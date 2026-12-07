//! Native file open/save dialog via CEF `BrowserHost::run_file_dialog`, and the system folder
//! picker for folders (`super::folder_picker`). Backs `showOpenDialog` and `showSaveDialog` from
//! `@luna/lib.native`. The work is posted to the CEF UI thread as a Task; the selected paths are
//! returned via a oneshot channel (empty = cancelled).

use cef::*;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

use super::folder_picker::Answer;
use crate::util::path_reach::DiskPath;
use crate::util::reply::OnceReply;

/// Unspent dialog answers. A plugin names its own destination: this is what separates a path
/// the user picked from one the renderer invented. Bounded: dialogs a plugin opens and never uses
/// would grow it without end.
static USER_CHOICES: Mutex<Vec<Choice>> = Mutex::new(Vec::new());
const MAX_USER_CHOICES: usize = 32;

/// Distinguishes one answer from the next for the same path. Matching by path alone let `consume`
/// spend a fresh entry that superseded mid-download, while the write had used the old one.
static NEXT_CHOICE_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Directories the user picked in a folder dialog. An album is many files behind one answer; the
/// unit of consent there is the directory and not a name the plugin composed inside it. Session
/// only: process memory, nothing persisted, gone when the app closes.
static GRANTED_FOLDERS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
const MAX_GRANTED_FOLDERS: usize = 32;

struct Choice {
    id: u64,
    resolved: PathBuf,
    replace_confirmed: bool,
}

/// What makes one write legitimate. The two carry different lifetimes on purpose, and the difference
/// lives in the type rather than a flag: `consume` spends a file answer and must not touch a folder
/// grant, and a conditional consume is what spent the wrong entry once already.
pub(crate) enum Authorisation {
    /// One save dialog answer for one exact path, matched by identity and spent once written.
    File { id: u64, replace_confirmed: bool },
    /// A directory the user picked in a folder dialog. Lives for the session, is never spent, and
    /// never replaces anything: no prompt named any file inside it.
    Folder,
}

impl Authorisation {
    /// Did the user answer a prompt about replacing this exact file? False when it did not exist,
    /// when sanitisation renamed it since the prompt then named something else, and always under a
    /// folder grant.
    pub(crate) fn replace_confirmed(&self) -> bool {
        matches!(
            self,
            Self::File {
                replace_confirmed: true,
                ..
            }
        )
    }

    /// A file already on disk under a folder grant is left alone and reported as done, which is what
    /// lets a re-run over a part-downloaded album finish instead of failing track by track.
    pub(crate) fn skips_existing(&self) -> bool {
        matches!(self, Self::Folder)
    }
}

/// The ledger key: the destination as the kernel will resolve it for the write.
///
/// `..` is refused rather than resolved: POSIX resolves it after following symlinks, Windows
/// collapses it lexically first; no single key matches both, and a dialog answer never carries one.
/// The directory is canonicalised as the write will resolve it, but the final component stays literal
/// since `rename` does not follow a final symlink (canonicalising it would make a link and its target
/// share an entry). Ancestors not yet created cannot be canonicalised. The deepest existing one is
/// resolved instead, and the rest rejoined.
fn resolved(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    if path
        .components()
        .any(|part| part == std::path::Component::ParentDir)
    {
        return None;
    }
    let name = path.file_name()?;
    let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
    let mut cursor = path.parent()?;
    loop {
        if let Ok(base) = cursor.canonicalize() {
            let mut out = base;
            out.extend(tail.iter().rev());
            out.push(name);
            return Some(out);
        }
        tail.push(cursor.file_name()?);
        cursor = cursor.parent()?;
    }
}

/// Whether a dialog answer may become an authorisation at all: never one inside the app's own
/// files, whatever the user clicked, since the plugin that opened the dialog chose its default.
/// A grant that merely contains them stays: each write under it is judged again.
fn admissible(guard: Option<&crate::platform::install_guard::Protected>, path: &Path) -> bool {
    guard.is_none_or(|guard| !guard.covers(path))
}

/// Why a dialog answer did not become an authorisation. An unresolvable path fails later at the
/// download; a protected one is refused to the plugin now.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NotRecorded {
    Unresolvable,
    Protected,
}

/// Why a folder answer did not become a grant: what a file answer meets, or holding the home.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NotGranted {
    Location(NotRecorded),
    /// A folder that is the user's home or holds it: every configuration folder under it would be
    /// the plugin's to write into.
    HoldsHome,
}

impl From<NotRecorded> for NotGranted {
    fn from(why: NotRecorded) -> Self {
        Self::Location(why)
    }
}

