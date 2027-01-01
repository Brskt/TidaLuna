mod io;
mod schedule;
mod step;

use std::path::PathBuf;

use super::FailureClass;
use super::install::current_target;
use crate::util::closable::{Closable, CloseOnDrop};
use crate::util::slot_pool::SlotPool;
use io::{Io, OnDisk};
use schedule::Why;
use step::Core;

/// Where the decoder stands, as last settled. The supervisor's task is its only writer: the
/// `watch::Sender` lives in that task alone, and nothing else in the process can publish.
#[derive(Debug, Clone, PartialEq)]
enum Phase {
    /// Nothing has been proven yet.
    Starting,
    Downloading,
    Ready(PathBuf),
    Unavailable(Unavailable),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unavailable {
    Off,
    Unsupported,
    Failed(FailureClass),
}

/// Why a cover gets no decoder: what the supervisor published, or a supervisor that is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoDecoder {
    Unavailable(Unavailable),
    /// Never started, or its task ended with the runtime: a step that panics fails `Crashed`.
    Stopped,
}

impl NoDecoder {
    /// A short phrase for the UI, not a log line. `'static`: no cause can be formatted into it.
    pub(crate) fn phrase(self) -> &'static str {
        match self {
            Self::Unavailable(Unavailable::Off) => "video decoding is turned off in settings",
            Self::Unavailable(Unavailable::Unsupported) => {
                "no video codec is published for this platform"
            }
            Self::Unavailable(Unavailable::Failed(class)) => class.phrase(),
            Self::Stopped => "the video codec service has stopped",
        }
    }
}

/// An ask answered from the phase. `Starting` and `Downloading` only outlive a step once the
/// supervisor is gone: a live one answers after it settled.
fn answer(phase: &Phase) -> Result<PathBuf, NoDecoder> {
    match phase {
        Phase::Ready(path) => Ok(path.clone()),
        Phase::Unavailable(u) => Err(NoDecoder::Unavailable(*u)),
        Phase::Starting | Phase::Downloading => Err(NoDecoder::Stopped),
    }
}

/// What the supervisor publishes. `seq` moves with every change; the page keeps the newest of
/// a push and a pull that crossed: they travel different paths.
#[derive(Debug, Clone, PartialEq)]
struct Snapshot {
    seq: u64,
    /// The user's switch, as the backend holds it.
    enabled: bool,
    phase: Phase,
}

/// How a failure gets asked again, as the settings row tells it. A named enum rather than a
/// `retrying` bool: "by itself" and "on the next demand" want different words.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum Recovery {
    Timer,
    OnDemand,
}

impl FailureClass {
    fn recovery(self) -> Recovery {
        match self {
            Self::Network => Recovery::Timer,
            Self::Refused | Self::Corrupt | Self::Disk | Self::Unloadable | Self::Crashed => {
                Recovery::OnDemand
            }
        }
    }
}

/// The page's copy of a [`Snapshot`], with no path and only `'static` text: no cause leaves the
/// process this way either.
#[derive(Debug, PartialEq, serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum PhaseView {
    Starting,
    Off,
    Unsupported,
    Downloading,
    Ready,
    Failed {
        reason: &'static str,
        recovery: Recovery,
    },
}

#[derive(Debug, PartialEq, serde::Serialize)]
pub(crate) struct SnapshotView {
    seq: u64,
    enabled: bool,
    phase: PhaseView,
}

fn view(snapshot: &Snapshot) -> SnapshotView {
    let phase = match snapshot.phase {
        Phase::Starting => PhaseView::Starting,
        Phase::Downloading => PhaseView::Downloading,
        Phase::Ready(_) => PhaseView::Ready,
        Phase::Unavailable(Unavailable::Off) => PhaseView::Off,
        Phase::Unavailable(Unavailable::Unsupported) => PhaseView::Unsupported,
        Phase::Unavailable(Unavailable::Failed(class)) => PhaseView::Failed {
            reason: class.phrase(),
            recovery: class.recovery(),
        },
    };
    SnapshotView {
        seq: snapshot.seq,
        enabled: snapshot.enabled,
        phase,
    }
}

/// The event the page listens to, and the request it pulls with at subscription.
const STATE_CHANNEL: &str = "settings.video_codec_state";

/// A change published before the page listens is lost here; the page's pull at subscription
/// makes up for it.
async fn emit_changes(mut state: tokio::sync::watch::Receiver<Snapshot>) {
    while state.changed().await.is_ok() {
        let view = view(&state.borrow_and_update());
        crate::app_state::emit_ipc_event_with_data(STATE_CHANNEL, &view);
    }
}

enum Wake {
    Ask(tokio::sync::oneshot::Sender<Result<PathBuf, NoDecoder>>),
    Recheck,
    /// A switch waits in the slot. Sent only when the slot goes from empty to filled: at most one
    /// is queued at a time, in the place of a burst's first switch.
    Switch,
}

