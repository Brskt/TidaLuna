//! Write Vorbis comments and cover art into a FLAC stream as it arrives.
//!
//! Hand-rolled rather than a dependency: the work is write-only and the block layout is
//! stable.

/// Cover art for the PICTURE block. `mime` must be printable ASCII per the spec.
pub(crate) struct Picture {
    pub(crate) mime: String,
    pub(crate) data: Vec<u8>,
}

const VORBIS_COMMENT: u8 = 4;
const PICTURE: u8 = 6;
/// Picture type 3 in the FLAC spec's table.
const FRONT_COVER: u32 = 3;
/// A metadata block's length field is 24 bits.
const MAX_BLOCK: usize = 0x00FF_FFFF;

const STREAMINFO: u8 = 0;
/// STREAMINFO is the one block of fixed length.
const STREAMINFO_LEN: u32 = 34;

/// The comment and picture blocks a retagged stream carries, built before any of the stream has
/// arrived: they follow the input's own blocks.
pub(crate) struct NewBlocks(Vec<(u8, Vec<u8>)>);

impl NewBlocks {
    /// A comment block always, the picture when it fits one block.
    pub(crate) fn new(
        comments: &[(String, String)],
        picture: Option<Picture>,
    ) -> anyhow::Result<Self> {
        let comment = vorbis_comment_body(comments);
        if comment.len() > MAX_BLOCK {
            anyhow::bail!("metadata block of {} bytes exceeds 24 bits", comment.len());
        }
        let mut blocks = vec![(VORBIS_COMMENT, comment)];
        if let Some(pic) = picture {
            let body = picture_body(&pic);
            if body.len() <= MAX_BLOCK {
                blocks.push((PICTURE, body));
            } else {
                // The track matters more than its artwork.
                crate::vprintln!("[DOWNLOAD] Cover art exceeds a metadata block, skipping it");
            }
        }
        Ok(Self(blocks))
    }

    /// Each header is built from its block's new place: only the last one carries the flag.
    fn write(&self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        let last = self.0.len() - 1;
        for (index, (block_type, body)) in self.0.iter().enumerate() {
            let flag = if index == last { 0x80 } else { 0x00 };
            out.write_all(&[flag | block_type])?;
            out.write_all(&(body.len() as u32).to_be_bytes()[1..])?;
            out.write_all(body)?;
        }
        Ok(())
    }
}

/// A FLAC stream read as it arrives, never held whole. Its chain is judged on the way (STREAMINFO
/// first, every block inside the stream, frames after) and, given new blocks, rewritten: the input's
/// comment and picture blocks are replaced, not appended, or a retag would grow the header each pass.
pub(crate) struct FlacStream {
    stage: Stage,
    /// The magic or a block header, gathered across chunks.
    pending: [u8; 4],
    filled: usize,
    first_block: bool,
    retag: Option<NewBlocks>,
    frames: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Magic,
    Header,
    Body {
        left: u64,
        keep: bool,
        last: bool,
    },
    Frames,
    /// Not a FLAC stream; whatever follows is ignored.
    Broken,
}

impl FlacStream {
    pub(crate) fn new(retag: Option<NewBlocks>) -> Self {
        Self {
            stage: Stage::Magic,
            pending: [0; 4],
            filled: 0,
            first_block: true,
            retag,
            frames: false,
        }
    }

    /// Takes the next bytes of the stream and writes what the file keeps of them.
    pub(crate) fn feed(
        &mut self,
        mut data: &[u8],
        out: &mut impl std::io::Write,
    ) -> std::io::Result<()> {
        while !data.is_empty() {
            match self.stage {
                Stage::Broken => return Ok(()),
                Stage::Frames => {
                    self.frames = true;
                    return out.write_all(data);
                }
                Stage::Magic | Stage::Header => {
                    let take = (4 - self.filled).min(data.len());
                    self.pending[self.filled..self.filled + take].copy_from_slice(&data[..take]);
                    self.filled += take;
                    data = &data[take..];
                    if self.filled == 4 {
                        self.filled = 0;
                        self.close_header(out)?;
                    }
                }
                Stage::Body { left, keep, last } => {
                    let take = usize::try_from(left).unwrap_or(usize::MAX).min(data.len());
                    if keep {
                        out.write_all(&data[..take])?;
                    }
                    data = &data[take..];
                    self.stage = Stage::Body {
                        left: left - take as u64,
                        keep,
                        last,
                    };
                    self.close_block(out)?;
                }
            }
        }
        Ok(())
    }

