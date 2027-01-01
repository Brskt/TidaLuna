use crate::state::{PreloadedTrack, RetainedTrack, TrackInfo};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use tokio_util::sync::CancellationToken;

mod head;
mod stage;

pub use head::head_has_landed;
pub use stage::{cancel_preload, start_preload};

use head::HEAD_TARGET_BYTES;

/// The staged "next" track and the load that named it, as one value: read separately, a track
/// and a generation can be paired stale with fresh. The stamp stays out of `TrackInfo`, whose
/// hand-written `PartialEq` answers stream identity and must not gain a field to exclude.
pub struct StagedNext {
    track: TrackInfo,
    load_gen: u32,
}

/// What a fade reads: the staged download, or a private copy read off disk.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FadeSource {
    Staged,
    Disk,
}

/// The fade playing the staged next into the foreground. Held weakly: it expires with the fade's
/// state, and no promotion or teardown site has to unbind it.
struct FadeBinding {
    revoked: Weak<AtomicBool>,
    source: FadeSource,
}

impl FadeBinding {
    fn is_live(&self) -> bool {
        self.revoked
            .upgrade()
            .is_some_and(|revoked| !revoked.load(Ordering::Acquire))
    }

    /// A fade over a private copy takes nothing from the record but its name; restaging the
    /// same track would cut it over a download it never reads.
    fn needs_no_restage(&self) -> bool {
        self.source == FadeSource::Disk && self.is_live()
    }
}

/// Every field is private and every transition is a method below, because every defect this
/// shape prevents came from a site moving PART of the group: a guard that re-affirmed the staged
/// next without re-stamping its generation, two branches that dropped a record's name while
/// leaving its download alive. No method moves one half of a pair.
pub struct PreloadState {
    next: Option<StagedNext>,
    data: Option<PreloadedTrack>,
    /// The staging task and the download it spawned. `task` covers both fetch shapes;
    /// `download_cancel` exists only for the streaming one, and only once its response has
    /// been seen: a live `task` with no `download_cancel` is an ordinary state, not a gap.
    /// That is why disposal has to name both: aborting the task leaves the download running,
    /// because `start_download` runs it in a task the staging one does not own.
    task: Option<tokio::task::JoinHandle<()>>,
    download_cancel: Option<CancellationToken>,
    /// Canonical id of the track the current attempt stages. Outlives the name on purpose: a
    /// load's clear and `take_next` spend the name, and the load's miss must still know whose
    /// staging it leaves without a reader.
    staging_id: Option<String>,
    /// Which staging attempt owns `task`, `download_cancel` and `data`. The lock is not held across
    /// the fetch's spawn; unnamed, two callers overwrite each other's handles and the survivor can
    /// name a track other than `next`, defeating cancel-on-skip.
    attempt: u64,
    /// The fade armed over `next`. The record is the page's declaration of what follows and a
    /// fade only carries it out: retiring the record has to retract the fade.
    fade: Option<FadeBinding>,
}

impl PreloadState {
    const fn new() -> Self {
        Self {
            next: None,
            data: None,
            task: None,
            download_cancel: None,
            staging_id: None,
            attempt: 0,
            fade: None,
        }
    }

    /// Tie a fade to the record naming `track`, or refuse because it no longer does. `bytes` is
    /// the staged buffer the fade reads, `None` for a track read off disk: a retire and restage
    /// of the same track keeps the name and swaps the download; the name alone is not enough.
    fn bind_fade(
        &mut self,
        track: &TrackInfo,
        bytes: Option<&crate::player::buffer::RamBuffer>,
    ) -> Option<Arc<AtomicBool>> {
        let id = crate::player::canonical_track_id(&track.url);
        let names_it = self.next_is_current()
            && self
                .next
                .as_ref()
                .is_some_and(|next| crate::player::canonical_track_id(&next.track.url) == id);
        let holds_bytes = bytes.is_none_or(|bytes| {
            self.data
                .as_ref()
                .is_some_and(|staged| staged.buffer.is_same_stream(bytes))
        });
        if !(names_it && holds_bytes) {
            return None;
        }
        let revoked = Arc::new(AtomicBool::new(false));
        self.fade = Some(FadeBinding {
            revoked: Arc::downgrade(&revoked),
            source: if bytes.is_some() {
                FadeSource::Staged
            } else {
                FadeSource::Disk
            },
        });
        Some(revoked)
    }

