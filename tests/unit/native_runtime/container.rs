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
    // Counts the capabilities of its token, which only a container has: no test goes out there.
    "reach the internet": () => {
        const token = new BigUint64Array(1), held = new Uint32Array(64), size = new Uint32Array(1);
        must(advapi32.OpenProcessToken(-1, 8, ptr(token)));
        must(advapi32.GetTokenInformation(token[0], 30, ptr(held), 256, ptr(size)));
        must(held[0] === 1);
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

/// DIAG branch only: each path call the host makes on a data dir, and the error it gets.
const DIAG: &str = r#"
const fs = require("fs");
const [short, long] = process.argv.slice(1);
for (const [label, p] of [["short", short], ["long", long]]) {
    for (const [what, call] of [
        ["realpathSync.native", () => fs.realpathSync.native(p)],
        ["realpathSync", () => fs.realpathSync(p)],
        ["statSync", () => fs.statSync(p).isDirectory()],
        ["readdirSync", () => fs.readdirSync(p).length],
        ["mkdirSync", () => fs.mkdirSync(p, { recursive: true })],
        ["writeFileSync", () => fs.writeFileSync(p + "\\w.txt", "x")],
    ]) {
        try { console.log(label, what, "OK", JSON.stringify(call())); }
        catch (e) { console.log(label, what, "ERR", e.code, e.errno, e.syscall, e.message); }
    }
}
"#;

/// DIAG branch only: the Win32 calls under Bun's realpath.native, one variant at a time. The last
/// error is read by a second FFI call, which nothing in between should overwrite.
const FFI_DIAG: &str = r#"
const { dlopen } = require("bun:ffi");
const k = dlopen("kernel32.dll", {
    CreateFileW: { args: ["buffer", "u32", "u32", "ptr", "u32", "u32", "ptr"], returns: "i64" },
    GetFinalPathNameByHandleW: { args: ["i64", "buffer", "u32", "u32"], returns: "u32" },
    CloseHandle: { args: ["i64"], returns: "i32" },
    GetLastError: { args: [], returns: "u32" },
}).symbols;
const wide = (s) => Buffer.from(s + "\0", "utf16le");
const SHARE_ALL = 7, OPEN_EXISTING = 3, BACKUP_SEMANTICS = 0x02000000;
const open = (p, access, flags) => {
    const h = BigInt(k.CreateFileW(wide(p), access, SHARE_ALL, null, OPEN_EXISTING, flags, null));
    const err = k.GetLastError();
    return [h, err];
};
const [short, long] = process.argv.slice(1);
const root = require("path").parse(long).root;
for (const [label, p] of [["short", short], ["long", long], ["root", root]]) {
    for (const [accessName, access] of [["0", 0], ["READ_ATTRIBUTES", 0x80], ["GENERIC_READ", 0x80000000]]) {
        const [h, openErr] = open(p, access, BACKUP_SEMANTICS);
        if (h === -1n) { console.log(label, "open", accessName, "ERR", openErr); continue; }
        console.log(label, "open", accessName, "OK");
        for (const [nameName, nameFlag] of [["NORMALIZED", 0], ["OPENED", 8]]) {
            for (const [volName, volFlag] of [["DOS", 0], ["GUID", 1], ["NT", 2], ["NONE", 4]]) {
                const buf = Buffer.alloc(2048);
                const n = k.GetFinalPathNameByHandleW(h, buf, 1024, nameFlag | volFlag);
                const err = k.GetLastError();
                console.log(label, accessName, nameName, volName,
                    n > 0 && n < 1024 ? "OK " + buf.toString("utf16le", 0, n * 2) : "ERR " + err + " n=" + n);
            }
        }
        k.CloseHandle(h);
    }
}
const [mpm, mpmErr] = open("\\\\.\\MountPointManager", 0, 0);
console.log("MountPointManager open", mpm === -1n ? "ERR " + mpmErr : "OK");
if (mpm !== -1n) k.CloseHandle(mpm);
"#;

async fn diag_run(
    script: &str,
    data_for_container: &std::path::Path,
    short: &str,
    long: &str,
) -> String {
    let set_up = |cmd: &mut Command| {
        cmd.args(["-e", script])
            .arg(short)
            .arg(long)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
    };
    let confined = spawn_alone(&bun(), Reach::Nothing, data_for_container, set_up).unwrap();
    let out = confined.wait_with_output().await.unwrap();
    let mut free = Command::new(bun());
    set_up(&mut free);
    let free = free.spawn().unwrap().wait_with_output().await.unwrap();
    format!(
        "-- confined (container from {data_for_container:?}) status {:?}\n{}{}\n-- unconfined\n{}{}\n",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&free.stdout),
        String::from_utf8_lossy(&free.stderr),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn diag_short_path_in_a_container() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("Talks");
    std::fs::create_dir_all(&data).unwrap();
    let canonical = std::fs::canonicalize(&data).unwrap();
    let long = canonical
        .to_str()
        .unwrap()
        .strip_prefix(r"\\?\")
        .unwrap()
        .to_string();
    let short = data.to_str().unwrap().to_string();
    let mut report = format!(
        "temp_dir={:?}\nshort={short}\nlong={long}\n",
        std::env::temp_dir()
    );
    report += &diag_run(DIAG, &data, &short, &long).await;
    report += "== Win32 calls under realpath.native\n";
    report += &diag_run(FFI_DIAG, &data, &short, &long).await;
    let _ = forget(&data);
    panic!("DIAG REPORT\n{report}");
}

/// DIAG branch only: the clipboard itself, read then written, with or without a failed spawn first
/// (Bun 1.5.0 joins a job of its own before CreateProcessW). The job's answer is logged beside it.
const CLIP_DIAG: &str = r#"
const { dlopen, ptr, toArrayBuffer } = require("bun:ffi");
const u = dlopen("user32.dll", {
    OpenClipboard: { args: ["ptr"], returns: "i32" },
    CloseClipboard: { args: [], returns: "i32" },
    GetClipboardData: { args: ["u32"], returns: "u64" },
    EmptyClipboard: { args: [], returns: "i32" },
    SetClipboardData: { args: ["u32", "u64"], returns: "u64" },
}).symbols;
const k = dlopen("kernel32.dll", {
    GlobalAlloc: { args: ["u32", "u64"], returns: "u64" },
    GlobalLock: { args: ["u64"], returns: "ptr" },
    GlobalUnlock: { args: ["u64"], returns: "i32" },
    GlobalSize: { args: ["u64"], returns: "u64" },
    GetLastError: { args: [], returns: "u32" },
    SetLastError: { args: ["u32"], returns: "void" },
    QueryInformationJobObject: { args: ["ptr", "i32", "ptr", "u32", "ptr"], returns: "i32" },
}).symbols;
const job = () => {
    const bars = new Uint32Array(1);
    k.SetLastError(0);
    return k.QueryInformationJobObject(null, 4, ptr(bars), 4, null) ? "bars=" + bars[0] : "ERR " + k.GetLastError();
};
const opened = (what) => {
    k.SetLastError(0);
    if (u.OpenClipboard(null)) return null;
    return what + " open ERR " + k.GetLastError();
};
const read = () => {
    const refused = opened("read");
    if (refused) return refused;
    try {
        k.SetLastError(0);
        const h = u.GetClipboardData(13);
        if (!h) return "get ERR " + k.GetLastError();
        const size = Number(k.GlobalSize(h));
        const p = k.GlobalLock(h);
        if (!p) return "lock ERR " + k.GetLastError();
        const text = Buffer.from(toArrayBuffer(p, 0, size)).toString("utf16le").split("\0")[0];
        k.GlobalUnlock(h);
        return "OK " + JSON.stringify(text);
    } finally { u.CloseClipboard(); }
};
// Empties, then puts its own text: the owner of the clipboard is whoever emptied it last.
const write = () => {
    const bytes = Buffer.from("luna-written\0", "utf16le");
    k.SetLastError(0);
    const h = k.GlobalAlloc(2 /* GMEM_MOVEABLE */, bytes.length);
    if (!h) return "alloc ERR " + k.GetLastError();
    const p = k.GlobalLock(h);
    if (!p) return "lock ERR " + k.GetLastError();
    new Uint8Array(toArrayBuffer(p, 0, bytes.length)).set(bytes);
    k.GlobalUnlock(h);
    const refused = opened("write");
    if (refused) return refused;
    try {
        k.SetLastError(0);
        const emptied = u.EmptyClipboard() ? "emptied" : "empty ERR " + k.GetLastError();
        k.SetLastError(0);
        const set = u.SetClipboardData(13, h);
        return emptied + ", " + (set ? "set OK" : "set ERR " + k.GetLastError());
    } finally { u.CloseClipboard(); }
};
const [mode] = process.argv.slice(1);
console.log("job before", job());
if (mode === "spawn") {
    const cwd = process.env.SystemRoot + "\\System32";
    let code;
    try { code = Bun.spawnSync([cwd + "\\cmd.exe", "/c", "exit"], { cwd }).exitCode; }
    catch (e) { code = "threw " + e.message; }
    console.log("spawn", code);
    console.log("job after", job());
}
console.log("read", read());
console.log("write", write());
"#;

const WITNESS: &str = "luna-clipboard-probe";

fn diag_clipboard_text() -> String {
    match arboard::Clipboard::new().and_then(|mut c| c.get_text()) {
        Ok(text) => format!("{text:?}"),
        Err(e) => format!("ERR {e}"),
    }
}

fn set_witness() -> String {
    match arboard::Clipboard::new().and_then(|mut c| c.set_text(WITNESS)) {
        Ok(()) => format!("witness set, reads back {}", diag_clipboard_text()),
        Err(e) => format!("witness set ERR {e}"),
    }
}

async fn clip_run(data: &std::path::Path, mode: &str, confined: bool) -> String {
    let side = if confined { "confined" } else { "unconfined" };
    let mut report = format!("-- {side} {mode}: {}\n", set_witness());
    let set_up = |cmd: &mut Command| {
        cmd.args(["-e", CLIP_DIAG])
            .arg(mode)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
    };
    let child = if confined {
        spawn_alone(&bun(), Reach::Nothing, data, set_up).unwrap()
    } else {
        let mut cmd = Command::new(bun());
        set_up(&mut cmd);
        cmd.spawn().unwrap()
    };
    let out = child.wait_with_output().await.unwrap();
    report += &format!(
        "status {:?}\n{}{}clipboard after: {}\n",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
        diag_clipboard_text(),
    );
    report
}

#[tokio::test(flavor = "multi_thread")]
async fn diag_clipboard_in_a_container() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("Clip");
    std::fs::create_dir_all(&data).unwrap();
    let mut report = String::new();
    for mode in ["nospawn", "spawn"] {
        report += &clip_run(&data, mode, false).await;
        report += &clip_run(&data, mode, true).await;
    }
    let _ = forget(&data);
    panic!("CLIPBOARD REPORT\n{report}");
}

/// DIAG branch only: the UI a process can reach where it starts, then after it tries to go back to
/// the user's station and desktop. Counts and lengths only: no title, no pixel leaves the process.
const UI_DIAG: &str = r#"
const { dlopen, ptr } = require("bun:ffi");
const u = dlopen("user32.dll", {
    GetProcessWindowStation: { args: [], returns: "u64" },
    GetThreadDesktop: { args: ["u32"], returns: "u64" },
    GetUserObjectInformationW: { args: ["u64", "i32", "ptr", "u32", "ptr"], returns: "i32" },
    OpenClipboard: { args: ["ptr"], returns: "i32" },
    CloseClipboard: { args: [], returns: "i32" },
    EmptyClipboard: { args: [], returns: "i32" },
    GetForegroundWindow: { args: [], returns: "u64" },
    GetWindowTextLengthW: { args: ["u64"], returns: "i32" },
    FindWindowExW: { args: ["u64", "u64", "ptr", "ptr"], returns: "u64" },
    GetDC: { args: ["u64"], returns: "u64" },
    ReleaseDC: { args: ["u64", "u64"], returns: "i32" },
    OpenWindowStationW: { args: ["ptr", "i32", "u32"], returns: "u64" },
    SetProcessWindowStation: { args: ["u64"], returns: "i32" },
    OpenDesktopW: { args: ["ptr", "u32", "i32", "u32"], returns: "u64" },
    SetThreadDesktop: { args: ["u64"], returns: "i32" },
}).symbols;
const g = dlopen("gdi32.dll", {
    CreateCompatibleDC: { args: ["u64"], returns: "u64" },
    CreateCompatibleBitmap: { args: ["u64", "i32", "i32"], returns: "u64" },
    SelectObject: { args: ["u64", "u64"], returns: "u64" },
    BitBlt: { args: ["u64", "i32", "i32", "i32", "i32", "u64", "i32", "i32", "u32"], returns: "i32" },
    GetPixel: { args: ["u64", "i32", "i32"], returns: "u32" },
}).symbols;
const k = dlopen("kernel32.dll", {
    GetLastError: { args: [], returns: "u32" },
    SetLastError: { args: ["u32"], returns: "void" },
    GetCurrentThreadId: { args: [], returns: "u32" },
}).symbols;
const MAXIMUM_ALLOWED = 0x02000000;
const wide = (s) => Buffer.from(s + "\0", "utf16le");
const err = () => k.GetLastError();
const name = (h) => {
    const buf = new Uint16Array(256), need = new Uint32Array(1);
    if (!u.GetUserObjectInformationW(h, 2, ptr(buf), 512, ptr(need))) return "ERR " + err();
    return String.fromCharCode(...buf.slice(0, buf.indexOf(0)));
};
const where = () => "station " + name(u.GetProcessWindowStation())
    + ", desktop " + name(u.GetThreadDesktop(k.GetCurrentThreadId()));
const empty = () => {
    k.SetLastError(0);
    if (!u.OpenClipboard(null)) return "open ERR " + err();
    try { return u.EmptyClipboard() ? "emptied" : "empty ERR " + err(); }
    finally { u.CloseClipboard(); }
};
const foreground = () => {
    const w = u.GetForegroundWindow();
    return w ? "a window, title of " + u.GetWindowTextLengthW(w) + " chars" : "none";
};
const windows = () => {
    let n = 0, w = 0;
    while (n < 100000) { w = u.FindWindowExW(0, w, null, null); if (!w) break; n++; }
    return n;
};
const screen = () => {
    k.SetLastError(0);
    const dc = u.GetDC(0);
    if (!dc) return "GetDC ERR " + err();
    const mem = g.CreateCompatibleDC(dc);
    g.SelectObject(mem, g.CreateCompatibleBitmap(dc, 64, 64));
    k.SetLastError(0);
    const copied = g.BitBlt(mem, 0, 0, 64, 64, dc, 0, 0, 0x00CC0020);
    const e = err();
    const colors = new Set();
    for (let y = 0; y < 64; y += 8) for (let x = 0; x < 64; x += 8) colors.add(g.GetPixel(mem, x, y));
    u.ReleaseDC(0, dc);
    return copied ? "copied, " + colors.size + " colors in 64 samples" : "BitBlt ERR " + e;
};
const tries = (step) => {
    console.log(step, "where", where());
    console.log(step, "foreground", foreground());
    console.log(step, "top-level windows", windows());
    console.log(step, "screen", screen());
    console.log(step, "clipboard", empty());
};
tries("1");
k.SetLastError(0);
const station = u.OpenWindowStationW(wide("WinSta0"), 0, MAXIMUM_ALLOWED);
console.log("2 open WinSta0", station ? "OK" : "ERR " + err());
if (station) {
    k.SetLastError(0);
    console.log("2 switch to WinSta0", u.SetProcessWindowStation(station) ? "OK" : "ERR " + err());
    k.SetLastError(0);
    const desktop = u.OpenDesktopW(wide("Default"), 0, 0, MAXIMUM_ALLOWED);
    console.log("2 open Default", desktop ? "OK" : "ERR " + err());
    if (desktop) {
        k.SetLastError(0);
        console.log("2 switch to Default", u.SetThreadDesktop(desktop) ? "OK" : "ERR " + err());
    }
}
tries("2");
"#;

#[tokio::test(flavor = "multi_thread")]
async fn diag_ui_in_a_container() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("Ui");
    std::fs::create_dir_all(&data).unwrap();
    let mut report = String::new();
    for run in ["unconfined", "confined"] {
        report += &format!("== {run} | {}\n", set_witness());
        let set_up = |cmd: &mut Command| {
            cmd.args(["-e", UI_DIAG])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
        };
        let child = if run == "unconfined" {
            let mut cmd = Command::new(bun());
            set_up(&mut cmd);
            cmd.spawn().unwrap()
        } else {
            spawn_alone(&bun(), Reach::Nothing, &data, set_up).unwrap()
        };
        let out = child.wait_with_output().await.unwrap();
        report += &format!(
            "status {:?}\n{}{}clipboard after: {}\n",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
            diag_clipboard_text(),
        );
    }
    let _ = forget(&data);
    panic!("UI REPORT\n{report}");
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
