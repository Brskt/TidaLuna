//! Tests for `src/util/bounded_lines.rs`, attached to it by `#[path]`.

use super::*;

/// Every line of `bytes`, read through buffers of `capacity` bytes.
async fn read_all(bytes: &[u8], capacity: usize, max: usize) -> Vec<Line> {
    let mut lines = BoundedLines::new(tokio::io::BufReader::with_capacity(capacity, bytes), max);
    let mut read = Vec::new();
    loop {
        let line = lines.next().await.expect("an in-memory read never fails");
        let end = matches!(line, Line::End);
        read.push(line);
        if end {
            return read;
        }
    }
}

fn whole(line: &Line) -> Option<&str> {
    match line {
        Line::Whole(text) => Some(text),
        _ => None,
    }
}

// The plugin writes its stderr: `lines()` would take a non-UTF-8 byte for the end and stop reading
// the pipe.
#[tokio::test]
async fn a_byte_that_is_not_utf8_neither_ends_nor_stops_the_stream() {
    let read = read_all(b"ok\n\xffbad\nlast", 4, 64).await;

    let texts: Vec<_> = read.iter().filter_map(whole).collect();
    assert_eq!(texts, ["ok", "\u{FFFD}bad", "last"]);
    assert!(matches!(read.last(), Some(Line::End)));
}

// The head is kept even when the bound is crossed within the first buffer read.
#[tokio::test]
async fn a_line_past_the_bound_is_skipped_and_the_next_one_read() {
    for capacity in [4, 64] {
        let read = read_all(b"12345678\n123456789\nafter\r\n", capacity, 8).await;

        assert_eq!(whole(&read[0]), Some("12345678"), "capacity {capacity}");
        match &read[1] {
            Line::Over { seen, head } => {
                assert_eq!(*seen, 9, "capacity {capacity}");
                assert_eq!(head, b"123456789", "capacity {capacity}");
            }
            _ => panic!("capacity {capacity}: a line past the bound was not refused"),
        }
        assert_eq!(whole(&read[2]), Some("after"), "capacity {capacity}");
        assert!(matches!(read[3], Line::End), "capacity {capacity}");
    }
}

// A line of exactly the bound is read whole though it is longer than the head; one more byte keeps
// only the head.
#[tokio::test]
async fn a_line_at_a_bound_longer_than_the_head_is_read_whole() {
    let max = HEAD + 44;
    let mut bytes = vec![b'a'; max];
    bytes.push(b'\n');
    bytes.extend(vec![b'b'; max + 1]);
    bytes.push(b'\n');
    for capacity in [4, 64, 1024] {
        let read = read_all(&bytes, capacity, max).await;

        assert_eq!(
            whole(&read[0]).map(str::len),
            Some(max),
            "capacity {capacity}"
        );
        match &read[1] {
            Line::Over { seen, head } => {
                assert_eq!(*seen, max + 1, "capacity {capacity}");
                assert_eq!(head.len(), HEAD, "capacity {capacity}");
            }
            _ => panic!("capacity {capacity}: a line past the bound was not refused"),
        }
    }
}
