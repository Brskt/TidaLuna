//! `plugin.download`: the disk half of `MediaItem.download()`.
//!
//! The renderer computes the manifest, the destination and the tags but cannot write to
//! disk; it hands them here: stream the urls into a temporary file beside the destination,
//! decrypting with the player's decryptor and tagging on the way, remux a DASH track, rename.
//! Decryption follows the manifest's `encryptionType`; tagging does not follow its `codecs`
//! field, see `run`.
//!
//! The renderer names the destination. A write is only legitimate if `ui::file_dialog`'s ledger shows
//! the user answered a save or folder dialog for it; otherwise this channel is a general file-write
//! primitive.

use super::{IpcCallback, ipc_callback_err, ipc_callback_json, park_query, take_ipc_callback};
use crate::app_state::IpcMessage;
use crate::audio::flac_tags::NewBlocks;
use crate::audio::mp4_tags;
use crate::state::{NotAdmitted, Pool};
use crate::util::Refused;
use crate::util::byte_cap::ByteGauge;
use serde::Deserialize;

mod content;
mod name;
mod net;
mod stage;

use content::read_tags;
pub(super) use name::{audio_named, sanitized_destination};
use net::{SinkGone, fetch_track};
use stage::{Form, Staging};

/// TIDAL's own container: one url, FLAC or AAC, encrypted per the manifest.
const BTS_MIME: &str = "application/vnd.tidal.bts";
/// Segmented AAC. The init segment and its media segments concatenate into a fragmented MP4, which
/// is remuxed to a progressive MP4, tagged when tags are sent.
const DASH_MIME: &str = "application/dash+xml";

/// Longest url list a real manifest produces. The list is plugin-supplied; without a bound, Rust
/// would issue as many requests as asked, and the byte ceiling does not stop that, since a list of
/// tiny 404s costs nothing per url. A captured DASH track ran 60 segments. This is headroom.
const MAX_URLS: usize = 4096;

fn is_supported_manifest(mime: &str) -> bool {
    mime == BTS_MIME || mime == DASH_MIME
}

fn url_count_within_bounds(count: usize) -> bool {
    count > 0 && count <= MAX_URLS
}

/// Requests waiting their turn at most: past every album, while the one known caller downloads
/// one track at a time.
const MAX_QUEUED_DOWNLOADS: usize = 1000;

/// Cap on the bytes the waiting requests retain, counted on each request as sent; a count alone
/// would let a few huge requests through.
const MAX_QUEUED_DOWNLOAD_BYTES: u64 = 64 << 20;

/// One download at a time, as upstream does: a parallel album would only share the same link and
/// the same disk, and hold as many temporary files at once.
static DOWNLOADS: std::sync::LazyLock<Pool> =
    std::sync::LazyLock::new(|| Pool::with_queue_cap(1, MAX_QUEUED_DOWNLOADS));

static QUEUED_BYTES: ByteGauge = ByteGauge::new(MAX_QUEUED_DOWNLOAD_BYTES);

/// Chunks the network may run ahead of the disk. Backpressure, not a bound anything relies on.
const CHUNKS_IN_FLIGHT: usize = 32;

#[derive(Deserialize)]
struct Request {
    #[serde(rename = "manifestMimeType")]
    manifest_mime_type: String,
    #[serde(default)]
    urls: Vec<String>,
    #[serde(rename = "keyId", default)]
    key_id: String,
    #[serde(rename = "encryptionType", default)]
    encryption_type: String,
    path: String,
    // Kept as text and read once the download is admitted: a waiting request holds the bytes the
    // queue counted for it, never a tree.
    #[serde(default)]
    tags: Option<Box<serde_json::value::RawValue>>,
}

