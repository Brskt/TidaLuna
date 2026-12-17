//! Tests for `src/ipc/plugin/native/mod.rs`, attached to it by `#[path]`.

use super::*;
use crate::ipc::plugin::trust_prompt::recordable;

fn owner(raw: &str) -> PluginName {
    PluginName::parse(raw).unwrap()
}

/// The module name is caller-chosen: without a bound one plugin grows this ledger AND the Bun
/// child's module table without limit. Refused rather than evicted: evicting the token would leave
/// the module loaded in Bun; the child leaks either way. The bound belongs before Bun is asked
/// to load anything.
#[test]
fn a_plugin_cannot_hold_unlimited_modules() {
    let held: Vec<String> = (0..MAX_MODULES_PER_PLUGIN)
        .map(|n| format!("Foo/{n}.native.ts"))
        .collect();
    let names: Vec<&str> = held.iter().map(String::as_str).collect();

    assert!(!admits_new_module(names.iter().copied(), &owner("Foo")));
    assert!(
        admits_new_module(names.iter().copied(), &owner("Bar")),
        "one plugin's modules must not exhaust another plugin's budget"
    );

    let under = &names[..MAX_MODULES_PER_PLUGIN - 1];
    assert!(admits_new_module(under.iter().copied(), &owner("Foo")));
}

// `NATIVE_MODULES` is a process-global and libtest runs these as threads of one process; every
// test owns its module names: issuing supersedes the previous entry for a name, which is right in
// production and evicts a neighbour's token here.

/// The token a registration of `module` gets: reserved, sent, then minted under that reservation.
fn minted(module: &str, hash: &str) -> String {
    let plugin = owner(module.split_once('/').map_or(module, |(plugin, _)| plugin));
    let reservation = PendingRegistration::reserve(module, &plugin).expect("under the bound");
    reservation
        .send_if_current(Reach::Nothing, || Ok(()))
        .expect("a current entry");
    reservation.mint(hash).expect("entropy available")
}

/// The module a call on `token` reaches, through the call path itself.
fn reached(token: &str) -> Option<String> {
    CallSlot::begin(token).ok().map(|slot| slot.module.clone())
}

fn calls_on(module: &str) -> Option<usize> {
    NATIVE_MODULES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(module)
        .and_then(|entry| entry.channel.as_ref())
        .map(|channel| channel.calls)
}

/// New code for a module replaces its channel while calls on the old one are still out: those
/// returning must not free the slots of calls on the new one, or the bound stops holding.
#[test]
fn a_call_slot_of_a_replaced_channel_does_not_free_the_new_one() {
    let module = "Slots/x.native.ts";
    let old = CallSlot::begin(&minted(module, "h1")).expect("a live channel");
    let new = CallSlot::begin(&minted(module, "h2")).expect("a live channel");

    drop(old);

    assert_eq!(
        calls_on(module),
        Some(1),
        "the stale slot must leave the new channel's count alone"
    );
    drop(new);
}

/// Every call in flight holds a waiter until Bun answers; a plugin firing calls that never return
/// would grow the waiters without limit.
#[test]
fn a_module_at_its_call_bound_refuses_the_next_call_until_one_returns() {
    let token = minted("CallBound/x.native.ts", "h");
    let mut held: Vec<CallSlot> = (0..MAX_CALLS_PER_MODULE)
        .map(|_| CallSlot::begin(&token).expect("under the bound"))
        .collect();

    assert!(matches!(
        CallSlot::begin(&token),
        Err(Refused::TooManyCalls)
    ));
    held.pop();
    assert!(
        CallSlot::begin(&token).is_ok(),
        "a returned call frees its slot"
    );
}

/// The channel must not be derivable from the module name: it used to be `__LunaNative.{name}`;
/// any plugin could type another's name to call its native exports.
#[test]
fn the_channel_token_is_not_the_module_name() {
    let token = minted("TokenShape/secret.native.ts", "hash");
    assert!(!token.contains("TokenShape"));
    assert!(!token.contains("secret"));
    assert_eq!(
        reached(&token).as_deref(),
        Some("TokenShape/secret.native.ts")
    );
}