/// Is `canonical` the home folder or one holding it? A home that cannot be named or resolved holds
/// every folder: refusing all grants beats one reaching the whole account. Both sides canonical,
/// since Windows hands back `\\?\C:\...` for one and `C:\...` for the other.
fn holds_home(canonical: &Path, home: Option<&Path>) -> bool {
    home.and_then(|home| home.canonicalize().ok())
        .is_none_or(|home| home.starts_with(canonical))
}

/// A file answer as the write will resolve it, unless it lies inside the app's own files. Shared by
/// the dialog that asks again on a refusal and by the record that mints the authorisation.
pub(crate) fn vet_destination(
    guard: Option<&crate::platform::install_guard::Protected>,
    path: &Path,
) -> Result<PathBuf, NotRecorded> {
    let resolved = resolved(path).ok_or(NotRecorded::Unresolvable)?;
    if !admissible(guard, &resolved) {
        return Err(NotRecorded::Protected);
    }
    Ok(resolved)
}

/// The same for a folder answer. Canonicalised outright rather than through `resolved`: the user
/// just picked it, and it exists. The key is the directory itself rather than a directory plus a
/// final component.
pub(crate) fn vet_folder(
    guard: Option<&crate::platform::install_guard::Protected>,
    home: Option<&Path>,
    dir: &Path,
) -> Result<PathBuf, NotGranted> {
    let canonical = dir.canonicalize().map_err(|_| NotRecorded::Unresolvable)?;
    if !admissible(guard, &canonical) {
        return Err(NotRecorded::Protected.into());
    }
    if holds_home(&canonical, home) {
        return Err(NotGranted::HoldsHome);
    }
    Ok(canonical)
}

/// Record what a dialog answered. Called on the dialog's own result: nothing the renderer
/// says can put a path in here.
pub(crate) fn record_user_choice(path: &Path, replace_confirmed: bool) -> Result<(), NotRecorded> {
    let resolved = match vet_destination(crate::platform::install_guard::get(), path) {
        Ok(resolved) => resolved,
        Err(NotRecorded::Unresolvable) => {
            crate::verr!(
                "[DIALOG] Cannot resolve the chosen destination: {}",
                path.display()
            );
            return Err(NotRecorded::Unresolvable);
        }
        Err(NotRecorded::Protected) => {
            crate::verr!(
                "[DIALOG] Refused a destination inside TidaLunar's own files: {}",
                path.display()
            );
            return Err(NotRecorded::Protected);
        }
    };
    let mut choices = USER_CHOICES.lock().unwrap_or_else(|e| e.into_inner());
    record_bounded(
        &mut choices,
        Choice {
            id: NEXT_CHOICE_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            resolved,
            replace_confirmed,
        },
    );
    Ok(())
}

/// Replaces any entry for the same destination, then bounds (in that order). One entry per
/// destination means a fresh answer needs no slot; bounding first destroyed an unrelated
/// authorisation and refused a download whose user had answered its dialog. Kept off the global,
/// testable without evicting entries a concurrent test holds.
fn record_bounded(choices: &mut Vec<Choice>, choice: Choice) {
    // One entry per destination: a fresh answer supersedes an unspent one. Appending left the oldest
    // in front of `find` for good. A retry kept a stale `replace_confirmed`, and `consume` could
    // not tell duplicates apart.
    choices.retain(|c| c.resolved != choice.resolved);
    if choices.len() >= MAX_USER_CHOICES {
        // Announced, not silent: the download that had this answer will be refused with a
        // message about no dialog, which would otherwise contradict what the user just did.
        let dropped = choices.remove(0);
        crate::verr!(
            "[DIALOG] {MAX_USER_CHOICES} dialog answers unused, dropping the oldest: {}",
            dropped.resolved.display()
        );
    }
    choices.push(choice);
}

/// The authorisation for `dest`: a save dialog answer for that exact path, else a folder grant
/// containing it. Does not consume: an attempt that fails downstream must not cost the user their
/// answer.
///
/// The file answer is checked first, being the more specific consent and the only one that can carry
/// a replace decision.
pub(crate) fn authorisation_for(dest: &Path) -> Option<Authorisation> {
    // Before anything resolves `dest`: canonicalising a path on a share connects to its host.
    if !reach_admitted(dest) {
        return None;
    }
    let wanted = resolved(dest)?;
    let choices = USER_CHOICES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(choice) = choices.iter().find(|c| c.resolved == wanted) {
        return Some(Authorisation::File {
            id: choice.id,
            replace_confirmed: choice.replace_confirmed,
        });
    }
    drop(choices);
    folder_grant_covers(&wanted).then_some(Authorisation::Folder)
}

