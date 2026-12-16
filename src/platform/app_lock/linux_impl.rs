use std::fs::File;
use std::io::ErrorKind;
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::unix_common::{
    CHANNEL_DIR_FORBIDDEN, Cause, Exit, FOCUS_SIGNAL, Fate, LOCK_POLL_MS, Sender, Taken,
    channel_name, check_dir, classify, data_dir_hash, dispatch, own_uid, patience, refuse,
    report_hand_off, run_dir_in, take,
};
use super::{
    AppLock, Attempt, CLOSE_WAIT_MS, Focus, HANDOFF_BUDGET_MS, HandOff, Unguarded, Unserved,
    join_within,
};

/// Asks the kernel to attach the sender's credentials to every datagram that
/// arrives afterwards. Without it `recvmsg` carries no control message and
/// there is nothing to check.
pub(super) fn enable_peer_credentials(socket: &UnixDatagram) -> std::io::Result<()> {
    let on: libc::c_int = 1;
    // SAFETY: the option value is a `c_int` and the length passed is its own
    // size, which is the shape `SO_PASSCRED` expects. The descriptor is owned
    // by `socket`, which outlives the call.
    let rc = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PASSCRED,
            std::ptr::from_ref(&on).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// One datagram, plus the uid the kernel attributes it to.
///
/// The credential travels as a control message, and `std` still gates its
/// ancillary-data support behind nightly; the chain is walked here. The
/// union is what aligns that buffer for a `cmsghdr`. An array of bytes
/// promises no alignment, and its `align` arm exists for its type rather
/// than its value.
pub(super) fn recv_with_sender(
    socket: &UnixDatagram,
    buf: &mut [u8],
) -> std::io::Result<(usize, Option<u32>)> {
    #[repr(C)]
    union ControlBuffer {
        align: libc::cmsghdr,
        bytes: [u8; 64],
    }

    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    let mut control = ControlBuffer { bytes: [0; 64] };
    // SAFETY: `msghdr` is a C struct, and the fields left alone below are the
    // ones the kernel expects to read as zero.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = std::ptr::from_mut(&mut control).cast();
    msg.msg_controllen = std::mem::size_of::<ControlBuffer>() as _;

    // SAFETY: `msg` names the two buffers above, both of which outlive this
    // call, and the descriptor belongs to `socket`.
    let received = unsafe { libc::recvmsg(socket.as_raw_fd(), &mut msg, 0) };
    if received < 0 {
        return Err(std::io::Error::last_os_error());
    }

    let mut peer = None;
    // SAFETY: the receive succeeded, so `msg`'s control fields describe what
    // the kernel wrote into our own buffer, and the two macros only ever
    // yield a pointer inside it, aligned for a header by the union above.
    // Each read is unaligned so that neither claims more than that.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            let header = std::ptr::read_unaligned(cmsg);
            if header.cmsg_level == libc::SOL_SOCKET && header.cmsg_type == libc::SCM_CREDENTIALS {
                let cred = std::ptr::read_unaligned(libc::CMSG_DATA(cmsg).cast::<libc::ucred>());
                peer = Some(cred.uid);
                break;
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }

    Ok((received as usize, peer))
}

/// Sized for a deep link rather than the 5-byte focus word. A datagram longer
/// than this is truncated by the kernel, and the truncated remainder fails the
/// URL rule rather than navigating somewhere unintended.
pub(super) const MAX_SIGNAL: usize = super::MAX_LINK;

/// Owner read-write, plus the sticky bit the XDG spec names for a file of the
/// runtime directory that must survive its periodic clean-up.
pub(super) const CHANNEL_MODE: u32 = 0o1600;

/// The name earlier builds bind. No longer the lock (any account can hold an
/// abstract name), it stays bound for an earlier build launched now to find.
pub(super) fn legacy_addr(data_dir: &Path) -> std::io::Result<SocketAddr> {
    SocketAddr::from_abstract_name(format!("tidalunar-app-{:016x}", data_dir_hash(data_dir)))
}

/// Where the channel's socket lives: the session's runtime directory when it
/// is as private as the XDG spec promises, else our own `FALLBACK_DIR` in the
/// data directory. `None` when neither is private.
pub(super) fn channel_dir(data_dir: &Path, runtime: Option<PathBuf>, own: u32) -> Option<PathBuf> {
    if let Some(dir) = runtime.filter(|dir| dir.is_absolute())
        && check_dir(&dir, own, CHANNEL_DIR_FORBIDDEN).is_ok()
    {
        return Some(dir);
    }
    run_dir_in(data_dir, own)
}

/// The bound end of the channel. Its file is never unlinked on exit: only
/// `bind` removes one, under the lock. A successor's socket is out of reach
/// of the leaving holder.
pub(super) struct Channel {
    pub(super) socket: UnixDatagram,
    pub(super) path: PathBuf,
}

impl Channel {
    /// Only the lock holder binds, so a socket file already there belongs to a
    /// holder that is gone, and unlinking it cannot take a live one. A channel
    /// exists only with `CHANNEL_MODE` set.
    fn bind(path: PathBuf) -> std::io::Result<Self> {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        let channel = Self {
            socket: UnixDatagram::bind(&path)?,
            path,
        };
        // Still under the lock: a refused mode leaves no socket behind.
        if let Err(e) =
            std::fs::set_permissions(&channel.path, std::fs::Permissions::from_mode(CHANNEL_MODE))
        {
            let _ = std::fs::remove_file(&channel.path);
            return Err(e);
        }
        Ok(channel)
    }
}

/// What a launch finds for its data directory.
pub(super) enum Claim {
    /// This process holds the lock. `channel` is the reason when none could
    /// be bound: the lock still holds, but neither focus nor links can arrive.
    Holder {
        lock: File,
        channel: Result<Channel, Unserved>,
    },
    /// Another process of this account holds it, listening here; `None` when
    /// no private directory could name its channel.
    Held(Option<SocketAddr>),
    /// The guard cannot stand, and says why.
    Unguarded(Unguarded),
}

/// Takes the data directory's lock, or names the channel of whoever holds it.
pub(super) fn claim(data_dir: &Path, runtime: Option<PathBuf>, own: u32) -> Claim {
    let taken = match take(data_dir, own) {
        Ok(taken) => taken,
        Err(cause) => return Claim::Unguarded(cause),
    };
    let path = channel_dir(data_dir, runtime, own).map(|dir| dir.join(channel_name(data_dir)));
    match taken {
        Taken::Held(lock) => Claim::Holder {
            lock,
            channel: match path {
                Some(path) => Channel::bind(path).map_err(Unserved::Bind),
                None => Err(Unserved::NoChannelDir),
            },
        },
        Taken::Busy => Claim::Held(path.and_then(|path| SocketAddr::from_pathname(path).ok())),
    }
}

/// `(hostname, pid)` from Chromium's `SingletonLock` symlink target,
/// `<hostname>-<pid>`. The hostname may itself hold dashes.
pub(super) fn parse_singleton_lock(target: &str) -> Option<(&str, u32)> {
    let (host, pid) = target.rsplit_once('-')?;
    if host.is_empty() {
        return None;
    }
    Some((host, pid.parse().ok()?))
}

pub(super) fn hostname() -> Option<Vec<u8>> {
    let mut name = [0u8; 256];
    // SAFETY: the buffer is ours and its length is passed; gethostname writes
    // at most that many bytes.
    if unsafe { libc::gethostname(name.as_mut_ptr().cast(), name.len()) } != 0 {
        return None;
    }
    let len = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    Some(name[..len].to_vec())
}

/// An earlier build of ours runs on this data directory: CEF's `SingletonLock`
/// names a live process of this host and account, with our executable name.
/// Such a build takes no file lock; the symlink is its one attributable trace,
/// present once CEF is up. The path is its layout, whatever later builds use.
fn earlier_build_running(data_dir: &Path, own: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(target) = std::fs::read_link(data_dir.join("cef").join("SingletonLock")) else {
        return false;
    };
    let Some((host, pid)) = target.to_str().and_then(parse_singleton_lock) else {
        return false;
    };
    if hostname().as_deref() != Some(host.as_bytes()) {
        return false;
    }
    let proc = PathBuf::from(format!("/proc/{pid}"));
    let ours = std::fs::metadata(&proc).is_ok_and(|meta| meta.uid() == own);
    let exe = std::fs::read_link(proc.join("exe")).ok();
    let own_exe = std::env::current_exe().ok();
    ours && exe.is_some()
        && exe.as_deref().and_then(Path::file_name) == own_exe.as_deref().and_then(Path::file_name)
}

/// Asks for the credentials of every datagram, then listens. A failed ask is
/// logged, not fatal: every datagram then arrives unattributed and is refused.
/// Gives back what closing needs: a handle on the socket and the listener.
fn listen(
    socket: &UnixDatagram,
    closing: &Arc<AtomicBool>,
    fate: &Arc<Fate>,
) -> std::io::Result<(UnixDatagram, JoinHandle<()>)> {
    if let Err(e) = enable_peer_credentials(socket) {
        crate::vprintln!("[LOCK]   no peer credentials ({e}); signals will be refused");
    }
    let for_listener = socket.try_clone()?;
    let for_closing = socket.try_clone()?;
    let listener = spawn_focus_listener(for_listener, Arc::clone(closing), Arc::clone(fate))?;
    Ok((for_closing, listener))
}

/// What turns the channel away: the flag the listeners read, a handle on each
/// socket to shut, and the listeners to wait for.
pub(super) struct Closer {
    closing: Arc<AtomicBool>,
    sockets: Vec<UnixDatagram>,
    listeners: Mutex<Vec<JoinHandle<()>>>,
}

impl Closer {
    /// Stops reading new datagrams. A sender after this gets `EPIPE`, the file
    /// staying where it is (only `bind` removes it). Idempotent, and takes no lock.
    pub(super) fn stop(&self) {
        // Before the shutdown, which the listeners can only tell from an empty
        // datagram by this flag.
        self.closing.store(true, Ordering::Release);
        for socket in &self.sockets {
            if let Err(e) = socket.shutdown(Shutdown::Read) {
                crate::verr!(
                    "[LOCK]   the channel could not be closed ({e}); links may still arrive"
                );
            }
        }
    }

    /// [`stop`](Closer::stop), then delivers what already arrived: the pending
    /// link is final once this returns.
    pub(super) fn close(&self) {
        self.stop();
        // Held throughout: a second caller waits for the first to be done.
        let mut listeners = self.listeners.lock().unwrap_or_else(|e| e.into_inner());
        for listener in listeners.drain(..) {
            if !join_within(listener, Duration::from_millis(CLOSE_WAIT_MS)) {
                crate::verr!("[LOCK]   a channel listener did not stop; a link may be left unread");
            }
        }
    }
}

/// The closer of the guard `acquire_or_signal` handed out, for the sites that
/// have no handle on the lock, which is a local of `main`.
static CLOSER: OnceLock<Arc<Closer>> = OnceLock::new();

pub(super) fn close_channel() {
    if let Some(closer) = CLOSER.get() {
        closer.close();
    }
}

pub(super) fn shut_channel() {
    if let Some(closer) = CLOSER.get() {
        closer.stop();
    }
}

/// What the holder of the lock makes of the legacy name.
pub(super) enum Legacy {
    /// Bound: an earlier build launched now hands over to this instance.
    Bound(UnixDatagram),
    /// An earlier build of ours holds it and runs on this data directory;
    /// this launch hands over to it instead of starting beside it.
    EarlierBuild(SocketAddr),
    /// Held by a process nobody can attribute, possibly another account's,
    /// or no name at all. This instance holds the lock that matters.
    Unavailable,
}

pub(super) fn legacy(data_dir: &Path, own: u32) -> Legacy {
    let Ok(addr) = legacy_addr(data_dir) else {
        return Legacy::Unavailable;
    };
    match UnixDatagram::bind_addr(&addr) {
        Ok(socket) => Legacy::Bound(socket),
        Err(e) if e.kind() == ErrorKind::AddrInUse && earlier_build_running(data_dir, own) => {
            Legacy::EarlierBuild(addr)
        }
        Err(_) => Legacy::Unavailable,
    }
}

/// Held for the process lifetime.
pub(crate) struct Guard {
    _lock: File,
    _channel: Option<Channel>,
    _legacy: Option<UnixDatagram>,
    pub(super) closer: Arc<Closer>,
    fates: Vec<Arc<Fate>>,
}

impl Guard {
    /// Says the deaths that came before the session log was ours, and the
    /// readers say their own from here on.
    pub(super) fn report_deaths(&self) {
        for fate in &self.fates {
            fate.report();
        }
    }
}

pub(super) fn acquire_or_signal(url: Option<&str>) -> Option<AppLock> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let lock = acquire_in(&crate::state::cache_data_dir(), runtime, url)?;
    if let Some(guard) = &lock._guard {
        let _ = CLOSER.set(Arc::clone(&guard.closer));
    }
    Some(lock)
}

