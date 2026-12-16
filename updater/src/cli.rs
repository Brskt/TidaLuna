use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};

use crate::{Args, cleanup};

/// What the command line asks for. Each mode keeps its failure: the installer runs the cleanup,
/// often silently, and gets an exit code where the apply shows a dialog and relaunches the app.
pub(crate) enum Request {
    Nothing,
    Apply(Result<Args>),
    CleanupStale(Result<CleanupArgs>),
}

pub(crate) struct CleanupArgs {
    app_dir: PathBuf,
    old_manifest: PathBuf,
    new_manifest: PathBuf,
}

/// `argv` without the program name, as the OS gave it: a path need not be Unicode.
pub(crate) fn parse(argv: &[OsString]) -> Request {
    match argv.first() {
        None => Request::Nothing,
        Some(first) if first == "--cleanup-stale" => {
            Request::CleanupStale(parse_cleanup(&argv[1..]))
        }
        Some(_) => Request::Apply(parse_apply(argv)),
    }
}

/// The app folder to relaunch after a failed apply, found even when other arguments are wrong.
pub(crate) fn app_dir_of(argv: &[OsString]) -> Option<PathBuf> {
    argv.windows(2)
        .find(|w| w[0] == "--app-dir")
        .map(|w| PathBuf::from(&w[1]))
}

fn value<'a>(rest: &mut impl Iterator<Item = &'a OsString>, flag: &str) -> Result<&'a OsString> {
    rest.next()
        .with_context(|| format!("{flag} requires a value"))
}

fn text<'a>(rest: &mut impl Iterator<Item = &'a OsString>, flag: &str) -> Result<&'a str> {
    value(rest, flag)?
        .to_str()
        .with_context(|| format!("{flag} is not valid Unicode"))
}

fn parse_apply(argv: &[OsString]) -> Result<Args> {
    let mut pid = None;
    let mut version = None;
    let mut app_dir = None;
    let mut skip_download = false;

    let mut rest = argv.iter();
    while let Some(arg) = rest.next() {
        match arg.to_str() {
            Some("--pid") => pid = Some(text(&mut rest, "--pid")?.parse::<u32>()?),
            Some("--version") => version = Some(text(&mut rest, "--version")?.to_owned()),
            Some("--app-dir") => app_dir = Some(PathBuf::from(value(&mut rest, "--app-dir")?)),
            Some("--skip-download") => skip_download = true,
            _ => bail!("unknown argument: {}", arg.to_string_lossy()),
        }
    }

    Ok(Args {
        pid: pid.context("--pid is required")?,
        version: version.context("--version is required")?,
        app_dir: app_dir.context("--app-dir is required")?,
        skip_download,
    })
}

fn parse_cleanup(argv: &[OsString]) -> Result<CleanupArgs> {
    let mut app_dir = None;
    let mut old_manifest = None;
    let mut new_manifest = None;

    let mut rest = argv.iter();
    while let Some(arg) = rest.next() {
        let slot = match arg.to_str() {
            Some("--app-dir") => &mut app_dir,
            Some("--old-manifest") => &mut old_manifest,
            Some("--new-manifest") => &mut new_manifest,
            _ => bail!("unknown argument: {}", arg.to_string_lossy()),
        };
        *slot = Some(PathBuf::from(value(&mut rest, &arg.to_string_lossy())?));
    }

    let (Some(app_dir), Some(old_manifest), Some(new_manifest)) =
        (app_dir, old_manifest, new_manifest)
    else {
        bail!("need --app-dir, --old-manifest, --new-manifest");
    };
    Ok(CleanupArgs {
        app_dir,
        old_manifest,
        new_manifest,
    })
}

pub(crate) fn run_cleanup_stale(args: &CleanupArgs) -> i32 {
    match cleanup::cleanup_stale(&args.app_dir, &args.old_manifest, &args.new_manifest) {
        Ok(n) => {
            say!("[cleanup-stale] removed {n} stale file(s)");
            0
        }
        Err(e) => {
            say!("[cleanup-stale] failed: {e:#}");
            1
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/cli/cli_tests.rs"]
mod cli_tests;
