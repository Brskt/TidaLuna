//! Tests for `src/platform/autostart/windows.rs`, attached by `#[path]`.

use std::path::Path;

use super::run_command;

const NSI: &str = include_str!("../../../../installer/windows/tidalunar.nsi");

#[test]
fn the_uninstaller_compares_against_the_entry_we_write() {
    let ours = run_command(Path::new(r"$INSTDIR\tidalunar.exe"));
    assert!(
        NSI.contains(&format!("== '{ours}'")),
        "the uninstaller no longer compares against {ours}"
    );
}
