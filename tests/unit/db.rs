//! Tests for `src/db/mod.rs`, attached to it by `#[path]`.

use super::*;
use std::sync::{Arc, Mutex};

// The actor. The first two tests below are what let IPC handlers stop waiting on the actor from
// the CEF UI thread: order survives the change, and a queued write can still land before exit.

fn actor() -> (DbActor, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("temp dir");
    let db = DbActor::open(dir.path()).expect("db actor");
    // The directory is returned with the actor: dropping it early would pull the database
    // files out from under the thread.
    (db, dir)
}

#[test]
fn posts_run_in_submission_order() {
    let (db, _dir) = actor();
    let order = Arc::new(Mutex::new(Vec::new()));

    for i in 0..64 {
        let order = Arc::clone(&order);
        db.post(move |_, _| order.lock().unwrap().push(i));
    }
    // Returning only once the queue has drained is what keeps a settings write from dying with
    // the process at exit.
    db.flush();

    let seen = order.lock().unwrap().clone();
    assert_eq!(
        seen,
        (0..64).collect::<Vec<i32>>(),
        "submission order is what a storage set followed by a get relies on"
    );
}

#[test]
fn a_later_call_observes_every_earlier_post() {
    let (db, _dir) = actor();
    let count = Arc::new(Mutex::new(0u32));

    for _ in 0..32 {
        let count = Arc::clone(&count);
        db.post(move |_, _| *count.lock().unwrap() += 1);
    }
    // No flush: the blocking call is queued behind the posts and cannot run before them.
    let observed = {
        let count = Arc::clone(&count);
        db.call_plugins(move |_| *count.lock().unwrap())
    };

    assert_eq!(observed, 32, "a call overtook the posts queued before it");
}

/// One panicking operation must not take the thread with it: every later write would be dropped
/// and every caller left waiting.
#[test]
fn a_panicking_operation_leaves_the_actor_serving() {
    let (db, _dir) = actor();
    db.call_plugins(|pc| {
        pc.execute_batch("CREATE TABLE t(v INTEGER); INSERT INTO t VALUES (1);")
            .unwrap()
    });

    db.post(|pc, _| {
        let _stable = Stable::begin(pc);
        let tx = pc.unchecked_transaction().unwrap();
        tx.execute("UPDATE t SET v = 2", []).unwrap();
        panic!("an operation failing mid-transaction");
    });

    let synchronous: i64 = db.call_plugins(|pc| {
        pc.query_row("PRAGMA synchronous", [], |r| r.get(0))
            .unwrap()
    });
    assert_eq!(synchronous, 1, "the full sync outlived its operation");
}

/// Exit closes the actor: a write queued just before must land, or it is lost without a word.
#[test]
fn closing_runs_what_was_queued() {
    let (db, dir) = actor();
    db.post(|pc, _| {
        pc.execute_batch("CREATE TABLE t(v INTEGER); INSERT INTO t VALUES (7);")
            .unwrap()
    });

    db.close();

    let written: i64 = Connection::open(dir.path().join("plugins.db"))
        .unwrap()
        .query_row("SELECT v FROM t", [], |r| r.get(0))
        .unwrap();
    assert_eq!(written, 7, "the write queued before the close was lost");
}

/// Blocks the actor on a job that waits for the returned sender, and returns once the actor has
/// started it. Sending on the sender, or dropping it, releases the actor.
fn hold(db: &DbActor) -> std::sync::mpsc::Sender<()> {
    let (release, held) = std::sync::mpsc::channel::<()>();
    let (started_tx, started) = std::sync::mpsc::channel::<()>();
    db.post(move |_, _| {
        let _ = started_tx.send(());
        let _ = held.recv();
    });
    started.recv().expect("the actor runs the holder");
    release
}

/// The quit path's flush would otherwise return with the change unwritten.
#[test]
fn a_setting_written_into_a_full_queue_lands_before_the_flush() {
    let (db, _dir) = actor();
    let release = hold(&db);
    for _ in 0..QUEUE_CAPACITY {
        db.post(|_, _| {});
    }
    let written = Arc::new(Mutex::new(None));

    let full = db.clone();
    let into = Arc::clone(&written);
    within_bound("it waited on the actor", move || {
        full.post_latest(Setting::LogLevel, move |_, _| {
            *into.lock().unwrap() = Some(3)
        });
    });
    release.send(()).expect("the holder waits");
    db.flush();

    assert_eq!(*written.lock().unwrap(), Some(3));
}

/// Admits `source`'s whole allowance; fails the test if a place that should have been given back is
/// still held.
fn fill_allowance(db: &DbActor, source: &str) -> Vec<Ticket> {
    (0..admission::PER_SOURCE_OPS)
        .map(|_| {
            db.admit(source, UNWEIGHED)
                .expect("a place was not given back")
        })
        .collect()
}

/// An abandoned read is skipped, but an abandoned write runs, because dropping it would lose it
/// silently. Both give their place back.
#[test]
fn an_abandoned_read_is_skipped_and_an_abandoned_write_runs() {
    let (db, _dir) = actor();
    let release = hold(&db);
    let ran = Arc::new(Mutex::new(Vec::new()));

    let read = Arc::clone(&ran);
    drop(db.read_admitted("plugin", UNWEIGHED, move |_, _| {
        read.lock().unwrap().push("read")
    }));
    let write = Arc::clone(&ran);
    drop(db.write_admitted("plugin", UNWEIGHED, move |_, _| {
        write.lock().unwrap().push("write")
    }));
    drop(release);
    db.flush();

    assert_eq!(*ran.lock().unwrap(), ["write"]);
    fill_allowance(&db, "plugin");
}

/// Runs `work` on its own thread and panics with `stuck` if it does not finish within the bound; a
/// hang becomes a failure. A panic inside `work` is re-raised as is.
fn within_bound(stuck: &str, work: impl FnOnce() + Send + 'static) {
    let (done_tx, done) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        work();
        let _ = done_tx.send(());
    });
    match done.recv_timeout(std::time::Duration::from_secs(10)) {
        Ok(()) => {}
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(worker.join().expect_err("it ended without reporting done"))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!("{stuck}"),
    }
}

/// An admitted write is refused by a full queue or a spent allowance; a decided write is subject to
/// neither, and runs even if abandoned.
#[test]
fn a_decided_write_lands_in_a_full_queue_under_a_spent_allowance() {
    within_bound("a decided write waited", || {
        let (db, _dir) = actor();
        let release = hold(&db);
        for _ in 0..QUEUE_CAPACITY {
            db.post(|_, _| {});
        }
        let _spent = fill_allowance(&db, "plugin");
        let ran = Arc::new(Mutex::new(Vec::new()));

        let awaited = Arc::clone(&ran);
        let reading = db.write_decided(move |_, _| {
            awaited.lock().unwrap().push("awaited");
            7
        });
        let abandoned = Arc::clone(&ran);
        drop(db.write_decided(move |_, _| abandoned.lock().unwrap().push("abandoned")));
        drop(release);
        db.flush();

        assert_eq!(*ran.lock().unwrap(), ["awaited", "abandoned"]);
        let answered = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a runtime")
            .block_on(reading);
        assert_eq!(answered, Ok(7));
    });
}
