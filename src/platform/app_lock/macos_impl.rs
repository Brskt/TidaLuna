use std::ffi::OsString;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use super::stream_channel::{self, Acquired, Closer, Wiring};
use super::unix_common;
use super::{AppLock, launch_link};

/// The account on the far end of a connection, as the kernel reports it.
fn peer_uid(stream: &UnixStream) -> std::io::Result<u32> {
    let (mut uid, mut gid): (libc::uid_t, libc::gid_t) = (0, 0);
    // SAFETY: the descriptor is owned by `stream`, which outlives the call, and both outputs
    // are locals the call writes to.
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(uid)
}

/// The system's per-user temporary directory, the fallback for a data directory whose path is too
/// long for a socket address. `None` when the system gives no absolute one; `bind_first` also
/// checks that no other account can enter it.
fn user_temp_dir() -> Option<PathBuf> {
    // SAFETY: a null buffer of length zero asks only for the size `confstr` needs.
    let size = unsafe { libc::confstr(libc::_CS_DARWIN_USER_TEMP_DIR, std::ptr::null_mut(), 0) };
    if size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size];
    // SAFETY: the buffer is ours and its length is passed; `confstr` writes at most that many
    // bytes, the terminating NUL included.
    let written = unsafe {
        libc::confstr(
            libc::_CS_DARWIN_USER_TEMP_DIR,
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if written == 0 || written > buf.len() {
        return None;
    }
    buf.truncate(written - 1);
    Some(PathBuf::from(OsString::from_vec(buf))).filter(|dir| dir.is_absolute())
}

/// The closer of the guard `acquire_or_signal` handed out, for the sites that have no handle on
/// the lock, which is a local of `main`.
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

pub(super) fn acquire_or_signal(url: Option<&str>) -> Option<AppLock> {
    let wiring = Wiring {
        peer: peer_uid,
        out: Arc::new(unix_common::dispatch),
    };
    let acquired = stream_channel::acquire_in(
        &crate::state::cache_data_dir(),
        user_temp_dir(),
        &wiring,
        url,
        launch_link::drain,
    );
    match acquired {
        Acquired::Left => None,
        Acquired::Running {
            guard,
            unserved,
            late_link,
        } => {
            if let Some(guard) = &guard {
                let _ = CLOSER.set(Arc::clone(&guard.closer));
            }
            Some(AppLock {
                _guard: guard,
                late_link,
                unserved,
            })
        }
    }
}

#[cfg(test)]
pub(super) fn channel_paths(data_dir: &std::path::Path) -> Vec<PathBuf> {
    stream_channel::candidates(data_dir, user_temp_dir().as_deref())
}

#[cfg(test)]
#[path = "../../../tests/unit/platform/app_lock/macos_impl.rs"]
mod tests;
