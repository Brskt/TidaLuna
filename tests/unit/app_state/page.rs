//! Tests for `src/app_state/page.rs`, attached to it by `#[path]`.

use super::{PagePhase, PassStood, Ticket};

/// A reload keeps the session, not one plugin of the page: the plugins the old page left waiting
/// on a store move would be injected a second time by the new page's own pass.
#[test]
fn a_new_page_drops_the_plugins_the_old_one_left_waiting() {
    let mut page = PagePhase::default();
    page.next();
    page.wait([("https://x/A".to_string(), "A".to_string())].into());

    page.next();

    assert!(
        page.take_waiting().is_empty(),
        "the old page's waiting plugins carried over"
    );
}

/// A store move's answer loads its plugins only once a pass tried every plugin, counting the rest
/// as live. A later pass that could not prepare one takes that back: the answer after it would
/// load a dependant against a library that never started.
#[test]
fn the_last_pass_of_a_page_says_whether_its_plugins_were_all_tried() {
    let mut page = PagePhase::default();
    let ticket = Ticket {
        epoch: 1,
        page: page.next(),
        signed_out: 0,
    };
    let other = Ticket {
        epoch: 2,
        page: ticket.page,
        signed_out: 0,
    };
    assert_eq!(page.pass_stood(ticket), PassStood::NotYet);

    page.mark_loaded(ticket);
    assert_eq!(page.pass_stood(ticket), PassStood::Completed);
    assert_eq!(
        page.pass_stood(other),
        PassStood::NotYet,
        "a pass of another session vouched for this one"
    );

    page.mark_incomplete(ticket);
    assert_eq!(
        page.pass_stood(ticket),
        PassStood::Incomplete,
        "an earlier complete pass outweighed the later one that could not load everything"
    );
}
