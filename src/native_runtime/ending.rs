//! Why a Bun process ends. A requested stop invokes no callback: its caller may hold locks the
//! callback would take.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Retired {
    /// Its plugin holds no module any more: uninstalled, reinstalled, or every registration attempt
    /// ended without keeping a channel.
    Left,
    AppExit,
}

/// An end nobody asked for: the plugin's channels and loads go with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Gone {
    /// Its output ended: the process exited or crashed.
    Exited,
    /// It stopped answering its probe and was killed.
    Frozen,
}
