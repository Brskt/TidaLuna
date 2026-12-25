//! The Linux sound server, reached over the PulseAudio protocol that PipeWire speaks too. It names
//! the outputs as Chromium does, and TIDAL joins the two lists by name: an ALSA name matches none,
//! and an output only Chromium lists cannot be picked.

mod playback;

pub(super) use playback::Playback;

use pulseaudio::protocol::{self, Command, CommandReply, Prop, Props, ProtocolError};
use std::ffi::CString;
use std::io::{BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

/// From 15 on a sink's description carries its state, and the codec refuses the whole list over
/// one still being created: the very moment a new output is announced (pulseaudio-rs issue 16).
pub(super) const LISTS: u16 = 14;
/// PipeWire ends a stream without a word to a client older than this.
pub(super) const PLAYS: u16 = 23;

/// How long the server may take to answer or to read. Past it, it counts as gone.
const ANSWER_WAIT: Duration = Duration::from_secs(2);

/// A server drops a client whose cookie has another length. PipeWire reads nothing in it;
/// PulseAudio compares it only for a client that its credentials do not admit.
const COOKIE_LEN: usize = 256;

/// One connection. The server ends everything it holds for it when it closes.
pub(super) struct Server {
    reader: BufReader<UnixStream>,
    version: u16,
    seq: u32,
}

/// One output of the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Sink {
    /// Never reused while the server runs: an output back under the same name is another one.
    pub(super) index: u32,
    /// The server's own name for it, stable across launches.
    pub(super) name: String,
    /// What a listener reads, and Chromium's label for the same output.
    pub(super) label: String,
}

/// The server's outputs; `None` when no server answers.
pub(super) fn sinks() -> Option<Vec<Sink>> {
    let list = Server::connect(LISTS)?.sinks();
    list.inspect_err(|e| crate::vprintln!("[PULSE]  the outputs could not be listed: {e}"))
        .ok()
}

/// The outputs as the server last listed them.
#[derive(Default)]
pub(super) struct Directory(Option<Vec<Sink>>);

impl Directory {
    /// `None` until a server has listed: the sound cards are the outputs of such a host.
    pub(super) fn sinks(&mut self) -> Option<&[Sink]> {
        self.hear(sinks());
        self.0.as_deref()
    }

    /// A failed read changes nothing: it does not show that an output left, and a card taken while
    /// the server restarts would be kept from it on its return.
    pub(super) fn hear(&mut self, read: Option<Vec<Sink>>) {
        if read.is_some() {
            self.0 = read;
        }
    }

    pub(super) fn holds(&self, index: u32) -> bool {
        self.0.iter().flatten().any(|sink| sink.index == index)
    }

    /// An output whose stream died is off the list until the server lists it again.
    pub(super) fn forget(&mut self, index: u32) {
        if let Some(known) = &mut self.0 {
            known.retain(|sink| sink.index != index);
        }
    }
}

impl Server {
    /// Speaks `version` of the protocol, `LISTS` or `PLAYS`. `None` when no server answers.
    pub(super) fn connect(version: u16) -> Option<Self> {
        let socket = UnixStream::connect(socket_path()?)
            .inspect_err(|e| crate::vprintln2!("[PULSE]  no server: {e}"))
            .ok()?;
        let cookie = pulseaudio::cookie_path_from_env()
            .and_then(|path| std::fs::read(path).ok())
            .unwrap_or_default();
        Self::greet(socket, cookie, version)
            .inspect_err(|e| crate::vprintln!("[PULSE]  the server refused the connection: {e}"))
            .ok()
    }

