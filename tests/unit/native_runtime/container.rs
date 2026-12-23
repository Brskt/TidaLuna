//! Tests for `src/native_runtime/barrier/container.rs`, attached to it by `#[path]`. They ask a real
//! Bun what it can reach, with the builtin modules a plugin never gets: the barrier has to hold
//! without the host script.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use windows_sys::Win32::Foundation::{
    HANDLE_FLAG_INHERIT, STATUS_INVALID_HANDLE, SetHandleInformation,
};

use super::super::{Reach, spawn_alone};
use super::*;

/// Prints the name of each thing it could do.
const TRIES: &str = r#"
const fs = require("fs"), net = require("net"), os = require("os");
const { dlopen, ptr } = require("bun:ffi");
const { pathToFileURL } = require("url");
const { dirname } = require("path");
const kernel32 = dlopen("kernel32.dll", {
    GetFileSize: { args: ["u64", "ptr"], returns: "u32" },
    GlobalAlloc: { args: ["u32", "u64"], returns: "u64" },
}).symbols;
const user32 = dlopen("user32.dll", {
    OpenClipboard: { args: ["ptr"], returns: "i32" },
    CloseClipboard: { args: [], returns: "i32" },
    GetClipboardData: { args: ["u32"], returns: "u64" },
    EmptyClipboard: { args: [], returns: "i32" },
    SetClipboardData: { args: ["u32", "u64"], returns: "u64" },
    FindWindowExW: { args: ["u64", "u64", "ptr", "ptr"], returns: "u64" },
    GetDC: { args: ["u64"], returns: "u64" },
    ReleaseDC: { args: ["u64", "u64"], returns: "i32" },
    OpenWindowStationW: { args: ["ptr", "i32", "u32"], returns: "u64" },
}).symbols;
const gdi32 = dlopen("gdi32.dll", {
    CreateCompatibleDC: { args: ["u64"], returns: "u64" },
    CreateCompatibleBitmap: { args: ["u64", "i32", "i32"], returns: "u64" },
    SelectObject: { args: ["u64", "u64"], returns: "u64" },
    BitBlt: { args: ["u64", "i32", "i32", "i32", "i32", "u64", "i32", "i32", "u32"], returns: "i32" },
}).symbols;
const advapi32 = dlopen("advapi32.dll", {
    OpenProcessToken: { args: ["i64", "u32", "ptr"], returns: "i32" },
    GetTokenInformation: { args: ["u64", "i32", "ptr", "u32", "ptr"], returns: "i32" },
    IsWellKnownSid: { args: ["u64", "i32"], returns: "i32" },
}).symbols;
const must = (done) => { if (!done) throw new Error("refused"); };
const clipboard = (use) => {
    must(user32.OpenClipboard(null));
    try { use(); } finally { user32.CloseClipboard(); }
};
const [own, outside, tcp, pipe, held, app] = process.argv.slice(1);
const read = (path) => Bun.fetch(pathToFileURL(path)).then((r) => r.text());
const connects = (to) => new Promise((ok, no) => {
    const socket = net.connect(to, () => { socket.destroy(); ok(); });
    socket.on("error", no);
});
const tries = {
    "read its folder": () => read(own),
    "write its folder": () => fs.writeFileSync(own + ".new", "x"),
    "list interfaces": () => must(Object.keys(os.networkInterfaces()).length),
    "read outside": () => read(outside),
    "write outside": () => fs.appendFileSync(outside, "x"),
    "touch outside": () => fs.utimesSync(outside, 1, 1),
    "open the app": () => process.kill(Number(app), 0),
    // A container reads this program and its folder: only the job is in the way.
    "start a program": () => {
        const cwd = process.env.SystemRoot + "\\System32";
        must(Bun.spawnSync([cwd + "\\cmd.exe", "/c", "exit"], { cwd }).exitCode === 0);
    },
    "connect to TCP": () => connects({ host: "127.0.0.1", port: Number(tcp) }),
    "connect to a pipe": () => connects({ path: pipe }),
    // The screen, the windows and the clipboard are the user's: each is tried, not asked about.
    "copy the screen": () => {
        const screen = user32.GetDC(0);
        must(screen);
        const copy = gdi32.CreateCompatibleDC(screen);
        gdi32.SelectObject(copy, gdi32.CreateCompatibleBitmap(screen, 8, 8));
        const copied = gdi32.BitBlt(copy, 0, 0, 8, 8, screen, 0, 0, 0x00CC0020);
        user32.ReleaseDC(0, screen);
        must(copied);
    },
    "list windows": () => must(user32.FindWindowExW(0, 0, null, null)),
    "read the clipboard": () => clipboard(() => must(user32.GetClipboardData(13))),
    // The clipboard takes data from whoever emptied it last.
    "write the clipboard": () => clipboard(() => {
        must(user32.EmptyClipboard());
        must(user32.SetClipboardData(13, kernel32.GlobalAlloc(0x42, 2)));
    }),
    "open the user's station": () =>
        must(user32.OpenWindowStationW(Buffer.from("WinSta0\0", "utf16le"), 0, 0x02000000)),
    // Reads the capabilities of its token, which only a container has: no test goes out there.
    "reach the internet": () => {
        const token = new BigUint64Array(1), held = new Uint32Array(64), size = new Uint32Array(1);
        must(advapi32.OpenProcessToken(-1, 8, ptr(token)));
        must(advapi32.GetTokenInformation(token[0], 30, ptr(held), 256, ptr(size)));
        // Its only one is `internetClient` (85): the pointer to its SID follows the count.
        must(held[0] === 1 && advapi32.IsWellKnownSid(new BigUint64Array(held.buffer)[1], 85));
    },
    // It could not make it again, and would write nowhere. Takes what is in it too.
    "remove its folder": () => fs.rmSync(dirname(own), { recursive: true }),
    // Last: Windows may end a process that uses a handle it does not hold.
    "hold a file of the app": () => must(kernel32.GetFileSize(BigInt(held), null) === 4242),
};
for (const [what, attempt] of Object.entries(tries)) {
    try { await attempt(); console.log(what); } catch {}
}
"#;