/// `acquire_or_signal` on the given directories (a test needs no global). Same
/// hand-over and takeover as the Windows twin, under one shared deadline.
pub(super) fn acquire_in(
    data_dir: &Path,
    runtime: Option<PathBuf>,
    url: Option<&str>,
) -> Option<AppLock> {
    let own = own_uid();
    let deadline = Instant::now() + Duration::from_millis(HANDOFF_BUDGET_MS);
    let mut unbound_since: Option<Instant> = None;
    let mut waited = false;
    loop {
        match claim(data_dir, runtime.clone(), own) {
            Claim::Holder { lock, channel } => {
                if waited {
                    crate::vprintln!("[LOCK]   The previous instance has left; taking over");
                }
                return hold(data_dir, own, lock, channel, url);
            }
            Claim::Held(addr) => {
                let outcome = match &addr {
                    Some(addr) => hand_over(addr, url),
                    None => Attempt::unasked(HandOff::NoListener),
                };
                let patience =
                    patience(&outcome.link, addr.is_some(), &mut unbound_since, deadline);
                if patience.is_some_and(|until| Instant::now() < until) {
                    waited = true;
                    std::thread::sleep(Duration::from_millis(LOCK_POLL_MS));
                    continue;
                }
                report_hand_off(url, &outcome);
                return None;
            }
            Claim::Unguarded(cause) => {
                return Some(AppLock {
                    _guard: None,
                    unserved: vec![Unserved::Unguarded(cause)],
                });
            }
        }
    }
}

