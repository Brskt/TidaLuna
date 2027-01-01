//! The loop of the player thread: handle the commands, poll the outputs and the decoder, sleep.

use super::{IDLE_POLL, PlayerThread};
use crate::player::{PlayerCommand, PlayerEvent};
use std::sync::mpsc;
use std::time::Duration;

// Alone in its own group so this note stays attached to it: rustfmt sorts a contiguous run of
// imports and leaves a leading comment where it was. Gated like its uses: without the gate Linux
// reports it unused, and removing it breaks the Windows build.
#[cfg(any(target_os = "windows", test))]
use std::sync::atomic::Ordering::Relaxed;

impl<F: Fn(PlayerEvent) + Send + 'static> PlayerThread<F> {
    pub fn run(&mut self) {
        loop {
            while let Ok(cmd) = self.cmd_rx.try_recv() {
                self.pending_cmds.push_back(cmd);
            }

            // `handle_seek` folds the seeks queued behind its own; the rest of the batch
            // stays in this queue, where the fold can see it.
            while let Some(cmd) = self.pending_cmds.pop_front() {
                self.handle_command(cmd);
            }

            #[cfg(not(target_os = "macos"))]
            self.poll_exclusive_events();

            #[cfg(target_os = "windows")]
            self.poll_asio_events();

            // Reap a drained ASIO teardown and run any parked device switch
            #[cfg(target_os = "windows")]
            self.poll_asio_teardown();

            #[cfg(target_os = "windows")]
            self.drain_session_events();

            // A seek in flight holds the same mute and lifts it with its answer.
            #[cfg(any(target_os = "windows", test))]
            if self.pending_unmute
                && !self.seeking
                && let Some(ref ack) = self.cpal_mute_ack
                && ack.load(Relaxed)
            {
                ack.store(false, Relaxed);
                if let Some(ref muted) = self.cpal_muted {
                    muted.store(false, Relaxed);
                }
                self.pending_unmute = false;
                // The mute held the played count still: the drain check starts over.
                self.drain_watch = Default::default();
            }

            // Poll playback state
            self.poll_playback();

            // Wait for next command. `recv_timeout` only paces this loop while a sender
            // lives: once the last one drops it answers in nanoseconds, so discarding the
            // error turns a 250ms poll into a busy-spin. `Player` holds a sender for its
            // whole life: Disconnected means the player is gone and this thread is done.
            // Same split `ControlCtx::run` already makes on its own `cmd_rx`.
            match self.cmd_rx.recv_timeout(self.poll_wait()) {
                Ok(cmd) => {
                    self.pending_cmds.push_back(cmd);
                    while let Ok(cmd) = self.cmd_rx.try_recv() {
                        self.pending_cmds.push_back(cmd);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    // Hand a live driver off unjoined, as the debounced idle release in
                    // `poll_asio_events` does. Letting the field drop instead would call
                    // `AsioHandle::drop`, whose join lasts as long as the driver wants.
                    #[cfg(not(target_os = "macos"))]
                    if let Some(handle) = self.asio_handle.take() {
                        self.asio_teardown = handle.shutdown();
                    }
                    crate::vprintln!("[PLAYER] command channel closed, thread exiting");
                    return;
                }
            }
        }
    }

    /// How long the loop may sleep. What it polls for wakes nobody.
    fn poll_wait(&self) -> Duration {
        if self.seeking || self.reposition.is_some() {
            return Duration::from_millis(1);
        }
        // A late look at the drain lengthens the gap to the next track.
        let draining = self.pending_complete
            && self.pending_crossfade.is_none()
            && self.is_playing
            && self.cpal_stream.is_some();
        // The output is silent until this loop lifts the mute, after a callback a paused stream
        // never runs.
        #[cfg(any(target_os = "windows", test))]
        let muted = self.pending_unmute && self.is_playing;
        #[cfg(not(any(target_os = "windows", test)))]
        let muted = false;
        #[cfg(not(target_os = "macos"))]
        let bypass = self.awaits_bypass_event();
        #[cfg(target_os = "macos")]
        let bypass = false;
        if draining || muted || bypass {
            Duration::from_millis(10)
        } else {
            IDLE_POLL
        }
    }

    pub(super) fn handle_command(&mut self, cmd: PlayerCommand) {
        match cmd {
            PlayerCommand::Load { request, auto_play } => {
                let auto_play = auto_play && !self.paused_while_fetched(request.load_gen);
                // Auto-play only if the load delivered a live track: a stale load
                // that handle_load rejects must not reach handle_play (it would
                // re-arm and replay after a Stop).
                let loaded = self.handle_load(request, auto_play);
                if auto_play && loaded {
                    crate::vprintln!("[AUTO]   Auto-play after load");
                    self.handle_play();
                }
            }
            PlayerCommand::LoadStarted { generation } => self.handle_load_started(generation),
            PlayerCommand::LoadSettled { generation } => self.handle_load_settled(generation),
            PlayerCommand::Play => self.handle_play(),
            PlayerCommand::ReassertResume {
                want_play,
                product_id,
                track_id,
                read_gen,
            } => self.handle_reassert_resume(want_play, product_id, track_id, read_gen),
            PlayerCommand::Pause => {
                self.handle_pause();
                if let Some(load) = &mut self.awaited_load {
                    load.paused = true;
                }
            }
            PlayerCommand::Stop(event_seq, owners) => {
                self.stop_as(owners, |thread| thread.handle_stop(event_seq));
                self.retire_load_for_stop(owners.minted);
            }
            PlayerCommand::Release(event_seq, owners) => {
                self.stop_as(owners, |thread| thread.handle_release(event_seq));
            }
            PlayerCommand::Orphan => self.handle_orphan(),
            PlayerCommand::Abandon => self.abandoned = true,
            PlayerCommand::Seek(time) => {
                self.handle_seek(time);
                // After the dispatch: a decoder parked for bytes comes back to take it.
                if self.seeking
                    && let Some(ref buf) = self.current_buffer
                {
                    buf.interrupt_for_seek(self.seek_ack_gen);
                }
            }
            PlayerCommand::SetVolume(vol) => self.handle_set_volume(vol),
            PlayerCommand::GetAudioDevices => {
                if self.device_requests.list.take().is_some() {
                    self.handle_get_audio_devices();
                }
            }
            PlayerCommand::DevicesChanged => self.handle_devices_changed(),
            #[cfg(target_os = "windows")]
            PlayerCommand::DefaultOutputChanged => {
                self.reopen_lost_default_output();
                self.rebind_stale_session();
                self.release_left_session();
            }
            PlayerCommand::SetAudioDevice => {
                if let Some((id, mode)) = self.device_requests.choice.take() {
                    self.handle_set_audio_device(id, mode);
                }
            }
            PlayerCommand::LoadFailed {
                error,
                code,
                seq,
                load_gen,
                product_id,
            } => self.handle_load_failed(error, code, seq, load_gen, product_id),
            #[cfg(target_os = "windows")]
            PlayerCommand::SetVolumeSync(enabled) => {
                self.handle_set_volume_sync(enabled);
            }
            PlayerCommand::SetCrossfadeSecs(secs) => self.handle_set_crossfade_secs(secs),
        }
    }

    /// Run a stop whose own `stopped` speaks for the music it ends. What follows is its mint's
    /// owner's, unless a newer load was handled first (two requesters can send in the opposite
    /// order to their mints): that load's owner stays.
    fn stop_as(&mut self, owners: crate::player::StopOwners, stop: impl FnOnce(&mut Self)) {
        let before = self.event_owner.get();
        self.event_owner.set(owners.stopped);
        stop(self);
        if !self.own_events_of(owners.minted) {
            self.event_owner.set(before);
        }
    }

    /// A stop bars the load under way: a Play after it waits for no load and re-arms instead.
    /// Skipped once something newer minted, which owns both fields.
    fn retire_load_for_stop(&mut self, minted: u32) {
        if minted == crate::player::current_gen() {
            self.loading_gen = None;
            self.stopped_gen = Some(minted);
        }
    }
}
