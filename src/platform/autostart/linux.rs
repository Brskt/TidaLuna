//! An XDG autostart entry, `$XDG_CONFIG_HOME/autostart/tidalunar.desktop`. Known by its name alone:
//! desktop tools write their own entry under it.

use std::path::{Path, PathBuf};

use super::{gone, this_exe};
use crate::platform::desktop_entry::quote_exec_arg;

/// The `.deb`'s launcher.
const LAUNCHER: &str = "/usr/bin/tidalunar";

fn entry_path() -> Option<PathBuf> {
    let config = crate::state::resolve_base(std::env::var_os("XDG_CONFIG_HOME"), || {
        crate::state::home_folder().map(|home| home.join(".config"))
    })?;
    Some(config.join("autostart/tidalunar.desktop"))
}

/// The copy the `.deb`'s launcher extracted starts through it, for its sandbox. Any other copy
/// starts itself.
fn unmanaged(exe: PathBuf) -> PathBuf {
    let extracted = crate::state::user_data_home()
        .and_then(|data| data.join("tidalunar/tidalunar").canonicalize().ok());
    let is_extracted = extracted.is_some_and(|p| exe.canonicalize().is_ok_and(|exe| exe == p));
    let launcher = PathBuf::from(LAUNCHER);
    if is_extracted && launcher.exists() {
        launcher
    } else {
        exe
    }
}

/// A profile path, never the store path, which changes with each version and is then collected.
/// The profile that holds this version wins.
fn managed(exe: &Path) -> Result<PathBuf, String> {
    let profiles = profiles();
    // `<out>/libexec/tidalunar/tidalunar`
    let out = exe.ancestors().nth(3);
    let ours = |p: &&PathBuf| {
        p.canonicalize()
            .is_ok_and(|target| out.is_some_and(|out| target.starts_with(out)))
    };
    profiles
        .iter()
        .find(ours)
        .or_else(|| profiles.iter().find(|p| p.exists()))
        .cloned()
        .ok_or_else(|| "no Nix profile holds TidaLunar".to_owned())
}

fn profiles() -> Vec<PathBuf> {
    let home = crate::state::home_folder();
    // Where `use-xdg-base-directories` puts the user's profile.
    let state = crate::state::resolve_base(std::env::var_os("XDG_STATE_HOME"), || {
        home.map(|home| home.join(".local/state"))
    });
    let user = std::env::var_os("USER").map(|user| Path::new("/etc/profiles/per-user").join(user));
    [
        state.map(|state| state.join("nix/profile")),
        home.map(|home| home.join(".nix-profile")),
        user,
        Some(PathBuf::from("/run/current-system/sw")),
        Some(PathBuf::from("/nix/var/nix/profiles/default")),
    ]
    .into_iter()
    .flatten()
    .map(|profile| profile.join("bin/tidalunar"))
    .collect()
}

fn this_program() -> Result<String, String> {
    let exe = this_exe()?;
    let program = if crate::util::is_managed_install() {
        managed(&exe)?
    } else {
        unmanaged(exe)
    };
    program
        .into_os_string()
        .into_string()
        .map_err(|_| "the app's path is not valid text".to_owned())
}

/// The `Exec` value for `program`, or `None` when not every reader of an autostart entry can run it.
/// systemd's generator, which starts it on Plasma, rejects or alters `$`, a backtick and a
/// backslash; a quote or a `%` would need `env` in front.
fn exec_line(program: &str) -> Option<String> {
    let refused = |c: char| c.is_ascii_control() || "$`\\%'\"".contains(c);
    (!program.contains(refused)).then(|| quote_exec_arg(program))
}

/// With `TryExec`, the entry of a removed install runs nothing.
fn entry(program: &str) -> Option<String> {
    let exec = exec_line(program)?;
    Some(format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=TidaLunar\n\
         Icon=tidalunar\n\
         Exec={exec}\n\
         TryExec={program}\n\
         Terminal=false\n"
    ))
}

fn value<'a>(content: &'a str, wanted: &str) -> Option<&'a str> {
    let mut main = false;
    content.lines().find_map(|line| {
        if line.starts_with('[') {
            main = line == "[Desktop Entry]";
        }
        line.split_once('=')
            .filter(|(key, _)| main && key.trim_end() == wanted)
            .map(|(_, value)| value.trim_start())
    })
}

/// KDE disables with `Hidden`, GNOME's tools with their own key.
fn switched_off(content: &str) -> bool {
    value(content, "Hidden") == Some("true")
        || value(content, "X-GNOME-Autostart-enabled") == Some("false")
}

/// Replaces the file whole. A symlink at `path` is replaced, never written through.
fn replace(path: &Path, content: &str) -> Result<(), String> {
    use std::io::Write;

    let write = || -> std::io::Result<()> {
        let dir = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
        std::fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(content.as_bytes())?;
        file.as_file().sync_all()?;
        crate::platform::durable_fs::persist(file, path)
    };
    // The kind alone: the page shows this, and tempfile's message holds the user's path.
    write().map_err(|e| format!("cannot write the autostart entry ({})", e.kind()))
}

fn remove(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("cannot remove the autostart entry ({e})"))
        }
        _ => Ok(()),
    }
}

/// Writes the entry for `program`, or removes it for `None`. An entry the user switched off in the
/// desktop's settings stays as it is.
fn set_at(path: &Path, program: Option<&str>) -> Result<(), String> {
    if std::fs::read_to_string(path).is_ok_and(|content| switched_off(&content)) {
        return match program {
            Some(_) => Err("switched off in your desktop's autostart settings".to_owned()),
            None => Ok(()),
        };
    }
    let Some(program) = program else {
        return remove(path);
    };
    let content =
        entry(program).ok_or("the app's path has a character that autostart cannot run")?;
    replace(path, &content)
}

pub(crate) fn enabled() -> bool {
    let Some(content) = entry_path().and_then(|path| std::fs::read_to_string(path).ok()) else {
        return false;
    };
    // Our entries carry `TryExec`; one without it counts as having its program.
    let program_is_gone = value(&content, "TryExec")
        .map(Path::new)
        .is_some_and(|p| p.is_absolute() && gone(p));
    !program_is_gone && !switched_off(&content)
}

pub(crate) fn set(on: bool) -> Result<(), String> {
    let path = entry_path().ok_or("no configuration folder")?;
    let program = on.then(this_program).transpose()?;
    set_at(&path, program.as_deref())
}

#[cfg(test)]
#[path = "../../../tests/unit/platform/autostart/linux.rs"]
mod tests;
