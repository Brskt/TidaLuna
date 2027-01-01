//! One line of the log: its timestamp, its length limit, and the characters it escapes.

use time::OffsetDateTime;

/// One timestamped line, its newline included.
///
/// The newline belongs to the buffer, not to the call that writes it. Several
/// processes of this app share one `console.log`, and `O_APPEND` makes each
/// WRITE atomic, not each line: emitting the text and the newline separately
/// interleaved four fifths of the lines under four concurrent writers.
pub(super) fn compose_line(now: OffsetDateTime, args: std::fmt::Arguments<'_>) -> String {
    let mut line = format!(
        "[{:02}:{:02}:{:02}:{:03}] ",
        now.hour(),
        now.minute(),
        now.second(),
        now.millisecond(),
    );
    let mut sink = LineSink {
        start: line.len(),
        out: &mut line,
        full: false,
    };
    let written = std::fmt::Write::write_fmt(&mut sink, args);
    if sink.full {
        line.push_str(&format!(" ...(cut at {LINE_MAX} bytes)"));
    } else {
        // Short of the bound the sink never fails: an `Err` comes from a broken `Display`, which
        // `format!` also treats as a bug.
        written.expect("a Display implementation returned an error");
    }
    line.push('\n');
    line
}

/// The most one line's arguments may write, as journald's `LineMax`. A plugin picks many of the
/// strings logged, and a channel name can be hundreds of megabytes long.
pub(crate) const LINE_MAX: usize = 48 << 10;

/// Where the arguments of a line are written. A physical line of the log starts with a timestamp
/// only when `compose_line` made it: a plugin's method, URL or channel name cannot forge one.
struct LineSink<'a> {
    out: &'a mut String,
    /// Where the arguments begin, after the timestamp.
    start: usize,
    full: bool,
}

/// Marks the continuation of a value that spans several lines, such as a JS stack.
const CONTINUATION: &str = "  | ";

impl std::fmt::Write for LineSink<'_> {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        for c in text.chars() {
            // Failing stops the formatter as well: a `{:?}` of a huge value would otherwise go on
            // escaping it piece by piece into a line that keeps none of it.
            if self.out.len() - self.start >= LINE_MAX {
                self.full = true;
                return Err(std::fmt::Error);
            }
            match c {
                '\n' => {
                    self.out.push('\n');
                    self.out.push_str(CONTINUATION);
                }
                '\t' => self.out.push('\t'),
                c if c.is_control() => self.out.extend(c.escape_default()),
                c if is_invisible_or_bidi(c) => self.out.extend(c.escape_unicode()),
                c => self.out.push(c),
            }
        }
        Ok(())
    }
}

/// Format characters a terminal does not show but obeys: bidi overrides reorder the line, line
/// separators break it, zero-width ones hide text inside it.
pub(crate) fn is_invisible_or_bidi(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

#[cfg(test)]
#[path = "../../tests/unit/logging/line.rs"]
mod tests;
