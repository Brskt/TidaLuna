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

    #[test]
    fn a_non_unicode_folder_reaches_the_apply_and_the_relaunch_byte_for_byte() {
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
        assert_eq!(app_dir_of(&argv), Some(PathBuf::from(&folder)));
    }
}
