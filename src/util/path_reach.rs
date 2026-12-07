//! Where a path leads, read on its text alone. A plugin hands the app paths it never opened; on
//! Windows a stat, a shell parse or a dialog's start folder on a UNC path already connects to that
//! host over SMB and offers it the session's NTLM hash. Only the text can be judged before that.

use std::path::Path;

/// Where a path leads on Windows.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    /// A local drive (a mapped one included), a relative path, or one rooted on the current drive.
    Disk,
    /// An SMB share: `\\host\share`, `//host/share`, `\\?\UNC\host\share`.
    Share(Share),
    /// Anything else Windows resolves off the disk: `\??\`, `\\.\`, `\\?\C:\`, `\\?\GLOBALROOT`, a
    /// `file:` or `shell:` location, a shell namespace item.
    Elsewhere,
}

/// A share as Windows names it, compared without case.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Share {
    server: String,
    share: String,
}

fn is_separator(c: char) -> bool {
    c == '\\' || c == '/'
}

impl Reach {
    /// Judged as Windows would, on every OS, so that the rule is tested everywhere.
    pub(crate) fn classify(raw: &str) -> Reach {
        let bytes = raw.as_bytes();
        let has_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
        let body = if has_drive { &raw[2..] } else { raw };
        let mut leading = body.chars();
        if !has_drive
            && leading.next().is_some_and(is_separator)
            && leading.next().is_some_and(|c| is_separator(c) || c == '?')
        {
            return Self::device_or_share(body);
        }
        // A `:` before the last separator names a scheme or a namespace item, never a folder. The
        // trailing separator counts: Chromium opens `file:%5C%5Ch%5Cs/` as a folder, and it reaches
        // the host.
        let dir_end = body.rfind(is_separator).unwrap_or(0);
        if body[..dir_end].contains(':') {
            return Reach::Elsewhere;
        }
        Reach::Disk
    }

    /// `classify` where the path is a Windows one; elsewhere `\\host\share` is a plain file name.
    pub(crate) fn of(raw: &str) -> Reach {
        if cfg!(windows) {
            Self::classify(raw)
        } else {
            Reach::Disk
        }
    }

    /// `body` starts with two separators, or with one and a `?`.
    fn device_or_share(body: &str) -> Reach {
        let Some(rest) = body
            .strip_prefix(['\\', '/'])
            .and_then(|b| b.strip_prefix(['\\', '/']))
        else {
            // `\??\` and its like: NT paths, never a folder on disk.
            return Reach::Elsewhere;
        };
        let mut parts = rest.split(is_separator);
        let first = parts.next().unwrap_or("");
        let (server, share) = match first {
            "?" if parts.next().is_some_and(|p| p.eq_ignore_ascii_case("UNC")) => {
                (parts.next(), parts.next())
            }
            // `\\?\C:\`, `\\?\GLOBALROOT\...`, `\\.\UNC\...`, `\\.\pipe\...`.
            "?" | "." => return Reach::Elsewhere,
            server => (Some(server), parts.next()),
        };
        match (server, share) {
            (Some(server), Some(share)) if !server.is_empty() && !share.is_empty() => {
                Reach::Share(Share {
                    server: server.to_lowercase(),
                    share: share.to_lowercase(),
                })
            }
            _ => Reach::Elsewhere,
        }
    }
}

/// A path a plugin proposed, kept only if it stays on the disk. Every dialog takes one as its
/// start, which makes a raw string there a compile error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiskPath(String);

impl DiskPath {
    pub(crate) fn new(raw: &str) -> Option<Self> {
        (!raw.is_empty() && !raw.contains('\0') && Reach::of(raw) == Reach::Disk)
            .then(|| Self(raw.to_owned()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// Whether a write may go where `reach` leads, given the paths the user chose in a dialog: the
/// disk always, a share only when a choice lies on it, anything else never.
pub(crate) fn admits<'a>(reach: &Reach, mut chosen: impl Iterator<Item = &'a Path>) -> bool {
    match reach {
        Reach::Disk => true,
        Reach::Elsewhere => false,
        Reach::Share(share) => chosen.any(|path| {
            path.to_str()
                .is_some_and(|text| matches!(Reach::classify(text), Reach::Share(s) if s == *share))
        }),
    }
}

#[cfg(test)]
#[path = "../../tests/unit/util/path_reach.rs"]
mod tests;
