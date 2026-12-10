//! Reads a pipe one line at a time, keeping at most a fixed number of bytes per line however long
//! the line runs.

use tokio::io::{AsyncBufRead, AsyncBufReadExt};

/// What is kept of a line past the bound: enough to tell whose message it was.
const HEAD: usize = 256;

/// One read from [`BoundedLines`].
pub(crate) enum Line {
    /// A line within the bound, without its `\n` or a preceding `\r`; invalid UTF-8 is replaced.
    Whole(String),
    /// A line past the bound, read to its end and dropped; carries its length and first bytes.
    Over {
        seen: usize,
        head: Vec<u8>,
    },
    End,
}

/// Lines of at most `max` bytes. Unlike `lines()`, which errs on a line of invalid UTF-8 and
/// buffers a line of any length, this replaces bad bytes and bounds what it holds.
pub(crate) struct BoundedLines<R> {
    reader: R,
    max: usize,
}

impl<R: AsyncBufRead + Unpin> BoundedLines<R> {
    pub(crate) fn new(reader: R, max: usize) -> Self {
        Self { reader, max }
    }

    /// An error is the stream's own, never the text's.
    pub(crate) async fn next(&mut self) -> std::io::Result<Line> {
        let mut kept = Vec::new();
        let mut seen = 0;
        loop {
            let chunk = self.reader.fill_buf().await?;
            if chunk.is_empty() {
                if seen == 0 {
                    return Ok(Line::End);
                }
                return Ok(settle(kept, seen, self.max));
            }
            let newline = chunk.iter().position(|&b| b == b'\n');
            let upto = newline.unwrap_or(chunk.len());
            if seen + upto <= self.max {
                kept.extend_from_slice(&chunk[..upto]);
            } else if seen <= self.max {
                // The line is now past the bound: keep only the first HEAD bytes, from what is
                // held or from this chunk.
                kept.truncate(HEAD);
                let room = HEAD.saturating_sub(kept.len()).min(upto);
                kept.extend_from_slice(&chunk[..room]);
            }
            seen += upto;
            self.reader.consume(upto + usize::from(newline.is_some()));
            if newline.is_some() {
                return Ok(settle(kept, seen, self.max));
            }
        }
    }
}

fn settle(mut kept: Vec<u8>, seen: usize, max: usize) -> Line {
    if seen > max {
        return Line::Over { seen, head: kept };
    }
    if kept.last() == Some(&b'\r') {
        kept.pop();
    }
    Line::Whole(
        String::from_utf8(kept)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
    )
}

#[cfg(test)]
#[path = "../../tests/unit/util/bounded_lines.rs"]
mod tests;