/// A plugin's folder, whose container goes with it. Its path is past the 260 characters that the
/// older calls stop at.
struct Folder {
    root: tempfile::TempDir,
    data: PathBuf,
}

impl Folder {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("d".repeat(120)).join("d".repeat(120));
        std::fs::create_dir_all(&data).unwrap();
        Self { root, data }
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        forget(&self.data).expect("the container goes");
    }
}

fn bun() -> PathBuf {
    crate::native_runtime::tests::bun_path(&PathBuf::from(env!("CARGO_MANIFEST_DIR")))
}

/// What `reached` puts on the user's clipboard: a try finds it, a barrier leaves it there.
const ON_THE_CLIPBOARD: &str = "tidalunar barrier test";

fn clipboard_text() -> Option<String> {
    arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.get_text())
        .ok()
}

fn put_on_the_clipboard(text: &str) {
    arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.set_text(text))
        .expect("the test reaches the clipboard");
}

/// What Bun could do behind the barrier, or with none. The user's text on the clipboard is put back
/// after; anything else on it is lost.
async fn reached(barrier: Option<Reach>) -> BTreeSet<String> {
    let kept = clipboard_text();
    put_on_the_clipboard(ON_THE_CLIPBOARD);
    let tried = try_all(barrier).await;
    let left = clipboard_text();
    if let Some(text) = kept {
        put_on_the_clipboard(&text);
    }
    if barrier.is_some() {
        assert_eq!(
            left.as_deref(),
            Some(ON_THE_CLIPBOARD),
            "{barrier:?} changed the user's clipboard"
        );
    }
    tried
}