#[test]
fn a_module_name_is_not_a_channel() {
    minted("NameGuess/secret.native.ts", "hash");
    assert!(
        reached("NameGuess/secret.native.ts").is_none(),
        "guessing the name must not reach the module"
    );
}

/// `DiscordRPC` and `DiscordRPC+` are two published plugins, and so are `@s/p` and `@s/pq`: a name
/// that starts another one owns none of its modules, bare entry included.
#[test]
fn a_plugin_owns_its_own_modules_only() {
    let cases = [
        ("Foo/x.native.ts", "Foo", true),
        ("Foo", "Foo", true),
        ("Foobar/x.native.ts", "Foo", false),
        ("Other/x.native.ts", "Foo", false),
        ("DiscordRPC+", "DiscordRPC", false),
        ("DiscordRPC+/x.native.ts", "DiscordRPC", false),
        ("@s/pq/x.native.ts", "@s/p", false),
        ("@s/p/x.native.ts", "@s/p", true),
    ];
    for (module, name, owned) in cases {
        assert_eq!(
            module_belongs_to(module, &owner(name)),
            owned,
            "{module} by {name}"
        );
    }
}

/// Uninstall clears pending trust by the key's module, which the key must give back whole, a
/// dependency with a `/` of its own included.
#[test]
fn a_pending_trust_key_names_its_module() {
    assert_eq!(
        pending_trust_module("Foo/x.native.ts::fs"),
        "Foo/x.native.ts"
    );
    assert_eq!(pending_trust_module("Foo::dns/promises"), "Foo");
}

/// Uninstall withdraws the plugin's persisted trust. A leftover token must stop reaching exports
/// whose grants were just revoked.
#[test]
fn uninstalling_clears_every_token_the_plugin_held() {
    let a = minted("Gone/one.native.ts", "hash");
    let b = minted("Gone/two.native.ts", "hash");

    clear_native_channels(&CleanupScope::Plugin(owner("Gone")));

    assert!(reached(&a).is_none());
    assert!(reached(&b).is_none());
}

/// Different code is a real supersession: trust is keyed by code hash, and Bun's one slot now holds
/// the new code.
#[test]
fn re_registering_different_code_revokes_the_previous_token() {
    let old = minted("Reload/x.native.ts", "hash-old");
    let new = minted("Reload/x.native.ts", "hash-new");
    assert!(reached(&old).is_none());
    assert_eq!(reached(&new).as_deref(), Some("Reload/x.native.ts"));
}

/// Minting a fresh token per call evicted the one already handed to a concurrent caller, leaving it
/// holding a live success whose channel answered 403.
#[test]
fn the_same_registration_hands_back_the_same_token() {
    let first = minted("Twice/x.native.ts", "hash-same");
    let second = minted("Twice/x.native.ts", "hash-same");
    assert_eq!(first, second);
    assert_eq!(
        reached(&first).as_deref(),
        Some("Twice/x.native.ts"),
        "the token handed to the first caller must stay live"
    );
}

/// An uninstall between a registration's check of its load and its mint took the entry: the token
/// it would put back reaches a module Bun unloaded, and a reinstall's same code would reuse it.
#[test]
fn a_registration_outlived_by_an_uninstall_mints_nothing() {
    let module = "Outlived/x.native.ts";
    let reservation = PendingRegistration::reserve(module, &owner("Outlived")).unwrap();

    clear_native_channels(&CleanupScope::Plugin(owner("Outlived")));

    assert!(reservation.mint("hash").is_err());
    let reinstalled = minted(module, "hash");
    assert_eq!(reached(&reinstalled).as_deref(), Some(module));
}

