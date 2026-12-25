use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio, exit};

use serde_json::Value;

use crate::manifest::generate_manifest;
use crate::project_root;

mod bun;
mod cef;
mod front;
mod macos;

use bun::{bun_dir, download_bun};
use cef::{build_and_find_cef_dir, copy_cef_files, copy_dir_flat, link_or_copy};
use front::{build_front, copy_front};
use macos::bundle_macos;

pub(crate) fn bundle(flags: &[String]) -> Result<(), String> {
    const EXE_NAME: &str = if cfg!(target_os = "windows") {
        "tidalunar.exe"
    } else {
        "tidalunar"
    };

    refuse_unknown(flags, &["--release", "--prebuilt-front"])?;
    let release = flags.iter().any(|f| f == "--release");
    let prebuilt_front = flags.iter().any(|f| f == "--prebuilt-front");
    let profile = if release { "release" } else { "dev" };
    let project_root = project_root()?;

    // 1. Build the front, then the binary (neither needs the other).
    if !prebuilt_front {
        build_front(project_root)?;
    }
    println!("Building {profile}...");
    let (cef_dir, exe_src) = build_and_find_cef_dir(release, EXE_NAME)?;
    println!("CEF dir: {}", cef_dir.display());

    let bundle_dir = project_root.join("dist");

    // 4. Assembled from empty. A file left by another platform or an earlier build would be
    //    hashed into the manifest and packaged.
    if bundle_dir.exists() {
        let in_the_way = |e: std::io::Error| format!("failed to empty dist/: {e}");
        // The exe goes first: Windows refuses while the app runs, with dist/ still whole.
        let old_exe = bundle_dir.join(EXE_NAME);
        if old_exe.exists() {
            fs::remove_file(old_exe).map_err(in_the_way)?;
        }
        // Its entries, not the folder (dist/ can be a link to another disk).
        for entry in fs::read_dir(&bundle_dir).map_err(in_the_way)? {
            let entry = entry.map_err(in_the_way)?;
            if entry.file_type().map_err(in_the_way)?.is_dir() {
                fs::remove_dir_all(entry.path()).map_err(in_the_way)?;
            } else {
                fs::remove_file(entry.path()).map_err(in_the_way)?;
            }
        }
    }
    fs::create_dir_all(&bundle_dir).map_err(|e| format!("failed to create dist/: {e}"))?;

    // 5. Platform-specific bundling
    let bin_dir = bundle_dir.join("bin");
    if cfg!(target_os = "macos") {
        bundle_macos(EXE_NAME, project_root, &exe_src, &cef_dir, &bundle_dir)?;
    } else {
        // Linux/Windows: structured layout
        // Root: exe + updater + manifest
        let exe_dst = bundle_dir.join(EXE_NAME);
        link_or_copy(&exe_src, &exe_dst)?;
        println!("  Copied {EXE_NAME}");

        // bin/cef/: all CEF runtime files
        let cef_bundle_dir = bin_dir.join("cef");
        fs::create_dir_all(&cef_bundle_dir)
            .map_err(|e| format!("failed to create bin/cef/: {e}"))?;

        copy_cef_files(&cef_dir, &cef_bundle_dir)?;

        copy_dir_flat(&cef_dir.join("locales"), &cef_bundle_dir.join("locales"))?;
        println!("  Copied bin/cef/locales/");
    }

    // 5b. The front folder, read by the app at launch.
    let front_dst = if cfg!(target_os = "macos") {
        bundle_dir.join(format!("{EXE_NAME}.app/Contents/Resources/frontend"))
    } else {
        bundle_dir.join("frontend")
    };
    copy_front(&project_root.join("frontend/dist"), &front_dst)?;

    // 6. Download Bun binary
    let bun_dst = bun_dir(&bundle_dir, cfg!(target_os = "macos").then_some(EXE_NAME));
    fs::create_dir_all(&bun_dst)
        .map_err(|e| format!("failed to create {}: {e}", bun_dst.display()))?;
    download_bun(&bun_dst)?;

    if release {
        strip_binaries(&bundle_dir)?;
    }

    // 8. Generate manifest.json
    generate_manifest(&bundle_dir)?;

    println!("Bundle created in: {}", bundle_dir.display());
    Ok(())
}

pub(crate) fn build_updater(flags: &[String]) -> Result<(), String> {
    refuse_unknown(flags, &["--release"])?;
    let release = flags.iter().any(|f| f == "--release");
    let project_root = project_root()?;
    let bundle_dir = project_root.join("dist");
    // `bundle` writes it last; without it, dist/ is empty or was left half filled.
    if !bundle_dir.join("manifest.json").is_file() {
        return Err("dist/manifest.json missing - run `cargo xtask bundle` first".into());
    }

    let mut args = vec!["--package", "updater"];
    if release {
        args.push("--release");
    }
    let mut built = None;
    cargo_build(&args, |msg| {
        built = built_exe(msg, "updater").or(built.take())
    })?;
    let src = built.ok_or("cargo reported no updater binary")?;

    let updater_name = if cfg!(target_os = "windows") {
        "updater.exe"
    } else {
        "updater"
    };

    let dst = bundle_dir.join(updater_name);
    fs::copy(&src, &dst).map_err(|e| format!("copy updater binary: {e}"))?;

    println!("Updater binary copied to {}", dst.display());

    // Regenerate manifest to include the updater binary
    generate_manifest(&bundle_dir)?;

    Ok(())
}

