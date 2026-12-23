//! The system calls a plugin's process may make: no other process, no socket it was not granted,
//! and none of the calls listed here, which no Landlock right covers.

use std::io;

use libc::{
    BPF_ABS, BPF_ALU, BPF_AND, BPF_JEQ, BPF_JGT, BPF_JMP, BPF_JSET, BPF_K, BPF_LD, BPF_RET, BPF_W,
    CLONE_THREAD, O_RDWR, O_TRUNC, O_WRONLY, PR_SET_NO_NEW_PRIVS, PR_SET_SECCOMP,
    SECCOMP_MODE_FILTER, SECCOMP_RET_ALLOW, SECCOMP_RET_ERRNO, SECCOMP_RET_KILL_PROCESS, c_long,
    sock_filter, sock_fprog,
};
use tokio::process::Command;

use super::Reach;

/// `AUDIT_ARCH_*`, which `libc` does not carry.
#[cfg(target_arch = "x86_64")]
const ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const ARCH: u32 = 0xC000_00B7;
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
compile_error!("the process barrier needs this architecture's AUDIT_ARCH and system calls");

/// The same numbers on every architecture. `libc` lacks them on one or both.
const SYS_FCHMODAT2: c_long = 452;
const SYS_STATMOUNT: c_long = 457;
const SYS_LISTMOUNT: c_long = 458;

/// The newest call this file was checked against. A later kernel may have one that reaches outside:
/// the process is told it has none of them.
const LAST_REVIEWED: c_long = libc::SYS_mseal;

/// No Landlock right covers them, and no privilege is asked for. Each gives a plugin what other
/// programs keep in the kernel, a file outside its folder, or more of the kernel to attack.
const REFUSED: &[c_long] = &[
    // A pair of datagram sockets sends to any socket file, as one of `AF_UNIX` would.
    libc::SYS_socketpair,
    // The user's keys.
    libc::SYS_keyctl,
    libc::SYS_add_key,
    libc::SYS_request_key,
    // The message queues programs share by name.
    libc::SYS_mq_open,
    libc::SYS_mq_unlink,
    // The memory, queues and semaphores programs share by number.
    libc::SYS_shmget,
    libc::SYS_shmat,
    libc::SYS_shmctl,
    libc::SYS_msgget,
    libc::SYS_msgsnd,
    libc::SYS_msgrcv,
    libc::SYS_msgctl,
    libc::SYS_semget,
    libc::SYS_semop,
    libc::SYS_semtimedop,
    libc::SYS_semctl,
    // Takes from a quota of the whole machine.
    libc::SYS_io_setup,
    // The names of the files other programs open, and the few watchers they share.
    #[cfg(target_arch = "x86_64")]
    libc::SYS_inotify_init,
    libc::SYS_inotify_init1,
    libc::SYS_inotify_add_watch,
    libc::SYS_fanotify_init,
    // A file's attributes. One of them is its access list, which sets its mode.
    libc::SYS_setxattr,
    libc::SYS_lsetxattr,
    libc::SYS_fsetxattr,
    libc::SYS_removexattr,
    libc::SYS_lremovexattr,
    libc::SYS_fremovexattr,
    libc::SYS_getxattr,
    libc::SYS_lgetxattr,
    libc::SYS_listxattr,
    libc::SYS_llistxattr,
    // The kernel's log and the mounts.
    libc::SYS_syslog,
    SYS_STATMOUNT,
    SYS_LISTMOUNT,
    // Bun needs none of these, and attacks on the kernel start there.
    libc::SYS_unshare,
    libc::SYS_userfaultfd,
    libc::SYS_perf_event_open,
    libc::SYS_bpf,
];

/// The commands that name which process a descriptor sends its signals to.
const OWNERS: [(c_long, u32); 4] = [
    (libc::SYS_fcntl, libc::F_SETOWN as u32),
    (libc::SYS_fcntl, 15),     // F_SETOWN_EX
    (libc::SYS_ioctl, 0x8901), // FIOSETOWN
    (libc::SYS_ioctl, 0x8902), // SIOCSPGRP
];

/// The calls that make a process. aarch64 only has `clone`.
#[cfg(target_arch = "x86_64")]
const FORKS: &[c_long] = &[libc::SYS_fork, libc::SYS_vfork];
#[cfg(target_arch = "aarch64")]
const FORKS: &[c_long] = &[];

/// The calls that open a file, with where each takes its flags. aarch64 has no `open`.
#[cfg(target_arch = "x86_64")]
const OPENS: &[(c_long, u32)] = &[(libc::SYS_open, ARG1_AT), (libc::SYS_openat, ARG2_AT)];
#[cfg(target_arch = "aarch64")]
const OPENS: &[(c_long, u32)] = &[(libc::SYS_openat, ARG2_AT)];

