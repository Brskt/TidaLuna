//! Tests for `src/native_runtime/host.rs`, attached to it by `#[path]`. They drive a real Bun
//! over the real bootstrap; only the host script is a stand-in.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::json;
use tokio::sync::mpsc;

use super::*;

const DIES_ON_FIRST_LINE: &str = r#"globalThis.__rl.on("line", () => process.exit(3));"#;

/// Answers probes until its first call, which never returns: the loop is gone.
const FREEZES_ON_CALL: &str = r#"globalThis.__rl.on("line", (l) => {
    const c = JSON.parse(l);
    if (c.type === "scan") console.log(JSON.stringify({ id: c.id, ok: true }));
    else for (;;) {}
});"#;

fn bun() -> PathBuf {
    super::super::tests::bun_path(&PathBuf::from(env!("CARGO_MANIFEST_DIR")))
}

fn owner(raw: &str) -> PluginName {
    PluginName::parse(raw).unwrap()
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn call() -> serde_json::Value {
    json!({ "type": "call", "name": "m", "fn": "f", "args": [] })
}

/// An exit callback that reports each cause it is called with.
fn recorder() -> (OnGone, mpsc::UnboundedReceiver<Gone>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (
        Arc::new(move |why| {
            let _ = tx.send(why);
        }),
        rx,
    )
}

fn spawn(script: &'static str, name: &str, limits: Limits, on_gone: OnGone) -> Arc<Host> {
    Host::spawn_with(
        &tokio::runtime::Handle::current(),
        &bun(),
        script,
        owner(name),
        Reach::Network,
        limits,
        on_gone,
    )
    .expect("bun spawns")
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_sent_after_the_process_ended_is_refused_at_once() {
    let (on_gone, _gone) = recorder();
    let host = spawn(DIES_ON_FIRST_LINE, "Dies", Limits::DEFAULT, on_gone);

    let rx = host.send(json!({ "type": "scan", "code": "" })).unwrap();
    let got = tokio::time::timeout(Duration::from_secs(5), rx)
        .await
        .expect("the waiter is failed when the process ends");
    assert!(matches!(got, Ok(Err(_))), "{got:?}");

    assert!(
        host.send(json!({ "type": "scan", "code": "" })).is_err(),
        "a command after the death must fail, not hang"
    );
}

// A plugin whose loop never returns would hold its callers forever.
#[tokio::test(flavor = "multi_thread")]
async fn a_frozen_host_is_killed_and_its_waiters_fail() {
    let (on_gone, mut gone) = recorder();
    let limits = Limits {
        probe_after: ms(50),
        silent_for: ms(300),
        beat: Duration::from_secs(1),
    };
    let host = spawn(FREEZES_ON_CALL, "Frozen", limits, on_gone);

    let rx = host.send(call()).unwrap();
    let got = tokio::time::timeout(Duration::from_secs(5), rx)
        .await
        .expect("a frozen host's waiter is failed");
    assert!(matches!(got, Ok(Err(_))), "{got:?}");

    let first = tokio::time::timeout(Duration::from_secs(5), gone.recv()).await;
    assert_eq!(first, Ok(Some(Gone::Frozen)));
    assert!(
        host.kill.lock().unwrap().is_none(),
        "the frozen process was not told to die"
    );
}

// The end of the output and the pulse can both see one death: the registry must hear it once.
#[test]
fn die_runs_the_exit_callback_once() {
    let (on_gone, mut gone) = recorder();
    let host = Host::detached(owner("Twice"), on_gone);

    host.die(Gone::Exited);
    host.die(Gone::Frozen);

    assert_eq!(gone.try_recv(), Ok(Gone::Exited));
    assert!(gone.try_recv().is_err(), "a second death was reported");
}

// A plugin picks the size of what it writes: a line past the bound is not parsed and fails only the
// call or the fetch it was for, and reading goes on with the next line.
#[tokio::test]
async fn a_line_past_the_bound_fails_only_what_it_was_for() {
    let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel();
    let (on_gone, _gone) = recorder();
    let host = Arc::new(Host::new(
        owner("Big"),
        Reach::Nothing,
        stdin_tx,
        None,
        on_gone,
    ));
    let waiter = |id: &str| {
        let (tx, rx) = tokio::sync::oneshot::channel();
        host.live()
            .insert_pending(id.to_string(), Waiting { tx })
            .expect("an open host");
        rx
    };
    let (big, next) = (waiter("7"), waiter("8"));
    let long = "x".repeat(64);
    let stdout = format!(
        "{{\"id\":\"7\",\"ok\":true,\"result\":\"{long}\"}}\n\
         {{\"type\":\"net.fetch\",\"reqId\":5,\"url\":\"{long}\"}}\n\
         {long}\n\
         {{\"id\":\"8\",\"ok\":true,\"result\":1}}\n"
    );

    read_replies(stdout.as_bytes(), host.clone(), 48).await;

    let big = big.await.expect("answered");
    assert!(
        big.as_ref().is_err_and(|e| e.contains("exceeds 48 bytes")),
        "{big:?}"
    );
    let next = next.await.expect("answered").expect("a whole line");
    assert_eq!(next["result"], 1);
    let refused: serde_json::Value =
        serde_json::from_str(&stdin_rx.try_recv().expect("the fetch is answered")).unwrap();
    assert_eq!(refused["reqId"], 5);
    assert_eq!(refused["ok"], false);
}

// The app acts with the rights of the user. A plugin that was not granted the network, and that its
// barrier keeps from it, would reach any server by asking.
#[tokio::test(flavor = "multi_thread")]
async fn a_process_without_the_network_is_served_none_of_it() {
    // Takes connections and answers none of them: a fetch that is served stays.
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    for (reach, served) in [(Reach::Nothing, false), (Reach::Network, true)] {
        let (host, mut lines) = Host::recording(owner("Asks"), reach);
        let (tx, read) = oneshot::channel();
        host.live()
            .insert_pending("1".to_string(), Waiting { tx })
            .unwrap();
        let asks = format!(
            "{}\n{}\n{}\n",
            json!({ "type": "net.fetch", "reqId": 1, "url": url }),
            json!({ "type": "socket.open", "stream": 1, "path": "nowhere" }),
            json!({ "id": "1" }),
        );
        let (mut stdout, app) = tokio::io::duplex(asks.len());
        tokio::spawn(read_replies(BufReader::new(app), host.clone(), 1 << 10));
        stdout.write_all(asks.as_bytes()).await.unwrap();
        let _ = read.await.expect("the lines are read");

        assert_eq!(host.live().has_fetches(), served, "{reach:?}");
        // A connection is either still open or was answered.
        let talks = host.live().has_sockets() || lines.try_recv().is_ok();
        assert_eq!(talks, served, "{reach:?}");
    }
}

// The plugin writes stderr: what is kept of it for the death report must stay bounded.
#[test]
fn the_stderr_tail_keeps_only_the_last_lines_and_trims_each() {
    let mut tail = Tail::default();
    let long = "x".repeat(10_000);
    for i in 0..TAIL_LINES + 3 {
        if i == TAIL_LINES + 1 {
            tail.push(&long);
        } else {
            tail.push(&format!("line {i}"));
        }
    }
    let kept: Vec<&str> = tail.lines().collect();
    assert_eq!(kept.len(), TAIL_LINES);
    assert_eq!(kept[0], "line 3", "the oldest lines go first");
    assert_eq!(kept[TAIL_LINES - 2].len(), TAIL_WIDTH);
    assert_eq!(kept[TAIL_LINES - 1], format!("line {}", TAIL_LINES + 2));
}