/// A later switch took the place of this one before the task reached it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Superseded;

/// The answer to one click: the snapshot after the step that took it, or `Superseded`. A sender
/// dropped unanswered means the task is gone.
type SwitchReply = tokio::sync::oneshot::Sender<Result<SnapshotView, Superseded>>;

/// The one switch waiting for the task. A switch is a level: a later one replaces the waiting one,
/// which is answered `Superseded` at once. A click made during a step waits for a step of its own.
/// Closed once the task ends; nobody is left to answer a switch.
type SwitchSlot = std::sync::Arc<Closable<Option<SwitchReply>>>;

/// Held by the task from its creation. However the task ends, even unpolled, the waiting answer
/// is dropped (its click learns the task is gone) and later switches find the slot closed.
type CloseSlot = CloseOnDrop<Option<SwitchReply>, SwitchSlot>;

/// The handle every caller holds. It carries a `Receiver` and the ways to wake the task, never the
/// `Sender`. Its entries are plain `send`, `store` and `notify_one`, callable from CEF's IO
/// thread, the UI thread or a blocking task with no runtime context.
struct Supervisor {
    state: tokio::sync::watch::Receiver<Snapshot>,
    wakes: tokio::sync::mpsc::UnboundedSender<Wake>,
    demand: std::sync::Arc<tokio::sync::Notify>,
    wanted: std::sync::Arc<std::sync::atomic::AtomicBool>,
    slot: SwitchSlot,
}

impl Supervisor {
    fn start<I: Io>(rt: &tokio::runtime::Handle, io: I, wanted: bool) -> Self {
        let (tx, state) = tokio::sync::watch::channel(Snapshot {
            seq: 0,
            enabled: wanted,
            phase: Phase::Starting,
        });
        let (wakes, rx) = tokio::sync::mpsc::unbounded_channel();
        let demand = std::sync::Arc::new(tokio::sync::Notify::new());
        let wanted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(wanted));
        let slot = SwitchSlot::default();
        rt.spawn(supervise(
            Core::new(io),
            tx,
            rx,
            demand.clone(),
            wanted.clone(),
            CloseSlot::new(slot.clone()),
        ));
        Self {
            state,
            wakes,
            demand,
            wanted,
            slot,
        }
    }

    /// A download under way finishes first: the task is busy with it, and `Off` follows.
    fn set_enabled(
        &self,
        on: bool,
    ) -> tokio::sync::oneshot::Receiver<Result<SnapshotView, Superseded>> {
        let (reply, answered) = tokio::sync::oneshot::channel();
        self.wanted.store(on, std::sync::atomic::Ordering::Release);
        let deposited = self.slot.deposit(reply, |waiting, reply| {
            let replaced = waiting.replace(reply);
            if replaced.is_none() {
                let _ = self.wakes.send(Wake::Switch);
            }
            replaced
        });
        match deposited {
            // The replaced click is answered outside the lock.
            Ok(Some(replaced)) => {
                let _ = replaced.send(Err(Superseded));
            }
            Ok(None) => {}
            // The task is gone: dropping `reply` here refuses the click.
            Err(reply) => drop(reply),
        }
        answered
    }

    fn is_ready(&self) -> bool {
        matches!(self.state.borrow().phase, Phase::Ready(_))
    }

    /// Asks share the task's queue: fifty cover jobs at once are one fetch and fifty answers.
    async fn ask(&self) -> Result<PathBuf, NoDecoder> {
        if let Phase::Ready(path) = &self.state.borrow().phase {
            return Ok(path.clone());
        }
        let (reply, answered) = tokio::sync::oneshot::channel();
        if self.wakes.send(Wake::Ask(reply)).is_err() {
            return answer(&self.state.borrow().phase);
        }
        answered
            .await
            .unwrap_or_else(|_| answer(&self.state.borrow().phase))
    }

    /// A page's ask: the demand step runs, and the answer is the snapshot it settled on, whatever
    /// the phase says (the page words the refusal). Only a supervisor that is gone refuses. Beyond
    /// the asks `pool` lets wait, it answers at once with the snapshot as it stands.
    async fn ask_settled_within(&self, pool: &'static SlotPool) -> Result<SnapshotView, NoDecoder> {
        let Some(_waiting) = pool.try_acquire() else {
            return Ok(view(&self.state.borrow()));
        };
        match self.ask().await {
            Ok(_) | Err(NoDecoder::Unavailable(_)) => Ok(view(&self.state.borrow())),
            Err(NoDecoder::Stopped) => Err(NoDecoder::Stopped),
        }
    }

    /// `notify_one` stores a single permit; a burst of requests wakes the task once. Nothing to
    /// wake for unless something failed.
    fn demand(&self) {
        if matches!(
            self.state.borrow().phase,
            Phase::Unavailable(Unavailable::Failed(_))
        ) {
            self.demand.notify_one();
        }
    }

    fn recheck(&self) {
        // A task already gone has nothing to recheck.
        let _ = self.wakes.send(Wake::Recheck);
    }
}