/// A plugin at its bound re-registering a module it already holds takes no new slot: refusing it
/// would answer a reload with a 403, while a name it does not hold is still refused.
#[test]
fn a_plugin_at_its_bound_can_reserve_a_module_it_already_holds() {
    let names: Vec<String> = (0..MAX_MODULES_PER_PLUGIN)
        .map(|n| format!("ReserveAtBound/{n}.native.ts"))
        .collect();
    let at_bound = owner("ReserveAtBound");
    let held: Vec<_> = names
        .iter()
        .map(|name| PendingRegistration::reserve(name, &at_bound).expect("under the bound"))
        .collect();

    assert!(
        matches!(
            PendingRegistration::reserve("ReserveAtBound/extra.native.ts", &at_bound),
            Err(ReserveRefused::ModuleBound)
        ),
        "a ninth distinct module is refused"
    );
    let again = PendingRegistration::reserve(&names[0], &at_bound);
    assert!(again.is_ok(), "a module already held needs no new slot");

    drop(again);
    drop(held);
}

/// A plugin looping `registerNative` on one name holds a waiter, a dialog answer and a trust write
/// per attempt; the attempts per module are bounded, and a finished attempt gives its place back.
#[test]
fn a_module_cannot_hold_unlimited_attempts() {
    let module = "AttemptBound/x.native.ts";
    let plugin = owner("AttemptBound");
    let held: Vec<_> = (0..MAX_ATTEMPTS_PER_MODULE)
        .map(|_| PendingRegistration::reserve(module, &plugin).expect("under the bound"))
        .collect();

    assert!(matches!(
        PendingRegistration::reserve(module, &plugin),
        Err(ReserveRefused::AttemptBound)
    ));
    drop(held);
    assert!(
        PendingRegistration::reserve(module, &plugin).is_ok(),
        "the places came back"
    );
}

fn entry_with(in_flight: usize, with_channel: bool) -> ModuleEntry {
    let mut entry = ModuleEntry::fresh(owner("Entry"));
    entry.in_flight = in_flight;
    if with_channel {
        entry.channel = Some(Channel {
            token: "t".to_string(),
            code_hash: "h".to_string(),
            calls: 0,
        });
    }
    entry
}

/// The unload goes to every module the scope names, the ones still being acquired as well as the
/// settled ones, and to no module of another plugin or of a plugin whose name merely starts the same.
#[test]
fn a_plugin_scope_names_every_module_it_holds_and_only_those() {
    let mut modules = HashMap::from([
        ("Gone/one.native.ts".to_string(), entry_with(0, true)),
        ("Gone".to_string(), entry_with(1, false)),
        ("Goner/x.native.ts".to_string(), entry_with(0, true)),
        ("Stays/x.native.ts".to_string(), entry_with(0, true)),
    ]);
    let mut gone = remove_scope(&mut modules, &CleanupScope::Plugin(owner("Gone")));
    gone.sort();
    assert_eq!(gone, ["Gone", "Gone/one.native.ts"]);
    let mut kept: Vec<_> = modules.keys().cloned().collect();
    kept.sort();
    assert_eq!(kept, ["Goner/x.native.ts", "Stays/x.native.ts"]);
}

#[test]
fn the_all_scope_names_every_module() {
    let mut modules = HashMap::from([
        ("A/x.native.ts".to_string(), entry_with(0, true)),
        ("B/x.native.ts".to_string(), entry_with(2, false)),
    ]);
    let mut gone = remove_scope(&mut modules, &CleanupScope::All);
    gone.sort();
    assert_eq!(gone, ["A/x.native.ts", "B/x.native.ts"]);
    assert!(modules.is_empty());
}

/// An attempt whose load ended under it gets no channel, yet Bun may already run its code. Its entry
/// is the only handle on that module: the last attempt to let go of it unloads it there.
#[test]
fn an_attempt_that_loaded_a_module_but_got_no_channel_unloads_it_as_it_goes() {
    let module = "Orphan/x.native.ts";
    let loaded = |in_flight: usize, with_channel: bool| {
        let mut entry = entry_with(in_flight, with_channel);
        entry.loaded = Some(Reach::Network);
        entry
    };
    for (what, entry, unloads, kept) in [
        (
            "sent to Bun, no channel",
            loaded(1, false),
            Some(Reach::Network),
            false,
        ),
        ("never sent to Bun", entry_with(1, false), None, false),
        ("a channel came of it", loaded(1, true), None, true),
        (
            "another attempt still holds it",
            loaded(2, false),
            None,
            true,
        ),
    ] {
        let epoch = entry.epoch;
        let mut modules = HashMap::from([(module.to_string(), entry)]);
        assert_eq!(
            release(&mut modules, module, epoch, &owner("Orphan")).unload,
            unloads,
            "{what}"
        );
        assert_eq!(modules.contains_key(module), kept, "{what}");
    }
}

