//! Top-level IPC dispatch for `connect.*` channels.
//!
//! Every inbound message is routed to a sub-module by domain
//! (`controller`, `playback`, `queue`, `receiver`, `state`); the bodies
//! stay small and reviewable. Shared concerns (device-command dispatch,
//! WS event forwarding, CEF posting) live in `helpers`.

mod controller;
mod helpers;
mod playback;
mod queue;
mod receiver;
mod state;

pub(crate) use controller::close_connect_flights;
pub(crate) use helpers::{post_emit, post_emit_with_data};
pub(crate) use receiver::{set_receiver_enabled, start_receiver_task};

use crate::app_state::{IpcCallback, IpcMessage};
use crate::connect::receiver::queue::ModeToggle;

/// Whether a fire-and-forget channel has a handler.
enum Dispatched {
    Handled,
    Unknown,
}

/// Fire-and-forget IPC (no callback).
pub(crate) fn handle_connect_ipc(msg: &IpcMessage) {
    if let Dispatched::Unknown = dispatch_fire_and_forget(msg) {
        crate::vprintln!("[connect::ipc] Unknown fire-and-forget: {}", msg.channel);
    }
}

fn dispatch_fire_and_forget(msg: &IpcMessage) -> Dispatched {
    let sub = msg.channel.strip_prefix("connect.").unwrap_or("");
    crate::vprintln!("[connect::ipc] {}", sub);

    match sub {
        "controller.discover" => controller::discover(),
        "controller.refresh" => controller::refresh(),
        "controller.set_auth" => controller::set_auth(msg),
        "receiver.start" => receiver::start(),
        "receiver.stop" => receiver::stop(),
        "receiver.set_always_on" => receiver::set_always_on(msg),
        "receiver.toggle_shuffle" => receiver::toggle_mode(ModeToggle::Shuffle),
        "receiver.cycle_repeat" => receiver::toggle_mode(ModeToggle::Repeat),
        "receiver.end_cast" => receiver::end_cast(msg),
        _ => return Dispatched::Unknown,
    }
    Dispatched::Handled
}

/// Invoke IPC (with callback).
pub(crate) fn handle_connect_invoke(msg: IpcMessage, callback: IpcCallback) {
    let sub = msg
        .channel
        .strip_prefix("connect.")
        .unwrap_or("")
        .to_string();

    match sub.as_str() {
        "get_state" => state::get_state(callback),
        "catch_up_level" => state::catch_up_level(callback),

        "controller.connect" => controller::connect(msg, callback),
        "controller.disconnect" => controller::disconnect(msg, callback),

        "controller.play_or_pause" => playback::play_or_pause(callback),
        "controller.play_next" => playback::play_next(callback),
        "controller.play_previous" => playback::play_previous(callback),
        "controller.refresh_queue" => playback::refresh_queue(callback),
        "controller.seek" => playback::seek(&msg, callback),
        "controller.set_volume" => playback::set_volume(&msg, callback),
        "controller.set_mute" => playback::set_mute(&msg, callback),
        "controller.set_repeat" => playback::set_repeat(&msg, callback),
        "controller.set_shuffle" => playback::set_shuffle(&msg, callback),

        "controller.load_media" => queue::load_media(&msg, callback),
        "controller.load_queue" => queue::load_queue(&msg, callback),
        "controller.select_queue_item" => queue::select_queue_item(&msg, callback),
        "controller.update_quality" => queue::update_quality(&msg, callback),

        // A plugin written for Electron may invoke a fire-and-forget channel; it gets "ok" once
        // its work starts. An unknown channel is refused: "ok" would tell a typo the work was done.
        _ => match dispatch_fire_and_forget(&msg) {
            Dispatched::Handled => crate::ipc::plugin::ipc_callback_ok(&callback, "ok"),
            Dispatched::Unknown => crate::ipc::plugin::ipc_callback_err(
                &callback,
                400,
                &format!("Unknown connect channel: {}", msg.channel),
            ),
        },
    }
}
