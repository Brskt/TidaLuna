//! Windows and macOS confine a process from inside, or as it is made by hand. The app starts itself
//! again in place of Bun, and that process puts Bun behind the barrier.

use std::ffi::{OsStr, OsString};
use std::io::{self, Write};
use std::path::PathBuf;

use tokio::process::Command;

use super::Reach;
#[cfg(windows)]
use super::container::run_bun;
#[cfg(target_os = "macos")]
use super::seatbelt::run_bun;

/// The first argument of such a launch. What follows is each system's own, then Bun and its
/// arguments. It gives whoever passes it a process with fewer rights than their own.
const MARKER: &str = "--tidalunar-native-launcher";

/// The launcher's own failure, in which Bun never ran.
const EXIT_REFUSED: i32 = 126;

/// Stands in for Bun. What the caller adds after Bun's path reaches Bun.
pub(super) fn command() -> io::Result<Command> {
    let mut cmd = Command::new(app()?);
    cmd.arg(MARKER);
    Ok(cmd)
}

fn app() -> io::Result<PathBuf> {
    let exe = std::env::current_exe()?;
    // A unit test runs in a harness, somewhere under the folder of the app Cargo built with it.
    #[cfg(test)]
    let exe = exe
        .ancestors()
        .map(|dir| dir.with_file_name(format!("tidalunar{}", std::env::consts::EXE_SUFFIX)))
        .find(|app| app.is_file())
        .expect("the app is built");
    Ok(exe)
}

/// How a launch spells its reach, read back by [`reach`].
pub(super) fn spelled(reach: Reach) -> &'static str {
    match reach {
        Reach::Nothing => "nothing",
        Reach::Network => "network",
    }
}

pub(super) fn reach(arg: &OsStr) -> io::Result<Reach> {
    [Reach::Nothing, Reach::Network]
        .into_iter()
        .find(|reach| arg == spelled(*reach))
        .ok_or_else(|| io::Error::other("unknown reach"))
}

/// Only the first argument counts. A link comes after `--`, and cannot pass for the marker.
pub(crate) fn is_launch(mut args: impl Iterator<Item = OsString>) -> bool {
    let _program = args.next();
    args.next().is_some_and(|arg| arg == MARKER)
}

/// Ends as Bun does, or without having run it. The reason goes to stderr, which the app logs as the
/// process's last words.
pub(crate) fn run() -> ! {
    let code = run_bun(std::env::args_os().skip(2)).unwrap_or_else(|why| {
        let _ = writeln!(io::stderr(), "native plugin barrier: {why}");
        EXIT_REFUSED
    });
    std::process::exit(code)
}
