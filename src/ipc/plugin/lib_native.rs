//! IPC handlers backing the `@luna/lib.native` module exports. Channels are
//! prefixed `__Luna.`: routed to `handle_plugin_ipc` with Promise support and
//! gated to trusted frames by `src/ui/client/ipc_gate.rs`.

use super::path_probe::DIALOG_PATHS;
use super::{ipc_callback_err, ipc_callback_ok, park_query, take_ipc_callback};
use crate::app_state::{IpcCallback, IpcMessage};
use crate::platform::clipboard::WriteFault;
use crate::platform::opener::{Opener, Settle, open_in_os_then, safe_open_url};
use crate::state::{NotAdmitted, Pool};
use crate::ui::activation::{ACTIVATION, Activation};
use crate::ui::destination_dialog::{Native, Refusal, Request, choose_destination, classify};
use crate::ui::file_dialog::{show_file_dialog, vet_folder};
use crate::ui::message_dialog::show_message_dialog;
use crate::util::byte_cap::{OverCap, bump_capped};
use crate::util::path_reach::DiskPath;
use cef::FileDialogMode;
use serde_json::{Value, json};
use std::sync::LazyLock;
use std::time::Instant;

/// Cap on plugin message boxes open at once. It is above one: a box a plugin leaves open must not
/// hold back another plugin's error.
const BOXES_OPEN_AT_ONCE: usize = 4;
/// Plugin message boxes waiting for a free place at most: more than the plugins every known store
/// lists together.
const BOXES_WAITING: usize = 128;
/// Cap on the text of one message box, fields and buttons summed; a readable error with its stack
/// trace takes a few KiB.
const MAX_BOX_TEXT_BYTES: u64 = 64 << 10;

static PLUGIN_BOXES: LazyLock<Pool> =
    LazyLock::new(|| Pool::with_queue_cap(BOXES_OPEN_AT_ONCE, BOXES_WAITING));

/// `clipboardWriteText(text) -> Promise<void>`: resolved once the text is written, as Electron
/// does. A non-string is refused: `IpcMessage::arg` would read it as an empty text, which would
/// clear the clipboard.
pub(super) fn handle_clipboard_write_text(msg: &IpcMessage, query_id: i64, callback: IpcCallback) {
    let Some(text) = msg.args.first().and_then(Value::as_str) else {
        ipc_callback_err(&callback, 400, "clipboardWriteText: text must be a string");
        return;
    };
    let written = match crate::platform::clipboard::write_text(text.to_owned()) {
        Ok(written) => written,
        Err(fault @ WriteFault::Busy) => {
            ipc_callback_err(
                &callback,
                503,
                &format!("clipboardWriteText refused: {fault}"),
            );
            return;
        }
        Err(fault) => {
            ipc_callback_err(
                &callback,
                500,
                &format!("clipboardWriteText failed: {fault}"),
            );
            return;
        }
    };
    if park_query(query_id, callback).is_none() {
        return;
    }
    crate::state::rt_handle().spawn(async move {
        let written = written.await;
        let Some(callback) = take_ipc_callback(query_id) else {
            return;
        };
        match written {
            Ok(Ok(())) => ipc_callback_ok(&callback, "null"),
            Ok(Err(why)) => {
                ipc_callback_err(&callback, 500, &format!("clipboardWriteText failed: {why}"));
            }
            Err(_) => {
                let why = "clipboardWriteText failed: the clipboard thread stopped";
                ipc_callback_err(&callback, 500, why);
            }
        }
    });
}

struct MessageBox {
    title: String,
    message: String,
    detail: String,
    buttons: Vec<String>,
    default_id: i32,
    cancel_id: i32,
}

impl MessageBox {
    /// Its text, fields and buttons summed, refused past `MAX_BOX_TEXT_BYTES`.
    fn within_text_cap(&self) -> Result<(), OverCap> {
        [&self.title, &self.message, &self.detail]
            .into_iter()
            .chain(&self.buttons)
            .try_fold(0, |sum, text| {
                bump_capped(sum, text.len(), MAX_BOX_TEXT_BYTES)
            })
            .map(|_| ())
    }
}

