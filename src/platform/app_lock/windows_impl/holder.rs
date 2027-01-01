//! The instance that holds the lock, its listeners, and how they close.

use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, FALSE, HANDLE, TRUE, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Pipes::ConnectNamedPipe;
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, INFINITE, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};

use super::hand_off::{hand_off, handoff_deadline};
use super::identity::owner_sid;
use super::namespace::{UserNamespace, in_namespace};
use super::pipe::{create_instance, open_instance, serve_instance};
use super::{FOCUS_LEAF, MutexGuard, Names};
use crate::platform::app_lock::{
    AppLock, CLOSE_WAIT_MS, LinkChannel, ObjectOwner, OwnIdentity, Unserved, classify_owner,
    join_within, post_focus,
};

struct SendHandle(HANDLE);

// SAFETY: a Win32 HANDLE is process-wide, not thread-bound, and each kind of
// handle sent through here is used only by thread-safe APIs: the focus event
// by WaitForMultipleObjects/SetEvent/CloseHandle, the link pipe by ConnectNamedPipe,
// ReadFile, DisconnectNamedPipe and CloseHandle, the stop event by SetEvent and
// the same wait. A focus event and a pipe belong to exactly one thread at a time;
// the stop event is shared, and is only signalled, never closed.
unsafe impl Send for SendHandle {}
// SAFETY: shared only through the stop event, whose two uses are thread-safe.
unsafe impl Sync for SendHandle {}

impl SendHandle {
    // Accessor (not a field read): the closure captures the whole wrapper;
    // disjoint capture of `.0` alone would move a bare `*mut c_void`, not Send.
    fn get(&self) -> HANDLE {
        self.0
    }
}

/// What the holder of the lock makes of the legacy name.
#[derive(Debug)]
enum Legacy {
    /// Held: an earlier build launched now finds this instance.
    Held(HANDLE),
    /// An earlier build of ours holds it; this launch hands over to it.
    EarlierBuild,
    /// Held by another or unreadable owner, or not openable. The lock that
    /// matters is ours.
    Unavailable,
}

/// `name` is `LEGACY_LOCK_PREFIX` plus our SID.
fn legacy_lock(name: &[u16], own: &OwnIdentity) -> Legacy {
    // SAFETY: NUL-terminated name; an owned handle or null.
    let mutex = unsafe { CreateMutexW(ptr::null(), FALSE, name.as_ptr()) };
    if mutex.is_null() {
        return Legacy::Unavailable;
    }
    // SAFETY: a live handle.
    let wait = unsafe { WaitForSingleObject(mutex, 0) };
    if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
        return Legacy::Held(mutex);
    }
    // An earlier build created it with its token's default owner, which
    // `classify_owner` already accepts.
    let earlier = wait == WAIT_TIMEOUT
        && classify_owner(owner_sid(mutex).as_deref(), own) == ObjectOwner::Ours;
    // SAFETY: our handle, closed once.
    unsafe { CloseHandle(mutex) };
    if earlier {
        Legacy::EarlierBuild
    } else {
        Legacy::Unavailable
    }
}

