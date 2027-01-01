//! The launch that finds the lock taken: what it hands the running instance, or how it takes over.

use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, FALSE, GetLastError, HANDLE,
    WAIT_ABANDONED, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Pipes::{GetNamedPipeServerProcessId, WaitNamedPipeW};
use windows_sys::Win32::System::Threading::{
    EVENT_MODIFY_STATE, OpenEventW, SetEvent, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

use super::identity::owner_sid;
use super::pipe::{MAX_LINK, open_instance, write_link};
use crate::platform::app_lock::{
    Attempt, Focus, HANDOFF_BUDGET_MS, HandOff, NO_LISTENER_GRACE_MS, ObjectOwner, OwnIdentity,
    classify_owner,
};

/// One slice of the budget, letting an instance that frees up early be
/// answered early instead of after the whole of it.
const LINK_PIPE_WAIT_MS: u32 = 250;

/// The pause before looking again for a pipe that is not there yet.
/// `WaitNamedPipeW` needs an existing name, which leaves this the one case
/// with nothing to wait on but the lock, when there is one.
const LINK_RETRY_PAUSE_MS: u32 = 50;

/// The deadline a launch that did not get the lock works to, for the pipe and
/// for the lock alike.
pub(super) fn handoff_deadline() -> Instant {
    Instant::now() + Duration::from_millis(HANDOFF_BUDGET_MS)
}

/// Whether a launch that did not get the lock ended up owning it.
pub(super) enum HandedOff {
    /// The running instance has what this launch carried, or nothing could be
    /// done; the launch ends.
    Left,
    /// The lock came free while waiting: this launch is the first instance.
    Owner,
}

/// Hands the running instance whatever this launch carried. A link that lands
/// raises the window there; with no link, or one that did not land, the focus
/// signal raises it.
///
/// The pipe is opened for every launch, link or not: its server is the one
/// process the kernel names, and this launch grants it the foreground. Windows
/// refuses a raise from a signal to a process nobody granted (the window stays
/// behind a flashing taskbar button); a launch started by the foreground
/// process may grant it, as Chromium's process finder does.
///
/// With the `lock` to wait on, a pipe that is not there is waited out on that
/// lock until `deadline`, and a launch that gets it ends as the first instance.
pub(super) fn hand_off(
    url: Option<&str>,
    pipe_name: &[u16],
    own: &OwnIdentity,
    focus_name: &[u16],
    lock: Option<HANDLE>,
    deadline: Instant,
) -> HandedOff {
    let wait = lock.map(|mutex| LockWait { mutex, focus_name });
    let pipe = match connect_link_pipe(pipe_name, own, wait, deadline) {
        Reach::Owner => return HandedOff::Owner,
        Reach::Pipe(pipe) => {
            grant_foreground(pipe);
            Ok(pipe)
        }
        Reach::Lost(unanswered) => {
            crate::verr!("[LOCK]   no foreground grant: {}", unanswered.reason());
            Err(unanswered)
        }
    };
    let handoff = match (url, pipe) {
        (Some(raw), Ok(pipe)) if raw.len() <= MAX_LINK => Some(write_link(pipe, raw)),
        (url, Ok(pipe)) => {
            // No link, or one too long: closed unwritten, the far end's read
            // fails and delivers nothing.
            // SAFETY: our own client end, closed once.
            unsafe { CloseHandle(pipe) };
            url.map(|_| HandOff::TooLong)
        }
        (url, Err(unanswered)) => url.map(|_| unanswered),
    };
    if let Some(HandOff::Landed) = handoff {
        crate::vprintln!("[LOCK]   Handed a deep link to the running instance");
        return HandedOff::Left;
    }
    // Asked before the verdict is logged, letting the line say what happened to the window.
    let focus = ask_focus(focus_name);
    match handoff {
        Some(link) => Attempt { link, focus }.report_lost(),
        None if focus == Focus::Asked => {
            crate::vprintln!("[LOCK]   Another instance is running; {focus}");
        }
        // Ungated: a focus request that reaches nobody.
        None => crate::verr!("[LOCK]   Another instance is running; {focus}"),
    }
    HandedOff::Left
}

/// Signals the running instance's focus event, and says how far that got.
fn ask_focus(focus_name: &[u16]) -> Focus {
    // SAFETY: focus_name is NUL-terminated UTF-16; null if no event exists.
    let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, FALSE, focus_name.as_ptr()) };
    if event.is_null() {
        // SAFETY: reads this thread's last error, set by the call above.
        return Focus::Gone(unsafe { GetLastError() });
    }
    // SAFETY: event opened with EVENT_MODIFY_STATE; signalled then closed, with
    // the error read before the close.
    unsafe {
        let focus = if SetEvent(event) == 0 {
            Focus::Unset(GetLastError())
        } else {
            Focus::Asked
        };
        CloseHandle(event);
        focus
    }
}

/// How a launch that found the lock taken got to the instance holding it.
enum Reach {
    /// A client end of the link pipe, its server known to be ours.
    Pipe(HANDLE),
    /// The lock came free while the pipe was away: this launch owns it now.
    Owner,
    /// Neither, and why.
    Lost(HandOff),
}

/// Whether `lock` was just taken by this thread: free, or left by an owner whose
/// thread ended, which is how a holder that exits releases it.
fn took(lock: HANDLE, wait_ms: u32) -> bool {
    // SAFETY: a live mutex handle; the wait is thread-safe.
    let wait = unsafe { WaitForSingleObject(lock, wait_ms) };
    wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED
}

/// The lock a launch waits on, and the focus event of the holder it waits for.
#[derive(Clone, Copy)]
struct LockWait<'a> {
    mutex: HANDLE,
    focus_name: &'a [u16],
}

