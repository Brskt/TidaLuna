//! Tests for `src/plugins/manager.rs`, attached to it by `#[path]`.

use super::*;
use crate::plugins::name::PluginName;

fn named(raw: &str) -> PluginName {
    PluginName::parse(raw).unwrap()
}

#[test]
fn random_nonce_is_none_on_entropy_failure() {
    assert_eq!(random_nonce_with(|_| false), None);
}

/// What a `registerNative` claim is checked against. Keyed by url, because that is the unique
/// half: two plugins may declare the same manifest name, and keyed by the name the second to load
/// would take the entry and leave the first unable to register anything at all.
#[test]
fn the_name_a_url_declared_is_what_answers_for_it() {
    let mut mgr = PluginManager::new();
    mgr.mark_loading("https://a.invalid/a.mjs", &named("Shared"), 1, "cap-a", 0);
    mgr.mark_loading("https://b.invalid/b.mjs", &named("Shared"), 2, "cap-b", 0);

    let name = |url: &str| mgr.name_for_url(url).map(PluginName::as_str);
    assert_eq!(name("https://a.invalid/a.mjs"), Some("Shared"));
    assert_eq!(name("https://b.invalid/b.mjs"), Some("Shared"));
    assert_eq!(name("https://c.invalid/c.mjs"), None);

    // Uninstalled, the url answers for nothing: a later claim on its name must not be served from
    // a plugin that is gone.
    mgr.forget_plugin("https://a.invalid/a.mjs");
    let name = |url: &str| mgr.name_for_url(url).map(PluginName::as_str);
    assert_eq!(name("https://a.invalid/a.mjs"), None);
    assert_eq!(name("https://b.invalid/b.mjs"), Some("Shared"));
}

/// Ending a session names the loads it drops in the same breath as dropping them. Listing
/// and retiring as two steps reopens the window the bulk form exists to close: the caller
/// hands the lock back between them, and a plugin registering in that gap is in neither the
/// list the caller cleans up nor the retirement. The injection it is about to post
/// outlives the session with nothing left naming it.
#[test]
fn retiring_every_load_names_exactly_what_it_dropped() {
    let mut mgr = PluginManager::new();
    let id_a = mgr.mark_loading("https://a.invalid/a.mjs", &named("A"), 1, "cap-a", 0);
    let id_b = mgr.mark_loading("https://b.invalid/b.mjs", &named("B"), 2, "cap-b", 0);

    let retired = mgr.retire_all_loaded();

    assert!(
        mgr.loaded_loads().is_empty(),
        "a load left behind survives the epoch bump that follows, and nothing else names it"
    );
    // The pair, not the url alone: a cleanup carrying no load id reaches past the session it
    // is ending into whatever load became current after it.
    assert!(
        retired.contains(&("https://a.invalid/a.mjs".to_string(), id_a)),
        "the first load went unnamed, got {retired:?}"
    );
    assert!(
        retired.contains(&("https://b.invalid/b.mjs".to_string(), id_b)),
        "the second load went unnamed, got {retired:?}"
    );
}

/// A dead process's loads are named at its death, and only that plugin's loads are named.
#[test]
fn loads_of_names_only_one_owners_loads() {
    let mut mgr = PluginManager::new();
    let url_a = "https://a.invalid/a.mjs";
    let id_a = mgr.mark_loading(url_a, &named("A"), 1, "cap-a", 0);
    mgr.mark_loading("https://b.invalid/b.mjs", &named("B"), 2, "cap-b", 0);

    assert_eq!(mgr.loads_of(&named("A")), vec![(url_a.to_string(), id_a)]);
}

/// The client holds the cookies. Shared, it sends one plugin's request with another's session;
/// rebuilt at each request, it silently loses the plugin's own.
#[test]
fn each_load_keeps_one_client_of_its_own() {
    let mut mgr = PluginManager::new();
    mgr.mark_loading("p", &named("p"), 1, "cap-old", 0);
    mgr.mark_loading("p", &named("p"), 2, "cap-new", 0);
    mgr.mark_loading("q", &named("q"), 3, "cap-q", 0);

    let new = mgr.load_client("cap-new").unwrap();
    assert!(Arc::ptr_eq(&new, &mgr.load_client("cap-new").unwrap()));
    for other in ["cap-old", "cap-q"] {
        assert!(
            !Arc::ptr_eq(&new, &mgr.load_client(other).unwrap()),
            "{other} shares the cookies of cap-new"
        );
    }
}

