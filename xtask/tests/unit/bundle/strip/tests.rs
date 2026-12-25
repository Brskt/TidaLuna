//! Tests for the ELF strip of `xtask/src/bundle/mod.rs`, attached to it by `#[path]`.

use std::fs;

/// Both failures ship a working build: an ELF left whole only weighs, and a CEF distribution
/// stripped through a hard link keeps building without its symbols.
#[test]
fn strip_reaches_bin_cef_without_touching_the_file_it_links_to() {
    let root = std::env::temp_dir().join(format!("xtask-strip-{}", std::process::id()));
    fs::create_dir_all(root.join("dist/bin/cef")).unwrap();
    let (source, linked) = (root.join("source"), root.join("dist/bin/cef/any-name"));
    fs::copy(std::env::current_exe().unwrap(), &source).unwrap();
    fs::hard_link(&source, &linked).unwrap();
    let before = fs::read(&source).unwrap();

    super::strip_binaries(&root.join("dist")).expect("strips");
    let after = fs::read(&source).unwrap();
    let shipped = fs::metadata(&linked).unwrap().len();
    fs::remove_dir_all(&root).unwrap();

    assert!(after == before, "the linked source was rewritten");
    assert!(shipped < before.len() as u64, "nothing stripped");
}