/// A release whose entry an uninstall already cleared must still report whether its plugin holds
/// anything; returning early would leave its process running with no entry to stop it.
#[test]
fn a_stale_release_still_reports_the_owner_gone() {
    let stale = entry_with(1, false);
    let epoch = stale.epoch;
    let mut modules: HashMap<String, ModuleEntry> = HashMap::new();
    let r = release(&mut modules, "Stale/x.native.ts", epoch, &owner("Stale"));
    assert!(r.unload.is_none());
    assert!(
        r.owner_left,
        "no entry left for the owner: its process must go"
    );

    modules.insert("Stale/y.native.ts".to_string(), entry_with(0, true));
    let r = release(&mut modules, "Stale/x.native.ts", epoch, &owner("Stale"));
    assert!(
        !r.owner_left,
        "another module of the owner keeps its process"
    );
}

/// A register queued for Bun marks its module as one Bun may run: unmarked, the attempt's release
/// would leave that module running with nothing to unload it.
#[test]
fn a_module_counts_as_loaded_once_its_register_is_queued() {
    let module = "Queued/x.native.ts";
    let reservation = PendingRegistration::reserve(module, &owner("Queued")).expect("admitted");
    let loaded = || {
        NATIVE_MODULES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(module)
            .and_then(|entry| entry.loaded)
    };

    assert_eq!(loaded(), None, "a reservation alone marked the module");
    assert_eq!(reservation.send_if_current(Reach::Nothing, || Ok(1)), Ok(1));
    assert_eq!(loaded(), Some(Reach::Nothing));
    drop(reservation);
}

/// A network grant given while a module loads sends it to the other process. What it started in the
/// first one would run on there, with no channel left to reach it.
#[test]
fn a_module_sent_to_the_other_process_is_unloaded_from_the_first() {
    let plugin = owner("Moves");
    let (host, mut sent) = crate::native_runtime::Host::recording(plugin.clone(), Reach::Nothing);
    NATIVE_HOSTS
        .ensure(&plugin, Reach::Nothing, move || Ok(host))
        .expect("the table takes the host");
    let reservation = PendingRegistration::reserve("Moves/x.native.ts", &plugin).unwrap();

    for reach in [Reach::Nothing, Reach::Network] {
        reservation.send_if_current(reach, || Ok(())).unwrap();
    }

    let line: serde_json::Value = serde_json::from_str(&sent.try_recv().unwrap()).unwrap();
    assert_eq!(line["type"], "cleanup");
}

/// An uninstall must stop the plugin's process; otherwise its modules would keep running.
#[test]
fn uninstalling_stops_the_plugins_process() {
    let host = crate::native_runtime::Host::detached(owner("Unload"), std::sync::Arc::new(|_| {}));
    let held = host.clone();
    NATIVE_HOSTS
        .ensure(&owner("Unload"), Reach::Network, move || Ok(held))
        .expect("the table takes the host");

    clear_native_channels(&CleanupScope::Plugin(owner("Unload")));

    assert!(
        !host.is_live(),
        "the plugin's process outlived its uninstall"
    );
}

/// A process that dies takes every channel of its plugin: the other one would run on unreachable.
#[test]
fn the_death_of_one_process_ends_the_other() {
    let plugin = owner("Sibling");
    let other = crate::native_runtime::Host::detached(plugin.clone(), std::sync::Arc::new(|_| {}));
    let held = other.clone();
    NATIVE_HOSTS
        .ensure(&plugin, Reach::Network, move || Ok(held))
        .expect("the table takes the host");

    gone::host_gone(plugin, crate::native_runtime::Gone::Exited);

    assert!(!other.is_live());
}