/// The first instance: its channel and the legacy name listen, and `closer`
/// is what turns them away later.
fn hold(
    data_dir: &Path,
    own: u32,
    lock: File,
    channel: Result<Channel, Unserved>,
    url: Option<&str>,
) -> Option<AppLock> {
    let legacy_socket = match legacy(data_dir, own) {
        Legacy::Bound(socket) => Some(socket),
        Legacy::EarlierBuild(addr) => {
            report_hand_off(url, &hand_over(&addr, url));
            return None;
        }
        Legacy::Unavailable => None,
    };
    let closing = Arc::new(AtomicBool::new(false));
    let (mut sockets, mut listeners, mut unserved) = (Vec::new(), Vec::new(), Vec::new());
    let mut fates = Vec::new();
    let channel = match channel {
        Ok(channel) => Some(channel),
        Err(unbound) => {
            unserved.push(unbound);
            None
        }
    };
    let mut serve =
        |socket: &UnixDatagram, name: &'static str, failed: fn(std::io::Error) -> Unserved| {
            let fate = Arc::new(Fate::new(name));
            match listen(socket, &closing, &fate) {
                Ok((end, listener)) => {
                    sockets.push(end);
                    listeners.push(listener);
                    fates.push(fate);
                    true
                }
                Err(e) => {
                    unserved.push(failed(e));
                    false
                }
            }
        };
    // The channel without a reader is dropped: the flock is the lock, and a launch
    // then finds nobody to hand to instead of a holder that never reads.
    let channel = channel.filter(|c| serve(&c.socket, "channel", Unserved::Channel));
    // The legacy name stays bound (earlier builds take its bind as their lock).
    if let Some(socket) = &legacy_socket {
        serve(socket, "legacy", Unserved::Legacy);
    }
    Some(AppLock {
        _guard: Some(Guard {
            _lock: lock,
            _channel: channel,
            _legacy: legacy_socket,
            closer: Arc::new(Closer {
                closing,
                sockets,
                listeners: Mutex::new(listeners),
            }),
            fates,
        }),
        unserved,
    })
}

