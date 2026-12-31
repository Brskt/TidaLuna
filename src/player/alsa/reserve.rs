//! The desktop's protocol to borrow a sound card, `org.freedesktop.ReserveDevice1`: whoever owns
//! the card's name on the session bus may open it. A card opened without that name can lose its
//! outputs in PipeWire for every program, until PipeWire restarts.

use dbus::arg::{PropMap, RefArg, Variant};
use dbus::blocking::Connection;
use dbus::blocking::stdintf::org_freedesktop_dbus::RequestNameReply;
use dbus::channel::{MatchingReceiver, Sender};
use dbus::message::{MatchRule, Message};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const INTERFACE: &str = "org.freedesktop.ReserveDevice1";
const BUS: &str = "org.freedesktop.DBus";
/// Above a sound server's (-20 for WirePlumber, 0 for PulseAudio), under a studio one's (JACK).
const PRIORITY: i32 = 10;
/// How long the holder may take to answer, then to let the name go.
const ANSWER_WAIT: Duration = Duration::from_secs(3);
/// Between two looks at the bus while the card is held. Not shorter: a card given back before
/// WirePlumber asks for it again is lost to every program.
const SERVE_TICK: Duration = Duration::from_millis(50);

/// Why a card was not lent.
#[derive(Debug)]
pub(super) enum Refusal {
    /// Nothing here can lend one: no session bus, or one that keeps the name from this program.
    Unavailable(String),
    /// WirePlumber before 0.5.8 renames the card's outputs each time it gets the card back.
    OldSessionManager,
    /// The program that holds the card keeps it.
    Held(String),
}

/// A card lent to this program, given back on drop: close every PCM of the card first.
pub(super) struct Reservation {
    returned: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    /// Whether another program had the card and let it go.
    pub(super) was_held: bool,
}