    /// Whether the whole stream was FLAC: the chain closed inside it and frames followed. A header
    /// alone is not a track.
    pub(crate) fn is_complete(&self) -> bool {
        self.stage == Stage::Frames && self.frames
    }

    fn close_header(&mut self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        let header = self.pending;
        if self.stage == Stage::Magic {
            if &header != b"fLaC" {
                self.stage = Stage::Broken;
                return Ok(());
            }
            self.stage = Stage::Header;
            return out.write_all(&header);
        }
        let block_type = header[0] & 0x7F;
        let last = header[0] & 0x80 != 0;
        let len = u32::from_be_bytes([0, header[1], header[2], header[3]]);
        if self.first_block && (block_type != STREAMINFO || len != STREAMINFO_LEN) {
            self.stage = Stage::Broken;
            return Ok(());
        }
        self.first_block = false;
        let keep = match self.retag {
            // Kept blocks are never last: the new comment block follows them.
            Some(_) if block_type == VORBIS_COMMENT || block_type == PICTURE => false,
            Some(_) => {
                out.write_all(&[block_type])?;
                out.write_all(&header[1..])?;
                true
            }
            None => {
                out.write_all(&header)?;
                true
            }
        };
        self.stage = Stage::Body {
            left: u64::from(len),
            keep,
            last,
        };
        self.close_block(out)
    }

    /// Moves past a block once its body is through: to the next header, or after the last one to
    /// the new blocks and the frames.
    fn close_block(&mut self, out: &mut impl std::io::Write) -> std::io::Result<()> {
        let Stage::Body { left: 0, last, .. } = self.stage else {
            return Ok(());
        };
        if !last {
            self.stage = Stage::Header;
            return Ok(());
        }
        if let Some(blocks) = &self.retag {
            blocks.write(out)?;
        }
        self.stage = Stage::Frames;
        Ok(())
    }
}

/// Vendor and entry lengths here are little endian, unlike every other length in FLAC:
/// the comment block keeps Vorbis' own byte order.
fn vorbis_comment_body(comments: &[(String, String)]) -> Vec<u8> {
    let vendor = concat!("TidaLunar ", env!("CARGO_PKG_VERSION"));
    let mut out = Vec::new();
    out.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    out.extend_from_slice(vendor.as_bytes());
    out.extend_from_slice(&(comments.len() as u32).to_le_bytes());
    for (field, value) in comments {
        let entry = format!("{field}={value}");
        out.extend_from_slice(&(entry.len() as u32).to_le_bytes());
        out.extend_from_slice(entry.as_bytes());
    }
    out
}

/// Every length in a PICTURE block is big endian. Dimensions and colour count are left at
/// zero, which the spec reads as unspecified, sparing a decode just to restate the size.
fn picture_body(pic: &Picture) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&FRONT_COVER.to_be_bytes());
    out.extend_from_slice(&(pic.mime.len() as u32).to_be_bytes());
    out.extend_from_slice(pic.mime.as_bytes());
    out.extend_from_slice(&0u32.to_be_bytes()); // no description
    for _ in 0..4 {
        out.extend_from_slice(&0u32.to_be_bytes());
    }
    out.extend_from_slice(&(pic.data.len() as u32).to_be_bytes());
    out.extend_from_slice(&pic.data);
    out
}

#[cfg(test)]
#[path = "../../tests/unit/audio/flac_tags.rs"]
mod tests;