/// Whether the holder still serves focus requests. Its listener closes the only
/// handle to the event when it stops, and an event is destroyed with its last
/// handle (CreateEventW, CloseHandle docs); the name is gone with it. This
/// launch's own handle lives for the length of the call.
fn focus_event_exists(focus_name: &[u16]) -> bool {
    // SAFETY: focus_name is NUL-terminated UTF-16; null if no event exists.
    let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, FALSE, focus_name.as_ptr()) };
    if event.is_null() {
        // SAFETY: reads this thread's last error, set by the call above.
        return unsafe { GetLastError() } != ERROR_FILE_NOT_FOUND;
    }
    // SAFETY: the handle opened above, closed once.
    unsafe { CloseHandle(event) };
    true
}

/// Retries only while the OS says the answer could still change.
///
/// The retry is bounded by diagnosis rather than by patience: a busy pipe and
/// an absent one are both transient and get the budget, anything else is
/// answered once and reported. The previous single attempt lost the startup
/// race outright.
///
/// A pipe that is absent is not made yet, or no longer there, or never was. With
/// a `lock` to wait on, the pause between looks is spent on it, freeing this
/// launch the moment the holder is gone. A holder still serving focus gets only
/// the startup grace; one that stopped serving it is closing, and gets the budget.
///
/// The one site a client handle is born, and the handle leaves it only once the
/// kernel names its server as ours: nothing is granted to, or written into, a name
/// another account claimed first. A foreign holder is not retried, since our own
/// server cannot coexist with it.
fn connect_link_pipe(
    pipe_name: &[u16],
    own: &OwnIdentity,
    lock: Option<LockWait<'_>>,
    deadline: Instant,
) -> Reach {
    let mut alive_since: Option<Instant> = None;
    loop {
        if let Some(pipe) = open_instance(pipe_name) {
            let refused = match classify_owner(owner_sid(pipe).as_deref(), own) {
                ObjectOwner::Ours => return Reach::Pipe(pipe),
                ObjectOwner::Foreign(sid) => {
                    crate::vprintln!("[LOCK]   link pipe held by {sid}, refused");
                    HandOff::ForeignServer
                }
                ObjectOwner::Unattributed => HandOff::UnattributedServer,
            };
            // SAFETY: our own client end, closed once and unwritten.
            unsafe { CloseHandle(pipe) };
            return Reach::Lost(refused);
        }
        // Why this attempt found nothing, kept only for the iteration that
        // runs out of budget.
        // SAFETY: reads this thread's last error, just set by open_instance.
        let unanswered = match unsafe { GetLastError() } {
            // Every instance is serving someone. The listener creates the
            // next one while the current is still connected, freeing this as
            // soon as that conversation ends.
            ERROR_PIPE_BUSY => {
                // SAFETY: pipe_name is NUL-terminated UTF-16.
                unsafe { WaitNamedPipeW(pipe_name.as_ptr(), LINK_PIPE_WAIT_MS) };
                if lock.is_some_and(|lock| took(lock.mutex, 0)) {
                    return Reach::Owner;
                }
                HandOff::Busy
            }
            // The name is not there. `WaitNamedPipeW` needs one; the pause goes
            // to the lock, or to a clock when there is none.
            ERROR_FILE_NOT_FOUND => {
                match lock {
                    Some(lock) if took(lock.mutex, LINK_RETRY_PAUSE_MS) => {
                        return Reach::Owner;
                    }
                    // Alive (still serving focus) and without a pipe, or not
                    // yet with one: it gets the grace the startup race needs,
                    // not the budget. Looked at again each time, since a holder
                    // that is closing drops its focus event before its pipe.
                    Some(lock) if focus_event_exists(lock.focus_name) => {
                        let since = *alive_since.get_or_insert_with(Instant::now);
                        if since.elapsed() >= Duration::from_millis(NO_LISTENER_GRACE_MS) {
                            return Reach::Lost(HandOff::NoListener);
                        }
                    }
                    Some(_) => {}
                    None => {
                        std::thread::sleep(Duration::from_millis(u64::from(LINK_RETRY_PAUSE_MS)))
                    }
                }
                HandOff::NoListener
            }
            // Not a race, since another attempt cannot answer differently.
            _ => return Reach::Lost(HandOff::Failed),
        };
        if Instant::now() >= deadline {
            return Reach::Lost(unanswered);
        }
    }
}

/// Lets the process serving `pipe` take the foreground until the user's next
/// input elsewhere.
///
/// The PID comes from the kernel, not the other end, and the grant reaches
/// exactly the process a link written here would (`ASFW_ANY` would hand it to
/// the whole session). A refusal is ungated for the reason the lost-link report
/// is (see `hand_off`); a success speaks only under `LOGS`, as the others there do.
fn grant_foreground(pipe: HANDLE) {
    let mut pid: u32 = 0;
    // SAFETY: a live client end of a named pipe; pid receives the server's id.
    if unsafe { GetNamedPipeServerProcessId(pipe, &mut pid) } == 0 {
        crate::verr!(
            "[LOCK]   no foreground grant: server pid unknown (gle={})",
            // SAFETY: reads this thread's last error, just set by the call above.
            unsafe { GetLastError() }
        );
        return;
    }
    // SAFETY: plain Win32 call on a process id; no memory is shared.
    let ok = unsafe { AllowSetForegroundWindow(pid) };
    if ok == 0 {
        crate::verr!(
            "[LOCK]   foreground grant to pid {pid} refused (gle={})",
            // SAFETY: reads this thread's last error, just set by the call above.
            unsafe { GetLastError() }
        );
    } else {
        crate::vprintln!("[LOCK]   foreground granted to pid {pid}");
    }
}