impl Reservation {
    /// Asks for ALSA card `card`, shown as `label`, and waits for the answer.
    pub(super) fn take(card: u32, label: &str) -> Result<Self, Refusal> {
        // Without an address libdbus can start a bus of its own.
        if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
            return Err(Refusal::Unavailable("no session bus".into()));
        }
        let returned = Arc::new(AtomicBool::new(false));
        let (answer_tx, answer_rx) = mpsc::channel();
        let (stop, label) = (returned.clone(), label.to_string());
        // The name lasts as long as the connection that owns it, served by this one thread.
        let thread = std::thread::Builder::new()
            .name("card-reservation".into())
            .spawn(move || hold(card, label, &stop, &answer_tx))
            .map_err(|e| Refusal::Unavailable(format!("thread: {e}")))?;
        let answer = answer_rx
            .recv()
            .unwrap_or_else(|_| Err(Refusal::Unavailable("the asking thread died".into())));
        match answer {
            Ok(was_held) => Ok(Self {
                returned,
                thread: Some(thread),
                was_held,
            }),
            Err(refusal) => {
                let _ = thread.join();
                Err(refusal)
            }
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.returned.store(true, Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn hold(
    card: u32,
    label: String,
    returned: &AtomicBool,
    answer: &mpsc::Sender<Result<bool, Refusal>>,
) {
    let name = format!("{INTERFACE}.Audio{card}");
    let path = format!("/org/freedesktop/ReserveDevice1/Audio{card}");
    let bus = match Connection::new_session() {
        Ok(bus) => bus,
        Err(e) => {
            let _ = answer.send(Err(Refusal::Unavailable(e.to_string())));
            return;
        }
    };
    // Served before the name is asked for: its new owner is questioned at once.
    bus.start_receive(
        MatchRule::new_method_call(),
        Box::new(move |call, bus| {
            let _ = bus.send(reply(&call, &label));
            true
        }),
    );
    let taken = ask(&bus, &name, &path);
    let held = taken.is_ok();
    if answer.send(taken).is_err() || !held {
        return;
    }
    while !returned.load(Relaxed) {
        if let Err(e) = bus.process(SERVE_TICK) {
            // The bus is gone, and the name with it: the card is kept until the PCM closes.
            crate::vprintln!("[ALSA]   the session bus went away: {e}");
            return;
        }
    }
    let _ = bus.release_name(name);
}

/// `Ok` once the name is owned: whether another program had it.
fn ask(bus: &Connection, name: &str, path: &str) -> Result<bool, Refusal> {
    let unavailable = |e: dbus::Error| Refusal::Unavailable(e.to_string());
    let owner = owner_of(bus, name);
    if owner
        .as_deref()
        .is_some_and(|owner| is_old_session_manager(bus, owner))
    {
        return Err(Refusal::OldSessionManager);
    }
    // Queued, we get the name the moment its holder drops it. Queuing only after its answer
    // would let WirePlumber take it back in between.
    let place = bus
        .request_name(name, false, false, false)
        .map_err(unavailable)?;
    if matches!(
        place,
        RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner
    ) {
        return Ok(false);
    }
    let holder = bus.with_proxy(name, path, ANSWER_WAIT);
    let answer: Result<(bool,), dbus::Error> =
        holder.method_call(INTERFACE, "RequestRelease", (PRIORITY,));
    let refused = match answer {
        Ok((true,)) if comes_to_us(bus, name) => return Ok(true),
        Ok((true,)) => "it agreed and kept the card".to_string(),
        Ok((false,)) => "it said no".to_string(),
        Err(e) => e.to_string(),
    };
    Err(Refusal::Held(refused))
}

fn comes_to_us(bus: &Connection, name: &str) -> bool {
    let deadline = Instant::now() + ANSWER_WAIT;
    let us = bus.unique_name().to_string();
    while owner_of(bus, name).as_deref() != Some(us.as_str()) {
        if Instant::now() >= deadline || bus.process(Duration::from_millis(10)).is_err() {
            return false;
        }
    }
    true
}

fn owner_of(bus: &Connection, name: &str) -> Option<String> {
    let daemon = bus.with_proxy(BUS, "/org/freedesktop/DBus", ANSWER_WAIT);
    let owner: Result<(String,), dbus::Error> = daemon.method_call(BUS, "GetNameOwner", (name,));
    owner.ok().map(|(owner,)| owner)
}

/// No bus tells WirePlumber's version: read from the library its process has loaded.
fn is_old_session_manager(bus: &Connection, owner: &str) -> bool {
    let daemon = bus.with_proxy(BUS, "/org/freedesktop/DBus", ANSWER_WAIT);
    let pid: Result<(u32,), dbus::Error> =
        daemon.method_call(BUS, "GetConnectionUnixProcessID", (owner,));
    pid.ok()
        .and_then(|(pid,)| std::fs::read_to_string(format!("/proc/{pid}/maps")).ok())
        .is_some_and(|maps| {
            let loaded = |library: &str| maps.contains(&format!("/libwireplumber-{library}."));
            // 0.5.0 and 0.5.1 carry their own number, the ones after them 500 more than theirs.
            loaded("0.4.so")
                || loaded("0.5.so.0.5")
                || (502..508).any(|version| loaded(&format!("0.5.so.0.{version}")))
        })
}

/// Never gives up the card: the listener chose to keep it for the music.
fn reply(call: &Message, label: &str) -> Message {
    let (interface, member) = (call.interface(), call.member());
    let asked = (
        interface.as_deref().unwrap_or(INTERFACE),
        member.as_deref().unwrap_or_default(),
    );
    match asked {
        (INTERFACE, "RequestRelease") => call.method_return().append1(false),
        ("org.freedesktop.DBus.Properties", "GetAll") => call.method_return().append1(
            ["Priority", "ApplicationName", "ApplicationDeviceName"]
                .into_iter()
                .filter_map(|name| Some((name.to_string(), property(name, label)?)))
                .collect::<PropMap>(),
        ),
        ("org.freedesktop.DBus.Properties", "Get") => {
            let (_, name): (Option<&str>, Option<&str>) = call.get2();
            match name.and_then(|name| property(name, label)) {
                Some(value) => call.method_return().append1(value),
                None => unknown(call, "org.freedesktop.DBus.Error.UnknownProperty"),
            }
        }
        ("org.freedesktop.DBus.Introspectable", "Introspect") => {
            call.method_return().append1(DESCRIPTION)
        }
        ("org.freedesktop.DBus.Peer", "Ping") => call.method_return(),
        _ => unknown(call, "org.freedesktop.DBus.Error.UnknownMethod"),
    }
}

fn property(name: &str, label: &str) -> Option<Variant<Box<dyn RefArg>>> {
    let value: Box<dyn RefArg> = match name {
        "Priority" => Box::new(PRIORITY),
        "ApplicationName" => Box::new("TidaLunar".to_string()),
        "ApplicationDeviceName" => Box::new(label.to_string()),
        _ => return None,
    };
    Some(Variant(value))
}

fn unknown(call: &Message, error: &str) -> Message {
    call.error(&error.into(), c"not offered here")
}

const DESCRIPTION: &str = r#"<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN" "http://www.freedesktop.org/standards/dbus/1.0/introspect.dtd">
<node><interface name="org.freedesktop.ReserveDevice1">
<method name="RequestRelease"><arg name="priority" type="i" direction="in"/><arg name="result" type="b" direction="out"/></method>
<property name="Priority" type="i" access="read"/>
<property name="ApplicationName" type="s" access="read"/>
<property name="ApplicationDeviceName" type="s" access="read"/>
</interface></node>"#;
