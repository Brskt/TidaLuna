//! Tests for `src/player/pulse/`, attached to it by `#[path]`. The server is the other end of a
//! socket pair, which the test plays by hand.

use super::{Playback, Server, Sink};
use crate::state::HANG_GUARD;
use pulseaudio::protocol::stream::BufferAttr;
use pulseaudio::protocol::{self, Command};
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::sync::mpsc;

/// The server's side of a stream.
pub(in crate::player) struct Desk {
    peer: BufReader<UnixStream>,
    /// The one the client announced.
    version: u16,
}

impl Desk {
    fn hear(&mut self) -> (u32, Command) {
        protocol::read_command_message(&mut self.peer, self.version).unwrap()
    }

    fn answer(&mut self, seq: u32, reply: &impl protocol::CommandReply) {
        protocol::write_reply_message(self.peer.get_mut(), seq, reply, self.version).unwrap();
    }
}

pub(in crate::player) fn sink_of(index: u32, name: &str) -> Sink {
    Sink {
        index,
        name: name.to_string(),
        label: name.to_string(),
    }
}

/// A stream opened on `sink`, of index 1, by a server whose output has this latency, and what it
/// hears of its end.
pub(in crate::player) fn open(
    sink: Option<&'static str>,
    latency_usec: u64,
) -> (Playback, Desk, mpsc::Receiver<String>) {
    let (ours, theirs) = UnixStream::pair().unwrap();
    theirs.set_read_timeout(Some(HANG_GUARD)).unwrap();
    let mut desk = Desk {
        peer: BufReader::new(theirs),
        version: protocol::MAX_VERSION,
    };
    let serving = std::thread::spawn(move || {
        let (seq, auth) = desk.hear();
        let Command::Auth(auth) = auth else {
            panic!("not a greeting: {auth:?}");
        };
        desk.version = auth.version;
        assert_eq!(auth.cookie.len(), 256, "a server drops the client here");
        let agreed = protocol::AuthReply {
            version: protocol::MAX_VERSION,
            ..Default::default()
        };
        desk.answer(seq, &agreed);
        let (seq, _name) = desk.hear();
        desk.answer(seq, &protocol::SetClientNameReply { client_id: 1 });
        let (seq, create) = desk.hear();
        let Command::CreatePlaybackStream(asked) = create else {
            panic!("not a stream: {create:?}");
        };
        // The headphones' music would move to the speakers.
        assert_eq!(asked.flags.no_move, sink.is_some());
        let opened = protocol::CreatePlaybackStreamReply {
            buffer_attr: BufferAttr {
                target_length: 0,
                ..Default::default()
            },
            stream_latency: latency_usec,
            ..Default::default()
        };
        desk.answer(seq, &opened);
        desk
    });
    let (lost_tx, lost) = mpsc::channel();
    let playback = Playback::open(
        Server::greet(ours, Vec::new(), super::PLAYS).unwrap(),
        sink.map(|name| sink_of(1, name)).as_ref(),
        44_100,
        2,
        |data| data.fill(1.0),
        move |reason| lost_tx.send(reason.to_string()).unwrap(),
    )
    .unwrap();
    (playback, serving.join().unwrap(), lost)
}

/// The server says it nowhere else: unheard, the track stands still for ever.
#[test]
fn a_stream_the_server_ends_is_reported_lost() {
    let (_playback, mut desk, lost) = open(Some("headphones"), 0);
    // As PipeWire does (`stream_send_killed`): an older client is told nothing.
    if desk.version >= 23 {
        let killed = Command::PlaybackStreamKilled(0);
        protocol::write_command_message(desk.peer.get_mut(), 0, &killed, desk.version).unwrap();
    }
    lost.recv_timeout(HANG_GUARD).expect("the end went unheard");
}