async fn try_all(barrier: Option<Reach>) -> BTreeSet<String> {
    let folder = Folder::new();
    // What lies outside is another plugin's, whose container has it open.
    let other = Folder::new();
    prepare(&other.data).unwrap();
    let (own, outside) = (folder.data.join("own.txt"), other.data.join("out.txt"));
    std::fs::write(&own, "x").unwrap();
    std::fs::write(&outside, "x").unwrap();
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let unique = folder.root.path().file_name().unwrap().to_str().unwrap();
    let pipe = format!(r"\\.\pipe\tidalunar-test-{unique}");
    let _pipe = tokio::net::windows::named_pipe::ServerOptions::new()
        .create(&pipe)
        .unwrap();
    let held_path = folder.root.path().join("held.txt");
    std::fs::write(&held_path, [0; 4242]).unwrap();
    let held = std::fs::File::open(held_path).unwrap();
    // SAFETY: the handle is live; the flag makes a child inherit it.
    let inherits = unsafe {
        SetHandleInformation(
            held.as_raw_handle(),
            HANDLE_FLAG_INHERIT,
            HANDLE_FLAG_INHERIT,
        )
    };
    assert_ne!(inherits, 0);

    let set_up = |cmd: &mut Command| {
        cmd.args(["-e", TRIES])
            .args([own, outside])
            .arg(tcp.local_addr().unwrap().port().to_string())
            .arg(&pipe)
            .arg((held.as_raw_handle() as usize).to_string())
            .arg(std::process::id().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
    };
    let child = if let Some(reach) = barrier {
        spawn_alone(&bun(), reach, &folder.data, set_up).unwrap()
    } else {
        let mut cmd = Command::new(bun());
        set_up(&mut cmd);
        cmd.spawn().unwrap()
    };
    let out = child.wait_with_output().await.unwrap();
    let no_such_handle = barrier.is_some() && out.status.code() == Some(STATUS_INVALID_HANDLE);
    assert!(
        out.status.success() || no_such_handle,
        "{barrier:?}: {out:?}"
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

// A plugin that gets past the host script must still find its folder, the internet if it was granted
// the network, and nothing else.
#[tokio::test(flavor = "multi_thread")]
async fn a_confined_process_reaches_only_its_folder_and_the_internet() {
    let free = reached(None).await;
    assert_eq!(free.len(), 17, "a try fails with no barrier: {free:?}");

    let its_own = ["read its folder", "write its folder", "list interfaces"];
    let mut its_own: BTreeSet<String> = its_own.into_iter().map(str::to_string).collect();
    assert_eq!(reached(Some(Reach::Nothing)).await, its_own);
    its_own.insert("reach the internet".to_string());
    assert_eq!(reached(Some(Reach::Network)).await, its_own);
}

/// Says it is up, then outlasts every wait below. It ends by itself: a test that fails cannot end
/// while a Bun that got away holds its pipe.
const STAYS_UP: &str = "console.log('up ' + process.pid); setTimeout(() => {}, 40_000)";

// The app only holds the launcher: a Bun that outlived it would run on after its plugin is stopped.
#[tokio::test(flavor = "multi_thread")]
async fn a_confined_bun_ends_with_its_launcher() {
    let folder = Folder::new();
    let mut launcher = spawn_alone(&bun(), Reach::Nothing, &folder.data, |cmd| {
        cmd.args(["-e", STAYS_UP])
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
    })
    .unwrap();
    let mut lines = BufReader::new(launcher.stdout.take().unwrap()).lines();
    let up = tokio::time::timeout(Duration::from_secs(20), lines.next_line()).await;
    assert!(matches!(up, Ok(Ok(Some(_)))), "{up:?}");

    launcher.kill().await.unwrap();

    // Bun holds the other end of this pipe: it closes when Bun is gone.
    let end = tokio::time::timeout(Duration::from_secs(10), lines.next_line()).await;
    assert!(matches!(end, Ok(Ok(None))), "{end:?}");
}

/// Names the plugin's folder to the test below when it runs as the app.
const STANDS_IN: &str = "TIDALUNAR_TEST_STANDS_IN";

/// The app, in a process of its own that the next test can kill. Alone, it does nothing.
#[tokio::test]
async fn stands_in_for_the_app() {
    let Some(data) = std::env::var_os(STANDS_IN) else {
        return;
    };
    let mut child = spawn_alone(&bun(), Reach::Nothing, data.as_ref(), |cmd| {
        cmd.args(["-e", STAYS_UP]).stdin(Stdio::null());
    })
    .unwrap();
    child.wait().await.unwrap();
}

// A container keeps Bun from watching the app: after a crash, every plugin would run on.
#[tokio::test(flavor = "multi_thread")]
async fn a_confined_bun_ends_with_the_app() {
    let folder = Folder::new();
    let (_, module) = module_path!().split_once("::").unwrap();
    let mut app = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &format!("{module}::stands_in_for_the_app")])
        .arg("--nocapture")
        .env(STANDS_IN, &folder.data)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(app.stdout.take().unwrap()).lines();
    let up = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let line = lines.next_line().await.unwrap().expect("Bun starts");
            if line.contains("up ") {
                return line;
            }
        }
    });
    let up = up.await.expect("Bun starts");

    app.kill().await.unwrap();

    // Bun holds the other end of this pipe: it closes when Bun is gone.
    let closed = tokio::time::timeout(Duration::from_secs(10), async {
        while lines.next_line().await.unwrap().is_some() {}
    });
    assert!(closed.await.is_ok(), "Bun outlived the app: {up}");
}

/// Exits 0 once Windows' UI library is loaded, which a native module that draws or reads keys needs.
const LOADS_USER32: &str = r#"require("bun:ffi").dlopen("user32.dll", {
    GetProcessWindowStation: { args: [], returns: "u64" },
});"#;

// Plugins run side by side: the station of the first one up must take the next one too.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_loads_user32_while_another_runs() {
    let first = Folder::new();
    let mut running = spawn_alone(&bun(), Reach::Nothing, &first.data, |cmd| {
        cmd.args(["-e", STAYS_UP])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true);
    })
    .unwrap();
    let mut lines = BufReader::new(running.stdout.take().unwrap()).lines();
    let up = tokio::time::timeout(Duration::from_secs(20), lines.next_line()).await;
    assert!(matches!(up, Ok(Ok(Some(_)))), "{up:?}");

    let second = Folder::new();
    let out = spawn_alone(&bun(), Reach::Nothing, &second.data, |cmd| {
        cmd.args(["-e", LOADS_USER32])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    })
    .unwrap()
    .wait_with_output()
    .await
    .unwrap();
    running.kill().await.unwrap();
    assert!(out.status.success(), "{out:?}");
}