/// Shows `dialog` once a place is free, then hands the button pressed (`None`: closed unanswered)
/// to `answer`, if the page still waits. A box still waiting when the page leaves never opens.
fn show_plugin_box(
    channel: &'static str,
    dialog: MessageBox,
    query_id: i64,
    callback: IpcCallback,
    answer: impl FnOnce(&IpcCallback, Option<i32>) + Send + 'static,
) {
    // Refused before parking: the answer goes straight back and leaves nothing behind.
    if let Err(over) = dialog.within_text_cap() {
        ipc_callback_err(
            &callback,
            400,
            &format!("{channel} refused: its text {over}"),
        );
        return;
    }
    let Some(cancel) = park_query(query_id, callback) else {
        return;
    };
    crate::state::rt_handle().spawn(async move {
        // Held until the box closes: the boxes on screen are what the cap counts.
        let _open = match PLUGIN_BOXES.admit_unless(&cancel).await {
            Ok(permit) => permit,
            Err(NotAdmitted::Cancelled) => return,
            Err(NotAdmitted::Full(full)) => {
                if let Some(callback) = take_ipc_callback(query_id) {
                    ipc_callback_err(&callback, 503, &format!("{channel} refused: {full}"));
                }
                return;
            }
        };
        let pressed = show_message_dialog(
            &dialog.title,
            &dialog.message,
            &dialog.detail,
            &dialog.buttons,
            dialog.default_id,
            dialog.cancel_id,
        )
        .await
        .ok();
        if let Some(callback) = take_ipc_callback(query_id) {
            answer(&callback, pressed);
        }
    });
}

/// `openExternal(url) -> Promise<void>`: https-only, rejects otherwise. Resolved once the browser
/// is launched and rejected if it could not be; it does not wait for the browser to close.
pub(super) fn handle_open_external(msg: &IpcMessage, query_id: i64, callback: IpcCallback) {
    open_external_with(msg, query_id, callback, &ACTIVATION, Instant::now());
}

/// `handle_open_external` on `activation` at `now`. The URL is judged before an input is spent,
/// and a refusal answers before anything is parked.
fn open_external_with(
    msg: &IpcMessage,
    query_id: i64,
    callback: IpcCallback,
    activation: &Activation,
    now: Instant,
) {
    let Some(url) = safe_open_url(msg.arg(0)) else {
        ipc_callback_err(
            &callback,
            400,
            "openExternal blocked: only https URLs are allowed",
        );
        return;
    };
    // A refusal, not a failure: not logged. A looping plugin must not drive the log.
    let Some(ticket) = activation.take(now) else {
        ipc_callback_err(&callback, 503, "openExternal refused: no user input");
        return;
    };
    // Parked: a cancel drops the entry, but the launch cannot be undone and finds no one to answer.
    if park_query(query_id, callback).is_none() {
        return;
    }
    open_in_os_then(
        url.as_str(),
        Opener::Page(ticket),
        Settle::new(move |outcome| {
            let Some(callback) = take_ipc_callback(query_id) else {
                return;
            };
            match outcome {
                Ok(()) => ipc_callback_ok(&callback, "null"),
                Err(why) => {
                    ipc_callback_err(&callback, 500, &format!("openExternal failed: {why}"));
                }
            }
        }),
    );
}

/// A button index exactly as given: a fraction is no button and rounding would invent one, while
/// a value past `i32` is refused instead of cut down to another button.
fn button_index(v: &Value) -> Option<i32> {
    i32::try_from(v.as_i64()?).ok()
}

