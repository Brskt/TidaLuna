use super::AudioCache;

/// Bytes of files on disk that no row describes (the index refused the row of a file that would
/// not delete): outside the cap until a Clear that saw them sweeps them, or the next start.
#[derive(Default, Clone, Copy)]
pub(super) struct Stranded(u64);

impl Stranded {
    fn add(&mut self, bytes: u64) {
        self.0 = self.0.saturating_add(bytes);
    }

    pub(super) fn any(self) -> bool {
        self.0 > 0
    }

    /// Gives back what a Clear read before its sweep, never what was added since.
    pub(super) fn release(&mut self, seen: Stranded) {
        self.0 = self.0.saturating_sub(seen.0);
    }
}

impl AudioCache {
    /// Count `files` left on disk without a row, `cause` being why the index has none: ungated,
    /// since no size the page compares can show these bytes, and the page is told.
    pub(super) fn strand(&mut self, files: usize, bytes: u64, cause: &dyn std::fmt::Display) {
        self.stranded.add(bytes);
        crate::verr!("[CACHE]  {files} undeleted file(s) left without a row: {cause}");
        self.changed();
    }
}
