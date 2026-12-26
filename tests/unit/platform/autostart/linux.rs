//! Tests for `src/platform/autostart/linux.rs`, attached by `#[path]`.

use super::{entry, set_at};

/// A plugin reaches the setter: off then on must not undo the desktop's switch.
#[test]
fn an_entry_the_desktop_switched_off_stays_as_it_is() {
    let root = tempfile::tempdir().expect("tempdir");
    let program = "/opt/tidalunar/tidalunar";
    let path = root.path().join("autostart/tidalunar.desktop");
    set_at(&path, Some(program)).expect("written");
    let disabled = format!("{}Hidden=true\n", entry(program).expect("writable path"));
    std::fs::write(&path, &disabled).expect("disabled");

    assert_eq!(set_at(&path, None), Ok(()));
    assert!(set_at(&path, Some(program)).is_err());
    assert_eq!(std::fs::read_to_string(&path).expect("kept"), disabled);
}
