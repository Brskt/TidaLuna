//! Tests for `updater/src/cli.rs`, attached to it by `#[path]`.

#[cfg(unix)]
mod non_unicode {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::path::PathBuf;

    use super::super::{Request, app_dir_of, parse};

    fn arg(s: &str) -> OsString {
        OsString::from(s)
    }

    /// An install folder whose name is not Unicode reaches the apply byte for byte, and a value
    /// that must be text is refused by name instead of panicking.
    #[test]
    fn a_non_unicode_folder_passes_through_and_a_non_unicode_pid_is_refused() {
        let folder = OsString::from_vec(b"/tmp/tidal\xffunar".to_vec());
        let argv = vec![
            arg("--pid"),
            arg("7"),
            arg("--version"),
            arg("1.0.0"),
            arg("--app-dir"),
            folder.clone(),
            arg("--skip-download"),
        ];
        match parse(&argv) {
            Request::Apply(Ok(args)) => assert_eq!(args.app_dir, PathBuf::from(&folder)),
            _ => panic!("a valid command line did not parse"),
        }

        let argv = vec![
            arg("--app-dir"),
            folder.clone(),
            arg("--pid"),
            OsString::from_vec(b"\xff".to_vec()),
        ];
        match parse(&argv) {
            Request::Apply(Err(e)) => assert!(e.to_string().contains("--pid"), "got: {e}"),
            _ => panic!("a non-Unicode pid was taken"),
        }
        // The failed apply still relaunches the app it names.
        assert_eq!(app_dir_of(&argv), Some(PathBuf::from(&folder)));
    }
}