/// A plugin names the destination of a download with no dialog at all: a share it never saw the
/// user pick must not even be resolved. One lock at a time, as `authorisation_for` takes them.
fn reach_admitted(dest: &Path) -> bool {
    use crate::util::path_reach::{Reach, admits};
    let reach = match dest.to_str() {
        Some(text) => Reach::of(text),
        // Every Windows path a plugin can give is UTF-8: one that is not was never chosen.
        None if cfg!(windows) => return false,
        None => Reach::Disk,
    };
    match reach {
        Reach::Disk => return true,
        Reach::Elsewhere => return false,
        Reach::Share(_) => {}
    }
    let chosen = {
        let choices = USER_CHOICES.lock().unwrap_or_else(|e| e.into_inner());
        admits(&reach, choices.iter().map(|c| c.resolved.as_path()))
    };
    chosen
        || admits(
            &reach,
            GRANTED_FOLDERS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(PathBuf::as_path),
        )
}

/// Spend an authorisation. Called once the file is on disk; one save dialog answer buys one
/// written file. Matched by id: an answer that arrived for the same path while the write ran is a
/// different entry, and spending it would consume consent nothing used.
///
/// A folder grant is not spendable: an album is many writes behind one answer.
pub(crate) fn consume(auth: Authorisation) {
    let Authorisation::File { id, .. } = auth else {
        return;
    };
    let mut choices = USER_CHOICES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(index) = choices.iter().position(|c| c.id == id) {
        choices.remove(index);
    }
}

/// Record a directory a folder dialog answered. Called on the dialog's own result, like
/// `record_user_choice`. Nothing the renderer says can put a path in here.
pub(crate) fn record_folder_grant(dir: &Path) -> Result<(), NotGranted> {
    let guard = crate::platform::install_guard::get();
    let canonical = match vet_folder(guard, crate::state::home_folder(), dir) {
        Ok(canonical) => canonical,
        Err(why @ NotGranted::Location(NotRecorded::Unresolvable)) => {
            crate::verr!(
                "[DIALOG] Cannot resolve the chosen folder, downloads to it will be refused: {}",
                dir.display()
            );
            return Err(why);
        }
        Err(why @ NotGranted::Location(NotRecorded::Protected)) => {
            crate::verr!(
                "[DIALOG] Refused a folder inside TidaLunar's own files: {}",
                dir.display()
            );
            return Err(why);
        }
        Err(why @ NotGranted::HoldsHome) => {
            crate::verr!(
                "[DIALOG] Refused a folder that is or holds the home folder: {}",
                dir.display()
            );
            return Err(why);
        }
    };
    let mut granted = GRANTED_FOLDERS.lock().unwrap_or_else(|e| e.into_inner());
    push_bounded(&mut granted, canonical);
    Ok(())
}

/// Deduplicate and bound. Kept off the global; the rule can be tested without evicting grants a
/// concurrent test holds, since libtest runs tests as threads in one process.
fn push_bounded(granted: &mut Vec<PathBuf>, canonical: PathBuf) {
    // Re-picking the same folder is the same consent, not a second one: appending would let a user
    // evict their own earlier grants by answering one dialog repeatedly.
    if granted.contains(&canonical) {
        return;
    }
    if granted.len() >= MAX_GRANTED_FOLDERS {
        // Announced, not silent: a download into the dropped folder is refused with a message about
        // no dialog, which would otherwise contradict what the user remembers doing.
        let dropped = granted.remove(0);
        crate::verr!(
            "[DIALOG] {MAX_GRANTED_FOLDERS} folder grants held, dropping the oldest: {}",
            dropped.display()
        );
    }
    granted.push(canonical);
}

/// Does a granted folder contain this destination? `dest_resolved` must already have been through
/// `resolved`, which refuses `..` and canonicalises the directory; this is a component-wise
/// containment test between two canonical paths rather than a string prefix.
fn folder_grant_covers(dest_resolved: &Path) -> bool {
    GRANTED_FOLDERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|granted| dest_resolved.starts_with(granted))
}

/// Would this write under a folder grant land in the home? `vet_folder` compares paths, and a bind
/// mount gives the home a second one. True when every covering grant passes through the home, and
/// when the destination or the home cannot be resolved.
pub(crate) fn folder_write_enters_home(dest: &Path) -> bool {
    use crate::platform::install_guard::FileId;
    let Some(wanted) = resolved(dest) else {
        return true;
    };
    let Some(home) = crate::state::home_folder().and_then(|home| home.canonicalize().ok()) else {
        return true;
    };
    let home_id = FileId::of(&home).ok();
    let covering: Vec<PathBuf> = GRANTED_FOLDERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|granted| wanted.starts_with(granted))
        .cloned()
        .collect();
    covering
        .iter()
        .all(|grant| passes_through_home(&wanted, grant, &home, home_id.as_ref(), FileId::of))
}