/// The trust dialog can sit open past an uninstall; its retry would then write a register line for
/// a plugin that is gone. Refused here, and nothing is sent.
#[test]
fn a_register_admitted_before_an_uninstall_is_not_sent_after_it() {
    let reservation =
        PendingRegistration::reserve("LateRegister/x.native.ts", &owner("LateRegister"))
            .expect("admitted");
    assert_eq!(reservation.while_current(|_| Ok(1)), Ok(1));

    clear_native_channels(&CleanupScope::Plugin(owner("LateRegister")));

    let mut acted = false;
    let refused = reservation.while_current(|_| {
        acted = true;
        Ok(())
    });
    assert!(refused.is_err());
    assert!(
        !acted,
        "a cleared entry starts no process and sends no line"
    );
}

/// A reinstall makes a new entry under the old name. An attempt admitted for the old one must
/// neither send under the new one nor retire its slot when it finally drops.
#[test]
fn a_reinstall_is_not_taken_for_the_attempt_that_preceded_it() {
    let name = "Reinstall/x.native.ts";
    let stale = PendingRegistration::reserve(name, &owner("Reinstall")).expect("admitted");
    clear_native_channels(&CleanupScope::Plugin(owner("Reinstall")));
    let fresh = PendingRegistration::reserve(name, &owner("Reinstall")).expect("admitted");

    assert!(stale.while_current(|_| Ok(())).is_err());
    assert!(fresh.while_current(|_| Ok(())).is_ok());

    drop(stale);
    let held = NATIVE_MODULES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(name)
        .map(|entry| entry.in_flight);
    assert_eq!(
        held,
        Some(1),
        "the stale attempt left the new entry's count alone"
    );
    drop(fresh);
}

/// Bun's scan runs where plugins run, and its list is a plugin's to shape: only the rows of the
/// closed list reach a dialog, a prompt key or the trust table.
#[test]
fn only_a_known_row_is_ever_asked() {
    for (dependency, row) in [
        ("fs", Some("fs")),
        ("fs/promises", Some("fs")),
        ("https", Some("net")),
        ("dns/promises", Some("net")),
        ("worker_threads", Some("worker_threads")),
        ("child_process", None),
        ("fs::P/x.native.ts", None),
        ("<b>fs</b>", None),
    ] {
        assert_eq!(trust_row(dependency), row, "{dependency}");
    }
}

/// The trust dialog can sit open past a reinstall: its answer, written after the reset, kept a
/// decision for identical bytes. The reset shuts the gate that write asks on the actor.
#[tokio::test]
async fn a_grant_read_before_a_reinstall_is_not_written_after_it() {
    let mut entered = PENDING_TRUST.enter("LateGrant/x.native.ts", "fs", 1);
    entered.answerer.take().expect("opener").answer(vec![true]);
    assert!(recordable(entered.waiting.decide().await).is_some());
    let gate = entered.waiting.gate();
    let mut sc = rusqlite::Connection::open_in_memory().unwrap();
    crate::settings::init_schema(&mut sc).unwrap();

    reset_trust(&mut sc, &owner("LateGrant")).unwrap();

    assert!(!gate.is_open());
}

/// Bun honours grants module by module: a row an older build saved module by module can hold a
/// refusal beside grants, and a plugin serving the granted code again would get the rest.
#[test]
fn a_refused_module_refuses_its_whole_row() {
    let map = |stored: &[(&str, bool)]| -> HashMap<String, bool> {
        stored.iter().map(|(m, g)| (m.to_string(), *g)).collect()
    };
    let net = |granted: bool| -> Vec<(&str, bool)> {
        NETWORK_MODULES.iter().map(|m| (*m, granted)).collect()
    };
    let mut partial = net(true);
    partial[0] = ("net", false);
    let cases = [
        (map(&partial), map(&net(false))),
        (map(&[("net", false)]), map(&net(false))),
        (
            map(&[("fs", true), ("os", false)]),
            map(&[("fs", true), ("os", false)]),
        ),
        (map(&net(true)), map(&net(true))),
    ];
    for (mut stored, expected) in cases {
        let before = stored.clone();
        refuse_whole_rows(&mut stored);
        assert_eq!(stored, expected, "stored {before:?}");
    }
}
