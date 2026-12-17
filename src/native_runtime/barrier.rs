//! What the OS refuses the Bun process of a plugin. `Bun.fetch` reads files and opens sockets, and
//! `Bun.WebView` runs a program the plugin picks: no JavaScript can take either away.
//!
//! The network opens no pipe or socket file of this machine: the app opens those, in
//! `local_socket.rs`.

use std::io;
use std::path::Path;

use tokio::process::{Child, Command};

#[cfg(target_os = "linux")]
mod landlock;
#[cfg(target_os = "macos")]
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
#[cfg_attr(windows, expect(unused_variables))]
pub(super) fn spawn_alone(
    bun: &Path,
    reach: Reach,
    data_dir: &Path,
    set_up: impl FnOnce(&mut Command),
) -> io::Result<Child> {
    #[cfg(target_os = "macos")]
    let mut cmd = seatbelt::command(bun, reach, data_dir)?;
    #[cfg(not(target_os = "macos"))]
    let mut cmd = Command::new(bun);
    set_up(&mut cmd);
    #[cfg(target_os = "linux")]
    confine(&mut cmd, reach, data_dir, landlock::abi()?)?;
    cmd.spawn()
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
