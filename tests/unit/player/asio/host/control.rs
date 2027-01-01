//! Tests for `src/player/asio/host/control/mod.rs`, attached to it by `#[path]`.
//!
//! The transport states the control thread reports, and the load each one names. Nothing here
//! opens a driver: `ControlCtx::new` holds none, and the transport arms below only ever reach the
//! driver through an `Option` that is empty.

use super::*;

const STREAM: u32 = 7;
/// The seq of the load that opened `STREAM`.
const OPENED_UNDER: u32 = 3;

fn control() -> ControlCtx {
    ControlCtx::new(Arc::new(AtomicU32::new(0)), Normalization::default(), None)
}

/// A control thread that has adopted `STREAM` for the load `OPENED_UNDER`, its announcements
/// already drained.
fn adopted() -> (
    ControlCtx,
    mpsc::Sender<AsioEvent>,
    mpsc::Receiver<AsioEvent>,
) {
    let mut ctx = control();
    let (event_tx, event_rx) = mpsc::channel();
    ctx.adopt_stream_identity(
        &event_tx,
        STREAM,
        OPENED_UNDER,
        44_100,
        2,
        180.0,
        0.0,
        Arc::new(AtomicU64::new(0)),
    );
    while event_rx.try_recv().is_ok() {}
    (ctx, event_tx, event_rx)
}

#[test]
fn an_adopted_stream_reports_its_start_state_under_the_load_that_opened_it() {
    for (start_paused, expected) in [
        (false, PlaybackState::Active),
        (true, PlaybackState::Paused),
    ] {
        let (mut ctx, event_tx, event_rx) = adopted();

        ctx.settle_transport(start_paused, &event_tx);

        assert!(
            matches!(
                event_rx.try_recv(),
                Ok(AsioEvent::StateChange {
                    opened_under: OPENED_UNDER,
                    state
                }) if state == expected
            ),
            "start_paused {start_paused}"
        );
    }
}

#[test]
fn a_pause_for_the_live_stream_reports_the_load_that_opened_it() {
    let (mut ctx, event_tx, event_rx) = adopted();
    ctx.state = AsioState::Playing;

    let exit = ctx.dispatch(AsioCommand::Pause { stream_id: STREAM }, &event_tx);

    assert!(!exit);
    assert!(matches!(ctx.state, AsioState::Paused));
    assert!(matches!(
        event_rx.try_recv(),
        Ok(AsioEvent::StateChange {
            opened_under: OPENED_UNDER,
            state: PlaybackState::Paused
        })
    ));
}

#[test]
fn a_resume_of_the_live_stream_reports_the_load_that_opened_it() {
    let (mut ctx, event_tx, event_rx) = adopted();
    ctx.state = AsioState::Paused;
    ctx.has_buffers = true;

    let exit = ctx.dispatch(AsioCommand::Play { stream_id: STREAM }, &event_tx);

    assert!(!exit);
    assert!(matches!(ctx.state, AsioState::Playing));
    assert!(matches!(
        event_rx.try_recv(),
        Ok(AsioEvent::StateChange {
            opened_under: OPENED_UNDER,
            state: PlaybackState::Active
        })
    ));
}

#[test]
fn a_pause_for_a_stream_not_yet_adopted_is_latched_and_reports_nothing() {
    let (mut ctx, event_tx, event_rx) = adopted();
    ctx.state = AsioState::Playing;

    ctx.dispatch(
        AsioCommand::Pause {
            stream_id: STREAM + 1,
        },
        &event_tx,
    );

    assert_eq!(ctx.pending_transport, Some((STREAM + 1, false)));
    assert!(matches!(ctx.state, AsioState::Playing));
    assert!(
        event_rx.try_recv().is_err(),
        "a latched Pause announced a pause the control thread never made"
    );
}

/// A superseding StartStream during a deferred rebuild re-targets the adopted identity and keeps
/// the armed deadline, and the settle that follows reports the load that superseded.
#[test]
fn a_superseded_adoption_reports_the_load_that_replaced_it() {
    let (mut ctx, event_tx, event_rx) = adopted();
    let armed = Instant::now() + Duration::from_secs(60);
    ctx.state = AsioState::Rebuilding {
        deadline: armed,
        start_paused: true,
    };

    ctx.dispatch(
        AsioCommand::StartStream {
            stream_id: STREAM + 1,
            opened_under: OPENED_UNDER + 1,
            sample_rate: 48_000,
            channels: 2,
            duration_secs: 180.0,
            start_secs: 0.0,
            start_paused: false,
            consumed: Arc::new(AtomicU64::new(0)),
            cancel: Arc::new(AtomicBool::new(false)),
            gains: TrackGains::UNITY,
        },
        &event_tx,
    );

    assert!(matches!(
        ctx.state,
        AsioState::Rebuilding { deadline, start_paused: false } if deadline == armed
    ));
    while event_rx.try_recv().is_ok() {}
    ctx.settle_transport(false, &event_tx);

    assert!(matches!(
        event_rx.try_recv(),
        Ok(AsioEvent::StateChange {
            opened_under,
            state: PlaybackState::Active
        }) if opened_under == OPENED_UNDER + 1
    ));
}
