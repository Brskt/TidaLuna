//! The pipes and socket files of this machine, for a plugin that was granted the network. The barrier
//! keeps its process from all of them. It asks in JSON lines, and the app opens the one it names.

use std::io;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, split};
use tokio::sync::{Notify, mpsc};

use super::host::Host;

/// The bytes one line carries, either way.
const CHUNK: usize = 64 * 1024;

/// What the process asks of one connection. Dropped when the process closes it or ends.
pub(super) struct Asks {
    read: Arc<Notify>,
    /// Holds one write. The host script waits for `socket.wrote` before it sends the next.
    writes: mpsc::Sender<Vec<u8>>,
}

struct Asked {
    read: Arc<Notify>,
    writes: mpsc::Receiver<Vec<u8>>,
}

/// Answers a `socket.*` line. The process numbers its connections; a number it forges is its own.
pub(super) fn handle(line: &Value, host: &Arc<Host>) {
    let Some(stream) = line["stream"].as_u64() else {
        return;
    };
    let kind = line["type"].as_str().unwrap_or_default();
    if kind == "socket.open" {
        open(stream, line["path"].as_str().unwrap_or_default(), host);
        return;
    }
    let mut live = host.live();
    let goes_on = live.socket(stream).is_some_and(|asks| match kind {
        "socket.read" => {
            asks.read.notify_one();
            true
        }
        "socket.write" => bytes_of(line).is_some_and(|bytes| asks.writes.try_send(bytes).is_ok()),
        _ => false,
    });
    if !goes_on {
        live.close_socket(stream);
    }
}

fn bytes_of(line: &Value) -> Option<Vec<u8>> {
    let data = line["data"].as_str()?;
    let bytes = STANDARD.decode(data).ok()?;
    (bytes.len() <= CHUNK).then_some(bytes)
}

fn say(host: &Host, stream: u64, kind: &str, data: &str) {
    host.send_raw(json!({ "type": kind, "stream": stream, "data": data }).to_string());
}

fn open(stream: u64, path: &str, host: &Arc<Host>) {
    let (writes, asked_writes) = mpsc::channel(1);
    let read = Arc::new(Notify::new());
    let asked = Asked {
        read: read.clone(),
        writes: asked_writes,
    };
    if !host.live().insert_socket(stream, Asks { read, writes }) {
        say(host, stream, "socket.error", "EBUSY");
        return;
    }
    let (path, host) = (path.to_string(), host.clone());
    tokio::spawn(async move {
        match connect(&path).await {
            Ok(server) => {
                say(&host, stream, "socket.opened", "");
                relay(server, asked, stream, &host).await;
                say(&host, stream, "socket.end", "");
            }
            Err(e) => say(&host, stream, "socket.error", code(&e)),
        }
        host.live().forget_socket(stream);
    });
}

/// The name Node gives the error, which a plugin tells an absent server by.
fn code(e: &io::Error) -> &'static str {
    match e.kind() {
        io::ErrorKind::NotFound => "ENOENT",
        io::ErrorKind::ConnectionRefused => "ECONNREFUSED",
        io::ErrorKind::PermissionDenied => "EACCES",
        _ => "ECONNRESET",
    }
}

#[cfg(windows)]
async fn connect(path: &str) -> io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use std::time::Duration;
    use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;

    const ROOT: &str = r"\\?\pipe\";
    let (root, name) = path
        .split_at_checked(ROOT.len())
        .ok_or(io::ErrorKind::NotFound)?;
    if !root.replacen('.', "?", 1).eq_ignore_ascii_case(ROOT) {
        return Err(io::ErrorKind::NotFound.into());
    }
    // Under this root Windows takes the name as it is. Under `\\.\` it would resolve a `..`, which
    // leads out of the pipes and to the files.
    let pipe = format!("{ROOT}{name}");
    let mut tries = 20;
    loop {
        match tokio::net::windows::named_pipe::ClientOptions::new().open(&pipe) {
            // A server makes the next instance once it has taken the last one.
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && tries > 0 => {
                tries -= 1;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            done => return done,
        }
    }
}

#[cfg(unix)]
async fn connect(path: &str) -> io::Result<tokio::net::UnixStream> {
    use std::os::unix::fs::FileTypeExt;

    tokio::net::UnixStream::connect(path).await.map_err(|e| {
        // A file answers as an absent one does: the network grant tells nothing of the user's files.
        let is_socket = std::fs::metadata(path).is_ok_and(|found| found.file_type().is_socket());
        if is_socket {
            e
        } else {
            io::ErrorKind::NotFound.into()
        }
    })
}

/// Carries bytes both ways until either side ends. Each way waits for the process, which a server
/// that writes faster than the plugin reads would otherwise flood.
async fn relay(server: impl AsyncRead + AsyncWrite, mut asked: Asked, stream: u64, host: &Host) {
    let (mut from, mut to) = split(server);
    let incoming = async {
        let mut buf = vec![0; CHUNK];
        loop {
            asked.read.notified().await;
            match from.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => say(host, stream, "socket.data", &STANDARD.encode(&buf[..n])),
            }
        }
    };
    let outgoing = async {
        while let Some(bytes) = asked.writes.recv().await {
            tokio::select! {
                biased;
                written = to.write_all(&bytes) => {
                    if written.is_err() {
                        return;
                    }
                }
                // A server that stopped reading would hold the write, and the host, for good.
                () = host.ended().cancelled() => return,
            }
            say(host, stream, "socket.wrote", "");
        }
    };
    tokio::select! {
        () = incoming => {}
        () = outgoing => {}
    }
}

#[cfg(test)]
#[path = "../../tests/unit/native_runtime/local_socket.rs"]
mod tests;
