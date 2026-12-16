//! Tests for `updater-contract/src/fsutil.rs`, attached to it by `#[path]`.

use super::same_path;

/// A release that only changes a file's case still ships it. On Windows, deleting the old name
/// deletes the new file.
#[test]
fn a_case_change_names_the_same_file_on_windows_only() {
    assert_eq!(same_path("Foo.dll", "foo.dll"), cfg!(windows));
}