/// `showMessageBox(options) -> Promise<{ response, checkboxChecked }>`
pub(super) fn handle_show_message_box(msg: &IpcMessage, query_id: i64, callback: IpcCallback) {
    let opts = msg.args.first().cloned().unwrap_or(Value::Null);
    let title = opts
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let message = opts
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let detail = opts
        .get("detail")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let buttons: Vec<String> = opts
        .get("buttons")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .filter(|v: &Vec<String>| !v.is_empty())
        .unwrap_or_else(|| vec!["OK".to_string()]);
    let default_id = opts.get("defaultId").and_then(button_index).unwrap_or(-1);
    // Match Electron: absent cancelId resolves to the first "cancel"/"no" button, else a defaultId-aware seed.
    let cancel_id = match opts.get("cancelId").and_then(button_index) {
        Some(id) => id,
        None => {
            let mut id = if default_id == 0 && buttons.len() > 1 {
                1
            } else {
                0
            };
            for (i, button) in buttons.iter().enumerate() {
                let text = button.to_lowercase();
                if text == "cancel" || text == "no" {
                    id = i as i32;
                    break;
                }
            }
            id
        }
    };

    let dialog = MessageBox {
        title,
        message,
        detail,
        buttons,
        default_id,
        cancel_id,
    };
    show_plugin_box(
        "showMessageBox",
        dialog,
        query_id,
        callback,
        move |callback, pressed| {
            let response = pressed.unwrap_or(cancel_id);
            let result = json!({ "response": response, "checkboxChecked": false });
            ipc_callback_ok(callback, &result.to_string());
        },
    );
}

/// `showErrorBox(title, content) -> Promise<void>`
pub(super) fn handle_show_error_box(msg: &IpcMessage, query_id: i64, callback: IpcCallback) {
    let dialog = MessageBox {
        title: msg.arg(0).to_string(),
        message: msg.arg(1).to_string(),
        detail: String::new(),
        buttons: vec!["OK".to_string()],
        default_id: 0,
        cancel_id: 0,
    };
    show_plugin_box("showErrorBox", dialog, query_id, callback, |callback, _| {
        ipc_callback_ok(callback, "null")
    });
}

/// `showOpenDialog(options) -> Promise<{ canceled, filePaths }>`
pub(super) fn handle_show_open_dialog(msg: &IpcMessage, callback: IpcCallback) {
    let opts = msg.args.first().cloned().unwrap_or(Value::Null);
    let title = opts
        .get("title")
        .and_then(Value::as_str)
        .map(str::to_string);
    let default_path = plugin_default_path(&opts);
    let filters = parse_filters(&opts);

    let properties: Vec<&str> = opts
        .get("properties")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let wants_directory = asked_for_a_directory(&properties);
    let mode = if wants_directory {
        FileDialogMode::OPEN_FOLDER
    } else if properties.contains(&"multiSelections") {
        FileDialogMode::OPEN_MULTIPLE
    } else {
        FileDialogMode::OPEN
    };

    crate::state::rt_handle().spawn(async move {
        // Read only through the probe: on a dead mount the dialog opens without it.
        let default_path = match default_path {
            None => None,
            Some(path) if wants_directory => DIALOG_PATHS
                .run(move || crate::ui::folder_picker::start_folder(Some(path.as_str())))
                .await
                .flatten()
                .and_then(|start| start.into_os_string().into_string().ok())
                .and_then(|start| DiskPath::new(&start)),
            // Only statted here; CEF reads it again on the UI thread.
            Some(path) => {
                DIALOG_PATHS
                    .run(move || {
                        let _ = std::fs::symlink_metadata(path.as_str());
                        path
                    })
                    .await
            }
        };
        // Only a folder grants writes; a dialog opened to read a file is answered as is.
        let paths = if wants_directory {
            let guard = crate::platform::install_guard::get();
            let request = Request {
                mode,
                title,
                default_path,
                filters,
            };
            choose_destination(&Native, request, move |answer| {
                classify(answer, |dir| vet_folder_answer(guard, dir))
            })
            .await
        } else {
            show_file_dialog(mode, title, default_path, filters)
                .await
                .unwrap_or_default()
        };
        // A picked directory authorises the per-track writes an album makes into it, which no save
        // dialog ever sees. Taken from the dialog's own answer; the renderer cannot name the folder
        // itself, and off the async worker since canonicalising could block on a stalled mount.
        if wants_directory {
            use crate::ui::file_dialog::{NotGranted, NotRecorded, record_folder_grant};
            let granted = paths.clone();
            let refused = tokio::task::spawn_blocking(move || {
                granted.iter().find_map(|path| {
                    match record_folder_grant(std::path::Path::new(path)) {
                        Err(NotGranted::Location(NotRecorded::Protected)) => Some(PROTECTED_ANSWER),
                        Err(NotGranted::HoldsHome) => Some(HOME_ANSWER),
                        Ok(()) | Err(NotGranted::Location(NotRecorded::Unresolvable)) => None,
                    }
                })
            })
            .await
            .unwrap_or(None);
            // Refused here only if the location changed since the dialog judged it.
            if let Some(why) = refused {
                ipc_callback_err(&callback, 403, why);
                return;
            }
        }
        let result = json!({ "canceled": paths.is_empty(), "filePaths": paths });
        ipc_callback_ok(&callback, &result.to_string());
    });
}