pub(super) fn handle_download(msg: &IpcMessage, query_id: i64, callback: IpcCallback) {
    let payload = msg.arg(0).to_string();
    // Parked before the task exists, on the thread a cancel is handled on: a page that reloads
    // before this request is admitted cancels it, and nothing downloads.
    let Some(cancel) = park_query(query_id, callback) else {
        return;
    };
    crate::state::rt_handle().spawn(async move {
        let req: Request = match serde_json::from_str(&payload) {
            Ok(req) => req,
            Err(e) => {
                refuse(query_id, 400, &format!("bad download request: {e}"));
                return;
            }
        };
        if !is_supported_manifest(&req.manifest_mime_type) {
            refuse(
                query_id,
                400,
                &format!("unsupported manifest type {}", req.manifest_mime_type),
            );
            return;
        }
        if !url_count_within_bounds(req.urls.len()) {
            refuse(
                query_id,
                400,
                &format!(
                    "manifest must carry 1 to {MAX_URLS} urls, got {}",
                    req.urls.len()
                ),
            );
            return;
        }
        // Queued after validation: a bad request answers at once, before it takes a place.
        let queued = match QUEUED_BYTES.hold(payload.len()) {
            Ok(queued) => queued,
            Err(over) => {
                refuse(
                    query_id,
                    503,
                    &format!("plugin.download refused: waiting requests {over}"),
                );
                return;
            }
        };
        drop(payload);
        let _permit = match DOWNLOADS.admit_unless(&cancel).await {
            Ok(permit) => permit,
            Err(NotAdmitted::Cancelled) => return,
            Err(NotAdmitted::Full(full)) => {
                refuse(query_id, 503, &format!("plugin.download refused: {full}"));
                return;
            }
        };
        drop(queued);
        // Once admitted, the download runs to its end; a write asked before a reload still lands.
        let outcome = run(req, crate::platform::install_guard::get()).await;
        let Some(callback) = take_ipc_callback(query_id) else {
            return;
        };
        match outcome {
            Ok(written) => ipc_callback_json(&callback, &written),
            Err(e) => ipc_callback_err(&callback, status_for(&e), &format!("{e:#}")),
        }
    });
}

/// Answers the query if it still waits; one the page cancelled has nobody left to hear it.
fn refuse(query_id: i64, code: i32, why: &str) {
    if let Some(callback) = take_ipc_callback(query_id) {
        ipc_callback_err(&callback, code, why);
    }
}

/// 403 for a permanent refusal, 500 for anything else. Walks the whole error chain: reqwest wraps the
/// redirect policy's `Refused` as a source, and checking only the top answered 500 for a refusal.
fn status_for(e: &anyhow::Error) -> i32 {
    if e.chain().any(|cause| cause.is::<Refused>()) {
        403
    } else {
        500
    }
}

/// What a plugin hears when a download targets the app's own files.
const IN_THE_INSTALL: &str = "destination is inside TidaLunar's own files";

/// What a plugin hears when a folder grant reaches the home folder under another path.
const INTO_THE_HOME: &str = "destination is inside the home folder, reached by another path";

/// What a plugin hears when it names a download for something other than audio.
const NOT_AUDIO_NAME: &str = "destination must end in .flac or .m4a";