/// The first instance, `mutex` owned by this thread: it listens for focus
/// signals and links, and the closer is what turns them away later.
pub(super) fn first_instance(
    url: Option<&str>,
    mutex: HANDLE,
    namespace: UserNamespace,
    names: &Names,
    own: &OwnIdentity,
) -> Option<AppLock> {
    let attributes = namespace.attributes();
    let focus_name = in_namespace(&names.namespace, FOCUS_LEAF);
    let legacy = match legacy_lock(&names.legacy_lock, own) {
        Legacy::Held(handle) => handle,
        Legacy::EarlierBuild => {
            hand_off(
                url,
                &names.pipe,
                own,
                &names.legacy_focus,
                None,
                handoff_deadline(),
            );
            // SAFETY: our own lock, closed once, so the earlier build stays
            // the only instance.
            unsafe { CloseHandle(mutex) };
            return None;
        }
        Legacy::Unavailable => ptr::null_mut(),
    };
    let wake = Arc::new(PipeWake {
        closing: AtomicBool::new(false),
        focus_alive: AtomicUsize::new(0),
        pipe: names.pipe.clone(),
    });
    // Manual-reset and unnamed: every focus listener waits on it beside its own
    // event, and it stays signalled once closing has begun.
    // SAFETY: no name, no attributes; an owned handle or null.
    let stop = unsafe { CreateEventW(ptr::null(), TRUE, FALSE, ptr::null()) };
    let mut unserved = Vec::new();
    if stop.is_null() {
        unserved.push(Unserved::Stop(std::io::Error::last_os_error()));
    }
    let mut listeners = Listeners {
        focus: Vec::new(),
        link: None,
    };
    let mut kept = Vec::new();
    // SAFETY: focus_name is NUL-terminated UTF-16; auto-reset, owned handle.
    let event = unsafe { CreateEventW(&attributes, FALSE, FALSE, focus_name.as_ptr()) };
    if event.is_null() {
        unserved.push(Unserved::Focus(std::io::Error::last_os_error()));
    } else {
        match spawn_focus_listener(event, stop, &wake) {
            Ok(listener) => listeners.focus.push(listener),
            Err(e) => {
                // Kept until closing begins: its presence is what tells a launch
                // this holder is not leaving, whether or not a thread reads it.
                kept.push(SendHandle(event));
                unserved.push(Unserved::Focus(e));
            }
        }
    }
    // The event an earlier build signals once it finds the legacy lock held.
    if !legacy.is_null() {
        // SAFETY: NUL-terminated name; auto-reset, owned handle.
        let event = unsafe { CreateEventW(ptr::null(), FALSE, FALSE, names.legacy_focus.as_ptr()) };
        if event.is_null() {
            unserved.push(Unserved::LegacyFocus(std::io::Error::last_os_error()));
        } else {
            match spawn_focus_listener(event, stop, &wake) {
                Ok(listener) => listeners.focus.push(listener),
                Err(e) => {
                    // SAFETY: no thread took it; it is ours alone, closed once. An
                    // earlier build reads nothing from it but the signal.
                    unsafe { CloseHandle(event) };
                    unserved.push(Unserved::LegacyFocus(e));
                }
            }
        }
    }
    // The address exists before this function returns, letting a link
    // that arrives in the next instant find something to write to.
    // Created here rather than inside the listener thread, which the
    // caller outruns. A client arriving first got `ERROR_FILE_NOT_FOUND`,
    // and the only retry was gated on the pipe being busy instead.
    let link = match create_instance(&names.pipe) {
        Some(pipe) => match spawn_link_listener(pipe, Arc::clone(&wake)) {
            Ok(listener) => {
                listeners.link = Some(listener);
                LinkChannel::Listening
            }
            Err(e) => {
                // SAFETY: no thread took it; it is ours alone, closed once. A launch then
                // finds no pipe instead of one that takes its link and never reads.
                unsafe { CloseHandle(pipe) };
                unserved.push(Unserved::Link(e));
                LinkChannel::Unavailable
            }
        },
        // Deep links are done for this run, and the window still comes
        // forward on a focus signal. The verdict travels rather than
        // being announced here; `report_channels` speaks it once the
        // log has been rotated.
        None => LinkChannel::Unavailable,
    };
    let closer = Closer {
        wake,
        stop: SendHandle(stop),
        kept: Mutex::new(kept),
        listeners: Mutex::new(listeners),
    };
    Some(AppLock {
        _mutex: MutexGuard {
            handle: mutex,
            legacy,
            _namespace: Some(namespace),
        },
        link,
        closer: Some(Arc::new(closer)),
        unserved,
    })
}

/// What takes the link pipe's name down once closing has begun, and when: the
/// focus events go first; the pipe never leaves while its holder's focus event
/// is still there. A launch tells a leaving holder from a live one without a pipe
/// by that event.
struct PipeWake {
    closing: AtomicBool,
    /// Focus listeners still serving: the last one out wakes the pipe.
    focus_alive: AtomicUsize,
    pipe: Vec<u16>,
}

impl PipeWake {
    /// The pipe listener sits in ConnectNamedPipe, which only a client ends. One
    /// that writes nothing makes the read fail (`ERROR_BROKEN_PIPE`): nothing is
    /// delivered, and past `closing` no next instance is made.
    fn wake(&self) {
        if let Some(client) = open_instance(&self.pipe) {
            // SAFETY: our own client end, closed once and unwritten.
            unsafe { CloseHandle(client) };
        }
    }

    fn focus_closed(&self) {
        // SeqCst with `Closer::stop`: this sees `closing`, or stop sees no listener left.
        if self.focus_alive.fetch_sub(1, Ordering::SeqCst) == 1
            && self.closing.load(Ordering::SeqCst)
        {
            self.wake();
        }
    }
}

/// What turns the link pipe and the focus events away: the wake (and its `closing`
/// flag) the listeners share, the event the focus listeners wait on beside their own,
/// the focus events no thread serves, and the listeners to wait for.
pub(in crate::platform::app_lock) struct Closer {
    wake: Arc<PipeWake>,
    stop: SendHandle,
    kept: Mutex<Vec<SendHandle>>,
    listeners: Mutex<Listeners>,
}

/// The listeners closing waits for, the focus ones before the pipe one.
struct Listeners {
    focus: Vec<JoinHandle<()>>,
    link: Option<JoinHandle<()>>,
}

