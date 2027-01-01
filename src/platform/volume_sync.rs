use std::sync::mpsc;

use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::core::*;

/// The output an open shared stream plays on, which a session binding must target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenOutput {
    /// cpal's virtual default: Windows reroutes it, so its endpoint is asked for each time.
    SystemDefault,
    /// A pinned endpoint, by its IMMDevice id.
    Endpoint(String),
}

impl OpenOutput {
    /// The endpoint the stream plays on now; `None` when Windows cannot say.
    pub fn endpoint(&self) -> Option<String> {
        match self {
            Self::SystemDefault => default_output_endpoint(),
            Self::Endpoint(id) => Some(id.clone()),
        }
    }
}

const TIDALUNAR_VOLUME_GUID: GUID = GUID::from_u128(0x5449_4441_4c55_4e41_5256_4f4c_5359_4e43);

pub struct ComGuard {
    needs_uninit: bool,
}

impl ComGuard {
    pub fn new() -> Result<Self> {
        // SAFETY: the reserved pointer is null, as the call wants; `Drop` balances a success.
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            if hr.is_ok() {
                Ok(Self { needs_uninit: true })
            } else if hr == windows::Win32::Foundation::RPC_E_CHANGED_MODE {
                crate::vprintln!("[COM]    RPC_E_CHANGED_MODE, using existing apartment model");
                Ok(Self {
                    needs_uninit: false,
                })
            } else {
                let e = Error::from(hr);
                crate::vprintln!("[COM]    CoInitializeEx failed: {e}");
                Err(e)
            }
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.needs_uninit {
            // SAFETY: balances the success of `new`; the guard stays on the thread that made it.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// A session's two settings: Windows mutes without touching the level.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SessionState {
    pub level: f32,
    pub muted: bool,
}

impl SessionState {
    /// The level the session plays at, which is the app's: 0 when muted.
    pub fn effective(self) -> f32 {
        if self.muted { 0.0 } else { self.level }
    }
}

#[implement(IAudioSessionEvents)]
struct VolumeCallback {
    tx: mpsc::Sender<SessionState>,
}

impl IAudioSessionEvents_Impl for VolumeCallback_Impl {
    fn OnSimpleVolumeChanged(
        &self,
        newvolume: f32,
        newmute: BOOL,
        eventcontext: *const GUID,
    ) -> Result<()> {
        if !eventcontext.is_null() {
            // SAFETY: not null, and Windows keeps the GUID alive for the callback.
            let ctx = unsafe { *eventcontext };
            if ctx == TIDALUNAR_VOLUME_GUID {
                return Ok(());
            }
        }
        let _ = self.tx.send(SessionState {
            level: newvolume,
            muted: newmute.as_bool(),
        });
        Ok(())
    }

    fn OnDisplayNameChanged(
        &self,
        _newdisplayname: &PCWSTR,
        _eventcontext: *const GUID,
    ) -> Result<()> {
        Ok(())
    }

    fn OnIconPathChanged(&self, _newiconpath: &PCWSTR, _eventcontext: *const GUID) -> Result<()> {
        Ok(())
    }

    fn OnChannelVolumeChanged(
        &self,
        _channelcount: u32,
        _newchannelvolumearray: *const f32,
        _changedchannel: u32,
        _eventcontext: *const GUID,
    ) -> Result<()> {
        Ok(())
    }

    fn OnGroupingParamChanged(
        &self,
        _newgroupingparam: *const GUID,
        _eventcontext: *const GUID,
    ) -> Result<()> {
        Ok(())
    }

    fn OnStateChanged(&self, _newstate: AudioSessionState) -> Result<()> {
        Ok(())
    }

    fn OnSessionDisconnected(&self, _disconnectreason: AudioSessionDisconnectReason) -> Result<()> {
        Ok(())
    }
}

pub struct VolumeSync {
    simple_volume: ISimpleAudioVolume,
    session_ctl: IAudioSessionControl,
    _callback: IAudioSessionEvents,
    /// The endpoint whose session this is: a session never follows a default Windows moves.
    endpoint: String,
}

impl VolumeSync {
    pub fn new(output: &OpenOutput, tx: mpsc::Sender<SessionState>) -> Result<Self> {
        // SAFETY: each interface comes from a call that succeeded; without COM the first one fails.
        unsafe {
            let dev_enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;

            let device = match output {
                // The console role, which cpal's default stream and the device watch follow.
                OpenOutput::SystemDefault => {
                    dev_enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?
                }
                OpenOutput::Endpoint(id) => {
                    dev_enumerator.GetDevice(&HSTRING::from(id.as_str()))?
                }
            };
            let endpoint = endpoint_id(&device)?;

            // Get the default process-specific session (GUID_NULL, StreamFlags=0).
            // This matches standard WASAPI behavior and should match cpal's default session.
            let session_mgr: IAudioSessionManager = device.Activate(CLSCTX_ALL, None)?;
            let session_ctl = session_mgr.GetAudioSessionControl(None, 0)?;

            let simple_volume: ISimpleAudioVolume = session_ctl.cast()?;

            let callback: IAudioSessionEvents = VolumeCallback { tx }.into();
            session_ctl.RegisterAudioSessionNotification(&callback)?;

            Ok(Self {
                simple_volume,
                session_ctl,
                _callback: callback,
                endpoint,
            })
        }
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// The session at the app's level, unmuted when that level is audible: the app's mute is a
    /// level of 0, which leaves a mixer's mute as it was. Level first: unmuting first plays the
    /// old level. An error can come after the level was written, which a caller must not assume.
    pub fn set(&self, level: f32) -> Result<()> {
        // SAFETY: `simple_volume` is a live interface, and the GUID is a constant.
        unsafe {
            self.simple_volume
                .SetMasterVolume(level, &TIDALUNAR_VOLUME_GUID)?;
            if level > 0.0 {
                self.simple_volume.SetMute(false, &TIDALUNAR_VOLUME_GUID)?;
            }
        }
        Ok(())
    }

    /// The session at full level, its mute left as it is.
    pub fn lift(&self) -> Result<()> {
        // SAFETY: as in `set`.
        unsafe {
            self.simple_volume
                .SetMasterVolume(1.0, &TIDALUNAR_VOLUME_GUID)
        }
    }

    pub fn state(&self) -> Result<SessionState> {
        // SAFETY: `simple_volume` is a live interface.
        unsafe {
            Ok(SessionState {
                level: self.simple_volume.GetMasterVolume()?,
                muted: self.simple_volume.GetMute()?.as_bool(),
            })
        }
    }
}

impl Drop for VolumeSync {
    fn drop(&mut self) {
        // SAFETY: `new` registered this callback on this session, and COM is still up.
        unsafe {
            let _ = self
                .session_ctl
                .UnregisterAudioSessionNotification(&self._callback);
        }
    }
}

/// The endpoint Windows routes this process's default output to, per-app preference included.
fn default_output_endpoint() -> Option<String> {
    // SAFETY: as in `VolumeSync::new`.
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
        endpoint_id(&device).ok()
    }
}

unsafe fn endpoint_id(device: &IMMDevice) -> Result<String> {
    // SAFETY: a success hands over a NUL-terminated string COM allocated: read, then freed once.
    let id = unsafe { device.GetId()? };
    let text = unsafe { id.to_string() };
    unsafe { CoTaskMemFree(Some(id.0 as *const _)) };
    text.map_err(|_| Error::from(windows::Win32::Foundation::E_FAIL))
}