/// Is a directory of `wanted`, from its parent up to `grant`, the home? By identity, which no second
/// path changes, else by path where either side has no id.
fn passes_through_home<Id: PartialEq>(
    wanted: &Path,
    grant: &Path,
    home: &Path,
    home_id: Option<&Id>,
    id_of: impl Fn(&Path) -> std::io::Result<Id>,
) -> bool {
    wanted
        .ancestors()
        .skip(1)
        .take_while(|dir| dir.starts_with(grant))
        .any(|dir| match (home_id, id_of(dir)) {
            (Some(home_id), Ok(id)) => *home_id == id,
            _ => dir == home,
        })
}

/// Show a native file dialog. Returns a receiver resolving to the selected
/// paths (empty Vec = cancelled). Safe to call from any thread.
pub(crate) fn show_file_dialog(
    mode: FileDialogMode,
    title: Option<String>,
    default_path: Option<DiskPath>,
    filters: Vec<String>,
) -> oneshot::Receiver<Vec<String>> {
    let (tx, rx) = oneshot::channel();
    let sender = Arc::new(OnceReply::new(tx));
    let mut task = FileDialogTask::new(mode, title, default_path, filters, sender, false);
    post_task(ThreadId::UI, Some(&mut task));
    rx
}

/// CEF's own folder dialog, for when the system picker is not available. `default_path` is what
/// the picker got from a `DiskPath`, judged again since it comes back as a string.
#[cfg(target_os = "linux")]
pub(crate) fn show_cef_folder_dialog(
    title: Option<String>,
    default_path: Option<String>,
    sender: Answer,
) {
    let mut task = FileDialogTask::new(
        FileDialogMode::OPEN_FOLDER,
        title,
        default_path.as_deref().and_then(DiskPath::new),
        Vec::new(),
        sender,
        true,
    );
    post_task(ThreadId::UI, Some(&mut task));
}

/// `IntoIterator` consumes the list and cloning is no way around it: a clone of the borrowed
/// list CEF hands us becomes a variant `into_iter` reads as empty. The raw pointer round trip
/// keeps it readable, and frees nothing, since only an owned list is freed.
fn read_paths(list: &mut CefStringList) -> Vec<String> {
    let raw: *mut sys::_cef_string_list_t = list.into();
    CefStringList::from(raw).into_iter().collect()
}

wrap_run_file_dialog_callback! {
    struct FileDialogCallback {
        sender: Answer,
    }
    impl RunFileDialogCallback {
        fn on_file_dialog_dismissed(&self, file_paths: Option<&mut CefStringList>) {
            self.sender
                .send(file_paths.map(read_paths).unwrap_or_default());
        }
    }
}

wrap_task! {
    struct FileDialogTask {
        mode: FileDialogMode,
        title: Option<String>,
        default_path: Option<DiskPath>,
        filters: Vec<String>,
        sender: Answer,
        cef_only: bool,
    }
    impl Task {
        fn execute(&self) {
            let Some(host) = crate::app_state::with_state(|s| s.browser.clone())
                .flatten()
                .and_then(|b| b.host())
            else {
                // No browser/host: resolve empty; the JS promise must still settle.
                self.sender.send(Vec::new());
                return;
            };

            if self.mode == FileDialogMode::OPEN_FOLDER && !self.cef_only {
                // The top-level window, readable only here on the UI thread.
                #[cfg(target_os = "windows")]
                let owner = host.window_handle().0 as usize;
                #[cfg(not(target_os = "windows"))]
                let owner = host.window_handle() as usize;
                super::folder_picker::open(
                    owner,
                    self.title.clone(),
                    self.default_path.as_ref().map(|p| p.as_str().to_owned()),
                    self.sender.clone(),
                );
                return;
            }

            let title = self.title.as_deref().map(CefString::from);
            let default_path = self
                .default_path
                .as_ref()
                .map(|p| CefString::from(p.as_str()));

            let mut filters = CefStringList::new();
            for f in &self.filters {
                filters.append(f);
            }
            let mut cb = FileDialogCallback::new(self.sender.clone());

            // Always a list, never NULL: CEF documents only `title` as nullable and
            // dereferences `accept_filters` to transfer its contents. Empty = no restriction.
            host.run_file_dialog(
                self.mode,
                title.as_ref(),
                default_path.as_ref(),
                Some(&mut filters),
                Some(&mut cb),
            );
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/ui/file_dialog.rs"]
mod tests;
