use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path};

use sha2::{Digest, Sha256};

/// True only for a relative path that stays under `base`: no root, no `..`, no drive prefix.
pub fn is_safe_relative_path(rel: &str, base: &Path) -> bool {
    let p = Path::new(rel);
    !p.is_absolute()
        && !p
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::Prefix(_)))
        && base.join(rel).starts_with(base)
}

/// Windows file names ignore case: `Foo.dll` dropped and `foo.dll` shipped are one file. Unicode
/// lowercase only approximates NTFS: it joins `K` and the Kelvin sign, which NTFS keeps apart.
pub fn same_path(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a == b || a.to_lowercase() == b.to_lowercase()
    } else {
        a == b
    }
}

/// The file's SHA-256 in lowercase hex, as a manifest records it.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(base16ct::lower::encode_string(&hasher.finalize()))
}

#[cfg(test)]
#[path = "../tests/unit/fsutil.rs"]
mod tests;
