//! Process-wide clipboard writer.
//!
//! On X11 the clipboard contents are served by the owning process: a
//! transient `Clipboard` dropped right after `set_text` loses the selection on
//! minimal window managers. A single long-lived owner thread keeps one
//! `arboard::Clipboard` alive for the process lifetime and serializes writes,
//! which also sidesteps `Clipboard` not being `Send`.

use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;

use crate::util::closable::{Closable, CloseOnDrop};

/// Callers waiting on one write at most. A policy bound, not a measurement: the one known caller
/// writes once per sign-in.
const MAX_WAITERS: usize = 64;

/// How a write went: `Err` carries the clipboard's own reason.
pub(crate) type Written = Result<(), String>;

#[derive(Debug, PartialEq)]
pub(crate) enum WriteFault {
    /// `MAX_WAITERS` callers already wait on the next write.
    Busy,
    NoOwner(String),
}

impl std::fmt::Display for WriteFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => f.write_str("too many writes are already waiting"),
            Self::NoOwner(why) => write!(f, "no clipboard thread: {why}"),
        }
    }
}

/// The next text to write, and every caller it answers.
struct Pending {
    text: String,
    waiters: Vec<oneshot::Sender<Written>>,
}

/// One text waiting: a newer text replaces it, unless `MAX_WAITERS` callers already wait, which
/// refuses the write. A clipboard keeps only its last text anyway; replaced texts are never
/// written, and their callers receive the result of the write that replaced them.
#[derive(Default)]
struct Slot(Closable<Option<Pending>>);

impl Slot {
    fn submit(&self, text: String) -> Result<oneshot::Receiver<Written>, WriteFault> {
        self.0
            .deposit(text, |pending, text| {
                if pending
                    .as_ref()
                    .is_some_and(|pending| pending.waiters.len() >= MAX_WAITERS)
                {
                    return Err(WriteFault::Busy);
                }
                let (tx, rx) = oneshot::channel();
                match pending {
                    Some(pending) => {
                        pending.text = text;
                        pending.waiters.push(tx);
                    }
                    None => {
                        *pending = Some(Pending {
                            text,
                            waiters: vec![tx],
                        });
                    }
                }
                Ok(rx)
            })
            .map_err(|_| WriteFault::NoOwner("it stopped".into()))?
    }

    /// The next text to write, once one waits; `None` once closed.
    fn take(&self) -> Option<Pending> {
        self.0.wait_for(Option::take)
    }
}

fn own_clipboard(slot: &Slot) {
    // Closes the slot however this thread ends; otherwise its callers would wait on a write nobody
    // makes.
    let _closing = CloseOnDrop::new(&slot.0);
    // Created lazily: a transient init failure (no display yet) fails that write only, and the
    // next one tries again; once made, it is kept.
    let mut clipboard: Option<arboard::Clipboard> = None;
    while let Some(Pending { text, waiters }) = slot.take() {
        let written = write(&mut clipboard, text);
        if let Err(why) = &written {
            crate::vprintln!("[CLIP]   write failed: {why}");
        }
        for waiter in waiters {
            let _ = waiter.send(written.clone());
        }
    }
}

fn write(clipboard: &mut Option<arboard::Clipboard>, text: String) -> Written {
    let board = match clipboard {
        Some(board) => board,
        None => clipboard.insert(arboard::Clipboard::new().map_err(|e| e.to_string())?),
    };
    board.set_text(text).map_err(|e| e.to_string())
}

/// The owner thread's slot. The next write makes a replacement if the thread failed to start or
/// has stopped; neither failure is remembered.
static WRITER: Mutex<Option<Arc<Slot>>> = Mutex::new(None);

fn writer() -> Result<Arc<Slot>, WriteFault> {
    let mut held = WRITER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(slot) = held.as_ref().filter(|slot| !slot.0.is_closed()) {
        return Ok(slot.clone());
    }
    let slot = Arc::new(Slot::default());
    let owner = slot.clone();
    std::thread::Builder::new()
        .name("clipboard".into())
        .spawn(move || own_clipboard(&owner))
        .map_err(|e| WriteFault::NoOwner(e.to_string()))?;
    *held = Some(slot.clone());
    Ok(slot)
}

/// Queues `text` for the owner thread; the receiver gets the result of the write that answers it,
/// which is a newer text's when one replaced `text`.
pub(crate) fn write_text(text: String) -> Result<oneshot::Receiver<Written>, WriteFault> {
    writer()?.submit(text)
}

#[cfg(test)]
#[path = "../../tests/unit/platform/clipboard.rs"]
mod tests;
