//! What the OS refuses the Bun process of a plugin. `Bun.fetch` reads files and opens sockets, and
//! `Bun.WebView` runs a program the plugin picks: no JavaScript can take either away.
//!
//! The network opens no pipe or socket file of this machine: the app opens those, in
//! `local_socket.rs`. On Windows it opens no local or private address either.

use std::io;
use std::path::Path;

use tokio::process::{Child, Command};

#[cfg(windows)]
pub(crate) mod container;
#[cfg(windows)]
mod desktop;
#[cfg(windows)]
mod job;
#[cfg(target_os = "linux")]
mod landlock;
#[cfg(not(target_os = "linux"))]
pub(crate) mod launcher;
#[cfg(target_os = "macos")]
mod seatbelt;
#[cfg(target_os = "linux")]
mod seccomp;

/// What a process may reach beyond its plugin's own folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Reach {
    Nothing,
    Network,
}

impl Reach {
    pub(crate) fn for_network(granted: bool) -> Self {
        if granted {
            Self::Network
        } else {
            Self::Nothing
        }
    }
}

/// Spawns Bun already confined, or not at all. `set_up` gives it its arguments, its pipes and its
/// environment.
pub(super) fn spawn_alone(
    bun: &Path,
    reach: Reach,
    data_dir: &Path,
    set_up: impl FnOnce(&mut Command),
) -> io::Result<Child> {
    #[cfg(target_os = "macos")]
    let mut cmd = seatbelt::command(bun, reach, data_dir)?;
    #[cfg(target_os = "linux")]
    let mut cmd = Command::new(bun);
    #[cfg(windows)]
    let mut cmd = container::command(bun, reach, data_dir)?;
    set_up(&mut cmd);
    #[cfg(target_os = "linux")]
    confine(&mut cmd, reach, data_dir, landlock::abi()?)?;
    let child = cmd.spawn()?;
    #[cfg(windows)]
    put_in_a_job(&child)?;
    Ok(child)
}

/// The launcher, which holds Bun in a job of its own. Nothing a plugin wrote runs before this: Bun
/// gets its script on stdin, from the caller.
#[cfg(windows)]
fn put_in_a_job(child: &Child) -> io::Result<()> {
    let process = child
        .raw_handle()
        .ok_or_else(|| io::Error::other("the process has already ended"))?;
    job::Job::of_the_app()?.add(process)
}

/// Landlock holds the process to its files, seccomp to its system calls. What the kernel's `abi`
/// leaves out of the first, the second covers.
#[cfg(target_os = "linux")]
fn confine(cmd: &mut Command, reach: Reach, data_dir: &Path, abi: u32) -> io::Result<()> {
    landlock::confine(cmd, reach, data_dir, abi)?;
    seccomp::confine(cmd, reach, abi);
    Ok(())
}

#[cfg(all(test, unix))]
#[path = "../../tests/unit/native_runtime/barrier.rs"]
mod tests;
