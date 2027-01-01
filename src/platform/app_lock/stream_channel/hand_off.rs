//! The end of a later launch: sending its link or a focus request, and what came of it.

use std::io::ErrorKind;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::bounded::connect_by;
use super::{ACK_CLOSING, ACK_TAKEN, TAG_FOCUS, TAG_LINK};
use crate::platform::app_lock::{Attempt, CLOSE_WAIT_MS, Focus, HandOff, MAX_LINK};

/// What one connection came to.
enum Exchange {
    Taken,
    Closing,
    /// Connected, but the message or the answer did not get through, or the answer byte is unknown.
    Unanswered,
    /// No candidate connected, and each one a holder could bind at had no socket or no listener.
    NoListener,
    /// No candidate connected, and one failed for another reason, such as a timeout, or none
    /// could hold a socket.
    Failed,
}

/// Sends `frame` to the first candidate that accepts a connection. A failed connect moves on to
/// the next candidate. A path too long for a socket is skipped, and any other failure outweighs
/// an absent holder: a candidate that timed out must not read as nothing listening.
fn exchange(paths: &[PathBuf], frame: &[u8], deadline: Instant) -> Exchange {
    let mut connected = None;
    let mut absent = false;
    let mut unreached = false;
    for path in paths {
        match connect_by(path, deadline) {
            Ok(stream) => {
                connected = Some(stream);
                break;
            }
            Err(e) => match e.kind() {
                ErrorKind::NotFound | ErrorKind::ConnectionRefused => absent = true,
                // `connect_by` refuses a path `sun_path` cannot hold: no holder can bind there.
                ErrorKind::InvalidInput => {}
                _ => unreached = true,
            },
        }
    }
    let Some(mut stream) = connected else {
        return if absent && !unreached {
            Exchange::NoListener
        } else {
            Exchange::Failed
        };
    };
    let mut ack = [0u8; 1];
    let answered = stream
        .write_by(frame, deadline)
        .and_then(|()| stream.read_by(&mut ack, deadline));
    match (answered, ack[0]) {
        (Ok(()), ACK_TAKEN) => Exchange::Taken,
        (Ok(()), ACK_CLOSING) => Exchange::Closing,
        _ => Exchange::Unanswered,
    }
}

/// The later of `deadline` and `CLOSE_WAIT_MS` from now. The holder bounds each connection to
/// `CLOSE_WAIT_MS`, and a launch that spent its budget on events still gets its answer.
fn waiting_until(deadline: Instant) -> Instant {
    deadline.max(Instant::now() + Duration::from_millis(CLOSE_WAIT_MS))
}

/// Asks for the window with a deadline of its own: the link that got no answer may have used up
/// the one it had.
fn ask_focus(paths: &[PathBuf], deadline: Instant) -> Focus {
    match exchange(paths, &[TAG_FOCUS], waiting_until(deadline)) {
        Exchange::Taken => Focus::Asked,
        _ => Focus::NotAsked,
    }
}

/// Hands over the link, or a focus request when there is none. A link that was too long or got no
/// answer is followed by a focus request. Each message is a connection of its own, waiting until
/// the later of `deadline` and `CLOSE_WAIT_MS` from now.
pub(super) fn connect_and_send(paths: &[PathBuf], url: Option<&str>, deadline: Instant) -> Attempt {
    let deadline = waiting_until(deadline);
    let Some(url) = url else {
        return match exchange(paths, &[TAG_FOCUS], deadline) {
            Exchange::Taken => Attempt {
                link: HandOff::Landed,
                focus: Focus::Asked,
            },
            Exchange::Closing => Attempt::unasked(HandOff::Closing),
            Exchange::Unanswered => Attempt::unasked(HandOff::Unanswered),
            Exchange::NoListener => Attempt::unasked(HandOff::NoListener),
            Exchange::Failed => Attempt::unasked(HandOff::Failed),
        };
    };
    let len = match u16::try_from(url.len()) {
        Ok(len) if url.len() <= MAX_LINK => len.to_be_bytes(),
        _ => return too_long(paths, deadline),
    };
    let mut frame = vec![TAG_LINK, len[0], len[1]];
    frame.extend_from_slice(url.as_bytes());
    match exchange(paths, &frame, deadline) {
        Exchange::Taken => Attempt::unasked(HandOff::Landed),
        // No focus request either: it would be turned away the same way.
        Exchange::Closing => Attempt::unasked(HandOff::Closing),
        Exchange::NoListener => Attempt::unasked(HandOff::NoListener),
        Exchange::Failed => Attempt::unasked(HandOff::Failed),
        // No answer came for the link; the window should still be asked to come forward.
        Exchange::Unanswered => Attempt {
            link: HandOff::Unanswered,
            focus: ask_focus(paths, deadline),
        },
    }
}

fn too_long(paths: &[PathBuf], deadline: Instant) -> Attempt {
    Attempt {
        link: HandOff::TooLong,
        focus: ask_focus(paths, deadline),
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/platform/app_lock/stream_channel/hand_off.rs"]
mod tests;