    /// Claim the right to stage `track`, or refuse because a live attempt already covers it.
    ///
    /// Refusing and re-stamping are ONE operation on purpose: a bare early return left the
    /// generation stamped by whichever load first named the track, so readers rejected a
    /// perfectly good staged copy and the same guard refused every call that would have healed
    /// it. Keyed on the canonical id, the signed url differing between two requests for one
    /// track.
    fn claim(&mut self, track: &TrackInfo, load_gen: u32) -> Option<u64> {
        let id = crate::player::canonical_track_id(&track.url);
        let already_named = self
            .next
            .as_ref()
            .is_some_and(|next| crate::player::canonical_track_id(&next.track.url) == id);
        // Occupancy stood in for liveness, and the two part company the moment a download dies
        // AFTER its head landed: `data` stays full while `task` is already finished, since
        // `stage_streaming` returns as soon as the head arrives and the transfer running past
        // that point belongs to a task this field never named. The corpse then read as a live
        // attempt on every later ask. Only the buffer knows its own download died.
        let still_working = self
            .data
            .as_ref()
            .is_some_and(|staged| !staged.buffer.has_failed())
            || self.task.as_ref().is_some_and(|task| !task.is_finished());
        let covered = still_working
            || self
                .fade
                .as_ref()
                .is_some_and(FadeBinding::needs_no_restage);
        if already_named && covered {
            if let Some(next) = self.next.as_mut() {
                next.load_gen = load_gen;
            }
            return None;
        }
        self.reset();
        self.next = Some(StagedNext {
            track: track.clone(),
            load_gen,
        });
        self.staging_id = Some(id.to_string());
        Some(self.attempt)
    }

    /// Stop the current attempt and make sure nothing it spawned can still land.
    ///
    /// The bump is the half that is easy to forget: retiring the handles stops the work that
    /// has started, while renaming the attempt is what stops the work already in flight from
    /// publishing into a slot its owner no longer holds.
    fn reset(&mut self) {
        self.retire_attempt();
        self.attempt += 1;
    }

    /// Hand the staging task's handle over, if the attempt that spawned it still owns the slot.
    ///
    /// A handle from a superseded attempt is aborted rather than stored: stored, it would
    /// answer `still_working` for a track nobody is staging, and a later disposal would abort
    /// it while the attempt actually in flight ran on unreachable.
    fn install_task(&mut self, attempt: u64, handle: tokio::task::JoinHandle<()>) {
        if attempt == self.attempt {
            self.task = Some(handle);
        } else {
            handle.abort();
        }
    }

    /// Publish the token that stops this attempt's download. False means the attempt was
    /// superseded while its response was in flight and the caller must cancel its own copy.
    fn arm_download(&mut self, attempt: u64, cancel: CancellationToken) -> bool {
        if attempt != self.attempt {
            return false;
        }
        self.download_cancel = Some(cancel);
        true
    }

    /// Publish the staged bytes, if this attempt still owns the slot.
    ///
    /// Gated on the ATTEMPT, not on `next` still naming the track: a load of the very track being
    /// staged clears the name on its way past, and a gate reading `next` refused the bytes that
    /// load was about to ask for, so the ordinary path downloaded the whole track a second time.
    fn publish(
        &mut self,
        attempt: u64,
        track: &TrackInfo,
        buffer: crate::player::buffer::RamBuffer,
    ) -> bool {
        if attempt != self.attempt {
            return false;
        }
        self.data = Some(PreloadedTrack {
            track: track.clone(),
            buffer,
        });
        true
    }

    /// Take back a slot this attempt published but could not fill.
    ///
    /// A buffer left standing after its own download was stopped is worse than no buffer: a load
    /// would adopt it and wait on bytes that can never come. `next` survives, the track still
    /// being the one that comes after this one. Only the slot goes: `download_cancel` is spent
    /// rather than stale, and erasing it would erase the one record of a download to stop.
    ///
    /// `cancel` stops the download only when the slot was still this attempt's, decided here
    /// under the lock: a load that adopted the buffer first owns that download from then on.
    fn abandon(&mut self, attempt: u64, cancel: &CancellationToken) {
        if attempt == self.attempt && self.data.take().is_some() {
            cancel.cancel();
        }
    }

