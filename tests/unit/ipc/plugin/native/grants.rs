//! Tests for `src/ipc/plugin/native/grants.rs`, attached to it by `#[path]`.

use super::super::NETWORK_MODULES;
use super::*;

fn grants(stored: &[(&str, bool)]) -> TrustGrants {
    TrustGrants::from_decisions(stored.iter().map(|(m, g)| (m.to_string(), *g)))
}

fn sent(grants: &TrustGrants) -> std::collections::BTreeSet<String> {
    match grants.to_json() {
        serde_json::Value::Null => Default::default(),
        serde_json::Value::Object(map) => map.keys().cloned().collect(),
        other => panic!("Bun handed {other}"),
    }
}

/// Builds before the closed vocabulary stored a sentinel's own spelling, a plugin's forgery among
/// them: a stored name only ever narrows what Bun is handed, in either order of the rows.
#[test]
fn a_stored_name_outside_the_rows_only_narrows_the_grants() {
    use Standing::Refused;
    let ask_fs = || Standing::Unanswered(Unanswered("fs"));
    let ask_net = || Standing::Unanswered(Unanswered("net"));

    for (stored, fs, net, keys) in [
        (vec![("fs/promises", true)], ask_fs(), ask_net(), &[][..]),
        (vec![("fs/promises", false)], Refused, ask_net(), &["fs"]),
        (
            vec![("node:fs", false), ("fs", true)],
            Refused,
            ask_net(),
            &["fs"],
        ),
        (vec![("node:node:fs", false)], ask_fs(), ask_net(), &[]),
        (
            vec![("node:net", false)],
            ask_fs(),
            Refused,
            NETWORK_MODULES,
        ),
        (
            vec![("child_process", true), ("__proto__", true)],
            ask_fs(),
            ask_net(),
            &[],
        ),
    ] {
        let reversed: Vec<_> = stored.iter().rev().copied().collect();
        for order in [&stored, &reversed] {
            let grants = grants(order);
            assert_eq!(grants.standing("fs").as_ref(), Some(&fs), "{order:?}");
            assert_eq!(grants.standing("net").as_ref(), Some(&net), "{order:?}");
            let expected = keys.iter().map(|k| k.to_string()).collect();
            assert_eq!(sent(&grants), expected, "{order:?}");
        }
    }
}

/// Only a granted network module opens the network: any other row doing it would open it without
/// the user having been asked.
#[test]
fn only_a_granted_network_module_reaches_the_network() {
    for (stored, network) in [
        (&[("fs", true), ("os", true), ("dgram", true)][..], false),
        (&[("net", false), ("http", true)], false),
        (&[("https", true)], true),
    ] {
        assert_eq!(
            grants(stored).reach(),
            Reach::for_network(network),
            "{stored:?}"
        );
    }
}

/// Two `registerNative` of one module with different code open two dialogs on `fs`: refused in the
/// first, an allow in the second must not replace the refusal.
#[test]
fn an_allow_from_an_older_dialog_does_not_replace_a_refusal() {
    let mut conn = rusqlite::Connection::open_in_memory().unwrap();
    crate::settings::init_schema(&mut conn).unwrap();
    let fs = [Unanswered("fs")];
    save_answers(&mut conn, "h0", "P/x.native.ts", &fs, &[false]).unwrap();

    let held = save_answers(&mut conn, "h1", "P/x.native.ts", &fs, &[true]).unwrap();
    assert_eq!(held, [false]);
    let stored =
        crate::native_runtime::trust::load_trust(&mut conn, "P/x.native.ts", "h1").unwrap();
    assert!(stored.iter().all(|d| !d.granted));
}
