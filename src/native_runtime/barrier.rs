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
