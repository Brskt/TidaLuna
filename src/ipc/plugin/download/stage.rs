//! A download written as it arrives: decrypted, judged and tagged chunk by chunk into a temporary
//! file beside the destination. No track is ever held whole in memory; nothing is visible under the
//! destination's name until `super::commit` renames the finished file.

use super::content::{BoxChain, KIND_PREFIX, Kind, kind_of};
use super::open_staging;
use crate::audio::decrypt::FlacDecryptor;
use crate::audio::flac_tags::{FlacStream, NewBlocks};
use crate::audio::fmp4_remux;
use crate::platform::install_guard::Protected;
use crate::util::Refused;
use std::io::{BufWriter, Seek, Write};
use std::path::{Path, PathBuf};

/// What a plugin hears when the bytes are not the audio the name promises.
pub(super) const NOT_AUDIO: &str = "the stream is not an audio container";

/// What a download becomes once written.
pub(super) enum Form {
    /// One BTS body: FLAC, retagged when new blocks are given, or AAC in ISO-BMFF, written as is.
    Bts { retag: Option<NewBlocks> },
    /// Fragmented MP4 segments, remuxed to a progressive MP4 carrying the `udta` body when given.
    Dash { udta: Option<Vec<u8>> },
}

pub(super) struct Staging {
    pub(super) dest: PathBuf,
    pub(super) guard: Option<&'static Protected>,
    pub(super) decryptor: Option<FlacDecryptor>,
    pub(super) form: Form,
}

/// A finished file, still under its temporary name.
pub(super) struct Staged {
    pub(super) file: tempfile::NamedTempFile,
    pub(super) len: u64,
}

/// Writes every chunk `chunks` delivers, until the sender is dropped. The decryption counter runs
/// across every url: the BTS keystream covers the concatenated body. Runs on a blocking thread;
/// an error drops the temporary file with the writer.
pub(super) fn stage(
    mut chunks: tokio::sync::mpsc::Receiver<Vec<u8>>,
    staging: Staging,
) -> anyhow::Result<Staged> {
    let Staging {
        dest,
        guard,
        decryptor,
        form,
    } = staging;
    let mut form = Some(form);
    let mut offset = 0u64;
    // Held back until the kind is known: a body that is not audio leaves no folder and no file.
    let mut prefix: Vec<u8> = Vec::new();
    let mut writer: Option<Writer> = None;
    while let Some(mut chunk) = chunks.blocking_recv() {
        if let Some(decryptor) = &decryptor {
            decryptor.decrypt_in_place(&mut chunk, offset)?;
        }
        offset += chunk.len() as u64;
        if let Some(writer) = writer.as_mut() {
            writer.feed(&chunk)?;
            continue;
        }
        prefix.extend_from_slice(&chunk);
        if prefix.len() >= KIND_PREFIX
            && let Some(form) = form.take()
        {
            let mut opened = Writer::open(kind_of(&prefix), form, &dest, guard)?;
            opened.feed(&std::mem::take(&mut prefix))?;
            writer = Some(opened);
        }
    }
    // Shorter than the kind's own prefix: no audio container is that small.
    writer
        .ok_or_else(|| anyhow::Error::from(Refused(NOT_AUDIO)))?
        .finish()
}

/// The chain the bytes are judged against as they pass.
enum Judge {
    Flac(FlacStream),
    Boxes(BoxChain),
}

struct Writer {
    judge: Judge,
    out: BufWriter<std::fs::File>,
    /// The destination's temporary file.
    file: tempfile::NamedTempFile,
    sink: Sink,
}

/// Where `out` writes.
enum Sink {
    /// Into `file` itself.
    Direct,
    /// For DASH: an unnamed spool, gone with its handle, that the remux reads back into `file`
    /// with the tags it adds.
    Spool { udta: Option<Vec<u8>> },
}

impl Writer {
    fn open(
        kind: Kind,
        form: Form,
        dest: &Path,
        guard: Option<&'static Protected>,
    ) -> anyhow::Result<Self> {
        let (judge, sink) = match (kind, form) {
            (Kind::Other, _) => return Err(Refused(NOT_AUDIO).into()),
            (Kind::Flac, Form::Dash { .. }) => {
                anyhow::bail!("DASH track is not a fragmented MP4")
            }
            (Kind::Flac, Form::Bts { retag }) => {
                (Judge::Flac(FlacStream::new(retag)), Sink::Direct)
            }
            (Kind::IsoBmff, Form::Bts { .. }) => (Judge::Boxes(BoxChain::new()), Sink::Direct),
            (Kind::IsoBmff, Form::Dash { udta }) => {
                (Judge::Boxes(BoxChain::new()), Sink::Spool { udta })
            }
        };
        let file = open_staging(dest, guard)?;
        let out = match sink {
            Sink::Direct => file.as_file().try_clone()?,
            Sink::Spool { .. } => {
                let dir = file
                    .path()
                    .parent()
                    .ok_or_else(|| anyhow::anyhow!("temporary file has no directory"))?;
                tempfile::tempfile_in(dir)?
            }
        };
        Ok(Self {
            judge,
            out: BufWriter::new(out),
            file,
            sink,
        })
    }

    fn feed(&mut self, data: &[u8]) -> anyhow::Result<()> {
        match &mut self.judge {
            Judge::Flac(stream) => stream.feed(data, &mut self.out)?,
            Judge::Boxes(chain) => {
                chain.feed(data);
                self.out.write_all(data)?;
            }
        }
        Ok(())
    }

    /// The verdict comes first: a body judged short of a whole container never gets a name.
    fn finish(self) -> anyhow::Result<Staged> {
        let Self {
            judge,
            out,
            file,
            sink,
        } = self;
        let complete = match &judge {
            Judge::Flac(stream) => stream.is_complete(),
            Judge::Boxes(chain) => chain.is_complete(),
        };
        if !complete {
            return Err(Refused(NOT_AUDIO).into());
        }
        let mut written = out.into_inner().map_err(|e| e.into_error())?;
        if let Sink::Spool { udta } = sink {
            // A remux that fails fails the download: the fragments are not the music file the
            // plugin asked for.
            let spooled = written.stream_position()?;
            let mut target = BufWriter::new(file.as_file().try_clone()?);
            fmp4_remux::to_progressive(&mut written, spooled, udta, &mut target)?;
            target.flush()?;
        }
        let len = file.as_file().metadata()?.len();
        Ok(Staged { file, len })
    }
}
