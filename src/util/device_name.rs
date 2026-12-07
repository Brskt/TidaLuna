/// Names Windows opens as a device, compared without case. `COM` and `LPT` take a digit on top.
const DEVICES: &[&str] = &["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];

/// Whether Windows may open `name`, one path component, as a device instead of a file. Judged by
/// the Windows 10 rule everywhere: Windows 11 opens `CON.flac` as a file, but the same disk may be
/// read by Windows 10.
pub(crate) fn is_dos_device(name: &str) -> bool {
    // The device is what precedes the first `.` or `:`, with its trailing spaces dropped.
    let base = name
        .split(['.', ':'])
        .next()
        .unwrap_or(name)
        .trim_end_matches(' ');
    if DEVICES.iter().any(|d| base.eq_ignore_ascii_case(d)) {
        return true;
    }
    // `get` and not slicing: a plugin's name may put a multibyte character across byte 3.
    let Some(head) = base.get(..3) else {
        return false;
    };
    if !head.eq_ignore_ascii_case("COM") && !head.eq_ignore_ascii_case("LPT") {
        return false;
    }
    let mut digit = base[3..].chars();
    // The superscripts are digits to Windows as well.
    matches!(
        (digit.next(), digit.next()),
        (Some('1'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}'), None)
    )
}

#[cfg(test)]
#[path = "../../tests/unit/util/device_name.rs"]
mod tests;