impl Closer {
    /// Stops serving new clients without waiting for the listeners: the focus
    /// events go, then the pipe's name with the last focus listener, or here when
    /// none runs. A link sent after this finds no pipe, and its sender waits on
    /// the lock. Idempotent.
    pub(super) fn stop(&self) {
        // Before the signals, which the listeners act on by reading it.
        self.wake.closing.store(true, Ordering::SeqCst);
        // Before the stop event, which may let the last focus listener take the pipe down.
        for event in self
            .kept
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
        {
            // SAFETY: no thread waits on it and nothing else closes it; drained, each is closed once.
            unsafe { CloseHandle(event.get()) };
        }
        if !self.stop.get().is_null() {
            // SAFETY: the stop event is a live handle, never closed.
            unsafe { SetEvent(self.stop.get()) };
        }
        if self.wake.focus_alive.load(Ordering::SeqCst) == 0 {
            self.wake.wake();
        }
    }

    /// [`stop`](Closer::stop), then waits for the listeners: what a connected
    /// client already wrote is delivered once this returns.
    pub(super) fn close(&self) {
        self.stop();
        // Held throughout: a second caller waits for the first to be done.
        let mut listeners = self.listeners.lock().unwrap_or_else(|e| e.into_inner());
        // One deadline for the group.
        let deadline = Instant::now() + Duration::from_millis(CLOSE_WAIT_MS);
        for listener in listeners.focus.drain(..) {
            if !join_within(listener, deadline.saturating_duration_since(Instant::now())) {
                crate::verr!("[LOCK]   a focus listener did not stop; its event stays open");
            }
        }
        // Again: a focus listener past its deadline never woke it.
        self.wake.wake();
        if let Some(listener) = listeners.link.take()
            && !join_within(listener, Duration::from_millis(CLOSE_WAIT_MS))
        {
            crate::verr!("[LOCK]   the link listener did not stop; a link may be left unread");
        }
    }
}

/// One connection at a time, serially. A deep link arrives on a click, not in
/// a stream, and a queue here would only let a stalled reader hide the next one.
/// Past `closing` it serves the connection in hand and makes no next instance,
/// the name going with the last. A failed start leaves the pipe with the caller.
fn spawn_link_listener(first: HANDLE, wake: Arc<PipeWake>) -> std::io::Result<JoinHandle<()>> {
    let served = SendHandle(first);
    std::thread::Builder::new()
        .name("app-link-listener".to_owned())
        .spawn(move || {
            let mut pipe = served.get();
            loop {
                // SAFETY: freshly created server end; blocks until a client connects.
                unsafe { ConnectNamedPipe(pipe, ptr::null_mut()) };

                // The next instance before this conversation ends, not after,
                // since the name is the address clients look for and closing
                // the only instance would take the address down with it.
                let next = if wake.closing.load(Ordering::SeqCst) {
                    None
                } else {
                    create_instance(&wake.pipe)
                };
                serve_instance(pipe);
                match next {
                    Some(handle) => {
                        pipe = handle;
                        // Closing began during that conversation: an earlier wake found no
                        // free instance. With no focus listener left to wake `next`, wake it
                        // here.
                        if wake.closing.load(Ordering::SeqCst)
                            && wake.focus_alive.load(Ordering::SeqCst) == 0
                        {
                            wake.wake();
                        }
                    }
                    None => return,
                }
            }
        })
}

/// Serves `event` until `stop` is signalled, then closes it: a wait on a handle
/// closed under it is undefined; the thread that waits is the one that closes,
/// and the name goes with it. A null `stop` is never signalled. A failed start
/// leaves the event with the caller.
fn spawn_focus_listener(
    event: HANDLE,
    stop: HANDLE,
    wake: &Arc<PipeWake>,
) -> std::io::Result<JoinHandle<()>> {
    let served = SendHandle(event);
    let stop = SendHandle(stop);
    let pipe_wake = Arc::clone(wake);
    // Counted before it runs (the pipe cannot leave ahead of its event).
    wake.focus_alive.fetch_add(1, Ordering::SeqCst);
    let spawned = std::thread::Builder::new()
        .name("app-focus-listener".to_owned())
        .spawn(move || {
            let handles = [served.get(), stop.get()];
            let count = if stop.get().is_null() { 1 } else { 2 };
            loop {
                // SAFETY: two live handles, or one when `stop` is null; neither is
                // closed while this wait runs, and the wait is thread-safe.
                let r = unsafe { WaitForMultipleObjects(count, handles.as_ptr(), FALSE, INFINITE) };
                // The event is the first handle; the stop event, or a failure, ends it.
                if r != WAIT_OBJECT_0 {
                    break;
                }
                post_focus();
            }
            // SAFETY: our event, waited on nowhere else and closed once.
            unsafe { CloseHandle(served.get()) };
            pipe_wake.focus_closed();
        });
    if spawned.is_err() {
        wake.focus_alive.fetch_sub(1, Ordering::SeqCst);
    }
    spawned
}
