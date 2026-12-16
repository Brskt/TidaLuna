#[cfg(target_os = "linux")]
use std::fs;

#[cfg(target_os = "linux")]
use updater_contract::Manifest;

pub(crate) const EXE_NAME: &str = if cfg!(target_os = "windows") {
    "tidalunar.exe"
} else {
    "tidalunar"
};

/// Read /usr/lib/tidalunar/SANDBOX_PROTOCOL_VERSION. `None` = file absent
/// (not a packaged .deb install: tar.gz/dev, gate N/A); `Some(0)` = present but
/// malformed. Mirrors src/updater/util.rs::read_system_sandbox_protocol.
#[cfg(target_os = "linux")]
fn read_system_sandbox_protocol() -> Option<u32> {
    fs::read_to_string("/usr/lib/tidalunar/SANDBOX_PROTOCOL_VERSION")
        .ok()
        .map(|s| s.trim().parse::<u32>().unwrap_or(0))
}

#[cfg(target_os = "linux")]
pub(crate) fn enforce_sandbox_protocol_gate(manifest: &Manifest) -> Result<(), anyhow::Error> {
    use anyhow::bail;
    // No system protocol file -> not a .deb install -> gate does not apply.
    let Some(system) = read_system_sandbox_protocol() else {
        return Ok(());
    };
    let required = manifest.sandbox_protocol_required.unwrap_or(0);
    if required > system {
        bail!(
            "Update v{} requires sandbox helper protocol {}, but system has {}. \
             Run 'sudo apt upgrade tidalunar' and re-launch.",
            manifest.version,
            required,
            system,
        );
    }
    Ok(())
}