    /// Stop and forget whatever the current attempt owns, parking any complete ciphertext.
    ///
    /// The one place disposal is written, because three callers cannot each get a different
    /// subset of it right. A staged track the listener never reached still cost a download and a
    /// decrypt, so complete bytes go to the disk cache before the record does; a partial file
    /// indexed as whole would later be served as valid.
    fn retire_attempt(&mut self) {
        // First, before any handle is stopped: a fade that finds its decoder ended must already
        // be able to read why.
        if let Some(revoked) = self.fade.take().and_then(|fade| fade.revoked.upgrade()) {
            revoked.store(true, Ordering::Release);
        }
        if let Some(handle) = self.task.take() {
            handle.abort();
        }
        if let Some(cancel) = self.download_cancel.take() {
            cancel.cancel();
        }
        if let Some(staged) = self.data.as_ref()
            && staged.buffer.is_complete()
            && let Some((file, len)) = staged.buffer.take_ciphertext()
        {
            crate::player::cache::AudioCache::store_ciphertext_detached(
                crate::player::canonical_track_id(&staged.track.url).to_string(),
                staged.track.format.clone(),
                file,
                len,
            );
        }
        self.data = None;
        self.next = None;
        self.staging_id = None;
    }

    /// A load of `track_id` settled on a source other than this staging: retire it when it
    /// stages that track and no current name keeps a reader for it. Repeat-one's restage
    /// answers the current load and stays for the completion path.
    fn release_unserved(&mut self, track_id: &str) {
        if self.staging_id.as_deref() == Some(track_id) && !self.next_is_current() {
            crate::vprintln!("[PRELOAD] Released a staging its own load did not use");
            self.reset();
        }
    }

    /// True while the staged "next" still answers the load that is current.
    ///
    /// A staged next belongs to the load that asked for it and to no other. Every reader comes
    /// through here rather than comparing at its own call site, so the rule has one home.
    /// Repeat-one passes by construction, re-staging the current track under the SAME load;
    /// what fails is a record left by a load since superseded, the only case anyone wants
    /// refused.
    ///
    /// The stamp alone dates a record without naming whose queue it came from. This slot has
    /// one producer (`start_preload`, called only from the renderer's `player.preload` IPC),
    /// and the renderer's queue is not synchronised with a controller's: a preload staged after
    /// another origin took over carries that origin's generation and would read as fresh.
    ///
    /// Deliberately silent on whether a receiver is running or a phone is attached: a phone
    /// attached but not casting leaves the renderer's own load current, and local gapless and
    /// crossfade go on working as they always did.
    fn next_is_current(&self) -> bool {
        let (cur_gen, origin) = crate::player::current_load();
        self.next.as_ref().is_some_and(|next| {
            next.load_gen == cur_gen && origin == crate::player::LoadOrigin::Local
        })
    }

    /// Hands back the generation the record was validated against, not just the track. Returning
    /// the track alone left the caller to sample the counter a second time for the other half of
    /// a pair only this check has proven coherent.
    fn peek_next(&self) -> Option<RetainedTrack> {
        self.next_is_current()
            .then(|| {
                self.next.as_ref().map(|next| RetainedTrack {
                    track: next.track.clone(),
                    load_gen: next.load_gen,
                })
            })
            .flatten()
    }

    /// Take the staged next for the completion path, dropping a superseded record.
    ///
    /// Dropping it retires the whole attempt, not just the name. Clearing the name alone left
    /// the download that fed it running uncapped, competing for bandwidth with the track
    /// playing and holding its buffer until some unrelated later preload swept it.
    ///
    /// The generation comes back with the track, as from `peek_next`: the advance mints on it,
    /// and only if it is still current by then.
    fn take_next(&mut self) -> Option<RetainedTrack> {
        if !self.next_is_current() {
            if self.next.is_some() {
                crate::vprintln!(
                    "[PRELOAD] Staged next track belongs to a superseded load, dropping"
                );
                self.reset();
            }
            return None;
        }
        self.next.take().map(|next| RetainedTrack {
            track: next.track,
            load_gen: next.load_gen,
        })
    }

