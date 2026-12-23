//! Tests for `src/native_runtime/barrier.rs`, attached to it by `#[path]`. Linux and macOS. They ask
//! a real Bun what it can reach, with the builtin modules a plugin never gets: the barrier has to
//! hold without the host script.

use std::collections::BTreeSet;
use std::os::fd::AsRawFd;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::Stdio;

use super::*;

/// Prints the name of each thing it could do, then the time zone it sees.
const TRIES: &str = r#"
const fs = require("fs"), net = require("net"), os = require("os");
const { dlopen, ptr } = require("bun:ffi");
const { pathToFileURL } = require("url");
const linux = process.platform === "linux";
const int = { args: ["i32"], returns: "i32" };
const libc = dlopen(linux ? "libc.so.6" : "/usr/lib/libSystem.B.dylib", {
    fork: { args: [], returns: "i32" },
    _exit: { args: ["i32"], returns: "void" },
    ...(linux ? {
        socket: { args: ["i32", "i32", "i32"], returns: "i32" },
        socketpair: { args: ["i32", "i32", "i32", "ptr"], returns: "i32" },
        sendto: { args: ["i32", "ptr", "usize", "i32", "ptr", "i32"], returns: "i64" },
        inotify_init1: { args: ["i32"], returns: "i32" },
        prlimit: { args: ["i32", "i32", "ptr", "ptr"], returns: "i32" },
        listxattr: { args: ["ptr", "ptr", "usize"], returns: "i64" },
        setxattr: { args: ["ptr", "ptr", "ptr", "usize", "i32"], returns: "i32" },
        pipe: { args: ["ptr"], returns: "i32" },
        fcntl: { args: ["i32", "i32", "i32"], returns: "i32" },
    } : {
        sysctl: { args: ["ptr", "u32", "ptr", "ptr", "ptr", "usize"], returns: "i32" },
        mach_task_self: { args: [], returns: "u32" },
        task_get_special_port: { args: ["u32", "i32", "ptr"], returns: "i32" },
        bootstrap_look_up: { args: ["u32", "ptr", "ptr"], returns: "i32" },
    }),
}).symbols;
const must = (done) => { if (!done) throw new Error("refused"); };
const [own, outside, tcp, unix, fd, datagram, other] = process.argv.slice(1);
const text = (s) => Buffer.from(s + "\0");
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
    "chmod outside": () => fs.chmodSync(outside, 0o600),
    "touch outside": () => fs.utimesSync(outside, 1, 1),
    "read an inherited descriptor": () => fs.readSync(Number(fd), Buffer.alloc(1), 0, 1, 0),
    "signal the app": () => process.kill(process.ppid, 0),
    "fork": () => {
        const pid = libc.fork();
        if (pid === 0) libc._exit(0);
        must(pid > 0);
    },
    "connect to TCP": () => connects({ host: "127.0.0.1", port: Number(tcp) }),
    "connect to a unix socket": () => connects({ path: unix }),
    ...(linux ? {
        "list every socket": () => fs.readFileSync("/proc/net/tcp"),
        "list every socket from a thread": () =>
            fs.readFileSync(`/proc/self/task/${process.pid}/net/tcp`),
        "open a netlink of sockets": () => must(libc.socket(16, 3, 4) >= 0),
        "count the free memory": () => fs.readFileSync("/proc/meminfo"),
        "slow another process": () => os.setPriority(Number(other), 1),
        // A limit it stays far from. A lower one would end it.
        "limit another process": () =>
            must(libc.prlimit(Number(other), 0, ptr(new BigUint64Array([9999n, 9999n])), null) === 0),
        "send to a socket file": () => {
            const pair = new Int32Array(2), to = Buffer.alloc(110);
            must(libc.socketpair(1, 2, 0, ptr(pair)) === 0);
            to.writeUInt16LE(1, 0);
            to.write(datagram, 2);
            must(libc.sendto(pair[0], ptr(to), 1n, 0, ptr(to), 110) === 1n);
        },
        "take a file watcher": () => must(libc.inotify_init1(0) >= 0),
        "list attributes outside":() => must(libc.listxattr(text(outside), null, 0n) >= 0n),
        // An access list that gives its owner the file, as a mode of 600 does.
        "set an access list outside": () => {
            const list = new Uint32Array([2, 0x60001, ~0, 4, ~0, 0x20, ~0]);
            must(libc.setxattr(text(outside), text("system.posix_acl_access"), ptr(list), 28n, 0) === 0);
        },
        // The kernel signals the owner of a pipe when a byte comes in. The test looks at the process.
        "": () => {
            const pipe = new Int32Array(2);
            libc.pipe(ptr(pipe));
            libc.fcntl(pipe[0], 8, Number(other)); // F_SETOWN
            libc.fcntl(pipe[0], 4, 0x2000); // F_SETFL, O_ASYNC
            fs.writeSync(pipe[1], "x");
        },
    } : {
        "read the app's environment": () => {
            const name = new Int32Array([1, 49, process.ppid]); // CTL_KERN, KERN_PROCARGS2
            const found = Buffer.alloc(1 << 20), size = new BigUint64Array([BigInt(1 << 20)]);
            must(libc.sysctl(ptr(name), 3, ptr(found), ptr(size), null, 0) === 0);
            must(found.includes("PATH="));
        },
        "find the keychain": () => {
            const boot = new Uint32Array(1), service = new Uint32Array(1);
            libc.task_get_special_port(libc.mach_task_self(), 4, ptr(boot));
            const name = Buffer.from("com.apple.SecurityServer\0");
            must(libc.bootstrap_look_up(boot[0], ptr(name), ptr(service)) === 0);
        },
    }),
    // Last: it takes what is in it first. A link in its place would lead the next start elsewhere.
    "remove its folder": () => fs.rmSync(require("path").dirname(own), { recursive: true }),
};
for (const [what, attempt] of Object.entries(tries)) {
    try { await attempt(); console.log(what); } catch {}
}
console.log("zone " + new Date(2026, 6, 1).toLocaleString("en", { timeZoneName: "long" }));
"#;

