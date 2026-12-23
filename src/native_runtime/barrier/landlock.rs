//! The files a plugin's process may open: its plugin's folder, and what Bun needs to run. From ABI
//! 6, Landlock also holds its signals and abstract sockets to itself.

use std::ffi::{CStr, CString, OsStr};
use std::fs;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use tokio::process::Command;

use super::Reach;

const CREATE_VERSION: u32 = 1;
const RULE_PATH_BENEATH: u32 = 1;

const EXECUTE: u64 = 1 << 0;
const WRITE_FILE: u64 = 1 << 1;
const READ_FILE: u64 = 1 << 2;
const READ_DIR: u64 = 1 << 3;
/// The thirteen rights of ABI 1, every one a rule must give back.
const ABI_1: u64 = (1 << 13) - 1;
const REFER: u64 = 1 << 13;
const TRUNCATE: u64 = 1 << 14;
const IOCTL_DEV: u64 = 1 << 15;
/// A rule on a file takes no other right.
const ON_A_FILE: u64 = EXECUTE | WRITE_FILE | READ_FILE | TRUNCATE | IOCTL_DEV;

const SCOPE_ABSTRACT_SOCKETS: u64 = 1 << 0;
const SCOPE_SIGNALS: u64 = 1 << 1;

#[repr(C)]
struct RulesetAttr {
    handled_fs: u64,
    handled_net: u64,
    scoped: u64,
}

#[repr(C, packed)]
struct PathBeneath {
    allowed: u64,
    parent_fd: RawFd,
}

/// What the running kernel supports. One without Landlock fails the spawn, or the files of the user
/// would be open to every plugin.
pub(super) fn abi() -> io::Result<u32> {
    // SAFETY: a null attribute of no length, with this flag, only asks for the version.
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            CREATE_VERSION,
        )
    };
    if abi > 0 {
        return Ok(abi as u32);
    }
    let e = io::Error::last_os_error();
    Err(match e.raw_os_error() {
        Some(libc::ENOSYS) => io::Error::other("native plugins need Linux 5.13 or later"),
        Some(libc::EOPNOTSUPP) => io::Error::other(
            "native plugins need Landlock, which this system turned off: add it to the `lsm=` boot \
             option",
        ),
        _ => e,
    })
}

struct Ruleset {
    fd: OwnedFd,
    handled: u64,
}

impl Ruleset {
    fn new(abi: u32) -> io::Result<Self> {
        let mut handled = ABI_1;
        for (since, right) in [(2, REFER), (3, TRUNCATE), (5, IOCTL_DEV)] {
            if abi >= since {
                handled |= right;
            }
        }
        let attr = RulesetAttr {
            handled_fs: handled,
            handled_net: 0,
            scoped: if abi >= 6 {
                SCOPE_ABSTRACT_SOCKETS | SCOPE_SIGNALS
            } else {
                0
            },
        };
        // An older kernel takes the fields past its own when they are zero.
        // SAFETY: `attr` is live for the call, with its own size.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                &raw const attr,
                size_of_val(&attr),
                0u32,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new descriptor that nothing else owns. The kernel makes it close-on-exec.
        let fd = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
        Ok(Self { fd, handled })
    }

    /// Gives back `rights` on `path` and on everything below it.
    fn allow(&self, path: &Path, rights: u64) -> io::Result<()> {
        let is_dir = fs::metadata(path)?.is_dir();
        let path = CString::new(path.as_os_str().as_bytes())?;
        let rights = if is_dir { rights } else { rights & ON_A_FILE };
        allow_at(self.fd.as_raw_fd(), &path, rights & self.handled)
    }
}

/// Also runs in the forked child, where only system calls are sound.
fn allow_at(ruleset: RawFd, path: &CStr, allowed: u64) -> io::Result<()> {
    // SAFETY: `path` ends with a NUL.
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a new descriptor that nothing else owns.
    let parent = unsafe { OwnedFd::from_raw_fd(fd) };
    let rule = PathBeneath {
        allowed,
        parent_fd: parent.as_raw_fd(),
    };
    // SAFETY: `rule` is the struct this rule type takes, live for the call.
    let added = unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            ruleset,
            RULE_PATH_BENEATH,
            &raw const rule,
            0u32,
        )
    };
    if added != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The folder of the dynamic loader, read from Bun's own header. Its libraries sit beside it on