    fn peek_data(&self) -> Option<PeekedTrack> {
        let staged = self.data.as_ref()?;
        // Checked before the head target below: a dead download can already have passed that
        // target, and its remaining bytes will never come.
        if staged.buffer.has_failed() {
            return None;
        }
        // Published is not the same as usable, and this is the one reader where it bites: the
        // slot fills as soon as bytes arrive, but `arm_crossfade` probes on the PLAYER thread
        // with a BLOCKING read and parks for up to thirty seconds if the head has not landed.
        // Charged to the only caller needing it, and arming polls four times a second, so
        // refusing costs one tick.
        if staged.buffer.written() < HEAD_TARGET_BYTES.min(staged.buffer.total_len()) {
            return None;
        }
        Some(PeekedTrack {
            track: staged.track.clone(),
            // An `Arc` bump over the same bytes, not a copy: refusing costs nothing and the
            // ciphertext stays where it is. A refused track still reaches the disk cache by
            // the ordinary path.
            buffer: staged.buffer.clone(),
        })
    }

    /// Spend the record for a track that has just become current.
    ///
    /// Both halves key on the canonical id. Full equality reads as stricter and is wrong here,
    /// the signed url being a credential rather than an identity: a copy re-staged under a fresh
    /// url left the name standing while its bytes were spent. A different next track has a
    /// different canonical id and is still left alone.
    ///
    /// `read` is the buffer the promoted fade decodes, and only that stream is handed over. Any
    /// other staging of the track has no reader left (the fade read a copy off disk, or never saw
    /// a restage) and is retired: handed over, its download ran to the end of the file unread.
    fn commit(&mut self, committed: &TrackInfo, read: &crate::player::buffer::RamBuffer) {
        let committed_id = crate::player::canonical_track_id(&committed.url);
        let stages_it = self.staging_id.as_deref() == Some(committed_id)
            || self.data.as_ref().is_some_and(|staged| {
                crate::player::canonical_track_id(&staged.track.url) == committed_id
            });
        if stages_it {
            if self
                .data
                .as_ref()
                .is_some_and(|staged| staged.buffer.is_same_stream(read))
            {
                // Its bytes are the listener's from here: they are charged to the playback
                // bucket, where the fixed preload rate sits below what a hi-res track needs to
                // stay fed, and a reconnect reads the credential `CURRENT_TRACK` carries.
                self.hand_over_to_playback();
            } else {
                self.reset();
            }
        }
        if self
            .next
            .as_ref()
            .is_some_and(|next| crate::player::canonical_track_id(&next.track.url) == committed_id)
        {
            self.next = None;
        }
    }

    /// The staged bytes were handed to a decoder and it gave up on them.
    ///
    /// `next` survives on purpose: it names the track the hard cut is about to advance to, and
    /// that cut is the whole answer to a fade that could not run. Strict equality, where `commit`
    /// takes the canonical id, because this is a consumer discarding a record it knows is bad: a
    /// copy re-staged under a fresh url is untried and has to stand. The bytes are not parked to
    /// the disk cache either, a copy a decoder rejected failing the same way from disk.
    fn discard_failed(&mut self, failed: &TrackInfo) {
        if self
            .data
            .as_ref()
            .is_some_and(|staged| &staged.track == failed)
        {
            self.data = None;
            // Nothing reads another byte of it. Left running, the task also keeps
            // `still_working` true, which suppresses a legitimate re-preload of the same
            // track later.
            if let Some(cancel) = self.download_cancel.take() {
                cancel.cancel();
            }
        }
    }

    /// A load for `track_id` has begun, and that track is no longer the NEXT one, unless the
    /// record naming it is one the current load can still use.
    ///
    /// Freshness is NOT re-derived here: `next_is_current` owns that rule, and a second
    /// predicate beside it is how two halves of one rule drift apart. This site keyed on the
    /// canonical id alone while its own doc claimed it weighed the moment, destroying a record
    /// staged FOR the load now asking, which only a deliberate repeat-one produces.
    ///
    /// Asking the shared rule rather than the caller's own generation is what makes a third
    /// load safe: an older load's task, running late, must not take a record belonging to the
    /// load that superseded it. "Newer than mine" would also have to order a counter that wraps.
    ///
    /// Only the name goes. The bytes stay for the load that just began to ask for them, and the
    /// attempt keeps its claim so a staging task still in flight publishes into that same
    /// request rather than being fetched twice.
    fn clear_next_for_load(&mut self, track_id: &str) {
        let names_the_load = self
            .next
            .as_ref()
            .is_some_and(|next| crate::player::canonical_track_id(&next.track.url) == track_id);
        if names_the_load && !self.next_is_current() {
            self.next = None;
        }
    }

