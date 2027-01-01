//! The driver and the stream that the control thread holds on it: opening, installing and freeing.
//! Every `StreamCtx` is made and reclaimed here.

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows_sys::Win32::UI::WindowsAndMessaging::GetDesktopWindow;

use super::{AsioState, ControlCtx};
use crate::player::asio::convert::AsioSampleType;
use crate::player::asio::driver::{AsioDriverInfo, driver_error_message};
use crate::player::asio::host::{AsioEvent, CHANNELS, STREAM_CTX, StreamCtx};
use crate::player::asio::iasio::{AsioBufferInfo, AsioChannelInfo, AsioDriver, ase_check, asio_ok};
use crate::player::declick::{DECLICK_FADE_MS, RESYNC_SILENCE_MS, silence_frames};

/// Resources produced by `ControlCtx::build_stream` once the driver buffers are
/// created and a fresh `StreamCtx` is allocated for the RT callback.
pub(super) struct OpenedAsioStream {
    ctx_ptr: *mut StreamCtx,
    producer: rtrb::Producer<i32>,
    ring_capacity: usize,
    frames: usize,
    flush_gen: Arc<AtomicU32>,
    played_frames: Arc<AtomicU64>,
    paused: Arc<AtomicBool>,
}

impl ControlCtx {
    /// Open ASIO buffers on the current driver, install the RT callback + a fresh
    /// `StreamCtx`, and return the producer side of its ring. The driver must
    /// already be created and `init`'d.
    pub(super) fn build_stream(
        &self,
        stream_id: Option<u32>,
        sample_rate: u32,
        channels: usize,
    ) -> Result<OpenedAsioStream, AsioEvent> {
        let Some(driver) = self.driver.as_ref() else {
            return Err(AsioEvent::InitFailed("no driver".into()));
        };
        // SAFETY: `driver` is a live, initialised IASIO; the calls below follow the
        // documented query -> createBuffers sequence. `self.callbacks` is heap-stable
        // and outlives the stream (dropped only with the handle).
        unsafe {
            if !asio_ok(driver.can_sample_rate(sample_rate as f64)) {
                return Err(AsioEvent::RateUnsupported { stream_id });
            }
            // Some clock-locked interfaces accept can_sample_rate but reject the switch;
            // rendering at the old clock plays wrong-speed. Fall back to shared.
            if !asio_ok(driver.set_sample_rate(sample_rate as f64)) {
                return Err(AsioEvent::RateUnsupported { stream_id });
            }
            // set_sample_rate can return ASE_OK yet leave the driver on its old clock
            // (ASIO4ALL/Steinberg-style drivers apply a rate change only after a full
            // reload). createBuffers + start would then run at a phantom rate and
            // bufferSwitch never fires: the "clock won't start after a rate change"
            // hang. Read the rate back and require a match; poll briefly, since a few
            // drivers need a moment to report the new value (JUCE sleeps after setSampleRate).
            let target = sample_rate as f64;
            let mut actual = 0.0f64;
            let mut applied = false;
            for _ in 0..5 {
                if asio_ok(driver.get_sample_rate(&mut actual)) && (actual - target).abs() < 1.0 {
                    applied = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            if !applied {
                crate::vprintln!(
                    "[ASIO] set_sample_rate({target} Hz) not applied (driver reports {actual} Hz); this track plays shared"
                );
                return Err(AsioEvent::RateUnsupported { stream_id });
            }

            let (mut num_in, mut num_out) = (0i32, 0i32);
            ase_check(driver.get_channels(&mut num_in, &mut num_out))
                .map_err(|e| AsioEvent::InitFailed(format!("getChannels failed: {e}")))?;
            if num_out < channels as i32 {
                return Err(AsioEvent::FormatUnsupported { stream_id });
            }

            let (mut min, mut max, mut pref, mut gran) = (0i32, 0i32, 0i32, 0i32);
            ase_check(driver.get_buffer_size(&mut min, &mut max, &mut pref, &mut gran))
                .map_err(|e| AsioEvent::InitFailed(format!("getBufferSize failed: {e}")))?;
            let frames = pref.max(1) as usize;

            let mut ch_info = AsioChannelInfo {
                channel: 0,
                is_input: 0,
                is_active: 0,
                channel_group: 0,
                sample_type: 0,
                name: [0; 32],
            };
            ase_check(driver.get_channel_info(&mut ch_info))
                .map_err(|e| AsioEvent::InitFailed(format!("getChannelInfo failed: {e}")))?;
            let Some(dst) = AsioSampleType::from_asio(ch_info.sample_type) else {
                return Err(AsioEvent::FormatUnsupported { stream_id });
            };
            let bps = dst.bytes_per_sample();

            let mut infos: Vec<AsioBufferInfo> = (0..channels)
                .map(|ch| AsioBufferInfo {
                    is_input: 0,
                    channel_num: ch as i32,
                    buffers: [core::ptr::null_mut(); 2],
                })
                .collect();
            ase_check(driver.create_buffers(
                infos.as_mut_ptr(),
                channels as i32,
                frames as i32,
                &*self.callbacks,
            ))
            .map_err(|e| AsioEvent::InitFailed(format!("createBuffers failed: {e}")))?;

            let mut out_buffers = [[core::ptr::null_mut::<u8>(); 2]; CHANNELS];
            for ch in 0..channels {
                out_buffers[ch] = [
                    infos[ch].buffers[0] as *mut u8,
                    infos[ch].buffers[1] as *mut u8,
                ];
            }

            // Two-second ring, at least 8 ASIO buffers, enough for the pre-fill cushion to fit.
            let ring_capacity = (sample_rate as usize * channels * 2).max(frames * channels * 8);
            let (producer, consumer) = rtrb::RingBuffer::<i32>::new(ring_capacity);
            let flush_gen = Arc::new(AtomicU32::new(0));
            let played_frames = Arc::new(AtomicU64::new(0));
            let paused = Arc::new(AtomicBool::new(false));

            let stream_ctx = StreamCtx {
                frames,
                channels,
                dst,
                bps,
                out_buffers,
                com: driver.as_ptr(),
                gain: self.gain.clone(),
                normalization: self.normalization.clone(),
                track_gains: self.track_gains.clone(),
                consumer: UnsafeCell::new(consumer),
                scratch: UnsafeCell::new(vec![0i32; frames * channels].into_boxed_slice()),
                flush_gen: flush_gen.clone(),
                local_flush_gen: AtomicU32::new(0),
                played_frames: played_frames.clone(),
                paused: paused.clone(),
                fade_len: silence_frames(sample_rate, DECLICK_FADE_MS),
                fade_out: AtomicBool::new(false),
                fade_out_done: AtomicBool::new(false),
                fade_out_silence: AtomicUsize::new(0),
                fade_out_pos: AtomicUsize::new(0),
                intro_silence: AtomicUsize::new(0),
                intro_fade: AtomicUsize::new(0),
            };
            crate::vprintln!(
                "[ASIO] stream opened: {sample_rate} Hz / {channels}ch / {frames} frames / type {} / readback {actual:.0} Hz / buffers {min}-{max} (pref {pref}, gran {gran})",
                ch_info.sample_type
            );
            Ok(OpenedAsioStream {
                ctx_ptr: Box::into_raw(Box::new(stream_ctx)),
                producer,
                ring_capacity,
                frames,
                flush_gen,
                played_frames,
                paused,
            })
        }
    }

    /// Adopt the resources of a freshly built stream and arm the deferred cold start.
    /// `resync` arms the silence + fade-in masking the DAC PLL relock at `sample_rate`; a
    /// first-stream cold start keeps its plain cushion start (nothing was playing to pop).
    pub(super) fn install_stream(
        &mut self,
        opened: OpenedAsioStream,
        resync: bool,
        sample_rate: u32,
    ) {
        STREAM_CTX.store(opened.ctx_ptr, Ordering::Release);
        self.ctx_ptr = opened.ctx_ptr;
        self.producer = Some(opened.producer);
        self.ring_capacity = opened.ring_capacity;
        self.frames = opened.frames;
        self.flush_gen = opened.flush_gen;
        self.played_frames = opened.played_frames;
        self.paused = opened.paused;
        self.paused.store(self.seek_held, Ordering::Relaxed);
        self.has_buffers = true;
        // Fresh buffers: the clock is stopped (dispose_stream stopped it). Arm
        // the deferred cold start. On a REUSE track-change the clock keeps running
        // (continuous device hold), and these are NOT reset there: doing so would
        // make maybe_start issue a second driver.start() on the live driver.
        self.client_started = false;
        self.pending_start = true;
        self.pending_since = Some(Instant::now());
        // Set the resync mask before ASIOStart (maybe_start), letting the RT honour it from
        // the first callback.
        if resync && !self.ctx_ptr.is_null() {
            let silence = silence_frames(sample_rate, RESYNC_SILENCE_MS);
            // SAFETY: ctx_ptr was just installed and the clock is not started yet
            // (pending_start), leaving no RT callback to race these stores.
            unsafe {
                let c = &*self.ctx_ptr;
                c.intro_silence.store(silence, Ordering::Relaxed);
                c.intro_fade.store(c.fade_len, Ordering::Relaxed);
            }
        }
    }

    /// `ASIOStop` if the clock is running (keeps the buffers for reuse).
    fn stop_driver_if_running(&mut self) {
        if self.client_started {
            if let Some(ref driver) = self.driver {
                // SAFETY: live driver; ASIOStop blocks until the RT thread is quiesced.
                unsafe {
                    driver.stop();
                }
            }
            self.client_started = false;
        }
    }

    /// Stop the clock, dispose the buffers, and reclaim the `StreamCtx`. Order is
    /// load-bearing: ASIOStop first (no callback can still be in flight), then null
    /// `STREAM_CTX`, then free the box - else a live callback would read freed memory.
    pub(super) fn dispose_stream(&mut self) {
        // A teardown mid-rebuild (shutdown/disconnect/racing switch) must wait the armed fade to
        // silence before ASIOStop, else it cuts the ramp (the click). Bounded by the rebuild's own
        // deadline -> no wait once it landed, no double wait on the stuck-RT/normal-finish paths.
        if let AsioState::Rebuilding { deadline, .. } = self.state
            && !self.ctx_ptr.is_null()
        {
            // SAFETY: ctx_ptr is the live leaked StreamCtx; the RT stores this atomic.
            let ctx = unsafe { &*self.ctx_ptr };
            while !ctx.fade_out_done.load(Ordering::Relaxed) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        self.stop_driver_if_running();
        if self.has_buffers
            && let Some(ref driver) = self.driver
        {
            // SAFETY: buffers were created on this driver and the clock is stopped.
            unsafe {
                driver.dispose_buffers();
            }
        }
        STREAM_CTX.store(core::ptr::null_mut(), Ordering::Release);
        if !self.ctx_ptr.is_null() {
            // SAFETY: ASIOStop above guarantees no RT callback is in flight, which leaves
            // the leaked StreamCtx box without a live reader and free to reclaim.
            unsafe {
                drop(Box::from_raw(self.ctx_ptr));
            }
            self.ctx_ptr = core::ptr::null_mut();
        }
        self.producer = None;
        self.has_buffers = false;
    }

    /// Drain the PCM still queued in the live ring (the decoded-but-unplayed head)
    /// letting a reset rebuild re-queue it instead of skipping it. ASIOStop first:
    /// no RT callback can race the read; dispose_stream's second stop is a no-op.
    pub(super) fn drain_ring_leftovers(&mut self) -> Vec<i32> {
        let was_running = self.client_started;
        self.stop_driver_if_running();
        if self.ctx_ptr.is_null() {
            return Vec::new();
        }
        // A running clock owes a flush to its next callback: the stop leaves in the ring what
        // was to be dropped. A stopped clock's ring was filled after its bump.
        // SAFETY: ctx_ptr is the live leaked StreamCtx, and the clock is stopped.
        let flushed = unsafe { (*self.ctx_ptr).local_flush_gen.load(Ordering::Relaxed) };
        if was_running && flushed != self.flush_gen.load(Ordering::Relaxed) {
            return Vec::new();
        }
        // SAFETY: the clock is stopped (no RT callback in flight), which leaves the control
        // thread as the only reader of the leaked StreamCtx until dispose_stream.
        let consumer = unsafe { &mut *(*self.ctx_ptr).consumer.get() };
        let avail = consumer.slots();
        let mut out = Vec::with_capacity(avail);
        if avail > 0
            && let Ok(chunk) = consumer.read_chunk(avail)
        {
            let (s1, s2) = chunk.as_slices();
            out.extend_from_slice(s1);
            out.extend_from_slice(s2);
            chunk.commit_all();
        }
        out
    }

    pub(super) fn teardown(&mut self) {
        self.dispose_stream();
        // AsioDriver::drop releases the COM reference.
        self.driver = None;
    }
}

/// Open one enumerated driver and verify it can actually play. The registry lists what is
/// INSTALLED: a driver whose interface is unplugged enumerates identically to a live one,
/// and `init` plus an output-channel count is all that parts them. The channel query here
/// is a presence probe; `build_stream` re-queries per stream and owns the format verdict.
pub(super) fn try_open_driver(info: &AsioDriverInfo) -> Result<AsioDriver, String> {
    crate::vprintln!("[ASIO] control: opening driver '{}'", info.name);
    // SAFETY: standard COM create + init; the desktop window parents the panel.
    let driver = match unsafe { AsioDriver::create(info.clsid) } {
        Ok(d) => d,
        Err(hr) => return Err(format!("create failed: {hr:#010x}")),
    };
    // SAFETY: the driver was just created, leaving the vtable call live.
    if unsafe { driver.init(GetDesktopWindow()) } == 0 {
        let reason = driver_error_message(&driver).unwrap_or_else(|| "no reason given".into());
        return Err(format!("init failed: {reason}"));
    }
    let (mut ins, mut outs) = (0i32, 0i32);
    // SAFETY: the driver is initialised and both out-params outlive the call.
    if let Err(code) = ase_check(unsafe { driver.get_channels(&mut ins, &mut outs) }) {
        return Err(format!("getChannels failed: {code}"));
    }
    if outs <= 0 {
        return Err(format!("no output channels ({ins} in / {outs} out)"));
    }
    Ok(driver)
}
