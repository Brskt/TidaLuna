use std::collections::VecDeque;
use std::fs;
use std::sync::{LazyLock, Mutex, Once};

use super::store::hold_moves_off;
use super::{Action, AudioCache, CacheError, CacheState, Request, locked};
use crate::util::closable::{Closable, CloseOnDrop};

enum Change {
    /// The cache on or off. A switch is a level: another switch waiting right behind this one
    /// makes this one moot.
    Switch {
        enabled: bool,
        completion: Option<Completion>,
    },
    /// A Clear: the applier takes the move gate before the cache lock and runs the wipe with the
    /// lock free between steps, which a closure over `&mut AudioCache` could not do.
    Wipe,
    /// A new cap: the applier lowers it under the lock, then runs the eviction pass with the lock
    /// free between steps, which a closure over `&mut AudioCache` could not do.
    Resize {
        max_bytes: u64,
        completion: Option<Completion>,
    },
}

impl Change {
    fn request(&self) -> Request {
        match self {
            Self::Switch { .. } => Request::Switch,
            Self::Wipe => Request::Clear,
            Self::Resize { .. } => Request::Resize,
        }
    }

    fn into_completion(self) -> Option<Completion> {
        match self {
            Self::Switch { completion, .. } | Self::Resize { completion, .. } => completion,
            Self::Wipe => None,
        }
    }
}

/// The reply a click waits on: the state its change left once applied, or why it heard none.
/// Dropped unanswered by any path, it fails as not applied, as CEF keeps the query open until
/// something answers and the page holds the click till then.
pub(crate) struct Completion(Option<Answer>);

type Answer = Box<dyn FnOnce(Result<CacheState, Unanswered>) + Send>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unanswered {
    /// A later change of its kind took its place before the applier reached it.
    Superseded,
    /// Nothing applied it: a poisoned lock, no thread to apply it, a panic in the change.
    NotApplied,
}

impl Unanswered {
    pub(crate) fn status(self) -> i32 {
        match self {
            Self::Superseded => 409,
            Self::NotApplied => 500,
        }
    }

    pub(crate) fn phrase(self) -> &'static str {
        match self {
            Self::Superseded => "audio cache change superseded by a newer one",
            Self::NotApplied => "audio cache change not applied",
        }
    }
}

impl Completion {
    pub(crate) fn new(
        answer: impl FnOnce(Result<CacheState, Unanswered>) + Send + 'static,
    ) -> Self {
        Self(Some(Box::new(answer)))
    }

    fn answer(self, state: CacheState) {
        self.settle(Ok(state));
    }

    fn refuse(self, why: Unanswered) {
        self.settle(Err(why));
    }

    fn settle(mut self, outcome: Result<CacheState, Unanswered>) {
        if let Some(answer) = self.0.take() {
            answer(outcome);
        }
    }
}

impl Drop for Completion {
    fn drop(&mut self) {
        if let Some(answer) = self.0.take() {
            answer(Err(Unanswered::NotApplied));
        }
    }
}

/// A change waiting for the applier, with the click owed its outcome, if one asked.
enum Entry {
    Switch {
        enabled: bool,
        completion: Option<Completion>,
    },
    Wipe,
    Resize {
        max_bytes: u64,
        completion: Option<Completion>,
    },
}

/// The changes the applier has yet to start, folded as they arrive. A Clear merges into one
/// already waiting, which wipes everything it would; a cap replaces the waiting cap, and a switch
/// replaces one at the tail. No two switches then sit side by side, and at most five changes wait.
#[derive(Default)]
struct Pending {
    entries: VecDeque<Entry>,
}

/// What became of a change handed to [`Pending::push`]; a click handed back is answered outside
/// the lock.
#[must_use]
enum Pushed {
    Queued,
    /// It replaced one still waiting, whose click is handed back to be answered `Superseded`.
    Superseded(Completion),
}

impl Pending {
    fn push(&mut self, change: Change) -> Pushed {
        let replaced = match change {
            Change::Switch {
                enabled,
                completion,
            } => match self.entries.back_mut() {
                Some(Entry::Switch {
                    enabled: waiting,
                    completion: owed,
                }) => {
                    *waiting = enabled;
                    std::mem::replace(owed, completion)
                }
                _ => {
                    self.entries.push_back(Entry::Switch {
                        enabled,
                        completion,
                    });
                    None
                }
            },
            Change::Wipe => {
                if !self
                    .entries
                    .iter()
                    .any(|entry| matches!(entry, Entry::Wipe))
                {
                    self.entries.push_back(Entry::Wipe);
                }
                None
            }
            Change::Resize {
                max_bytes: cap,
                completion,
            } => {
                let waiting = self.entries.iter_mut().find_map(|entry| match entry {
                    Entry::Resize {
                        max_bytes,
                        completion: owed,
                    } => Some((max_bytes, owed)),
                    _ => None,
                });
                match waiting {
                    Some((max_bytes, owed)) => {
                        *max_bytes = cap;
                        std::mem::replace(owed, completion)
                    }
                    None => {
                        self.entries.push_back(Entry::Resize {
                            max_bytes: cap,
                            completion,
                        });
                        None
                    }
                }
            }
        };
        replaced.map_or(Pushed::Queued, Pushed::Superseded)
    }
}