    fn take_data_if_match(&mut self, track: &TrackInfo) -> Option<PreloadedTrack> {
        // Health weighed alongside identity, never after it. Handing a dead download to a load
        // costs more than refusing it does: the refusal buys an ordinary fetch, whereas the
        // handover buys a read error once the track is already playing. Refused, the copy is
        // left where it sits. The load that follows finds the slot exactly as a name
        // mismatch would have left it.
        if !self
            .data
            .as_ref()
            .is_some_and(|staged| staged.track == *track && !staged.buffer.has_failed())
        {
            return None;
        }
        self.next = None;
        self.hand_over_to_playback()
    }

    /// Give the staged bytes to the playback, with everything of the attempt that served them.
    ///
    /// The staging task goes too, and its attempt with it: left running, it took the wake-up the
    /// load waited for, and its deadline cancelled the download the load had adopted.
    fn hand_over_to_playback(&mut self) -> Option<PreloadedTrack> {
        let staged = self.data.take()?;
        staged.buffer.adopt_as_playback();
        self.staging_id = None;
        // No longer ours to stop: the buffer is published while still filling, and the track now
        // playing needs this download to reach the end of the file. Clearing this copy strands
        // nothing, the buffer carrying the same token.
        self.download_cancel = None;
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.attempt += 1;
        Some(staged)
    }
}

/// The narrow window other modules' tests get onto this state.
///
/// Two accessors that cannot express a partial update are the whole surface: a test able to set
/// a name without its stamp could build a state the production code can no longer reach.
#[cfg(test)]
impl PreloadState {
    pub(crate) fn stage_for_test(&mut self, track: TrackInfo) {
        self.next = Some(StagedNext {
            track,
            load_gen: crate::player::current_gen(),
        });
    }

    pub(crate) fn staged_next(&self) -> Option<&TrackInfo> {
        self.next.as_ref().map(|next| &next.track)
    }
}

/// Deliberately a std mutex, not a tokio one: no holder suspends while holding it, and the
/// player thread (which has no runtime) has to take it unconditionally at a promotion. A tokio
/// mutex offers that thread only `blocking_lock`, which panics inside a runtime, or a
/// try-and-skip that turns a one-shot commit into a silent no-op.
pub static PRELOAD_STATE: std::sync::Mutex<PreloadState> =
    std::sync::Mutex::new(PreloadState::new());

fn preload_state() -> std::sync::MutexGuard<'static, PreloadState> {
    PRELOAD_STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Return the next track info (set during preload) without consuming preloaded data.
/// Used by the auto-load logic after "completed" to know which track to load next.
///
/// A record from a superseded load is dropped rather than returned: it named a queue nobody is
/// playing, and promoting it starts a track the listener never chose. The generation it was
/// validated against travels with it, for [`crate::player::Player::advance`].
pub async fn take_next_track() -> Option<RetainedTrack> {
    preload_state().take_next()
}

/// What a caller needs to decide whether it can use the staged track, WITHOUT
/// consuming it. The buffer is a cheap clone over shared bytes.
pub struct PeekedTrack {
    pub track: TrackInfo,
    pub buffer: crate::player::buffer::RamBuffer,
}