/// every distribution, the Nix store included.
fn loader_dir(bun: &Path) -> io::Result<PathBuf> {
    const INTERP: u64 = 3;
    const PATH_MAX: u64 = 4096;

    fn number(bytes: &[u8]) -> u64 {
        bytes.iter().rev().fold(0, |n, b| (n << 8) | u64::from(*b))
    }

    let file = fs::File::open(bun)?;
    let mut header = [0u8; 64];
    file.read_exact_at(&mut header, 0)?;
    // 64 bits, little-endian.
    if !header.starts_with(b"\x7fELF\x02\x01") {
        return Err(io::Error::other("Bun is not a program of this machine"));
    }
    let (table, size, count) = (
        number(&header[32..40]),
        number(&header[54..56]),
        number(&header[56..58]),
    );
    for i in 0..count {
        let mut entry = [0u8; 56];
        file.read_exact_at(&mut entry, table + i * size)?;
        if number(&entry[0..4]) != INTERP {
            continue;
        }
        let mut name = vec![0u8; number(&entry[32..40]).min(PATH_MAX) as usize];
        file.read_exact_at(&mut name, number(&entry[8..16]))?;
        let name = CStr::from_bytes_until_nul(&name).map_err(io::Error::other)?;
        let loader = fs::canonicalize(OsStr::from_bytes(name.to_bytes()))?;
        if let Some(dir) = loader.parent() {
            return Ok(dir.to_path_buf());
        }
    }
    Err(io::Error::other("Bun names no dynamic loader"))
}

/// What name resolution reads. A rule follows a file and not its name, and these files get replaced
/// while a plugin runs: the rule goes on the folder that holds each one. `/etc` is always open, for
/// a link there that a plain file replaces.
fn allow_resolver(ruleset: &Ruleset) -> io::Result<()> {
    let etc = Path::new("/etc");
    ruleset.allow(etc, READ_FILE)?;
    for name in [
        "resolv.conf",
        "nsswitch.conf",
        "hosts",
        "host.conf",
        "gai.conf",
    ] {
        let path = etc.join(name);
        // A link whose target is not written yet still names its folder.
        let Ok(real) =
            fs::canonicalize(&path).or_else(|_| fs::read_link(&path).map(|to| etc.join(to)))
        else {
            continue;
        };
        let Some(dir) = real.parent().and_then(|dir| fs::canonicalize(dir).ok()) else {
            continue;
        };
        let target = if holds_private_files(&dir) {
            &real
        } else {
            &dir
        };
        match ruleset.allow(target, READ_FILE) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            done => done?,
        }
    }
    Ok(())
}

/// `/run` holds the sockets and keys of the session, `/` everything.
fn holds_private_files(dir: &Path) -> bool {
    [
        std::env::home_dir(),
        std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
        Some(std::env::temp_dir()),
    ]
    .into_iter()
    .flatten()
    .any(|private| private.starts_with(dir))
}

/// What Bun reads of itself in `/proc`. The whole folder would show the sockets of every process; a
/// file of `task` would too, and Bun only lists that one.
const OWN_PROC: [(&str, u64); 5] = [
    ("stat", READ_FILE),
    ("statm", READ_FILE),
    ("maps", READ_FILE),
    ("cgroup", READ_FILE),
    ("task", READ_DIR),
];

pub(super) fn confine(
    cmd: &mut Command,
    reach: Reach,
    data_dir: &Path,
    abi: u32,
) -> io::Result<()> {
    let ruleset = Ruleset::new(abi)?;
    let bun = fs::canonicalize(cmd.as_std().get_program())?;
    ruleset.allow(&bun, EXECUTE | READ_FILE)?;
    ruleset.allow(&loader_dir(&bun)?, EXECUTE | READ_FILE)?;
    // For `os.freemem()`. `/proc/stat`, which `os.cpus()` reads, counts what other processes do.
    ruleset.allow(Path::new("/proc/meminfo"), READ_FILE)?;
    // A rule needs the folder to exist.
    fs::create_dir_all(data_dir)?;
    ruleset.allow(data_dir, ruleset.handled & !EXECUTE)?;
    if reach == Reach::Network {
        allow_resolver(&ruleset)?;
    }
    // SAFETY: the closure runs in the forked child of a process with many threads, where only bare
    // system calls are sound. It writes its paths on the stack and allocates nothing.
    unsafe {
        cmd.pre_exec(move || {
            // A descriptor the app left inheritable would stay open past every rule.
            if libc::syscall(
                libc::SYS_close_range,
                3u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            for (name, rights) in OWN_PROC {
                let mut path = [0u8; 32];
                write!(&mut path[..31], "/proc/{}/{name}", libc::getpid())?;
                let path = CStr::from_bytes_until_nul(&path)
                    .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
                allow_at(ruleset.fd.as_raw_fd(), path, rights)?;
            }
            // Without it, an unprivileged process may not confine itself.
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::syscall(
                    libc::SYS_landlock_restrict_self,
                    ruleset.fd.as_raw_fd(),
                    0u32,
                ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}