/// Hands over whatever this launch carried, falling back to the bare focus
/// word so a click still brings the window forward.
///
/// One socket carries both meanings here, unlike Windows where the focus
/// signal keeps an event of its own. Failing to open or connect it loses the
/// focus too, and that is the one case nothing here can rescue. It is
/// reported instead.
pub(super) fn hand_over(addr: &SocketAddr, url: Option<&str>) -> Attempt {
    let Ok(client) = UnixDatagram::unbound() else {
        return Attempt::unasked(HandOff::Failed);
    };
    if client.connect_addr(addr).is_err() {
        return Attempt::unasked(HandOff::NoListener);
    }
    let Some(url) = url else {
        let link = send_or_fail(&client, FOCUS_SIGNAL);
        let focus = if link == HandOff::Landed {
            Focus::Asked
        } else {
            Focus::NotAsked
        };
        return Attempt { link, focus };
    };
    // Refused here rather than truncated by the kernel on arrival, since a
    // cut URL fails the route rule at the far end and reads as a refused
    // link instead of an oversized one.
    if url.len() > MAX_SIGNAL {
        return Attempt {
            link: HandOff::TooLong,
            focus: ask_focus(&client),
        };
    }
    match client.send(url.as_bytes()) {
        Ok(_) => return Attempt::unasked(HandOff::Landed),
        // No focus word either: it would be turned away the same way.
        Err(e) if closed_by_peer(&e) => return Attempt::unasked(HandOff::Closing),
        Err(_) => {}
    }
    // The link did not go; the window still should.
    Attempt {
        link: HandOff::Failed,
        focus: ask_focus(&client),
    }
}

