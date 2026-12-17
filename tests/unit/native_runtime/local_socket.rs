//! Tests for `src/native_runtime/local_socket.rs`, attached to it by `#[path]`. They write the lines
//! a plugin could write itself, past the host script.

use std::time::Duration;

use tokio::sync::mpsc::UnboundedReceiver;

use super::*;
use crate::native_runtime::Reach;
use crate::plugins::name::PluginName;

type Lines = UnboundedReceiver<String>;

fn host() -> (Arc<Host>, Lines) {
    Host::recording(PluginName::parse("Talks").unwrap(), Reach::Network)
}

/// The type and the data of the next line the process is sent.
async fn answer(lines: &mut Lines) -> (String, String) {
    let line = tokio::time::timeout(Duration::from_secs(10), lines.recv()).await;
    let line: Value = serde_json::from_str(&line.expect("an answer").unwrap()).unwrap();
    let text = |name: &str| line[name].as_str().unwrap().to_string();
    (text("type"), text("data"))
}

fn answers(kind: &str, data: &str) -> (String, String) {
    (format!("socket.{kind}"), data.to_string())
}

async fn open_one(host: &Arc<Host>, lines: &mut Lines, path: &str) -> (String, String) {
    handle(
        &json!({ "type": "socket.open", "stream": 1, "path": path }),
        host,
    );
    answer(lines).await
}

/// A path for a server of the test's own, in `dir` where paths are files.
#[cfg(unix)]
fn path_in(dir: &tempfile::TempDir) -> String {
    dir.path().join("server").to_str().unwrap().to_string()
}
#[cfg(windows)]
fn path_in(dir: &tempfile::TempDir) -> String {
    let unique = dir.path().file_name().unwrap().to_str().unwrap();
    format!(r"\\.\pipe\tidalunar-test-{unique}")
}

/// A server that takes connections at `path`, as any program of the user can.
#[cfg(unix)]
fn serve(path: &str) -> tokio::net::UnixListener {
    tokio::net::UnixListener::bind(path).unwrap()
}
#[cfg(windows)]
fn serve(path: &str) -> tokio::net::windows::named_pipe::NamedPipeServer {
    tokio::net::windows::named_pipe::ServerOptions::new()
        .create(path)
        .unwrap()
}

// The user granted the network, not the files. The app opens what it is asked with the rights of the
// user: a path that led it to a file would give the plugin that file.
#[tokio::test(flavor = "multi_thread")]
async fn any_server_is_opened_and_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = path_in(&dir);
    let _server = serve(&path);
    let file = dir.path().join("file.txt");
    std::fs::write(&file, "x").unwrap();
    let file = file.to_str().unwrap().to_string();
    #[cfg(unix)]
    let no_server = [file, dir.path().join("absent").display().to_string()];
    #[cfg(windows)]
    let no_server = [
        // The root of the pipes, left for the files.
        format!(r"\\.\pipe\..\{file}"),
        format!(r"\\?\pipe\..\{file}"),
        file,
        format!("{path}-absent"),
        // Stands for the pipe of any other machine.
        path.replacen(r"\\.\", r"\\localhost\", 1),
    ];

    let (host, mut lines) = host();
    for path in &no_server {
        let (kind, _) = open_one(&host, &mut lines, path).await;
        assert_eq!(kind, "socket.error", "{path}");
        // The number is free again once its task has ended.
        while host.live().has_sockets() {
            tokio::task::yield_now().await;
        }
    }
    let got = open_one(&host, &mut lines, &path).await;
    assert_eq!(got, answers("opened", ""));
}

// Told apart, a file and an absent path would show a plugin which files the user has.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_file_answers_as_an_absent_one_does() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file.txt");
    std::fs::write(&file, "x").unwrap();
    let (host, mut lines) = host();

    let got = open_one(&host, &mut lines, file.to_str().unwrap()).await;

    assert_eq!(got, answers("error", "ENOENT"));
}

/// A process connected to a server of the test's own.
async fn connected() -> (Arc<Host>, Lines, impl AsyncRead + Unpin) {
    let dir = tempfile::tempdir().unwrap();
    let path = path_in(&dir);
    let server = serve(&path);
    let (host, mut lines) = host();
    let got = open_one(&host, &mut lines, &path).await;
    assert_eq!(got, answers("opened", ""));
    #[cfg(unix)]
    let server = server.accept().await.unwrap().0;
    #[cfg(windows)]
    server.connect().await.unwrap();
    (host, lines, server)
}

// The app holds the connection, not the process: one left open after a plugin stops would still speak
// for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_sees_a_stopped_plugin_leave() {
    let (host, _lines, mut server) = connected().await;

    host.retire(crate::native_runtime::Retired::Left);

    let end = tokio::time::timeout(Duration::from_secs(10), server.read(&mut [0])).await;
    assert!(matches!(end, Ok(Ok(0) | Err(_))), "{end:?}");
}

// A write the server does not take never ends by itself. It would hold the connection of a plugin the
// user stopped.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_hangs_holds_no_stopped_plugin() {
    let (host, mut lines, _server) = connected().await;
    let write =
        json!({ "type": "socket.write", "stream": 1, "data": STANDARD.encode(vec![0; CHUNK]) });
    let stuck = async {
        loop {
            handle(&write, &host);
            let wrote = tokio::time::timeout(Duration::from_millis(300), lines.recv()).await;
            if wrote.is_err() {
                return;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(20), stuck)
        .await
        .expect("the server stops taking bytes");

    host.retire(crate::native_runtime::Retired::Left);

    // The connection holds the host while it lasts.
    let ended = tokio::time::timeout(Duration::from_secs(10), async {
        while Arc::strong_count(&host) > 1 {
            tokio::task::yield_now().await;
        }
    });
    assert!(ended.await.is_ok(), "the write still waits");
}