/// Readiness is read through the transition rather than through a field: `mark_ready` only
/// matches a LOADING entry; a second one finding nothing to promote is the manager saying
/// the first moved the state. That pins the machine, where a peek only pinned a value.
#[test]
fn test_mark_ready_with_matching_load_id_and_nonce() {
    let mut mgr = PluginManager::new();
    let nonce = 0xABCD;
    let load_id = mgr.mark_loading("p", &named("p"), nonce, "cap-p", 0);
    assert!(
        mgr.mark_ready("p", load_id, nonce),
        "an ack naming its own load is accepted"
    );
    assert!(
        !mgr.mark_ready("p", load_id, nonce),
        "and the entry has left Loading: a second ack has nothing to promote"
    );
    assert_eq!(mgr.current_load_id("p"), Some(load_id));
}

/// Both loads carry the same nonce: only the load id can tell the stale ack apart.
#[test]
fn test_mark_ready_with_stale_load_id_ignored() {
    let mut mgr = PluginManager::new();
    let nonce = 0x1111;
    let old_id = mgr.mark_loading("p", &named("p"), nonce, "cap-old", 0);
    let new_id = mgr.mark_loading("p", &named("p"), nonce, "cap-new", 0); // reload
    assert!(
        !mgr.mark_ready("p", old_id, nonce),
        "an ack for the load the reload replaced"
    );
    assert!(
        mgr.mark_ready("p", new_id, nonce),
        "the reload is still waiting for its own"
    );
}

#[test]
fn test_mark_ready_with_wrong_nonce_rejected() {
    let mut mgr = PluginManager::new();
    let load_id = mgr.mark_loading("p", &named("p"), 0x4242, "cap-p", 0);
    assert!(!mgr.mark_ready("p", load_id, 99999)); // wrong nonce
    assert!(
        mgr.mark_ready("p", load_id, 0x4242),
        "the entry is still Loading, so the right nonce is still accepted"
    );
}

/// Nothing serialises `plugin.enable` against `plugin.disable`, and a disable holds no lock
/// across its DB round trip. The removal therefore has to name the load it is ending.
///
/// Unconditional, it erased whatever entry happened to be there. A disable that lost the
/// race dropped the `Loading` a newer enable had just written, while that enable went on to
/// inject its code regardless. The plugin then ran in the renderer with no map knowing it: no
/// sweep unloads it, and the ten-second watchdog looks it up, finds nothing, and concludes
/// there is nothing to rescue.
#[test]
fn retiring_a_stale_load_leaves_a_newer_one_standing() {
    let mut mgr = PluginManager::new();
    let old = mgr.mark_loading("p", &named("p"), 1, "cap-old", 0);
    let new = mgr.mark_loading("p", &named("p"), 2, "cap-new", 0);

    assert!(
        !mgr.retire_load("p", old),
        "the disable arrived late: the load it meant to end is already gone"
    );
    assert_eq!(
        mgr.current_load_id("p"),
        Some(new),
        "and the load that replaced it is still tracked, which is what stops it becoming a ghost"
    );

    assert!(mgr.retire_load("p", new), "its own load still retires");
    assert_eq!(mgr.current_load_id("p"), None);
}

/// The watchdogs fire on a load that never acked and must not touch one that did. An ack
/// landing between a separate read and removal is exactly the window this closes.
#[test]
fn a_watchdog_abandons_only_a_load_still_waiting_for_its_ack() {
    let mut mgr = PluginManager::new();
    let load_id = mgr.mark_loading("p", &named("p"), 7, "cap-p", 0);
    assert!(mgr.mark_ready("p", load_id, 7));

    assert!(
        !mgr.abandon_if_still_loading("p", load_id),
        "the ack landed first: tearing this down would destroy a plugin that works"
    );
    assert_eq!(
        mgr.current_load_id("p"),
        Some(load_id),
        "and it is left exactly as it was"
    );

    let second = mgr.mark_loading("q", &named("q"), 8, "cap-q", 0);
    assert!(
        mgr.abandon_if_still_loading("q", second),
        "one that never acked is still the watchdog's to abandon"
    );
    assert_eq!(mgr.current_load_id("q"), None);
}

/// The ack deadline slides with each step and stops while the user has a dialog open: a fixed ten
/// seconds failed every plugin whose user took longer to read its trust dialogs.
#[test]
fn an_ack_deadline_slides_with_progress_and_waits_on_the_user() {
    let start = Instant::now();
    let idle = Duration::from_secs(10);
    let progress = LoadProgress::new(start);
    assert_eq!(
        progress.next_look(start + Duration::from_secs(4), idle),
        Some(Duration::from_secs(6)),
        "a fresh load has the rest of its ten seconds"
    );
    assert_eq!(
        progress.next_look(start + idle, idle),
        None,
        "ten idle seconds end it"
    );

    let user = progress.wait();
    assert_eq!(
        progress.next_look(start + Duration::from_secs(60), idle),
        Some(idle),
        "a dialog open for a minute is the user's time"
    );
    drop(user);
    assert!(
        progress.next_look(Instant::now(), idle).is_some(),
        "the answer is a step"
    );
}