/// Closed once no applier will run any change: it never started, or it has ended.
#[derive(Default)]
struct ChangeQueue(Closable<Pending>);

impl ChangeQueue {
    fn push(&self, change: Change) {
        let request = change.request();
        match self.0.deposit(change, Pending::push) {
            Ok(Pushed::Queued) => {}
            Ok(Pushed::Superseded(replaced)) => replaced.refuse(Unanswered::Superseded),
            Err(change) => {
                drop(change.into_completion());
                crate::verr!("[CACHE]  {request:?} not applied: no thread to apply it");
            }
        }
    }

    /// The next change, once one waits; `None` once closed. The lock is released before the change
    /// runs: a Clear unlinks every cached file, and the UI thread pushes onto this queue.
    fn next(&self) -> Option<Entry> {
        self.0.wait_for(|pending| pending.entries.pop_front())
    }
}

fn apply_changes(queue: &ChangeQueue, slot: &Mutex<AudioCache>) {
    // A queue outliving the applier would take changes nobody runs, and the clicks waiting on them
    // would never be answered.
    let _closing = CloseOnDrop::new(&queue.0);
    while let Some(entry) = queue.next() {
        match entry {
            Entry::Switch {
                enabled,
                completion,
            } => apply_one(slot, Request::Switch, completion, move |cache| {
                cache.set_enabled(enabled);
                Ok(())
            }),
            Entry::Wipe => {
                // Gate first, cache lock second: a move in flight is waited out here with the lock
                // free for every lookup, and no other lands until the Clear is answered; the reply
                // carries the state the wipe left, a download's row included only if it came after.
                let moves_off = hold_moves_off();
                if slot.is_poisoned() {
                    crate::vprintln!("[CACHE]  Lock poisoned, Clear skipped");
                    continue;
                }
                let outcome = AudioCache::wipe(slot, &moves_off, &|p| fs::remove_file(p));
                apply_one(slot, Request::Clear, None, move |_| outcome);
                drop(moves_off);
            }
            Entry::Resize {
                max_bytes,
                completion,
            } => {
                if slot.is_poisoned() {
                    crate::vprintln!("[CACHE]  Lock poisoned, Resize skipped");
                    continue;
                }
                {
                    let mut cache = locked(slot);
                    cache.max_bytes = max_bytes;
                    cache.changed();
                }
                let outcome = AudioCache::drain(slot, None, 0, &|p| fs::remove_file(p));
                // The last step of the pass, the settling and the answer are one section: the
                // reply is numbered after every snapshot a step of the pass let the publisher
                // take, and carries the reason the pass left, if it did.
                apply_one(slot, Request::Resize, completion, move |cache| {
                    cache.finish_pass(Action::Resize, outcome)
                });
            }
        }
    }
}

fn apply_one(
    slot: &Mutex<AudioCache>,
    request: Request,
    owed: Option<Completion>,
    run: impl FnOnce(&mut AudioCache) -> Result<(), CacheError>,
) {
    let Ok(mut cache) = slot.lock() else {
        crate::vprintln!("[CACHE]  Lock poisoned, {request:?} skipped");
        return;
    };
    // Held across all three: the publisher can only snapshot the outcome with its record, and
    // the reply is numbered after every snapshot taken before the change.
    let outcome = run(&mut cache);
    cache.settle(request, outcome);
    let answered = owed.map(|completion| (completion, cache.state()));
    drop(cache);
    if let Some((completion, state)) = answered {
        completion.answer(state);
    }
}

static CHANGES: LazyLock<ChangeQueue> = LazyLock::new(ChangeQueue::default);

/// One thread applies the user's changes, in the order they were made. Racing for the lock on
/// threads of their own, a switch flipped off then on could land off. And none of it can run on
/// the UI thread its handlers live on: a clear or a lowered cap deletes files.
static APPLIER: Once = Once::new();

fn start_applier() {
    let applier = || apply_changes(&CHANGES, &crate::state::AUDIO_CACHE);
    // Not `thread::spawn`: a panic here would poison this lock for the process lifetime.
    if let Err(e) = std::thread::Builder::new()
        .name("cache-changes".into())
        .spawn(applier)
    {
        crate::verr!("[CACHE]  No thread to apply settings changes: {e}");
        CHANGES.0.close();
    }
}

/// Queue the cache on or off. The page learns the result once it is applied, and the click that
/// asked for it (if any) through `completion`.
pub(crate) fn queue_switch(enabled: bool, completion: Option<Completion>) {
    send_change(Change::Switch {
        enabled,
        completion,
    });
}

/// Queue a Clear. The wipe needs the move gate taken before the cache lock, and `apply_changes`
/// takes it.
pub(crate) fn queue_clear() {
    send_change(Change::Wipe);
}

/// Run by the applier: lowering the cap unlinks files, which must not happen on the UI thread its
/// callers run on, and the applier keeps the user's changes in order.
pub(crate) fn queue_resize(max_bytes: u64, completion: Option<Completion>) {
    send_change(Change::Resize {
        max_bytes,
        completion,
    });
}

fn send_change(change: Change) {
    APPLIER.call_once(start_applier);
    CHANGES.push(change);
}

#[cfg(test)]
#[path = "../../../tests/unit/player/cache/queue.rs"]
mod tests;