/// Take the lock if it is free. For the callers a miss costs nothing: they poll again.
///
/// A poisoned lock is recovered rather than read as busy: std poisons where tokio did not,
/// and mapping a poison onto "come back later" would wedge these callers for the rest of the
/// process instead of for one tick.
fn try_preload_state() -> Option<std::sync::MutexGuard<'static, PreloadState>> {
    match PRELOAD_STATE.try_lock() {
        Ok(lock) => Some(lock),
        Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

/// The track staged as "next" without consuming it, or `None` if none is staged
/// or the lock is held right now.
///
/// Distinct from [`peek_preloaded`]: `next_track` is set even when no bytes were staged, which
/// is what happens for a track already in the disk cache. A record from a superseded load reads
/// as nothing, arming a fade into it playing a track off a queue nobody is on. The generation
/// travels with the track because the two are only coherent together.
pub fn peek_next_track() -> Option<RetainedTrack> {
    try_preload_state()?.peek_next()
}

/// Look at the staged track without taking it, or `None` if nothing is staged or
/// the lock is held right now.
///
/// Skipping on a busy lock is affordable HERE, and only here: arming polls four times a second,
/// so a miss costs one tick. Peek and commit are separate because arming can still refuse the
/// track after inspecting it, and consuming first destroyed the staged track on every refusal,
/// leaving the completion path with nothing to advance to.
pub fn peek_preloaded() -> Option<PeekedTrack> {
    try_preload_state()?.peek_data()
}

/// Bind a fade to the staged record naming `track` and holding `bytes`. `None` when the record
/// no longer does, or the lock is busy; arming asks again next tick.
pub fn bind_fade(
    track: &TrackInfo,
    bytes: Option<&crate::player::buffer::RamBuffer>,
) -> Option<Arc<AtomicBool>> {
    try_preload_state()?.bind_fade(track, bytes)
}

/// Consume the track a previous [`peek_preloaded`] inspected, once the caller has
/// committed to playing it.
///
/// Both halves key on the canonical id; see [`PreloadState::commit`] for why the name cannot
/// key on the signed url, and for `read`, the buffer the fade decodes.
pub fn commit_peeked(committed: &TrackInfo, read: &crate::player::buffer::RamBuffer) {
    // Unconditional, unlike the peeks above: this runs once per promotion and never again.
    // Skipping it on a busy lock leaves `download_cancel` naming the track that just BECAME
    // current, and the next ordinary preload cancels it, killing the download of the track
    // being listened to. The wait is bounded because no holder of this lock suspends; the
    // longest ones spawn a thread they never join, or unlink a staging file they drop.
    preload_state().commit(committed, read);
}

/// The staged bytes were handed to a decoder and it gave up on them. Drop the copy and
/// stop the download still filling it.
///
/// `next_track` survives: it names the track the hard cut is about to advance to. The failed
/// copy must not, because re-armed it fails the same way on every poll and the completion path
/// hands it to the load as a preload hit, so the cut meant to rescue the transition lands on the
/// same unusable bytes. Strict equality: see [`PreloadState::discard_failed`].
pub fn discard_staged_if_match(failed: &TrackInfo) {
    // Unconditional for the same reason as `commit_peeked`: the branch that calls this fires
    // once, when the incoming decoder's failure is drained, and cannot fire again once the
    // fade is cancelled. A miss here is permanent, and it leaves the copy that already failed
    // for the hard cut to fail on again.
    preload_state().discard_failed(failed);
}

/// A load for `track_id` has begun. That track is no longer the NEXT one: drop
/// the staged record if it names it.
///
/// The two clears above need staged bytes or a committed fade, and a cache-hit load returns
/// before either runs. `next_track` then keeps naming the track now playing, and the readers
/// `commit_peeked` warns about act on it: the crossfade arms a fade of the track into itself,
/// and the completion path reloads it instead of advancing.
///
/// Staleness stays [`PreloadState::next_is_current`]'s business rather than a second copy here,
/// so a repeat-one preload naming the current track is left standing for the completion path to
/// replay.
///
/// Keyed on the canonical id, not on `TrackInfo`, the signed url being a credential that differs
/// between a preload and the load naming the same track: a url compare would silently never
/// match. A genuinely different next track is left alone. `data` is untouched: a cache-hit load
/// staged none, and a staged copy still belongs to whoever loads it.
pub async fn clear_next_track_if_match(track_id: &str) {
    preload_state().clear_next_for_load(track_id);
}

/// A load of `track_id` settled on the disk cache or its own download. A staging of that track
/// whose name the load already spent has no reader left: stopped here, it neither downloads
/// the track a second time nor holds it in RAM until the next preload.
pub async fn release_unserved_staging(track_id: &str) {
    preload_state().release_unserved(track_id);
}

pub async fn take_preloaded_if_match(track: &TrackInfo) -> Option<PreloadedTrack> {
    preload_state().take_data_if_match(track)
}

#[cfg(test)]
#[path = "../../../tests/unit/audio/preload.rs"]
// `pub(crate)`: the player-thread tests take the same `PRELOAD_STATE` lock this
// module's tests take. Two private locks would not serialise against each other.
pub(crate) mod tests;
