//! Not offered on macOS yet: the refusal puts TIDAL's switch back, with a message.

pub(crate) fn enabled() -> bool {
    false
}

pub(crate) fn set(_on: bool) -> Result<(), String> {
    Err("not available on macOS yet".to_owned())
}
