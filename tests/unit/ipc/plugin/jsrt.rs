//! Tests for `src/ipc/plugin/jsrt/mod.rs`, attached by `#[path]`.

use super::*;

/// A failed load whose flag cannot be written off stays enabled on disk: reported off, its card
/// would show it off until the next launch. The ones left on share one line of the log.
#[test]
fn a_failed_load_whose_flag_stays_on_is_not_reported_off() {
    let (stuck, off, also_stuck) = ("https://a/stuck", "https://b/off", "https://c/stuck");
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    crate::plugins::store::init_schema(&mut conn).unwrap();
    for url in [stuck, off, also_stuck] {
        conn.execute(
            "INSERT INTO plugins (url, name, manifest, hash, enabled, installed)
             VALUES (?1, ?1, '{}', 'h', 1, 1)",
            [url],
        )
        .unwrap();
    }
    conn.execute_batch(
        "CREATE TRIGGER full BEFORE UPDATE ON plugins WHEN old.url LIKE '%stuck'
         BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
    )
    .unwrap();
    crate::logging::take_lines();

    let reconciled = turn_off_failed(
        &mut conn,
        vec![stuck.to_string(), off.to_string(), also_stuck.to_string()],
    );

    assert_eq!(
        reconciled,
        Reconciled {
            off: vec![off.to_string()],
            kept_on: vec![stuck.to_string(), also_stuck.to_string()],
        }
    );
    let enabled = |url: &str| {
        conn.query_row("SELECT enabled FROM plugins WHERE url = ?1", [url], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap()
    };
    assert_eq!((enabled(stuck), enabled(off)), (1, 0));
    let lines = crate::logging::take_lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains(&format!("{stuck:?}")) && lines[0].contains(&format!("{also_stuck:?}")),
        "{lines:?}"
    );
}

/// When this machine could not prepare a plugin, the plugins stranded behind it are told and keep
/// their flag: a disable would outlive the glitch. A plugin whose dependency failed by itself is
/// turned off.
#[test]
fn a_machine_failure_tells_the_plugins_it_stranded_instead_of_disabling_them() {
    let waiting: HashMap<String, String> = [("https://x/W".to_string(), "W".to_string())].into();
    let unresolved = || vec!["https://x/D".to_string(), "https://x/W".to_string()];

    assert_eq!(
        settle_unresolved(unresolved(), &waiting, &HashMap::new(), true),
        Unresolved {
            failed: vec![],
            stopped: vec!["https://x/D".to_string()],
            blocked: vec![],
        },
        "a machine failure disabled a plugin, or a plugin waiting on a store move was told"
    );
    assert_eq!(
        settle_unresolved(unresolved(), &waiting, &HashMap::new(), false),
        Unresolved {
            failed: vec!["https://x/D".to_string()],
            stopped: vec![],
            blocked: vec![],
        },
        "a plugin whose dependency failed was left on"
    );
}

/// A plugin behind one kept on without running, its stored data unreadable for one, keeps its flag
/// and is told, since a disable would outlast damage that is not its own.
#[test]
fn a_plugin_behind_one_kept_on_without_running_keeps_its_flag() {
    let blocked: HashMap<String, String> = [("https://x/B".to_string(), "B".to_string())].into();
    let unresolved = vec!["https://x/B".to_string(), "https://x/D".to_string()];

    assert_eq!(
        settle_unresolved(unresolved, &HashMap::new(), &blocked, false),
        Unresolved {
            failed: vec!["https://x/D".to_string()],
            stopped: vec![],
            blocked: vec!["https://x/B".to_string()],
        },
        "a plugin behind one not running was disabled"
    );
}

/// A plugin's flood is turned away. Work the app owes itself counts toward a full queue yet is
/// never refused.
#[test]
fn a_full_pass_queue_refuses_a_page_call_but_never_owed_work() {
    let section = Section::new();
    let _pages: Vec<_> = (1..MAX_QUEUED_PAGE_CALLS)
        .map(|_| section.queue(Entry::Page).expect("room for a page call"))
        .collect();
    let _owed = section.queue(Entry::Owed).expect("owed work gets a place");

    assert!(
        matches!(section.queue(Entry::Page), Err(NotRun::Busy)),
        "a page call joined a full queue"
    );
    assert!(
        section.queue(Entry::Owed).is_ok(),
        "owed work was turned away by a full queue"
    );
}

fn poll_once<F: std::future::Future>(future: std::pin::Pin<&mut F>) -> std::task::Poll<F::Output> {
    future.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
}

/// A page call waiting for its turn counts against the queue until it leaves; without that, a
/// plugin's burst would queue without end.
#[test]
fn a_waiting_page_call_holds_its_place_until_it_leaves() {
    let section = Section::new();
    let std::task::Poll::Ready(Ok(_turn)) = poll_once(std::pin::pin!(section.enter(Entry::Owed)))
    else {
        panic!("the free turn was not given");
    };
    let mut waiting: Vec<_> = (0..MAX_QUEUED_PAGE_CALLS)
        .map(|_| Box::pin(section.enter(Entry::Page)))
        .collect();
    for call in &mut waiting {
        assert!(
            poll_once(call.as_mut()).is_pending(),
            "the held turn was given twice"
        );
    }

    assert!(
        matches!(
            poll_once(std::pin::pin!(section.enter(Entry::Page))),
            std::task::Poll::Ready(Err(NotRun::Busy))
        ),
        "a page call joined a queue full of waiting ones"
    );
    drop(waiting);
    assert!(
        poll_once(std::pin::pin!(section.enter(Entry::Page))).is_pending(),
        "the places of abandoned waits were not given back"
    );
}