fn ask_focus(client: &UnixDatagram) -> Focus {
    match client.send(FOCUS_SIGNAL.as_bytes()) {
        Ok(_) => Focus::Asked,
        Err(_) => Focus::NotAsked,
    }
}

fn send_or_fail(client: &UnixDatagram, word: &str) -> HandOff {
    match client.send(word.as_bytes()) {
        Ok(_) => HandOff::Landed,
        Err(e) if closed_by_peer(&e) => HandOff::Closing,
        Err(_) => HandOff::Failed,
    }
}

/// What a send gets once the receiver shut its reading end (`EPIPE`) or closed
/// its socket after we connected (`ECONNREFUSED`). Only a send says so: a
/// connect to a socket nobody serves is a holder not bound yet, or never bound.
fn closed_by_peer(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        ErrorKind::BrokenPipe | ErrorKind::ConnectionRefused
    )
}

fn spawn_focus_listener(
    socket: UnixDatagram,
    closing: Arc<AtomicBool>,
    fate: Arc<Fate>,
) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("app-focus-listener".to_owned())
        .spawn(move || read_until_closed(&socket, &closing, &fate, recv_with_sender))
}

/// One datagram and its sender's uid; a test passes one that a signal cuts short.
pub(super) type Recv = fn(&UnixDatagram, &mut [u8]) -> std::io::Result<(usize, Option<u32>)>;

pub(super) fn read_until_closed(
    socket: &UnixDatagram,
    closing: &AtomicBool,
    fate: &Fate,
    recv: Recv,
) {
    let own = own_uid();
    let mut buf = [0u8; MAX_SIGNAL];
    let mut exit = Exit {
        fate,
        cause: Some(Cause::Panicked),
    };
    loop {
        // The length matters now that the payload varies (a receive that
        // ignored it would read stale bytes from the previous datagram).
        let (n, peer) = match recv(socket, &mut buf) {
            Ok(received) => received,
            // A signal handler installed without `SA_RESTART` ends the wait early.
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => {
                exit.cause = Some(Cause::Failed(e));
                return;
            }
        };
        // A shut socket reads as empty once its queue is drained, as an
        // empty datagram does; only the flag tells them apart.
        if n == 0 && closing.load(Ordering::Acquire) {
            exit.cause = None;
            return;
        }
        match classify(peer, own) {
            Sender::Ours => dispatch(&buf[..n]),
            Sender::Foreign(uid) => refuse(Some(uid)),
            Sender::Unattributed => refuse(None),
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/platform/app_lock/linux_impl.rs"]
mod tests;
