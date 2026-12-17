//! One Bun process running native plugin modules, spoken to in JSON lines over stdin/stdout.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use tokio::io::{AsyncBufRead, AsyncRead, AsyncWriteExt, BufReader, BufWriter};
use tokio::process::Command;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::barrier::{self, Reach};
use super::ending::{Gone, Retired};
use super::find_binary;
use super::live::{Fate, Live, Rx, Waiting};
use super::local_socket;
use super::net_fetch::{self, Clients, RedirectMode};
use super::pulse::{Beat, Limits, Owed, Pulse};
use crate::plugins::name::PluginName;
use crate::plugins::outbound::MAX_MESSAGE_BYTES;
use crate::util::bounded_lines::{BoundedLines, Line};

/// Called once when the process ends without being asked to.
pub(crate) type OnGone = Arc<dyn Fn(Gone) + Send + Sync>;

/// Stderr kept for the report of a death. The plugin writes it: count and width are both bounded.
const TAIL_LINES: usize = 20;
const TAIL_WIDTH: usize = 200;

#[derive(Default)]
struct Tail(VecDeque<String>);

impl Tail {
    fn push(&mut self, line: &str) {
        if self.0.len() == TAIL_LINES {
            self.0.pop_front();
        }
        self.0
            .push_back(crate::util::truncate_str(line, TAIL_WIDTH).to_string());
    }

    fn lines(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }
}

pub(crate) struct Host {
    owner: PluginName,
    reach: Reach,
    live: Mutex<Live>,
    /// Cancelled when the process ends, with its fetches and any write a server has not taken.
    ended: CancellationToken,
    stdin_tx: mpsc::UnboundedSender<String>,
    next_id: AtomicU64,
    /// Asks the task holding the child to kill it. Taken by the first stop.
    kill: Mutex<Option<oneshot::Sender<()>>>,
    /// Built at the process's first fetch; its jar ends with the process.
    clients: OnceLock<Clients>,
    /// When the process was last heard from. A leaf lock: nothing is taken under it.
    pulse: Mutex<Pulse>,
    /// The plugin had a module loaded here: silence is checked even with nothing owed.
    armed: AtomicBool,
    /// Wakes the watcher when what is owed changes or the process ends.
    nudge: Notify,
    on_gone: OnGone,
}

impl Host {
    /// Bootstrap: Function() wrapper provides a proper CJS module scope
    /// (require/module/exports) that direct execution wouldn't have. A name declared at the top of a
    /// `-e` script is global to every plugin. The command reader is a parameter, out of their reach.
    pub(crate) const BOOTSTRAP: &str = r#"(function(){const b=[];const r=require("readline").createInterface({input:process.stdin});r.on("line",function h(l){if(l==="__END__"){r.removeListener("line",h);new Function("require","module","exports","__dirname","__filename","__rl",b.join("\n"))(require,{exports:{}},{},"/","[stdin]",r)}else b.push(l)})})()"#;

    /// `--no-orphans` has Bun end itself with the app on a crash or a kill. A rejection nobody handles
    /// only warns, as in Electron, which plugins are written for; by default it ends Bun. `parent` is
    /// the app's pid, which the host's macOS watchdog compares its parent against.
    fn spawn_args(parent: &str) -> [&str; 5] {
        [
            "--no-orphans",
            "--unhandled-rejections=warn",
            "-e",
            Self::BOOTSTRAP,
            parent,
        ]
    }

    fn new(
        owner: PluginName,
        reach: Reach,
        stdin_tx: mpsc::UnboundedSender<String>,
        kill: Option<oneshot::Sender<()>>,
        on_gone: OnGone,
    ) -> Self {
        Self {
            owner,
            reach,
            live: Mutex::new(Live::open()),
            ended: CancellationToken::new(),
            stdin_tx,
            next_id: AtomicU64::new(1),
            kill: Mutex::new(kill),
            clients: OnceLock::new(),
            pulse: Mutex::new(Pulse::new(Instant::now())),
            armed: AtomicBool::new(false),
            nudge: Notify::new(),
            on_gone,
        }
    }

