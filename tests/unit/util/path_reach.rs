//! Tests for `src/util/path_reach.rs`, attached to it by `#[path]`.

use std::path::PathBuf;

use super::*;

fn share(server: &str, share: &str) -> Reach {
    Reach::Share(Share {
        server: server.to_string(),
        share: share.to_string(),
    })
}

/// Every form that opens an SMB connection on Windows, judged on its text alone.
#[test]
fn a_path_that_reaches_a_host_is_never_the_disk() {
    for (raw, expected) in [
        (r"\\h\s\x", share("h", "s")),
        (r"//h/s/x", share("h", "s")),
        (r"\/H/S/x", share("h", "s")),
        (r"\\?\UNC\h\s\x", share("h", "s")),
        (r"//?/unc/h/s/x", share("h", "s")),
        (r"\\.\UNC\h\s\x", Reach::Elsewhere),
        (r"\??\UNC\h\s\x", Reach::Elsewhere),
        (r"\\?\GLOBALROOT\Device\Mup\h\s", Reach::Elsewhere),
        (r"\\?\C:\x", Reach::Elsewhere),
        (r"\\", Reach::Elsewhere),
        (r"\\h", Reach::Elsewhere),
        (r"file://h/s/x", Reach::Elsewhere),
        (r"file:////h/s/x", Reach::Elsewhere),
        (r"shell:Downloads\x.flac", Reach::Elsewhere),
        (
            r"::{20D04FE0-3AEA-1069-A2D8-08002B30309D}\x",
            Reach::Elsewhere,
        ),
    ] {
        assert_eq!(Reach::classify(raw), expected, "{raw:?}");
    }
}

/// Chromium opens a path ending in a separator as a folder, and the shell then parses all of it.
#[test]
fn a_trailing_separator_keeps_a_scheme_off_the_disk() {
    for raw in [
        r"file:%5C%5Ch%5Cs/",
        r"FILE:%5C%5Ch%5Cs%5Cx/",
        r"file:%5C%5Ch%5Cs\",
    ] {
        assert_eq!(Reach::classify(raw), Reach::Elsewhere, "{raw:?}");
    }
}

/// Forms that open no connection on Windows, or are local by construction.
#[test]
fn a_local_path_stays_on_the_disk() {
    for raw in [
        r"Z:\x",
        r"Z:/x",
        r"C:x",
        r"C:",
        r"C:\\h\s\x",
        r"C:\a\",
        r"track.flac",
        r"Artist: Title.flac",
        r"sub\track.flac",
        r"\rooted",
        r"/rooted",
        r"\.\\h\s\x",
        r" \\h\s\x",
        r"＼＼h＼s＼x",
    ] {
        assert_eq!(Reach::classify(raw), Reach::Disk, "{raw:?}");
    }
}

#[cfg(windows)]
#[test]
fn a_dialog_start_is_only_ever_on_the_disk() {
    assert!(DiskPath::new(r"C:\Users\x\Music").is_some());
    for raw in [r"\\h\s\x", r"\\?\UNC\h\s", r"file://h/s/x"] {
        assert!(DiskPath::new(raw).is_none(), "{raw:?}");
    }
}

/// A download to a share goes ahead only onto a share the user picked in a dialog, whatever the
/// case: the ledger keeps the spelling of the host as Windows canonicalised it.
#[test]
fn a_share_is_admitted_only_when_a_choice_lies_on_it() {
    let chosen = [
        PathBuf::from(r"\\?\C:\Users\x\Music"),
        PathBuf::from(r"\\?\UNC\NAS\Musique\Album"),
    ];
    let admitted = |raw: &str| admits(&Reach::classify(raw), chosen.iter().map(PathBuf::as_path));

    assert!(admitted(r"C:\Users\x\Music\a.flac"));
    assert!(admitted(r"\\nas\musique\Album\a.flac"));
    assert!(!admitted(r"\\attacker\musique\a.flac"));
    assert!(!admitted(r"\\nas\autre\a.flac"));
    assert!(!admitted(r"\??\UNC\nas\musique\a.flac"));
}