/// Answers the path of the file, whose name `sanitized_destination` may have changed.
async fn run(
    req: Request,
    guard: Option<&'static crate::platform::install_guard::Protected>,
) -> anyhow::Result<std::path::PathBuf> {
    let dest = sanitized_destination(&req.path)?;
    // Auth and identity are matched, not spent; a failed fetch must not cost the user their answer.
    // A symlink swap of an ancestor between here and the rename is an accepted window: closing it
    // needs a directory handle `tempfile` cannot use, and plugins have no symlink call.
    // Canonicalising ancestors blocks. This runs off the async worker rather than pinning a runtime
    // thread on a stalled network mount.
    // The snapshot is taken after the download permit: an already-finished sibling's write must be
    // visible here, and anchoring at dialog time would flag our own queued write as tampering.
    let (auth, enters_home, before, protected) = {
        let dest = dest.clone();
        tokio::task::spawn_blocking(move || {
            use crate::ui::file_dialog::{
                Authorisation, authorisation_for, folder_write_enters_home,
            };
            // Nothing below touches the disk for a destination nobody chose: on Windows, a stat of
            // a path on a share the plugin made up connects to that host.
            let auth = authorisation_for(&dest)?;
            let enters_home =
                matches!(auth, Authorisation::Folder) && folder_write_enters_home(&dest);
            Some((
                auth,
                enters_home,
                FileIdentity::of(&dest),
                guard.is_some_and(|g| g.covers(&dest)),
            ))
        })
        .await?
        .ok_or(Refused("destination was not chosen in a save dialog"))?
    };
    // Judged before the fetch and before the existing-file check: an install file answers alike
    // present or absent. `commit` judges again at the rename.
    if protected {
        return Err(Refused(IN_THE_INSTALL).into());
    }
    if enters_home {
        return Err(Refused(INTO_THE_HOME).into());
    }
    // The plugin names the file, with no dialog at all under a folder grant, and its tags join the
    // bytes unjudged, since the content check judges what the server sent: only the name can keep
    // another program from opening it.
    if !audio_named(&dest) {
        return Err(Refused(NOT_AUDIO_NAME).into());
    }

    // Settled before anything is fetched, from the same policy the write applies: the two cannot
    // disagree. Asking here rather than at the rename is what keeps a doomed download from pulling
    // and decrypting a whole track first.
    if before.is_some() {
        match OnExisting::for_authorisation(&auth) {
            // Nobody was asked about this file; it is left alone and the track counts as done.
            // Upstream behaved this way too, which is what lets a re-run over a part-downloaded
            // album finish instead of failing track by track.
            OnExisting::Skip => {
                crate::vprintln!("[DOWNLOAD] Already present, keeping it: {}", dest.display());
                return Ok(dest);
            }
            // The OS prompts only for the name it was handed: a sanitised rename means the
            // answer confirmed nothing about the path actually being written.
            OnExisting::Fail => {
                return Err(Refused("destination exists and no replacement was confirmed").into());
            }
            OnExisting::Replace => {}
        }
    }

    // DASH is never encrypted (no key fields; `Player::load_dash` decrypts nothing). Stated rather
    // than inferred: a manifest must not claim otherwise and run segments through the FLAC keystream.
    // BTS follows its own field: a NONE manifest still carrying a keyId would otherwise be decrypted.
    let decrypt = if req.manifest_mime_type == DASH_MIME {
        false
    } else {
        match req.encryption_type.as_str() {
            "OLD_AES" => true,
            "NONE" => false,
            "" if req.key_id.is_empty() => false,
            other => anyhow::bail!("unusable manifest encryption type {other:?}"),
        }
    };
    let decryptor = if decrypt {
        Some(crate::audio::decrypt::FlacDecryptor::new(&req.key_id)?)
    } else {
        None
    };

    // Read before the first byte: the tags go at the head of the file. `codecs` calls real FLAC
    // non-FLAC (why upstream dropped the check) and BTS does carry AAC: the container decides, and
    // a non-FLAC BTS stream is written through untagged rather than failing the download.
    let tags = match req.tags.as_deref() {
        Some(meta) => Some(read_tags(meta).await?),
        None => None,
    };
    let form = if req.manifest_mime_type == DASH_MIME {
        Form::Dash {
            udta: match tags {
                Some((comments, picture)) => {
                    Some(mp4_tags::udta_body(&comments, picture.as_ref())?)
                }
                None => None,
            },
        }
    } else {
        Form::Bts {
            retag: match tags {
                Some((comments, picture)) => Some(NewBlocks::new(&comments, picture)?),
                None => None,
            },
        }
    };

    // The name is audio already; the bytes must be too, from offset 0, where a reader that sniffs
    // content looks first: the writer judges them before the file gets its name.
    let (chunks, received) = tokio::sync::mpsc::channel(CHUNKS_IN_FLIGHT);
    let staging = Staging {
        dest: dest.clone(),
        guard,
        decryptor,
        form,
    };
    let writer = tokio::task::spawn_blocking(move || stage::stage(received, staging));
    let fetched = fetch_track(&req.urls, &chunks).await;
    drop(chunks);
    let staged = writer.await?;
    // A writer that stopped is the reason the fetch did; a fetch that failed leaves a body the
    // writer judged short. Either way the temporary file goes with the result.
    let staged = match fetched {
        Ok(()) => staged?,
        Err(e) if e.is::<SinkGone>() => {
            staged?;
            return Err(e);
        }
        Err(e) => return Err(e),
    };

    let size = staged.len;
    let shown = dest.display().to_string();
    let outcome = commit(
        staged.file,
        dest.clone(),
        OnExisting::for_authorisation(&auth),
        before,
        guard,
    )
    .await?;
    // Spent only now: one save dialog answer buys one file on disk, and a failure above leaves the
    // answer usable for the retry. A folder grant is not spent at all.
    crate::ui::file_dialog::consume(auth);
    match outcome {
        WriteOutcome::Written => crate::vprintln!(
            "[DOWNLOAD] Wrote {shown} ({})",
            crate::util::fmt::format_bytes(size)
        ),
        WriteOutcome::Skipped => {
            crate::vprintln!("[DOWNLOAD] Appeared during the download, keeping it: {shown}")
        }
    }
    Ok(dest)
}

/// Enough to tell "still the file this run was authorised against" from "something else now": consent
/// names a file, and the fetch can run an hour before the rename. Unix uses `(dev, ino)`; Windows has
/// no stable equivalent (rust#63010); timestamps are a signal there, not proof.
#[derive(PartialEq, Eq)]
struct FileIdentity {
    len: u64,
    marks: (u64, u64),
}

