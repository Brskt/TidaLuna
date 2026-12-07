//! A save or folder dialog whose answer may be refused. The user is told and picks
//! again or gives up, as Chromium does for a folder its File System Access API blocks: CEF has no
//! hook to refuse inside the native dialog, which has closed by the time the answer is judged.

use std::path::{Path, PathBuf};

use cef::FileDialogMode;
use tokio::sync::oneshot;

use super::file_dialog::{NotGranted, NotRecorded};
use crate::util::path_reach::DiskPath;

/// The two dialogs a turn opens, behind a seam that lets tests run the loop without CEF.
pub(crate) trait Dialogs: Sync {
    fn file(
        &self,
        mode: FileDialogMode,
        title: Option<String>,
        default_path: Option<DiskPath>,
        filters: Vec<String>,
    ) -> oneshot::Receiver<Vec<String>>;

    fn message(
        &self,
        title: &str,
        message: &str,
        detail: &str,
        buttons: &[String],
        default_id: i32,
        cancel_id: i32,
    ) -> oneshot::Receiver<i32>;
}

pub(crate) struct Native;

impl Dialogs for Native {
    fn file(
        &self,
        mode: FileDialogMode,
        title: Option<String>,
        default_path: Option<DiskPath>,
        filters: Vec<String>,
    ) -> oneshot::Receiver<Vec<String>> {
        super::file_dialog::show_file_dialog(mode, title, default_path, filters)
    }

    fn message(
        &self,
        title: &str,
        message: &str,
        detail: &str,
        buttons: &[String],
        default_id: i32,
        cancel_id: i32,
    ) -> oneshot::Receiver<i32> {
        super::message_dialog::show_message_dialog(
            title, message, detail, buttons, default_id, cancel_id,
        )
    }
}

/// Why an answer is turned down: where it points, or, for a save a download will write, its name.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    Location(NotRecorded),
    HoldsHome,
    NotAudioName,
}

impl From<NotRecorded> for Refusal {
    fn from(why: NotRecorded) -> Self {
        Self::Location(why)
    }
}

impl From<NotGranted> for Refusal {
    fn from(why: NotGranted) -> Self {
        match why {
            NotGranted::Location(why) => Self::Location(why),
            NotGranted::HoldsHome => Self::HoldsHome,
        }
    }
}

/// What one dialog answer amounts to.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Cancelled,
    /// The first path turned down, and why.
    Refused(PathBuf, Refusal),
    /// The answer as the dialog gave it: the caller hands it on unchanged.
    Chosen(Vec<String>),
}

/// `vet` is the site's own judgement of one path. Whatever it does not admit is refused, an
/// unresolvable path included: a blob download has no later gate that would refuse it.
pub(crate) fn classify<E: Into<Refusal>>(
    answer: Vec<String>,
    vet: impl Fn(&Path) -> Result<(), E>,
) -> Verdict {
    if answer.is_empty() {
        return Verdict::Cancelled;
    }
    for raw in &answer {
        if let Err(why) = vet(Path::new(raw)) {
            return Verdict::Refused(PathBuf::from(raw), why.into());
        }
    }
    Verdict::Chosen(answer)
}

/// One dialog, opened the same way on every turn.
pub(crate) struct Request {
    pub mode: FileDialogMode,
    pub title: Option<String>,
    pub default_path: Option<DiskPath>,
    pub filters: Vec<String>,
}

const CANCEL: i32 = 0;
const CHOOSE_ANOTHER: i32 = 1;

/// Open the dialog, judge the answer, and on a refusal say why and reopen until the user picks an
/// admitted location or cancels (empty result). Turns are uncapped: a count would turn repicking
/// the install folder into a silent cancel.
pub(crate) async fn choose_destination<D, J>(dialogs: &D, request: Request, judge: J) -> Vec<String>
where
    D: Dialogs,
    J: Fn(Vec<String>) -> Verdict + Clone + Send + 'static,
{
    loop {
        let answer = dialogs
            .file(
                request.mode,
                request.title.clone(),
                request.default_path.clone(),
                request.filters.clone(),
            )
            .await
            .unwrap_or_default();
        // Off the async worker, since judging resolves the path on disk.
        let judge = judge.clone();
        let Ok(verdict) = tokio::task::spawn_blocking(move || judge(answer)).await else {
            return Vec::new();
        };
        let (path, why) = match verdict {
            Verdict::Cancelled => return Vec::new(),
            Verdict::Chosen(paths) => return paths,
            Verdict::Refused(path, why) => (path, why),
        };
        crate::vprintln!(
            "[DIALOG] Refused {} ({why:?}), asking again",
            path.display()
        );
        let (title, choose) = match why {
            Refusal::Location(_) | Refusal::HoldsHome => {
                ("Location Not Allowed", "Choose Another Location")
            }
            Refusal::NotAudioName => ("File Name Not Allowed", "Choose Another Name"),
        };
        let message = match why {
            Refusal::Location(NotRecorded::Protected) => {
                "This folder holds TidaLunar's own files.\n\nChoose a location outside it."
            }
            Refusal::Location(NotRecorded::Unresolvable) => {
                "TidaLunar cannot use this location.\n\nChoose another one."
            }
            Refusal::HoldsHome => {
                "A folder picked here lets the plugin save audio files anywhere inside it without asking again.\n\n\
                 Your home folder, and any folder holding it, contains files other programs run.\n\n\
                 Choose a folder inside it, such as Music. Saving a single file in your home still works."
            }
            Refusal::NotAudioName => {
                "This file name must end in .flac or .m4a.\n\nChoose a name that does."
            }
        };
        let buttons = ["Cancel".to_string(), choose.to_string()];
        let reply = dialogs
            .message(
                title,
                message,
                &path.display().to_string(),
                &buttons,
                CHOOSE_ANOTHER,
                CANCEL,
            )
            .await;
        // A message that never answers stops too; reopening on no reply would loop unseen.
        if reply != Ok(CHOOSE_ANOTHER) {
            return Vec::new();
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/ui/destination_dialog.rs"]
mod tests;