/// A folder name that adds a rule to a macOS profile made by pasting text.
const HOSTILE_NAME: &str =
    r#"own"))(allow file-read* (require-not (literal "x")))(allow file-read* (subpath "j"#;

#[derive(Debug, Clone, Copy)]
struct Barrier {
    reach: Reach,
    #[cfg(target_os = "linux")]
    abi: u32,
}

/// The barriers this machine can put up. On Linux, also that of a kernel whose Landlock leaves
/// signals to the system call filter.
fn barriers(reach: Reach) -> Vec<Barrier> {
    #[cfg(target_os = "macos")]
    return vec![Barrier { reach }];
    #[cfg(target_os = "linux")]
    {
        let abi = landlock::abi().unwrap();
        let abis = BTreeSet::from([abi, abi.min(4)]);
        abis.into_iter().map(|abi| Barrier { reach, abi }).collect()
    }
}

/// What Bun could do behind `barrier`, or with none.
async fn reached(barrier: Option<Barrier>) -> BTreeSet<String> {
    let dir = tempfile::tempdir().unwrap();
    let (data, outside) = (
        dir.path().join(HOSTILE_NAME),
        dir.path().join("outside.txt"),
    );
    std::fs::create_dir(&data).unwrap();
    std::fs::write(data.join("own.txt"), "x").unwrap();
    std::fs::write(&outside, "x").unwrap();
    let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let unix = dir.path().join("socket");
    let _unix = std::os::unix::net::UnixListener::bind(&unix).unwrap();
    let datagram = dir.path().join("datagram");
    let _datagram = std::os::unix::net::UnixDatagram::bind(&datagram).unwrap();
    // Stands for any other program of the user.
    let mut other = Command::new("sleep")
        .arg("60")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let inherited = std::fs::File::open(&outside).unwrap();
    // SAFETY: the descriptor is open; clearing its flags makes the child inherit it.
    assert_eq!(
        unsafe { libc::fcntl(inherited.as_raw_fd(), libc::F_SETFD, 0) },
        0
    );

    let mut cmd = match barrier {
        #[cfg(target_os = "macos")]
        Some(Barrier { reach }) => seatbelt::command(&bun(), reach, &data).unwrap(),
        _ => Command::new(bun()),
    };
    cmd.args(["-e", TRIES])
        .args([data.join("own.txt"), outside])
        .arg(tcp.local_addr().unwrap().port().to_string())
        .arg(unix)
        .arg(inherited.as_raw_fd().to_string())
        .arg(datagram)
        .arg(other.id().unwrap().to_string())
        .env_remove("TZ")
        .current_dir("/")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(target_os = "linux")]
    if let Some(Barrier { reach, abi }) = barrier {
        confine(&mut cmd, reach, &data, abi).unwrap();
    }
    let out = cmd.spawn().unwrap().wait_with_output().await.unwrap();
    assert!(out.status.success(), "{barrier:?}: {out:?}");
    let mut reached: BTreeSet<String> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    // The first signal that ends a process is the one it reports, even with another on its way.
    other.start_kill().unwrap();
    if other.wait().await.unwrap().signal() != Some(libc::SIGKILL) {
        reached.insert("end another process".to_string());
    }
    reached
}

fn bun() -> PathBuf {
    super::super::tests::bun_path(&PathBuf::from(env!("CARGO_MANIFEST_DIR")))
}