/// Did the caller ask for a directory? This and nothing else mints a write grant: a dialog opened
/// to read a file leaves no permission behind.
fn asked_for_a_directory(properties: &[&str]) -> bool {
    properties.contains(&"openDirectory")
}

/// Does this `defaultPath` name a directory rather than a file? Electron's contract allows a bare
/// directory, meaning "open the dialog here with no suggested name", and `Path::file_name` ignores a
/// trailing separator; treating one as a file name silently moved the dialog to its parent.
fn names_a_directory(path: &DiskPath) -> bool {
    let raw = path.as_str();
    raw.chars().next_back().is_some_and(std::path::is_separator)
        || std::path::Path::new(raw).is_dir()
}

/// The name to open the dialog on, sanitised BEFORE it opens. What the user confirms is what gets
/// written. Sanitising after left the two different for any title carrying a character POSIX allows
/// and Windows refuses, and the overwrite prompt was then about a file we never wrote. Skipped when
/// the path names a directory: there is no name to clean.
fn suggested_save_name(path: &DiskPath) -> DiskPath {
    if names_a_directory(path) {
        return path.clone();
    }
    super::download::sanitized_destination(path.as_str())
        .ok()
        .and_then(|clean| clean.to_str().and_then(DiskPath::new))
        .unwrap_or_else(|| path.clone())
}

/// The dialog's start as the plugin proposed it, kept only on the disk. Dropped otherwise, never the
/// call: Electron opens without one, and on Windows a UNC start reaches its host before any click.
fn plugin_default_path(opts: &Value) -> Option<DiskPath> {
    let raw = opts.get("defaultPath").and_then(Value::as_str)?;
    let path = DiskPath::new(raw);
    if path.is_none() && !raw.is_empty() {
        crate::verr!(
            "[DIALOG] Dropped a default path that leaves the disk: {}",
            crate::util::truncate_str(raw, 120)
        );
    }
    path
}

/// `showSaveDialog(options) -> Promise<{ canceled, filePath }>`
pub(super) fn handle_show_save_dialog(msg: &IpcMessage, callback: IpcCallback) {
    let opts = msg.args.first().cloned().unwrap_or(Value::Null);
    let title = opts
        .get("title")
        .and_then(Value::as_str)
        .map(str::to_string);
    let raw_default = plugin_default_path(&opts);
    let filters = parse_filters(&opts);

    // Off the CEF UI thread (`on_query_str`), and the plugin's path is read only through the probe:
    // a dead network mount holds a stat until its server returns. `show_file_dialog` posts its own
    // UI-thread task and is safe to call from anywhere.
    crate::state::rt_handle().spawn(async move {
        let default_path = match raw_default {
            None => None,
            Some(path) => DIALOG_PATHS.run(move || suggested_save_name(&path)).await,
        };
        let guard = crate::platform::install_guard::get();
        let request = Request {
            mode: FileDialogMode::SAVE,
            title,
            default_path,
            filters,
        };
        let paths = choose_destination(&Native, request, move |answer| {
            classify(answer, |path| vet_save_answer(guard, path))
        })
        .await;
        let file_path = paths.into_iter().next().unwrap_or_default();
        // Recorded the way the download will resolve it, sanitised, since recording the raw answer
        // would never match; JS still gets the raw path unchanged. Off the async worker because the
        // existence test and the recording both touch the filesystem.
        if !file_path.is_empty() {
            let answered = file_path.clone();
            let recorded = tokio::task::spawn_blocking(move || record_save_answer(&answered)).await;
            // Refused here only if the location changed since the dialog judged it.
            if matches!(
                recorded,
                Ok(Err(crate::ui::file_dialog::NotRecorded::Protected))
            ) {
                ipc_callback_err(&callback, 403, PROTECTED_ANSWER);
                return;
            }
        }
        let result = json!({ "canceled": file_path.is_empty(), "filePath": file_path });
        ipc_callback_ok(&callback, &result.to_string());
    });
}