/// Change a file's mode, owner or times, by path or by descriptor. No Landlock right covers them,
/// and the descriptor of a file granted for reading only is enough for the kernel.
#[cfg(target_arch = "x86_64")]
const METADATA: &[c_long] = &[
    libc::SYS_chmod,
    libc::SYS_fchmod,
    libc::SYS_fchmodat,
    SYS_FCHMODAT2,
    libc::SYS_chown,
    libc::SYS_fchown,
    libc::SYS_lchown,
    libc::SYS_fchownat,
    libc::SYS_utime,
    libc::SYS_utimes,
    libc::SYS_futimesat,
    libc::SYS_utimensat,
];
#[cfg(target_arch = "aarch64")]
const METADATA: &[c_long] = &[
    libc::SYS_fchmod,
    libc::SYS_fchmodat,
    SYS_FCHMODAT2,
    libc::SYS_fchown,
    libc::SYS_fchownat,
    libc::SYS_utimensat,
];

/// Offsets in `struct seccomp_data`. An argument takes eight bytes, its low half first.
const NR_AT: u32 = 0;
const ARCH_AT: u32 = 4;
const ARG0_AT: u32 = 16;
const ARG1_AT: u32 = 24;
const ARG2_AT: u32 = 32;

/// Stands for the process's own id until the process exists. No process has this one.
const OWN_PID: u32 = u32::MAX;

const REFUSE: u32 = SECCOMP_RET_ERRNO | libc::EPERM as u32;
/// For a call whose caller falls back on another when the kernel does not know it.
const UNKNOWN: u32 = SECCOMP_RET_ERRNO | libc::ENOSYS as u32;

fn step(code: u32, jt: u8, jf: u8, k: u32) -> sock_filter {
    sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    }
}

fn load(offset: u32) -> sock_filter {
    step(BPF_LD | BPF_W | BPF_ABS, 0, 0, offset)
}

/// Skips `jt` steps when the test holds, `jf` when it does not.
fn jump(test: u32, k: u32, jt: u8, jf: u8) -> sock_filter {
    step(BPF_JMP | test | BPF_K, jt, jf, k)
}

fn verdict(action: u32) -> sock_filter {
    step(BPF_RET | BPF_K, 0, 0, action)
}

/// Every block starts with the call's number loaded, and leaves it loaded.
fn answer(nr: c_long, action: u32) -> [sock_filter; 2] {
    [jump(BPF_JEQ, nr as u32, 0, 1), verdict(action)]
}

/// Lets `nr` pass when its first argument is the process itself.
fn only_to_itself(nr: c_long) -> [sock_filter; 5] {
    [
        jump(BPF_JEQ, nr as u32, 0, 4),
        load(ARG0_AT),
        jump(BPF_JEQ, OWN_PID, 1, 0),
        verdict(REFUSE),
        load(NR_AT),
    ]
}

/// Lets `nr` pass when the process its argument at `at` names is itself, by its id or by 0.
fn only_on_itself(nr: c_long, at: u32) -> [sock_filter; 6] {
    [
        jump(BPF_JEQ, nr as u32, 0, 5),
        load(at),
        jump(BPF_JEQ, 0, 2, 0),
        jump(BPF_JEQ, OWN_PID, 1, 0),
        verdict(REFUSE),
        load(NR_AT),
    ]
}

/// Refuses `nr` when its argument at `at` is `value`.
fn refuse_when(nr: c_long, at: u32, value: u32) -> [sock_filter; 5] {
    [
        jump(BPF_JEQ, nr as u32, 0, 4),
        load(at),
        jump(BPF_JEQ, value, 0, 1),
        verdict(REFUSE),
        load(NR_AT),
    ]
}

/// Refuses `nr` unless its argument at `at` is `value`.
fn refuse_unless(nr: c_long, at: u32, value: u32) -> [sock_filter; 5] {
    let mut steps = refuse_when(nr, at, value);
    steps[2] = jump(BPF_JEQ, value, 1, 0);
    steps
}

/// Refuses `nr` when the bits of `mask` in its argument at `at` are `value`.
fn refuse_bits(nr: c_long, at: u32, mask: u32, value: u32) -> [sock_filter; 6] {
    [
        jump(BPF_JEQ, nr as u32, 0, 5),
        load(at),
        step(BPF_ALU | BPF_AND | BPF_K, 0, 0, mask),
        jump(BPF_JEQ, value, 0, 1),
        verdict(REFUSE),
        load(NR_AT),
    ]
}