/// Uninstall is the one removal that names no load: the DB row is gone, and a conditional
/// removal that lost a race would strand an entry for a plugin nothing can reach again.
#[test]
fn forgetting_a_plugin_ignores_which_load_is_current() {
    let mut mgr = PluginManager::new();
    mgr.mark_loading("p", &named("p"), 1, "cap-old", 0);
    mgr.mark_loading("p", &named("p"), 2, "cap-new", 0);

    mgr.forget_plugin("p");

    assert_eq!(mgr.current_load_id("p"), None);
    assert!(mgr.loaded_loads().is_empty());
}

#[test]
fn random_capability_is_none_on_entropy_failure() {
    assert_eq!(random_capability_with(|_| false), None);
}

#[test]
fn a_capability_resolves_only_to_its_own_plugin() {
    let mut mgr = PluginManager::new();
    mgr.mark_loading("https://example.test/a.js", &named("A"), 1, "cap-a", 0);
    mgr.mark_loading("https://example.test/b.js", &named("B"), 2, "cap-b", 0);
    for (cap, plugin) in [
        ("cap-a", "https://example.test/a.js"),
        ("cap-b", "https://example.test/b.js"),
    ] {
        assert_eq!(mgr.plugin_for_capability(cap).as_deref(), Some(plugin));
    }
}

#[test]
fn an_unknown_capability_resolves_to_nothing() {
    let mgr = PluginManager::new();
    assert!(mgr.plugin_for_capability("never-issued").is_none());
    assert!(mgr.plugin_for_capability("").is_none());
}

/// `eval_js` dispatches the cleanup: `onUnload` runs after the load is retired; revoking here
/// refused the settings write those handlers exist to make.
#[test]
fn unloading_leaves_the_capability_usable_for_the_unload_handler() {
    let mut mgr = PluginManager::new();
    let load_id = mgr.mark_loading("https://example.test/a.js", &named("A"), 1, "cap-a", 0);
    mgr.retire_load("https://example.test/a.js", load_id);
    assert_eq!(
        mgr.plugin_for_capability("cap-a").as_deref(),
        Some("https://example.test/a.js"),
        "the unload handler still needs to be attributable"
    );
}

/// `reload()` awaits `disable()` then `enable()`, and disable only dispatches the cleanup: an async
/// `onUnload` continuing after an await still needs to be attributable.
#[test]
fn reloading_leaves_the_previous_capability_usable() {
    let mut mgr = PluginManager::new();
    mgr.mark_loading("https://example.test/a.js", &named("A"), 1, "cap-old", 0);
    mgr.mark_loading("https://example.test/a.js", &named("A"), 2, "cap-new", 0);
    for cap in ["cap-old", "cap-new"] {
        assert_eq!(
            mgr.plugin_for_capability(cap).as_deref(),
            Some("https://example.test/a.js"),
            "{cap}"
        );
    }
}

/// Bounded per plugin, not globally: a plugin reloading in a loop must not be able to evict another
/// plugin's capability and turn its storage writes into 403s.
#[test]
fn reloads_beyond_the_bound_drop_only_that_plugins_oldest() {
    let mut mgr = PluginManager::new();
    mgr.mark_loading(
        "https://example.test/other.js",
        &named("Other"),
        0,
        "cap-other",
        0,
    );
    for i in 0..=MAX_CAPABILITIES_PER_PLUGIN {
        mgr.mark_loading(
            "https://example.test/a.js",
            &named("A"),
            i as u64,
            &format!("cap-{i}"),
            0,
        );
    }

    assert!(
        mgr.plugin_for_capability("cap-0").is_none(),
        "its own oldest is dropped"
    );
    assert_eq!(
        mgr.plugin_for_capability(&format!("cap-{MAX_CAPABILITIES_PER_PLUGIN}"))
            .as_deref(),
        Some("https://example.test/a.js"),
        "the newest survives"
    );
    assert_eq!(
        mgr.plugin_for_capability("cap-other").as_deref(),
        Some("https://example.test/other.js"),
        "another plugin's capability is untouched"
    );
}