    /// `host_script` is the native-host sandbox script, read from the front folder at launch
    /// (`<front>/native-host.cjs`). Bun gets it over stdin, never from a path of its own.
    pub(crate) fn spawn(
        rt: &tokio::runtime::Handle,
        host_script: &'static str,
        owner: PluginName,
        reach: Reach,
        data_dir: &Path,
        on_gone: OnGone,
    ) -> anyhow::Result<Arc<Self>> {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));

        // No PATH fallback (fail closed).
        let bun_path = find_binary(&exe_dir, if cfg!(windows) { "bun.exe" } else { "bun" })
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Bun binary not found beside the app. Native plugin modules require the bundled Bun."
                )
            })?;
        Self::spawn_with(
            rt,
            &bun_path,
            host_script,
            owner,
            (reach, data_dir),
            Limits::DEFAULT,
            on_gone,
        )
    }

    fn set_up(cmd: &mut Command) {
        cmd.args(Self::spawn_args(&std::process::id().to_string()))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);

        // Hygiene: strip inherited env, only pass safe vars (matches upstream TidaLuna).
        // Not a boundary; the barrier holds what the process may reach.
        cmd.env_clear();
        for key in [
            // Upstream TidaLuna whitelist (temp/home/path)
            "TMPDIR",
            "TMP",
            "TEMP",
            "HOME",
            "USERPROFILE",
            "PATH",
            "APPDATA",
            // An AppContainer does not start without it. Bun gets the container's own folder there.
            "LOCALAPPDATA",
            // Deliberately absent: XDG_RUNTIME_DIR. Anything forwarded here is readable
            // by every plugin through globalThis.Bun.env, which cannot be neutered: the value
            // travels in the register command instead (see `do_register`).
            // Windows system vars (required for DLL loading, crypto, etc.)
            "SystemRoot",
            "WINDIR",
            "SYSTEMDRIVE",
            "COMSPEC",
            "PATHEXT",
            "PROGRAMDATA",
        ] {
            if let Ok(val) = std::env::var(key) {
                cmd.env(key, val);
            }
        }

        #[cfg(target_os = "windows")]
        {
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
    }

    /// Runs on a worker thread of the runtime. On Linux, `--no-orphans` ends Bun with the thread
    /// that spawned it. One from `spawn_blocking` or `block_in_place` retires when idle and would
    /// take a running plugin with it.
    pub(crate) fn spawn_with(
        rt: &tokio::runtime::Handle,
        bun_path: &Path,
        host_script: &'static str,
        owner: PluginName,
        (reach, data_dir): (Reach, &Path),
        limits: Limits,
        on_gone: OnGone,
    ) -> anyhow::Result<Arc<Self>> {
        crate::vprintln!("[BUN]    Spawning: {}", bun_path.display());

        // Bun runs the `preload` of a `bunfig.toml` and loads the `.env` of the folder it starts in,
        // before the host script. Only an administrator writes to this one.
        let start_dir = if cfg!(windows) {
            std::env::var_os("SystemRoot")
                .ok_or_else(|| anyhow::anyhow!("SystemRoot is not set"))?
        } else {
            "/".into()
        };
        let mut child = barrier::spawn_alone(bun_path, reach, data_dir, |cmd| {
            cmd.current_dir(start_dir);
            Self::set_up(cmd);
        })
        .map_err(|e| anyhow::anyhow!("Failed to spawn Bun behind its barrier: {e}"))?;

        let stdout = child.stdout.take().expect("stdout captured");
        let stderr = child.stderr.take().expect("stderr captured");
        let stdin = child.stdin.take().expect("stdin captured");

        let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<String>();
        let (kill_tx, kill_rx) = oneshot::channel::<()>();
        let host = Arc::new(Self::new(owner, reach, stdin_tx, Some(kill_tx), on_gone));

        let tail = rt.spawn(relay_stderr(stderr, host.owner.clone()));

        // The child lives in a task that only waits on it: dropped with the runtime at exit, the
        // task drops the child, which kill_on_drop kills. A blocking call here would outlive the
        // shutdown timeout.
        let ended = host.clone();
        rt.spawn(async move {
            let status = tokio::select! {
                status = child.wait() => status,
                Ok(()) = kill_rx => {
                    let _ = child.start_kill();
                    child.wait().await
                }
            };
            // The last lines before a crash are the ones worth reporting: wait for all of them.
            let tail = tail.await.unwrap_or_default();
            ended.report_end(status, &tail);
        });

        rt.spawn(watch(host.clone(), limits));

        rt.spawn(async move {
            let mut writer = BufWriter::new(stdin);

            if writer.write_all(host_script.as_bytes()).await.is_err()
                || writer.write_all(b"\n__END__\n").await.is_err()
                || writer.flush().await.is_err()
            {
                return;
            }

            while let Some(line) = stdin_rx.recv().await {
                if writer.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if writer.write_all(b"\n").await.is_err() {
                    break;
                }
                let _ = writer.flush().await;
            }
        });

        rt.spawn(read_replies(
            BufReader::new(stdout),
            host.clone(),
            MAX_MESSAGE_BYTES,
        ));

        Ok(host)
    }

    /// A line past the bound fails the call or the fetch it was for, named by its first bytes; one
    /// naming neither is dropped. The ids are this plugin's own: a forged one fails its own call.
    fn refuse_line(&self, seen: usize, head: &[u8], max: usize) {
        crate::verr!(
            "[NATIVE] The Bun process of '{}' wrote a {seen}-byte line, limit {max}",
            self.owner.as_str()
        );
        match whose(head) {
            Oversized::Reply(id) => {
                if let Some(waiting) = self.live().take_pending(&id) {
                    let _ = waiting.tx.send(Err(format!(
                        "the native module's answer exceeds {max} bytes"
                    )));
                }
            }
            Oversized::Fetch(req_id) => self.send_raw(net_fetch::build_error_result(
                &req_id.into(),
                &format!("the request exceeds {max} bytes"),
            )),
            Oversized::Unknown => {}
        }
    }

    pub(super) fn live(&self) -> MutexGuard<'_, Live> {
        self.live.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn pulse(&self) -> MutexGuard<'_, Pulse> {
        self.pulse.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Closes the books, fails every waiter and cancels what runs for the process, outside the lock.
    /// False when already closed: the first end stands.
    fn close(&self, fate: Fate) -> bool {
        let Some(waiting) = self.live().close(fate) else {
            return false;
        };
        for waiting in waiting {
            let _ = waiting.tx.send(Err("native process stopped".to_string()));
        }
        self.ended.cancel();
        self.nudge.notify_one();
        true
    }

    fn kill(&self) {
        let kill = self.kill.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(kill) = kill {
            let _ = kill.send(());
        }
    }

    fn owed(&self) -> Owed {
        if self.live().owes_replies() {
            Owed::Waiting
        } else if self.armed.load(Ordering::Relaxed) {
            Owed::Armed
        } else {
            Owed::Nothing
        }
    }

    /// A command that evaluates nothing. Never awaited: any answer only proves the loop ran.
    fn probe(&self) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed).to_string();
        self.send_raw(serde_json::json!({ "type": "scan", "code": "", "id": id }).to_string());
    }

    pub(super) fn owner(&self) -> &PluginName {
        &self.owner
    }

    pub(crate) fn reach(&self) -> Reach {
        self.reach
    }

    pub(super) fn ended(&self) -> &CancellationToken {
        &self.ended
    }

    pub(super) fn client(&self, redirect: RedirectMode) -> reqwest::Client {
        self.clients.get_or_init(Clients::new).for_mode(redirect)
    }

    /// Sends a line to the process without waiting for an answer.
    pub(super) fn send_raw(&self, line: String) {
        let _ = self.stdin_tx.send(line);
    }

    pub(crate) fn is_live(&self) -> bool {
        !self.live().is_closed()
    }

    /// The plugin has a module loaded here: from now on its silence is checked even when nothing
    /// is owed. Never disarmed; the process stops when its plugin holds no module.
    pub(crate) fn arm(&self) {
        self.armed.store(true, Ordering::Relaxed);
        self.nudge.notify_one();
    }

    /// Ends the process on request. Calls nothing back, unlike a death.
    pub(crate) fn retire(&self, why: Retired) {
        if !self.close(Fate::Retired(why)) {
            return;
        }
        crate::vprintln!(
            "[NATIVE] Stopping the Bun process of '{}' ({why:?})",
            self.owner.as_str()
        );
        self.kill();
    }

    /// Ends the process on its death or freeze. Only the first end calls back, once every lock of
    /// this host is released: the callback takes the lock of the module ledger (`NATIVE_MODULES`).
    fn die(&self, why: Gone) {
        if !self.close(Fate::Gone(why)) {
            return;
        }
        self.kill();
        (self.on_gone)(why);
    }

    /// One line for an end nobody asked for, at the default log level too: without it a plugin
    /// that died leaves no cause anyone can read.
    fn report_end(&self, status: std::io::Result<std::process::ExitStatus>, tail: &Tail) {
        let how = match self.live().fate() {
            Some(Fate::Retired(_)) => return,
            Some(Fate::Gone(Gone::Frozen)) => "was killed after it stopped answering",
            Some(Fate::Gone(Gone::Exited)) | None => "ended",
        };
        let status = match status {
            Ok(status) => status.to_string(),
            Err(e) => format!("status unknown: {e}"),
        };
        let said = tail.lines().collect::<Vec<_>>().join(" | ");
        crate::verr!(
            "[NATIVE] The Bun process of '{}' {how} ({status}); last stderr: {}",
            self.owner.as_str(),
            if said.is_empty() {
                "none"
            } else {
                said.as_str()
            }
        );
    }

    /// A host with no process behind it, for the table's tests.
    #[cfg(test)]
    pub(crate) fn detached(owner: PluginName, on_gone: OnGone) -> Arc<Self> {
        let (stdin_tx, _) = mpsc::unbounded_channel();
        Arc::new(Self::new(owner, Reach::Nothing, stdin_tx, None, on_gone))
    }

    /// A host with no process behind it, and the lines it is sent.
    #[cfg(test)]
    pub(crate) fn recording(
        owner: PluginName,
        reach: Reach,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<String>) {
        let (stdin_tx, lines) = mpsc::unbounded_channel();
        let host = Self::new(owner, reach, stdin_tx, None, Arc::new(|_| {}));
        (Arc::new(host), lines)
    }

    /// Synchronous (safe under a lock): the caller awaits the returned receiver outside it.
    /// `cmd` must carry no `"id"`: one is assigned and injected before sending.
    pub(crate) fn send(&self, mut cmd: serde_json::Value) -> Result<Rx, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed).to_string();
        cmd["id"] = serde_json::Value::String(id.clone());

        let line =
            serde_json::to_string(&cmd).map_err(|e| format!("failed to serialize command: {e}"))?;
        let (tx, rx) = oneshot::channel();
        if self
            .live()
            .insert_pending(id.clone(), Waiting { tx })
            .is_err()
        {
            return Err("the native process is stopped".to_string());
        }
        self.nudge.notify_one();
        if self.stdin_tx.send(line).is_err() {
            self.live().take_pending(&id);
            return Err("Bun stdin channel closed".to_string());
        }

        Ok(rx)
    }
}