/// What a plugin hears when the user picked a path inside the app's own files.
const PROTECTED_ANSWER: &str = "the chosen location is inside TidaLunar's own files";

/// What a plugin hears when the user picked their home folder, or one holding it, for downloads.
const HOME_ANSWER: &str = "the chosen folder is the home folder or holds it";

/// Authorise the download that follows a save dialog's answer, under the sanitised name it will
/// write to.
fn record_save_answer(answered: &str) -> Result<(), crate::ui::file_dialog::NotRecorded> {
    match super::download::sanitized_destination(answered) {
        Ok(dest) => {
            // The OS prompts about replacing only when the file is already there, and
            // only for the name it was given: sanitisation can rename that, and the
            // prompt then said nothing about what gets written.
            let confirmed =
                dest.as_os_str() == std::path::Path::new(answered).as_os_str() && dest.exists();
            crate::ui::file_dialog::record_user_choice(&dest, confirmed)
        }
        Err(e) => {
            crate::verr!("[DIALOG] Unusable destination, download not authorised: {e:#}");
            Err(crate::ui::file_dialog::NotRecorded::Unresolvable)
        }
    }
}

/// The save dialog's own judgement, on the sanitised name `record_save_answer` records and the
/// download writes. Held to an audio name as `run` is: the download is a save answer's only reader,
/// no native plugin being sent a `grant` to write one itself.
fn vet_save_answer(
    guard: Option<&crate::platform::install_guard::Protected>,
    answered: &std::path::Path,
) -> Result<(), Refusal> {
    use crate::ui::file_dialog::NotRecorded;
    let dest = super::download::sanitized_destination(&answered.to_string_lossy())
        .map_err(|_| NotRecorded::Unresolvable)?;
    crate::ui::file_dialog::vet_destination(guard, &dest)?;
    if !super::download::audio_named(&dest) {
        return Err(Refusal::NotAudioName);
    }
    Ok(())
}

/// The folder dialog's own judgement. A protected folder and one holding the home are refused. One
/// that cannot be resolved gets no grant (`record_folder_grant`) and the download into it is what
/// fails; refusing it here would loop the dialog until the user gave up.
fn vet_folder_answer(
    guard: Option<&crate::platform::install_guard::Protected>,
    dir: &std::path::Path,
) -> Result<(), crate::ui::file_dialog::NotGranted> {
    use crate::ui::file_dialog::{NotGranted, NotRecorded};
    match vet_folder(guard, crate::state::home_folder(), dir) {
        Err(why @ (NotGranted::Location(NotRecorded::Protected) | NotGranted::HoldsHome)) => {
            Err(why)
        }
        Ok(_) | Err(NotGranted::Location(NotRecorded::Unresolvable)) => Ok(()),
    }
}

/// Flatten Electron-style `filters: [{ name, extensions: [...] }]` into the
/// `.ext` entries CEF's `accept_filters` accepts.
fn parse_filters(opts: &Value) -> Vec<String> {
    opts.get("filters")
        .and_then(Value::as_array)
        .map(|filters| {
            filters
                .iter()
                .filter_map(|f| f.get("extensions").and_then(Value::as_array))
                .flatten()
                .filter_map(Value::as_str)
                .filter(|ext| *ext != "*")
                .map(|ext| format!(".{ext}"))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
#[path = "../../../tests/unit/ipc/plugin/lib_native.rs"]
mod tests;