/// A capability records the session it was minted under, so the one reader that hands out a
/// live token can tell a capability from this session from one that outlived its own.
///
/// The window this closes: a plugin activated as a logout lands gets its code into the
/// renderer anyway, and nothing tracks it afterwards; it is in no `loaded_urls()`, so no
/// later sweep unloads it. Its capability still resolves, which is deliberate, and until this
/// it still bought the NEXT session's access token.
///
/// The epoch serves that credential check alone and must not become an attribution check:
/// refusing a past-session capability where the CALLER is resolved would 403 the `onUnload`
/// settings write of every plugin loaded at logout, not just a ghost.
#[test]
fn a_capability_remembers_the_session_that_issued_it() {
    let mut mgr = PluginManager::new();
    mgr.mark_loading("https://example.test/a.js", &named("A"), 1, "cap-old", 4);
    mgr.mark_loading("https://example.test/b.js", &named("B"), 2, "cap-now", 5);

    assert_eq!(mgr.capability_epoch("cap-old"), Some(4));
    assert_eq!(mgr.capability_epoch("cap-now"), Some(5));
    assert_eq!(
        mgr.capability_epoch("never-issued"),
        None,
        "a capability nobody minted names no session"
    );
    // Even with a load recorded under an empty capability, which is what the guard is for.
    mgr.mark_loading("https://example.test/c.js", &named("C"), 3, "", 6);
    assert_eq!(
        mgr.capability_epoch(""),
        None,
        "an empty envelope field cannot match, here as in attribution"
    );
}

#[test]
fn revoking_a_plugin_takes_only_its_own_capabilities() {
    let mut mgr = PluginManager::new();
    mgr.mark_loading("https://example.test/a.js", &named("A"), 1, "cap-a", 0);
    mgr.mark_loading("https://example.test/b.js", &named("B"), 2, "cap-b", 0);
    mgr.revoke_capabilities("https://example.test/a.js");
    assert!(mgr.plugin_for_capability("cap-a").is_none());
    assert_eq!(
        mgr.plugin_for_capability("cap-b").as_deref(),
        Some("https://example.test/b.js")
    );
}

/// `plugin.uninstall_all` used to skip the forget: a registration in flight then still found its
/// load current and was handed a channel for a plugin no longer installed.
#[test]
fn forgetting_every_plugin_drops_its_loads_and_names() {
    let mut mgr = PluginManager::new();
    mgr.mark_loading("https://example.test/a.js", &named("A"), 1, "cap-a", 0);
    mgr.mark_loading("https://example.test/b.js", &named("B"), 2, "cap-b", 0);
    mgr.forget_all_plugins();
    assert!(mgr.loaded_loads().is_empty());
    for url in ["https://example.test/a.js", "https://example.test/b.js"] {
        assert_eq!(mgr.current_load_id(url), None, "{url}");
        assert!(mgr.name_for_url(url).is_none(), "{url}");
    }
}

/// A load marked with what it runs, as `inject_plugin` does.
fn loading(mgr: &mut PluginManager, url: &str, nonce: u64, ran: &str) -> u64 {
    let id = mgr.mark_loading(url, &named("A"), nonce, &format!("cap-{nonce}"), 0);
    mgr.record_ran(url, id, ran.to_string());
    id
}

/// A failure ack rolls a plugin back to its previous version: one that does not carry the load's own
/// id and nonce, or names another plugin, is refused and the load stays as it was.
#[test]
fn a_failure_ack_needs_the_loads_own_id_and_nonce() {
    let (a, b) = ("https://example.test/a.js", "https://example.test/b.js");
    let mut mgr = PluginManager::new();
    let id_a = loading(&mut mgr, a, 11, "ran-a");
    let id_b = loading(&mut mgr, b, 22, "ran-b");
    for (url, id, nonce) in [(b, id_b, 11), (a, id_a + 7, 11)] {
        assert_eq!(mgr.fail_loading(url, id, nonce), None, "{url} {id} {nonce}");
    }
    assert_eq!(
        mgr.fail_loading(a, id_a, 11),
        Some(FailedLoad {
            ran: Some("ran-a".into())
        })
    );
}

/// One ack per load: a failure after the success, or a success after the failure, is stale.
#[test]
fn a_load_is_either_ready_or_failed_never_both() {
    let url = "https://example.test/a.js";
    let mut mgr = PluginManager::new();
    let id = loading(&mut mgr, url, 5, "ran");
    assert!(mgr.mark_ready(url, id, 5));
    assert_eq!(mgr.fail_loading(url, id, 5), None);

    let id = loading(&mut mgr, url, 6, "ran");
    assert!(mgr.fail_loading(url, id, 6).is_some());
    assert!(!mgr.mark_ready(url, id, 6));
}