/// Reads the process's answers and requests until its stdout ends, then declares the death: every
/// line it wrote before was read, its last answer included. A read error counts as that end.
async fn read_replies<R: AsyncBufRead + Unpin>(stdout: R, host: Arc<Host>, max: usize) {
    let mut lines = BoundedLines::new(stdout, max);
    loop {
        let line = match lines.next().await {
            Ok(Line::Whole(line)) => line,
            Ok(Line::Over { seen, head }) => {
                // Read to its end, the line shows the loop ran, as a line that parses does.
                host.pulse().heard(Instant::now());
                host.refuse_line(seen, &head, max);
                continue;
            }
            Ok(Line::End) | Err(_) => break,
        };
        let parsed: serde_json::Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => {
                crate::vprintln!(
                    "[BUN]    Invalid JSON from stdout: {}",
                    crate::util::truncate_str(&line, 200)
                );
                continue;
            }
        };
        host.pulse().heard(Instant::now());

        let kind = parsed.get("type").and_then(|t| t.as_str());
        // The app serves these with the rights of the user. One gate for all of them: a process its
        // barrier keeps from the network would reach it through the app.
        if host.reach() != Reach::Network
            && kind.is_some_and(|kind| kind.starts_with("net.") || kind.starts_with("socket."))
        {
            crate::vprintln!(
                "[NATIVE] The Bun process of '{}' asked the app for the network it was not granted",
                host.owner().as_str()
            );
            continue;
        }

        // Child-initiated egress request: dispatch off the read loop; the
        // HTTP round-trip never blocks other responses.
        match kind {
            Some("net.fetch") => {
                net_fetch::dispatch(parsed, host.clone());
                continue;
            }
            // The child aborted (AbortSignal): cancel the in-flight fetch.
            Some("net.fetch.cancel") => {
                net_fetch::cancel(&parsed, &host);
                continue;
            }
            Some(kind) if kind.starts_with("socket.") => {
                local_socket::handle(&parsed, &host);
                continue;
            }
            _ => {}
        }

        let id = parsed
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if id.is_empty() {
            continue;
        }

        let result = if let Some(err) = parsed.get("error") {
            Err(err.as_str().unwrap_or("unknown error").to_string())
        } else {
            Ok(parsed)
        };

        if let Some(waiting) = host.live().take_pending(&id) {
            let _ = waiting.tx.send(result);
        }
    }
    host.die(Gone::Exited);
}