impl FileIdentity {
    /// `None` when nothing is there, which the comparison must tell apart from a file: "was absent,
    /// is absent" is a match, "was absent, something arrived" is not.
    fn of(path: &std::path::Path) -> Option<Self> {
        let meta = std::fs::metadata(path).ok()?;
        #[cfg(unix)]
        let marks = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino())
        };
        #[cfg(windows)]
        let marks = {
            use std::os::windows::fs::MetadataExt;
            (meta.creation_time(), meta.last_write_time())
        };
        #[cfg(not(any(unix, windows)))]
        let marks = (0, 0);
        Some(Self {
            len: meta.len(),
            marks,
        })
    }
}

/// What to do when the destination exists at the rename. One value rather than a bool plus a check
/// elsewhere: the pre-fetch test and the rename must not disagree, and they did: a file that appeared
/// mid-download failed the track with `AlreadyExists` while the pre-fetch check called it done.
#[derive(Clone, Copy)]
enum OnExisting {
    /// The user answered a replace prompt for this exact name.
    Replace,
    /// A folder grant: nobody was asked about this file; it is kept and the track counts as done.
    Skip,
    /// A save dialog answer that did not confirm a replacement. Refuse rather than destroy.
    Fail,
}

impl OnExisting {
    /// Derived from the authorisation: the policy has one origin.
    fn for_authorisation(auth: &crate::ui::file_dialog::Authorisation) -> Self {
        if auth.replace_confirmed() {
            Self::Replace
        } else if auth.skips_existing() {
            Self::Skip
        } else {
            Self::Fail
        }
    }
}

/// Whether anything was actually written. The caller's log must not claim a write that was
/// skipped.
enum WriteOutcome {
    Written,
    Skipped,
}

/// The temporary file a download is written into, in the destination's directory: the rename that
/// ends it cannot cross volumes, and an interrupted download leaves the previous file in place
/// rather than a truncated one. The app's own files are never a download's to touch, whatever the
/// dialog answered: judged before a directory is created, then again at the rename. Its name says
/// what it is, should a killed process leave it behind: media libraries skip a `.part`.
fn open_staging(
    dest: &std::path::Path,
    guard: Option<&'static crate::platform::install_guard::Protected>,
) -> anyhow::Result<tempfile::NamedTempFile> {
    let dir = dest
        .parent()
        .ok_or_else(|| anyhow::anyhow!("destination has no directory: {}", dest.display()))?;
    if guard.is_some_and(|g| g.covers(dest)) {
        return Err(Refused(IN_THE_INSTALL).into());
    }
    std::fs::create_dir_all(dir)?;
    Ok(tempfile::Builder::new()
        .prefix(".tidalunar-")
        .suffix(".part")
        .tempfile_in(dir)?)
}

/// Give the finished file its name. Flushed before the rename to survive power loss; mode widened
/// from the temp file's owner-only default for a media server to read the library.
async fn commit(
    tmp: tempfile::NamedTempFile,
    dest: std::path::PathBuf,
    on_existing: OnExisting,
    before: Option<FileIdentity>,
    guard: Option<&'static crate::platform::install_guard::Protected>,
) -> anyhow::Result<WriteOutcome> {
    tokio::task::spawn_blocking(move || -> anyhow::Result<WriteOutcome> {
        tmp.as_file().sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o644))?;
        }
        if guard.is_some_and(|g| g.covers(&dest)) {
            return Err(Refused(IN_THE_INSTALL).into());
        }
        // Replaces only what the user was actually asked about. A file that appeared after they
        // answered, or one whose sanitised rename meant the dialog asked about a different name, was
        // never confirmed: refuse rather than destroy it.
        match on_existing {
            OnExisting::Replace => {
                // The consent covers the file this run started against, and the fetch since then can
                // have taken an hour. A different file here now is one nobody was asked about; it is
                // not ours to destroy: `persist` renames over whatever it finds, without looking.
                if FileIdentity::of(&dest) != before {
                    return Err(
                        Refused("the destination changed while the download was running").into(),
                    );
                }
                tmp.persist(&dest).map_err(|e| e.error)?;
                Ok(WriteOutcome::Written)
            }
            OnExisting::Skip => match tmp.persist_noclobber(&dest) {
                Ok(_) => Ok(WriteOutcome::Written),
                // The pre-fetch check already skips a file that was there when the track started;
                // this is the same outcome for one that arrived while it downloaded.
                Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    Ok(WriteOutcome::Skipped)
                }
                Err(e) => Err(e.error.into()),
            },
            OnExisting::Fail => {
                tmp.persist_noclobber(&dest).map_err(|e| e.error)?;
                Ok(WriteOutcome::Written)
            }
        }
    })
    .await?
}

#[cfg(test)]
#[path = "../../../../tests/unit/ipc/plugin/download.rs"]
mod tests;
