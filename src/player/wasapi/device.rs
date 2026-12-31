use wasapi::{AudioClient, AudioRenderClient, DeviceEnumerator, Handle};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW,
};

use super::endpoint::{init_exclusive_client, try_open_stream};
use super::fault::DeviceLoss;
use crate::player::exclusive::device::{ExclusiveDevice, ExclusiveStream};
use crate::player::exclusive::pcm::PcmLayout;
use crate::player::exclusive::render::EVENT_WAIT_RUNNING_MS;
use crate::player::exclusive::{EndpointFailure, ExclusiveEvent, StreamStart};

pub(in crate::player) struct WasapiDevice {
    _mmcss: Option<ProAudioMmcss>,
    device: wasapi::Device,
    _enumerator: DeviceEnumerator,
}

impl ExclusiveDevice for WasapiDevice {
    type Stream = WasapiStream;

    fn connect(device_id: &str) -> Result<Self, ExclusiveEvent> {
        let hr = wasapi::initialize_mta();
        if hr.is_err() {
            return Err(ExclusiveEvent::InitFailed(format!("COM init: {hr}")));
        }
        let (enumerator, device) = init_exclusive_client(device_id)?;
        Ok(Self {
            _mmcss: ProAudioMmcss::register(),
            device,
            _enumerator: enumerator,
        })
    }

    fn open(&mut self, start: &StreamStart) -> Result<WasapiStream, ExclusiveEvent> {
        try_open_stream(&self.device, start)
    }
}

/// An open event-driven exclusive client.
pub(in crate::player) struct WasapiStream {
    render: AudioRenderClient,
    event: Handle,
    client: AudioClient,
    layout: PcmLayout,
    buffer_frames: u32,
    packet_bytes: usize,
    /// A short write padded to a whole packet.
    packet: Vec<u8>,
}

impl WasapiStream {
    pub(super) fn new(
        client: AudioClient,
        render: AudioRenderClient,
        event: Handle,
        layout: PcmLayout,
        buffer_frames: u32,
        channels: u32,
    ) -> Self {
        let packet_bytes = buffer_frames as usize * layout.bytes_per_sample() * channels as usize;
        Self {
            render,
            event,
            client,
            layout,
            buffer_frames,
            packet_bytes,
            packet: Vec::with_capacity(packet_bytes),
        }
    }
}

impl ExclusiveStream for WasapiStream {
    fn layout(&self) -> PcmLayout {
        self.layout
    }

    fn buffer_frames(&self) -> u32 {
        self.buffer_frames
    }

    fn wait(&mut self, timeout_ms: u32) {
        let _ = self.event.wait_for_event(timeout_ms);
    }

    fn free_frames(&mut self) -> Result<usize, EndpointFailure> {
        // `?` ends the stream: none of this call's documented codes is transient.
        Ok(self.client.get_available_space_in_frames()? as usize)
    }

    fn check(&mut self) -> Result<(), EndpointFailure> {
        // The call Windows documents as failing once the device is gone.
        self.client.get_current_padding()?;
        Ok(())
    }

    fn write(&mut self, data: &[u8]) -> Result<(), EndpointFailure> {
        // Exclusive event mode requires full-buffer packets: zero-pad a short tail (track end),
        // else the write returns AUDCLNT_E_BUFFER_SIZE_ERROR and drops the last frames.
        let packet = if data.len() < self.packet_bytes {
            self.packet.clear();
            self.packet.extend_from_slice(data);
            self.packet.resize(self.packet_bytes, 0);
            &self.packet
        } else {
            data
        };
        // A write that fails because the device is gone ends the stream. Any other failure drops
        // one packet and is logged: no documented code of it is a lasting condition.
        if let Err(e) = self.render.write_to_device(packet, None) {
            if let Some(loss) = DeviceLoss::of(&e) {
                return Err(loss.into());
            }
            crate::vprintln!("[WASAPI] write error: {e}");
        }
        Ok(())
    }

    fn start(&mut self) {
        let _ = self.client.start_stream();
    }

    fn stop(&mut self) {
        let _ = self.client.stop_stream();
    }

    fn flush(&mut self) {
        let _ = self.client.reset_stream();
    }

    fn play_out(&mut self) {
        // The last wake started the last PCM: one more, and Stop() no longer cuts it.
        self.wait(EVENT_WAIT_RUNNING_MS);
    }
}

/// RAII guard registering the render thread with the MMCSS "Pro Audio" task, which
/// wakes it on the device period. The default timer granularity wakes too late and
/// starves the endpoint, which glitches. Reverted on drop.
struct ProAudioMmcss(HANDLE);

impl ProAudioMmcss {
    fn register() -> Option<Self> {
        let mut task_index = 0u32;
        // SAFETY: `task_index` is a valid out-pointer; the returned handle is
        // owned by this guard and released in `Drop`.
        match unsafe {
            AvSetMmThreadCharacteristicsW(windows::core::w!("Pro Audio"), &mut task_index)
        } {
            Ok(handle) => Some(Self(handle)),
            Err(e) => {
                crate::vprintln!("[WASAPI] MMCSS 'Pro Audio' registration failed: {e}");
                None
            }
        }
    }
}

impl Drop for ProAudioMmcss {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a live handle returned by AvSetMmThreadCharacteristicsW.
        unsafe {
            let _ = AvRevertMmThreadCharacteristics(self.0);
        }
    }
}