/// What a line past the bound was, told by its first bytes.
enum Oversized {
    /// The answer to the command of this id.
    Reply(String),
    /// A fetch the process asked for, by its request id.
    Fetch(u64),
    Unknown,
}

/// Identifies a line from its first bytes: the host script writes an answer's id first, and a
/// fetch's type then its request id.
fn whose(head: &[u8]) -> Oversized {
    fn digits(rest: &[u8]) -> Option<(&str, u8)> {
        let len = rest.iter().take_while(|b| b.is_ascii_digit()).count();
        let after = *rest.get(len)?;
        let digits = std::str::from_utf8(&rest[..len]).ok()?;
        (len > 0).then_some((digits, after))
    }
    if let Some((id, b'"')) = head.strip_prefix(br#"{"id":""#).and_then(digits) {
        return Oversized::Reply(id.to_string());
    }
    let fetch = head.strip_prefix(br#"{"type":"net.fetch","reqId":"#);
    if let Some((req_id, b',' | b'}')) = fetch.and_then(digits)
        && let Ok(req_id) = req_id.parse()
    {
        return Oversized::Fetch(req_id);
    }
    Oversized::Unknown
}

/// Relays the process's stderr to the log under its owner's name, and keeps the last lines. A line
/// longer than the log accepts is cut to its head.
async fn relay_stderr<R: AsyncRead + Unpin>(stderr: R, owner: PluginName) -> Tail {
    let mut tail = Tail::default();
    let mut lines = BoundedLines::new(BufReader::new(stderr), crate::logging::LINE_MAX);
    loop {
        let line = match lines.next().await {
            Ok(Line::Whole(line)) => line,
            Ok(Line::Over { seen, head }) => format!(
                "{} ...(line of {seen} bytes cut)",
                crate::util::truncate_str(&String::from_utf8_lossy(&head), TAIL_WIDTH)
            ),
            Ok(Line::End) | Err(_) => break,
        };
        crate::vprintln!("[BUN:{}] {line}", owner.as_str());
        tail.push(&line);
    }
    tail
}

/// Probes the process after a silence and kills it when a probe goes unanswered. Sleeps until the
/// next moment a verdict can change, or until woken: nothing runs while nothing is owed.
async fn watch(host: Arc<Host>, limits: Limits) {
    while host.is_live() {
        let owed = host.owed();
        let look = host.pulse().next_look(Instant::now(), owed, &limits);
        let due = async {
            match look {
                Some(wait) => tokio::time::sleep(wait).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = host.nudge.notified() => continue,
            _ = due => {}
        }
        let now = Instant::now();
        let owed = host.owed();
        let beat = host.pulse().judge(now, owed, &limits);
        match beat {
            Beat::Quiet => {}
            Beat::Probe => {
                host.pulse().probed(now);
                host.probe();
            }
            Beat::Frozen => host.die(Gone::Frozen),
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/native_runtime/host.rs"]
mod tests;
