//! The macOS side: the launcher confines itself, then becomes Bun. Apple deprecated these calls and
//! offers no other to a program outside its store. Chromium and Firefox use them too.

use std::ffi::{CStr, CString, OsString, c_char, c_int};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};

use tokio::process::Command;

use super::{Reach, launcher};

/// Nothing is open but what is named here. A path stands resolved, and one of ours comes as a
/// parameter: pasted into the text, a folder's name could add a rule.
///
/// The folder itself cannot go, only what is in it. A link in its place would open what it leads to at
/// the next start.
///
/// `deny default` leaves `process-info` open, and with it the environment of every process, the
/// app's included. `(target others)` would spare the process group, which is the app's. Without its
/// names, `sysctl-read` would show the same environment.
const PROFILE: &str = r#"
(version 1)
(deny default)
(allow process-exec (literal (param "BUN")))
(allow file-read* file-write* (subpath (param "DATA")))
(deny file-write-unlink (literal (param "DATA")))
(allow file-read* (literal "/"))
(allow file-read* (subpath "/usr/share/icu"))
(allow file-read* (literal "/private/etc/localtime"))
(allow file-read-metadata (literal "/var") (literal "/etc"))
(allow sysctl-read
    (sysctl-name-prefix "hw.") (sysctl-name-prefix "vm.") (sysctl-name-prefix "machdep.")
    (sysctl-name-prefix "kern.os") (sysctl-name-prefix "net.routetable")
    (sysctl-name "kern.version") (sysctl-name "kern.boottime") (sysctl-name "kern.hostname")
    (sysctl-name "kern.argmax") (sysctl-name "kern.maxfilesperproc"))
(deny process-info*)
(allow process-info* (target self))
"#;

/// Added for [`Reach::Network`]. The only local socket it opens is the name resolver's. A name under
/// the temporary folder can be asked about: a plugin looks for a socket there before it asks the app.
const NETWORK: &str = r#"
(allow network-outbound (remote ip))
(allow network-inbound network-bind (local ip))
(allow network-outbound (literal "/private/var/run/mDNSResponder"))
(allow file-read-metadata (subpath (param "TMP")))
"#;

unsafe extern "C" {
    fn sandbox_init_with_parameters(
        profile: *const c_char,
        flags: u64,
        parameters: *const *const c_char,
        error: *mut *mut c_char,
    ) -> c_int;
    fn sandbox_free_error(error: *mut c_char);
}

pub(super) fn command(bun: &Path, reach: Reach, data_dir: &Path) -> io::Result<Command> {
    // A rule needs the real path of the folder, which has to exist.
    std::fs::create_dir_all(data_dir)?;
    let mut cmd = launcher::command()?;
    cmd.arg(launcher::spelled(reach)).arg(data_dir).arg(bun);
    Ok(cmd)
}

/// Becomes Bun, confined. Returns only when it could not.
pub(super) fn run_bun(mut args: impl Iterator<Item = OsString>) -> io::Result<i32> {
    let (Some(reach), Some(data), Some(bun)) = (args.next(), args.next(), args.next()) else {
        return Err(io::Error::other("an argument is missing"));
    };
    let mut profile = PROFILE.to_string();
    if launcher::reach(&reach)? == Reach::Network {
        profile.push_str(NETWORK);
    }
    // Where Bun puts `os.tmpdir()`, from the same environment.
    let tmp = std::env::var_os("TMPDIR").and_then(|dir| std::fs::canonicalize(dir).ok());
    let bun = std::fs::canonicalize(bun)?;
    let parameters = [
        ("BUN", bun.clone()),
        ("DATA", std::fs::canonicalize(data)?),
        ("TMP", tmp.unwrap_or_else(|| "/private/tmp".into())),
    ];

    close_inherited_on_exec();
    sandbox(&profile, &parameters)?;
    Err(std::process::Command::new(bun).args(args).exec())
}

/// A descriptor the app left inheritable would stay open past every rule.
fn close_inherited_on_exec() {
    // SAFETY: both calls take plain integers. One that names no open descriptor changes nothing.
    unsafe {
        for fd in 3..libc::getdtablesize() {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
}

fn sandbox(profile: &str, parameters: &[(&str, PathBuf)]) -> io::Result<()> {
    let profile = CString::new(profile)?;
    let mut strings = Vec::new();
    for (name, value) in parameters {
        strings.push(CString::new(*name)?);
        strings.push(CString::new(value.as_os_str().as_bytes())?);
    }
    let pointers: Vec<*const c_char> = strings
        .iter()
        .map(|s| s.as_ptr())
        .chain([std::ptr::null()])
        .collect();
    let mut error: *mut c_char = std::ptr::null_mut();
    // SAFETY: the strings and the array outlive the call, and the array ends with a null.
    let refused = unsafe {
        sandbox_init_with_parameters(profile.as_ptr(), 0, pointers.as_ptr(), &raw mut error)
    } != 0;
    if !refused {
        return Ok(());
    }
    if error.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call gave a string of its own, read once and then given back.
    let why = unsafe {
        let why = CStr::from_ptr(error).to_string_lossy().into_owned();
        sandbox_free_error(error);
        why
    };
    Err(io::Error::other(why))
}