async fn supervise<I: Io>(
    mut core: Core<I>,
    tx: tokio::sync::watch::Sender<Snapshot>,
    mut wakes: tokio::sync::mpsc::UnboundedReceiver<Wake>,
    demand: std::sync::Arc<tokio::sync::Notify>,
    wanted: std::sync::Arc<std::sync::atomic::AtomicBool>,
    close: CloseSlot,
) {
    let wanted = || wanted.load(std::sync::atomic::Ordering::Acquire);
    core.step(&tx, wanted(), Why::Boot).await;
    loop {
        let next_at = core.next_at;
        let timer = async move {
            match next_at {
                Some(t) => tokio::time::sleep_until(t).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            wake = wakes.recv() => match wake {
                None => return,
                Some(Wake::Ask(reply)) => {
                    core.step(&tx, wanted(), Why::Demand).await;
                    let _ = reply.send(answer(&tx.borrow().phase));
                }
                Some(Wake::Recheck) => core.step(&tx, wanted(), Why::Recheck).await,
                Some(Wake::Switch) => {
                    let reply = close.get().with(Option::take);
                    core.step(&tx, wanted(), Why::Switch).await;
                    if let Some(reply) = reply {
                        let _ = reply.send(Ok(view(&tx.borrow())));
                    }
                }
            },
            () = demand.notified() => core.step(&tx, wanted(), Why::Demand).await,
            () = timer => core.step(&tx, wanted(), Why::Timer).await,
        }
    }
}

static SUPERVISOR: std::sync::OnceLock<Supervisor> = std::sync::OnceLock::new();

/// Starts the one supervisor, whatever the switch says: with it off, it answers `Off` and fetches
/// nothing. Fetched at launch, as Firefox does, rather than on the first animated cover: until the
/// library is proven the artwork filter keeps the now-playing view on still covers. Waiting for
/// a cover to ask would leave it still until an album page happened to.
pub(crate) fn start(rt: &tokio::runtime::Handle, enabled: bool) {
    SUPERVISOR.get_or_init(|| {
        let io = OnDisk {
            target: current_target(),
        };
        let supervisor = Supervisor::start(rt, io, enabled);
        rt.spawn(emit_changes(supervisor.state.clone()));
        supervisor
    });
}

/// The page's pull, answered from the published snapshot: a `borrow` and serde, no IO; it
/// does not block the UI thread it runs on. `null` before [`start`], which the page ignores.
pub(crate) fn state_json() -> String {
    SUPERVISOR
        .get()
        .and_then(|supervisor| serde_json::to_string(&view(&supervisor.state.borrow())).ok())
        .unwrap_or_else(|| "null".to_string())
}

/// The artwork filter reads it once per request. False until the library is proven (TIDAL
/// then serves the still cover), and never on a platform or network where it cannot be.
pub(crate) fn is_ready() -> bool {
    SUPERVISOR.get().is_some_and(Supervisor::is_ready)
}

/// The decoder's path for a cover job, fetching it first when the schedule allows.
pub(crate) async fn decoder() -> Result<PathBuf, NoDecoder> {
    match SUPERVISOR.get() {
        Some(supervisor) => supervisor.ask().await,
        None => Err(NoDecoder::Stopped),
    }
}

/// Page asks that may wait on the task at once, a policy value: one per clip a page adopts while
/// the codec is not ready, plus asks the page gave up on. Cover jobs are not counted.
static PAGE_ASKS: SlotPool = SlotPool::new(8);

/// A clip's ask from the page: answered with the settled snapshot after the demand step, or with
/// the snapshot as it stands once [`PAGE_ASKS`] are all waiting.
pub(crate) async fn settled_state() -> Result<SnapshotView, NoDecoder> {
    match SUPERVISOR.get() {
        Some(supervisor) => supervisor.ask_settled_within(&PAGE_ASKS).await,
        None => Err(NoDecoder::Stopped),
    }
}

/// A request the artwork filter armed for: someone wants animated covers. Free unless the codec
/// failed, and then rate-limited by the class's floor.
pub(crate) fn note_demand() {
    if let Some(supervisor) = SUPERVISOR.get() {
        supervisor.demand();
    }
}

/// The user's switch, live. Off keeps the installed file (Firefox removes nothing either); on
/// again only verifies it.
pub(crate) fn set_enabled(
    on: bool,
) -> tokio::sync::oneshot::Receiver<Result<SnapshotView, Superseded>> {
    match SUPERVISOR.get() {
        Some(supervisor) => supervisor.set_enabled(on),
        // Never started: the sender dropped here is the refusal.
        None => tokio::sync::oneshot::channel().1,
    }
}

/// A decode could not load the file the supervisor called ready: verify it again.
pub(crate) fn recheck() {
    if let Some(supervisor) = SUPERVISOR.get() {
        supervisor.recheck();
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/video/codec/supervisor.rs"]
mod tests;