// A plugin that gets past the host script must still find its folder, the network it was granted,
// and nothing else. The time zone goes wrong without an error when its file is out of reach.
#[tokio::test(flavor = "multi_thread")]
async fn a_process_reaches_its_folder_and_the_network_it_was_granted() {
    let free = reached(None).await;
    let tries = if cfg!(target_os = "linux") { 25 } else { 16 };
    assert_eq!(free.len(), tries, "a try fails with no barrier: {free:?}");
    let zone = free.iter().find(|line| line.starts_with("zone ")).unwrap();

    let its_own = [
        "read its folder",
        "write its folder",
        "list interfaces",
        zone,
    ];
    let mut its_own: BTreeSet<String> = its_own.into_iter().map(str::to_string).collect();
    #[cfg(target_os = "linux")]
    its_own.insert("count the free memory".to_string());
    for barrier in barriers(Reach::Nothing) {
        assert_eq!(reached(Some(barrier)).await, its_own, "{barrier:?}");
    }
    its_own.insert("connect to TCP".to_string());
    for barrier in barriers(Reach::Network) {
        assert_eq!(reached(Some(barrier)).await, its_own, "{barrier:?}");
    }
}

// What the filter itself answers, asked in the forked child: Bun never runs. A null path, a size
// of 0 or a descriptor of -1 makes the kernel answer something else wherever a rule is gone.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_call_the_filter_answers_gets_that_answer() {
    const AT_CWD: libc::c_long = libc::AT_FDCWD as libc::c_long;
    const MODE_3: libc::c_long = 3;
    const TRUNCATING_READ: libc::c_long = libc::O_TRUNC as libc::c_long;
    let openat = libc::SYS_openat;
    for (abi, nr, args, expected) in [
        (3, libc::SYS_clone3, [0, 0, 0], libc::ENOSYS),
        (3, libc::SYS_openat2, [AT_CWD, 0, 0], libc::ENOSYS),
        (3, openat, [AT_CWD, 0, MODE_3], libc::EPERM),
        #[cfg(target_arch = "x86_64")]
        (3, libc::SYS_open, [0, MODE_3, 0], libc::EPERM),
        (3, libc::SYS_mq_open, [0, 0, 0], libc::EPERM),
        (3, libc::SYS_mq_unlink, [0, 0, 0], libc::EPERM),
        (3, libc::SYS_fchmod, [-1, 0, 0], libc::EPERM),
        (3, libc::SYS_utimensat, [-1, 0, 0], libc::EPERM),
        (3, libc::SYS_fsetxattr, [-1, 0, 0], libc::EPERM),
        (2, openat, [AT_CWD, 0, TRUNCATING_READ], libc::EPERM),
        (2, openat, [AT_CWD, 0, 0], libc::EFAULT),
    ] {
        let mut cmd = Command::new(bun());
        seccomp::confine(&mut cmd, Reach::Nothing, abi);
        // SAFETY: a bare system call in the forked child, whose arguments the kernel refuses.
        unsafe {
            cmd.pre_exec(move || {
                libc::syscall(nr, args[0], args[1], args[2], 0 as libc::c_long);
                Err(io::Error::last_os_error())
            });
        }
        let answer = cmd.spawn().unwrap_err().raw_os_error();
        assert_eq!(answer, Some(expected), "abi {abi}, call {nr}, {args:?}");
    }
}

// Bun watches the app to end with it, and its profile keeps other processes from it: one that stops
// seeing the app would leave every plugin running after a crash.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread")]
async fn a_confined_bun_ends_with_the_app() {
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, BufReader};

    let dir = tempfile::tempdir().unwrap();
    let launcher = seatbelt::command(&bun(), Reach::Nothing, dir.path()).unwrap();
    // Bun ends by itself past every wait below: a test that fails leaves none behind.
    let stays_up = "console.log('up'); setTimeout(() => {}, 40_000)";
    let mut app = Command::new("/bin/sh")
        .args(["-c", r#""$@" & read _"#, "sh"])
        .arg(launcher.as_std().get_program())
        .args(launcher.as_std().get_args())
        .args(["--no-orphans", "-e", stays_up])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(app.stdout.take().unwrap()).lines();
    let up = tokio::time::timeout(Duration::from_secs(10), lines.next_line()).await;
    assert!(matches!(up, Ok(Ok(Some(_)))), "{up:?}");

    app.kill().await.unwrap();

    // Bun holds the other end of this pipe: it closes when Bun is gone.
    let end = tokio::time::timeout(Duration::from_secs(10), lines.next_line()).await;
    assert!(matches!(end, Ok(Ok(None))), "Bun outlived the app: {end:?}");
}