/// `execve` stays, Bun itself starts with it. The filter outlives it and cannot be lifted.
fn program(reach: Reach, abi: u32) -> Vec<sock_filter> {
    let mut program = vec![
        load(ARCH_AT),
        jump(BPF_JEQ, ARCH, 1, 0),
        verdict(SECCOMP_RET_KILL_PROCESS),
        load(NR_AT),
        // The x32 ABI goes by the architecture of x86_64, with this bit set in its numbers.
        jump(BPF_JSET, 0x4000_0000, 0, 1),
        verdict(SECCOMP_RET_KILL_PROCESS),
    ];
    for nr in FORKS {
        program.extend(answer(*nr, REFUSE));
    }
    // `clone3` keeps its flags in memory, out of the filter's reach. On ENOSYS, and on no other
    // error, glibc makes its threads with `clone`.
    program.extend(answer(libc::SYS_clone3, UNKNOWN));
    program.extend([
        jump(BPF_JEQ, libc::SYS_clone as u32, 0, 4),
        load(ARG0_AT),
        jump(BPF_JSET, CLONE_THREAD as u32, 1, 0),
        verdict(REFUSE),
        load(NR_AT),
    ]);
    // It opens sockets on its own, past the tests below. Bun never asks for it.
    program.extend(answer(libc::SYS_io_uring_setup, UNKNOWN));
    // Landlock asks no right for access mode 3: its descriptor takes `ioctl`s and reads attributes
    // of a file no rule grants, and `O_TRUNC` empties that file before ABI 3.
    // Not `O_ACCMODE`: musl's takes `O_PATH` in too.
    const MODE: u32 = (O_WRONLY | O_RDWR) as u32;
    for (nr, at) in OPENS {
        program.extend(refuse_bits(*nr, *at, MODE, MODE));
        if abi < 3 {
            // This Landlock asks nothing for truncating a file opened to read.
            program.extend(refuse_bits(*nr, *at, MODE | O_TRUNC as u32, O_TRUNC as u32));
        }
    }
    // Its flags are in memory, out of the filter's reach. On ENOSYS, Bun opens with `openat`.
    program.extend(answer(libc::SYS_openat2, UNKNOWN));
    for nr in METADATA {
        program.extend(answer(*nr, REFUSE));
    }
    if abi < 3 {
        program.extend(answer(libc::SYS_truncate, REFUSE));
    }
    if abi < 6 {
        // The app runs as the same user, and a plugin could end it.
        for nr in [
            libc::SYS_kill,
            libc::SYS_tgkill,
            libc::SYS_rt_sigqueueinfo,
            libc::SYS_rt_tgsigqueueinfo,
        ] {
            program.extend(only_to_itself(nr));
        }
        for nr in [libc::SYS_tkill, libc::SYS_pidfd_send_signal] {
            program.extend(answer(nr, REFUSE));
        }
        for (nr, command) in OWNERS {
            program.extend(refuse_when(nr, ARG1_AT, command));
        }
    }
    // A limit on its processor time ends a process, as a signal does. The others starve it.
    for nr in [
        libc::SYS_prlimit64,
        libc::SYS_sched_setaffinity,
        libc::SYS_sched_setscheduler,
        libc::SYS_sched_setparam,
        libc::SYS_sched_setattr,
    ] {
        program.extend(only_on_itself(nr, ARG0_AT));
    }
    // These two also take a group, or every process of the user.
    const IOPRIO_WHO_PROCESS: u32 = 1;
    for (nr, one_process) in [
        (libc::SYS_setpriority, libc::PRIO_PROCESS),
        (libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS),
    ] {
        program.extend(refuse_unless(nr, ARG0_AT, one_process));
        program.extend(only_on_itself(nr, ARG1_AT));
    }
    for nr in REFUSED {
        program.extend(answer(*nr, REFUSE));
    }
    program.extend(sockets(reach));
    program.extend([
        jump(BPF_JGT, LAST_REVIEWED as u32, 0, 1),
        verdict(UNKNOWN),
        verdict(SECCOMP_RET_ALLOW),
    ]);
    program
}

/// The families `reach` may open. Never `AF_UNIX`: the app opens socket files, the same way on every
/// system. The netlink protocol is held to routes, which list the network interfaces; another one
/// lists the sockets of every process.
fn sockets(reach: Reach) -> Vec<sock_filter> {
    let families: &[i32] = match reach {
        Reach::Nothing => &[],
        Reach::Network => &[libc::AF_INET, libc::AF_INET6],
    };
    let mut steps = vec![load(ARG0_AT)];
    for (i, family) in families.iter().enumerate() {
        // Past the families left, the four steps of netlink.
        let to_the_end = (families.len() - i - 1) as u8 + 4;
        steps.push(jump(BPF_JEQ, *family as u32, to_the_end, 0));
    }
    steps.extend([
        jump(BPF_JEQ, libc::AF_NETLINK as u32, 0, 2),
        load(ARG2_AT),
        jump(BPF_JEQ, libc::NETLINK_ROUTE as u32, 1, 0),
        verdict(REFUSE),
        load(NR_AT),
    ]);
    steps.insert(
        0,
        jump(BPF_JEQ, libc::SYS_socket as u32, 0, steps.len() as u8),
    );
    steps
}

/// A kernel that refuses the filter fails the spawn.
pub(super) fn confine(cmd: &mut Command, reach: Reach, abi: u32) {
    let mut program = program(reach, abi);
    // SAFETY: the closure runs in the forked child of a process with many threads, where only bare
    // system calls are sound. It writes into the program built here, which the kernel then reads,
    // and allocates nothing.
    unsafe {
        cmd.pre_exec(move || {
            let own_pid = libc::getpid() as u32;
            for step in &mut program {
                if step.k == OWN_PID {
                    step.k = own_pid;
                }
            }
            let filter = sock_fprog {
                len: program.len() as u16,
                filter: program.as_mut_ptr(),
            };
            // Without it, an unprivileged process may not install a filter.
            if libc::prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &raw const filter) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}