    fn greet(socket: UnixStream, mut cookie: Vec<u8>, version: u16) -> Result<Self, ProtocolError> {
        cookie.resize(COOKIE_LEN, 0);
        socket.set_read_timeout(Some(ANSWER_WAIT))?;
        socket.set_write_timeout(Some(ANSWER_WAIT))?;
        // Signs every send. Unasked, the kernel skips those made between the server's accept and
        // its own request for credentials, and PulseAudio then takes this client for a stranger.
        if let Err(e) = crate::platform::peer_credentials::enable_peer_credentials(&socket) {
            crate::vprintln!("[PULSE]  credentials may not be sent: {e}");
        }
        let mut server = Self {
            reader: BufReader::new(socket),
            version,
            seq: 0,
        };
        let auth = Command::Auth(protocol::AuthParams {
            version,
            supports_shm: false,
            supports_memfd: false,
            cookie,
        });
        let agreed: protocol::AuthReply = server.ask(&auth)?;
        server.version = version.min(agreed.version);
        let _: protocol::SetClientNameReply = server.ask(&Command::SetClientName(identity()))?;
        Ok(server)
    }

    pub(super) fn sinks(&mut self) -> Result<Vec<Sink>, ProtocolError> {
        let list: protocol::SinkInfoList = self.ask(&Command::GetSinkInfoList)?;
        Ok(list
            .into_iter()
            .map(|sink| {
                let index = sink.index;
                let name = sink.name.to_string_lossy().into_owned();
                let label = sink
                    .description
                    .map_or_else(|| name.clone(), |d| d.to_string_lossy().into_owned());
                Sink { index, name, label }
            })
            .collect())
    }

    /// Asks for an event each time an output comes or goes, and waits for them without a limit.
    pub(super) fn follow_sinks(&mut self) -> Result<(), ProtocolError> {
        self.send(&Command::Subscribe(protocol::SubscriptionMask::SINK))?;
        protocol::read_ack_message(&mut self.reader)?;
        self.socket().set_read_timeout(None)?;
        Ok(())
    }

    /// The next message, or `None` for one this codec cannot read: the framing stays right.
    pub(super) fn next(&mut self) -> Result<Option<Command>, ProtocolError> {
        let head = protocol::read_descriptor(&mut self.reader)?;
        let mut body = vec![0; head.length as usize];
        self.reader.read_exact(&mut body)?;
        Ok(
            Command::read_tag_prefixed(&mut body.as_slice(), self.version)
                .ok()
                .map(|(_, command)| command),
        )
    }

    pub(super) fn socket(&self) -> &UnixStream {
        self.reader.get_ref()
    }

    /// Bytes already read off the socket: `poll` does not report them.
    fn has_buffered(&self) -> bool {
        !self.reader.buffer().is_empty()
    }

    fn send(&mut self, command: &Command) -> Result<(), ProtocolError> {
        self.seq = self.seq.wrapping_add(1);
        let mut message = Vec::new();
        protocol::encode_command_message(&mut message, self.seq, command, self.version)?;
        self.write(&message)?;
        Ok(())
    }

    fn write(&mut self, message: &[u8]) -> std::io::Result<()> {
        self.reader.get_mut().write_all(message)
    }

    /// Only before a stream or a subscription exists: nothing else can come in between.
    fn ask<R: CommandReply>(&mut self, command: &Command) -> Result<R, ProtocolError> {
        self.send(command)?;
        Ok(protocol::read_reply_message(&mut self.reader, self.version)?.1)
    }
}

/// A server `PULSE_SERVER` places elsewhere than on a local socket is left to ALSA's own bridge.
/// A unit test reaches none: it would play on the machine that runs it.
fn socket_path() -> Option<std::path::PathBuf> {
    let elsewhere =
        std::env::var("PULSE_SERVER").is_ok_and(|s| !s.is_empty() && !s.starts_with("unix:"));
    if cfg!(test) || elsewhere {
        return None;
    }
    pulseaudio::socket_path_from_env()
}

/// What the desktop's mixer shows. No media role: WirePlumber would file the volume under it,
/// shared with every other music player.
fn identity() -> Props {
    let mut props = Props::new();
    props.set(Prop::ApplicationName, c"TidaLunar");
    props.set(Prop::MediaName, c"TidaLunar");
    if let Ok(pid) = CString::new(std::process::id().to_string()) {
        props.set(Prop::ApplicationProcessId, pid);
    }
    props
}

#[cfg(test)]
#[path = "../../../tests/unit/player/pulse.rs"]
pub(super) mod tests;