/// An argument outside `known` is refused: a mistyped `--release` would build dev in silence.
fn refuse_unknown(flags: &[String], known: &[&str]) -> Result<(), String> {
    match flags.iter().find(|f| !known.contains(&f.as_str())) {
        Some(other) => Err(format!("unknown argument: {other}")),
        None => Ok(()),
    }
}

fn cargo_build(args: &[&str], mut on_message: impl FnMut(&Value)) -> Result<(), String> {
    let mut cmd = Command::new("cargo");
    cmd.args(["build", "--message-format=json-render-diagnostics"])
        .args(args);
    // Progress and diagnostics stay on the inherited stderr; stdout carries only JSON.
    let mut child = cmd
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to run cargo: {e}"))?;
    let stdout = child.stdout.take().ok_or("cargo stdout was not captured")?;

    // Read to the end before waiting, or a full pipe would stall cargo.
    for line in BufReader::new(stdout).lines() {
        let line = line.map_err(|e| format!("cannot read cargo output: {e}"))?;
        if let Ok(msg) = serde_json::from_str::<Value>(&line) {
            on_message(&msg);
        }
    }

    let status = child
        .wait()
        .map_err(|e| format!("failed to wait for cargo: {e}"))?;
    if !status.success() {
        exit(status.code().unwrap_or(1));
    }
    Ok(())
}

/// The `name` binary where cargo says it wrote it: `CARGO_TARGET_DIR`, a `target-dir` setting
/// or a build target each move it off `target/<profile>/`.
fn built_exe(msg: &Value, name: &str) -> Option<PathBuf> {
    if msg["reason"] != "compiler-artifact" || msg["target"]["name"] != name {
        return None;
    }
    msg["executable"].as_str().map(PathBuf::from)
}

fn strip_binaries(bundle_dir: &Path) -> Result<(), String> {
    if cfg!(target_os = "windows") {
        Ok(())
    } else if cfg!(target_os = "macos") {
        strip_macos_app(bundle_dir, &["-x"])
    } else {
        // `bin/` holds the third-party binaries; cargo strips the ones at the root itself.
        strip_elfs(&bundle_dir.join("bin"))
    }
}

/// Told by the magic number, since a list of names would miss the next file CEF ships.
fn strip_elfs(dir: &Path) -> Result<(), String> {
    let unreadable = |e: std::io::Error| format!("cannot read {}: {e}", dir.display());
    // Listed whole first: stripping adds and renames files in this folder.
    let entries = fs::read_dir(dir)
        .map_err(unreadable)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(unreadable)?;
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            strip_elfs(&path)?;
            continue;
        }
        let mut magic = Vec::new();
        fs::File::open(&path)
            .and_then(|file| file.take(4).read_to_end(&mut magic))
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if magic == b"\x7fELF" {
            strip_elf(&path)?;
        }
    }
    Ok(())
}

/// Written beside the file and renamed over it: the CEF files are hard links, and stripping in
/// place would strip the CEF distribution `target/` or `CEF_PATH` holds.
fn strip_elf(path: &Path) -> Result<(), String> {
    let failed = |e: std::io::Error| format!("strip failed for {}: {e}", path.display());
    let before = fs::metadata(path).map_err(failed)?;
    let mut stripped = path.as_os_str().to_owned();
    stripped.push(".stripped");

    let status = Command::new("strip")
        .args(["--strip-debug", "--strip-unneeded", "-o"])
        .arg(&stripped)
        .arg(path)
        .status()
        .map_err(failed)?;
    if !status.success() {
        return Err(format!("strip failed for {}: {status}", path.display()));
    }
    // `-o` creates a new file, whose mode is not the original's.
    fs::set_permissions(&stripped, before.permissions()).map_err(failed)?;
    fs::rename(&stripped, path).map_err(failed)?;

    let after = fs::metadata(path).map_err(failed)?;
    let saved_mb = before.len().saturating_sub(after.len()) as f64 / 1_048_576.0;
    println!("  Stripped {} ({saved_mb:.1} MB saved)", path.display());
    Ok(())
}

fn strip_macos_app(dir: &Path, strip_args: &[&str]) -> Result<(), String> {
    let unreadable = |e: std::io::Error| format!("cannot read {}: {e}", dir.display());
    for entry in fs::read_dir(dir).map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        let path = entry.path();
        if path.is_dir() {
            strip_macos_app(&path, strip_args)?;
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(".dylib") || name == "Chromium Embedded Framework" {
            let status = Command::new("strip")
                .args(strip_args)
                .arg(&path)
                .status()
                .map_err(|e| format!("strip failed for {}: {e}", path.display()))?;
            if !status.success() {
                return Err(format!("strip failed for {}: {status}", path.display()));
            }
            println!("  Stripped {name}");
        }
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
#[path = "../../tests/unit/bundle/strip/tests.rs"]
mod tests;
