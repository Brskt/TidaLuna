//! Reading minified code: where an identifier starts and ends, and a walk that fails on the first
//! difference.

pub(super) fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

/// Start of the identifier ending at `end` (`end` itself when there is none).
pub(super) fn ident_start(bytes: &[u8], end: usize) -> usize {
    let mut start = end;
    while start > 0 && is_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    start
}

/// End of the identifier starting at `start` (`start` itself when there is none).
pub(super) fn ident_end(bytes: &[u8], start: usize) -> usize {
    let mut end = start;
    while end < bytes.len() && is_ident_byte(bytes[end]) {
        end += 1;
    }
    end
}

/// Walks a saga's text left to right, each step consuming what it names or failing the match.
pub(super) struct Cursor<'a> {
    pub(super) js: &'a str,
    pub(super) at: usize,
}

impl<'a> Cursor<'a> {
    pub(super) fn lit(&mut self, s: &str) -> Option<()> {
        self.js[self.at..]
            .starts_with(s)
            .then(|| self.at += s.len())
    }

    pub(super) fn ident(&mut self) -> Option<&'a str> {
        let end = ident_end(self.js.as_bytes(), self.at);
        (end > self.at).then(|| {
            let id = &self.js[self.at..end];
            self.at = end;
            id
        })
    }

    /// The identifier captured earlier, not the head of a longer one.
    pub(super) fn same(&mut self, id: &str) -> Option<()> {
        self.lit(id)?;
        let next = self.js.as_bytes().get(self.at);
        (!next.is_some_and(|b| is_ident_byte(*b))).then_some(())
    }

    /// The quote the minifier chose, then the same one closing `text`.
    pub(super) fn quoted(&mut self, text: &str) -> Option<&'a str> {
        let quote = self.js.get(self.at..self.at + 1)?;
        if !matches!(quote, "`" | "\"" | "'") {
            return None;
        }
        self.lit(quote)?;
        self.lit(text)?;
        self.lit(quote)?;
        Some(quote)
    }
}
