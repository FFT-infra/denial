//! KDE Input Method Panel (`org.kde.impanel` / `org.kde.impanel2`) D-Bus bridge.
//!
//! When the built-in software keyboard panel is visible, deniald dynamically
//! claims `org.kde.impanel` on the session bus so Fcitx5 routes preedit text
//! and candidate lists into the OSK strip instead of opening a floating popup.
//! Releasing `org.kde.impanel` after deactivation lets Fcitx5 fall back to its
//! floating popup automatically when using a physical keyboard.

use std::collections::VecDeque;
use std::error::Error;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use smithay::reexports::calloop::channel::{Channel, Sender, channel};
use tracing::{debug, info, warn};
use zbus::blocking::Connection;
use zbus::blocking::connection::Builder as ConnectionBuilder;

pub(super) const CONTROL_CHANNEL: &str = "denial/kimpanel";
pub(super) const STATE_CHANNEL: &std::ffi::CStr = c"denial/kimpanel_state";

const SERVICE_NAME: &str = "org.kde.impanel";
const OBJECT_PATH: &str = "/org/kde/impanel";
const IMPANEL_IFACE: &str = "org.kde.impanel";
const IMPANEL2_IFACE: &str = "org.kde.impanel2";
const FCITX_IM_IFACE: &str = "org.kde.kimpanel.inputmethod";
const FCITX_DBUS_NAME: &str = "org.fcitx.Fcitx5";

const MAX_COMMAND_QUEUE: usize = 64;
const MAX_COMMAND_BYTES: usize = 512;
const MAX_CANDIDATES: usize = 64;
const MAX_TEXT_BYTES: usize = 512;
const RELEASE_GRACE: Duration = Duration::from_millis(300);

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub(super) struct Snapshot {
    pub(super) visible: bool,
    pub(super) preedit: String,
    pub(super) aux: String,
    pub(super) candidates: Vec<String>,
    pub(super) labels: Vec<String>,
    pub(super) cursor: i32,
    pub(super) has_prev: bool,
    pub(super) has_next: bool,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Command {
    Read,
    SetActive { active: bool },
    Select { index: i32 },
    PageUp,
    PageDown,
}

impl Command {
    fn valid(&self) -> bool {
        match self {
            Self::Select { index } => *index >= 0 && *index < i32::try_from(MAX_CANDIDATES).unwrap_or(64),
            Self::Read | Self::SetActive { .. } | Self::PageUp | Self::PageDown => true,
        }
    }
}

pub(super) fn enqueue(queue: &mut VecDeque<Command>, bytes: &[u8]) {
    let command = (bytes.len() <= MAX_COMMAND_BYTES)
        .then(|| serde_json::from_slice::<Command>(bytes).ok())
        .flatten();
    let Some(command) = command.filter(Command::valid) else {
        return;
    };
    if queue.len() >= MAX_COMMAND_QUEUE {
        queue.pop_front();
    }
    queue.push_back(command);
}

#[derive(Default)]
struct InnerState {
    panel_active: bool,
    lookup_visible: bool,
    preedit_visible: bool,
    aux_visible: bool,
    preedit: String,
    aux: String,
    candidates: Vec<String>,
    labels: Vec<String>,
    cursor: i32,
    has_prev: bool,
    has_next: bool,
    last_sent: Option<Snapshot>,
}

impl InnerState {
    fn snapshot(&self) -> Snapshot {
        if !self.panel_active {
            return Snapshot::default();
        }
        let preedit = if self.preedit_visible {
            self.preedit.clone()
        } else {
            String::new()
        };
        let aux = if self.aux_visible {
            self.aux.clone()
        } else {
            String::new()
        };
        let (candidates, labels, cursor, has_prev, has_next) = if self.lookup_visible {
            (
                self.candidates.clone(),
                self.labels.clone(),
                self.cursor,
                self.has_prev,
                self.has_next,
            )
        } else {
            (Vec::new(), Vec::new(), -1, false, false)
        };
        let visible = !candidates.is_empty() || !preedit.is_empty() || !aux.is_empty();
        Snapshot {
            visible,
            preedit,
            aux,
            candidates,
            labels,
            cursor,
            has_prev,
            has_next,
        }
    }

    fn clear_content(&mut self) {
        self.lookup_visible = false;
        self.preedit_visible = false;
        self.aux_visible = false;
        self.preedit.clear();
        self.aux.clear();
        self.candidates.clear();
        self.labels.clear();
        self.cursor = -1;
        self.has_prev = false;
        self.has_next = false;
    }
}

struct SharedState {
    inner: Mutex<InnerState>,
    sender: Sender<Snapshot>,
    stopping: AtomicBool,
}

impl SharedState {
    fn new(sender: Sender<Snapshot>) -> Self {
        Self {
            inner: Mutex::new(InnerState::default()),
            sender,
            stopping: AtomicBool::new(false),
        }
    }

    fn update(&self, mutate: impl FnOnce(&mut InnerState)) {
        if self.stopping.load(Ordering::Acquire) {
            return;
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        mutate(&mut inner);
        let next = inner.snapshot();
        if inner.last_sent.as_ref() != Some(&next) {
            inner.last_sent = Some(next.clone());
            drop(inner);
            let _ = self.sender.send(next);
            crate::loop_wake::wake();
        }
    }

    fn resend(&self) {
        let next = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let snapshot = inner.snapshot();
            inner.last_sent = Some(snapshot.clone());
            snapshot
        };
        let _ = self.sender.send(next);
        crate::loop_wake::wake();
    }

    fn is_panel_active(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .panel_active
    }
}

fn clamp_text(text: String) -> String {
    if text.len() <= MAX_TEXT_BYTES {
        return text;
    }
    let mut end = MAX_TEXT_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

struct ImpanelV1;

#[zbus::interface(name = "org.kde.impanel", introspection_docs = false)]
impl ImpanelV1 {
    #[allow(dead_code)]
    #[zbus(signal, name = "PanelCreated")]
    async fn panel_created(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;

    #[allow(dead_code)]
    #[zbus(signal, name = "SelectCandidate")]
    async fn select_candidate(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        index: i32,
    ) -> zbus::Result<()>;

    #[allow(dead_code)]
    #[zbus(signal, name = "LookupTablePageUp")]
    async fn lookup_table_page_up(
        emitter: &zbus::object_server::SignalEmitter<'_>,
    ) -> zbus::Result<()>;

    #[allow(dead_code)]
    #[zbus(signal, name = "LookupTablePageDown")]
    async fn lookup_table_page_down(
        emitter: &zbus::object_server::SignalEmitter<'_>,
    ) -> zbus::Result<()>;
}

struct ImpanelV2 {
    shared: Arc<SharedState>,
}

#[zbus::interface(name = "org.kde.impanel2", introspection_docs = false)]
impl ImpanelV2 {
    #[zbus(name = "SetLookupTable")]
    #[allow(clippy::too_many_arguments, reason = "org.kde.impanel2 D-Bus signature")]
    fn set_lookup_table(
        &self,
        labels: Vec<String>,
        texts: Vec<String>,
        _attrs: Vec<String>,
        has_prev: bool,
        has_next: bool,
        cursor: i32,
        _layout: i32,
    ) {
        let candidates = texts
            .into_iter()
            .take(MAX_CANDIDATES)
            .map(clamp_text)
            .collect::<Vec<_>>();
        let labels = labels
            .into_iter()
            .take(candidates.len())
            .map(clamp_text)
            .collect::<Vec<_>>();
        self.shared.update(|inner| {
            inner.candidates = candidates;
            inner.labels = labels;
            inner.has_prev = has_prev;
            inner.has_next = has_next;
            inner.cursor = cursor;
        });
    }

    #[zbus(name = "SetRelativeSpotRect")]
    fn set_relative_spot_rect(&self, _x: i32, _y: i32, _w: i32, _h: i32) {}

    #[zbus(name = "SetRelativeSpotRectV2")]
    fn set_relative_spot_rect_v2(&self, _x: i32, _y: i32, _w: i32, _h: i32, _scale: f64) {}

    #[zbus(name = "SetSpotRect")]
    fn set_spot_rect(&self, _x: i32, _y: i32, _w: i32, _h: i32) {}

    #[allow(dead_code)]
    #[zbus(signal, name = "PanelCreated2")]
    async fn panel_created2(emitter: &zbus::object_server::SignalEmitter<'_>) -> zbus::Result<()>;
}

enum WorkerCommand {
    SetPanelActive(bool),
    Reannounce,
    Select(i32),
    PageUp,
    PageDown,
    Read,
    Stop,
}

pub(super) struct KimpanelService {
    commands: SyncSender<WorkerCommand>,
    shared: Arc<SharedState>,
    worker: Option<JoinHandle<()>>,
}

impl KimpanelService {
    pub(super) fn start() -> Result<(Self, Channel<Snapshot>), Box<dyn Error>> {
        let (sender, source) = channel();
        let shared = Arc::new(SharedState::new(sender));
        let (commands_tx, commands_rx) = mpsc::sync_channel(MAX_COMMAND_QUEUE);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);

        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("denial-kimpanel".to_owned())
            .spawn(move || {
                run_worker(commands_rx, worker_shared, ready_tx);
            })?;

        match ready_rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(message)) => return Err(message.into()),
            Err(_) => return Err("kimpanel worker stopped during startup".into()),
        }

        let listener_shared = Arc::clone(&shared);
        if let Err(error) = thread::Builder::new()
            .name("denial-kimpanel-sig".to_owned())
            .spawn(move || {
                if let Err(error) = listen_fcitx_signals(&listener_shared) {
                    debug!(%error, "kimpanel signal listener ended");
                }
            })
        {
            warn!(%error, "could not start kimpanel signal listener");
        }

        let watcher_shared = Arc::clone(&shared);
        let watcher_tx = commands_tx.clone();
        if let Err(error) = thread::Builder::new()
            .name("denial-kimpanel-im".to_owned())
            .spawn(move || {
                if let Err(error) = watch_fcitx_owner(&watcher_shared, &watcher_tx) {
                    debug!(%error, "kimpanel owner watcher ended");
                }
            })
        {
            warn!(%error, "could not start kimpanel owner watcher");
        }

        Ok((
            Self {
                commands: commands_tx,
                shared,
                worker: Some(worker),
            },
            source,
        ))
    }

    pub(super) fn set_panel_active(&self, active: bool) {
        let _ = self.commands.try_send(WorkerCommand::SetPanelActive(active));
    }

    pub(super) fn request_snapshot(&self) {
        let _ = self.commands.try_send(WorkerCommand::Read);
    }

    pub(super) fn select_candidate(&self, index: i32) {
        let _ = self.commands.try_send(WorkerCommand::Select(index));
    }

    pub(super) fn page_up(&self) {
        let _ = self.commands.try_send(WorkerCommand::PageUp);
    }

    pub(super) fn page_down(&self) {
        let _ = self.commands.try_send(WorkerCommand::PageDown);
    }
}

impl Drop for KimpanelService {
    fn drop(&mut self) {
        self.shared.stopping.store(true, Ordering::Release);
        let _ = self.commands.send(WorkerCommand::Stop);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn run_worker(
    commands: Receiver<WorkerCommand>,
    shared: Arc<SharedState>,
    ready: SyncSender<Result<(), String>>,
) {
    let connection = match ConnectionBuilder::session()
        .and_then(|builder| builder.serve_at(OBJECT_PATH, ImpanelV1))
        .and_then(|builder| {
            builder.serve_at(
                OBJECT_PATH,
                ImpanelV2 {
                    shared: Arc::clone(&shared),
                },
            )
        })
        .and_then(ConnectionBuilder::build)
    {
        Ok(connection) => connection,
        Err(error) => {
            let _ = ready.send(Err(format!(
                "could not connect kimpanel to the session bus: {error}"
            )));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    info!("Denial kimpanel D-Bus object server ready");

    let mut owns_name = false;
    let mut release_deadline: Option<Instant> = None;

    loop {
        let received = match release_deadline {
            Some(deadline) => {
                commands.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            }
            None => commands.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };

        match received {
            Ok(WorkerCommand::SetPanelActive(true)) => {
                release_deadline = None;
                shared.update(|inner| {
                    inner.panel_active = true;
                });
                if !owns_name {
                    match connection.request_name(SERVICE_NAME) {
                        Ok(_) => {
                            owns_name = true;
                            info!(service = SERVICE_NAME, "claimed kimpanel service name");
                            emit_panel_created(&connection);
                        }
                        Err(error) => {
                            warn!(%error, "could not claim org.kde.impanel on the session bus");
                        }
                    }
                }
            }
            Ok(WorkerCommand::Reannounce) => {
                if owns_name && shared.is_panel_active() {
                    emit_panel_created(&connection);
                    debug!("re-announced kimpanel to fcitx5");
                }
            }
            Ok(WorkerCommand::SetPanelActive(false)) => {
                shared.update(|inner| {
                    inner.panel_active = false;
                    inner.clear_content();
                });
                if owns_name && release_deadline.is_none() {
                    release_deadline = Some(Instant::now() + RELEASE_GRACE);
                }
            }
            Ok(WorkerCommand::Select(index)) => {
                if owns_name
                    && shared.is_panel_active()
                    && let Err(error) = connection.emit_signal(
                        None::<&str>,
                        OBJECT_PATH,
                        IMPANEL_IFACE,
                        "SelectCandidate",
                        &(index,),
                    )
                {
                    warn!(index, %error, "failed to emit kimpanel SelectCandidate");
                }
            }
            Ok(WorkerCommand::PageUp) => {
                if owns_name
                    && shared.is_panel_active()
                    && let Err(error) = connection.emit_signal(
                        None::<&str>,
                        OBJECT_PATH,
                        IMPANEL_IFACE,
                        "LookupTablePageUp",
                        &(),
                    )
                {
                    warn!(%error, "failed to emit kimpanel LookupTablePageUp");
                }
            }
            Ok(WorkerCommand::PageDown) => {
                if owns_name
                    && shared.is_panel_active()
                    && let Err(error) = connection.emit_signal(
                        None::<&str>,
                        OBJECT_PATH,
                        IMPANEL_IFACE,
                        "LookupTablePageDown",
                        &(),
                    )
                {
                    warn!(%error, "failed to emit kimpanel LookupTablePageDown");
                }
            }
            Ok(WorkerCommand::Read) => {
                shared.resend();
            }
            Ok(WorkerCommand::Stop) | Err(RecvTimeoutError::Disconnected) => {
                if owns_name {
                    let _ = connection.release_name(SERVICE_NAME);
                }
                break;
            }
            Err(RecvTimeoutError::Timeout) => {
                release_deadline = None;
                if owns_name && !shared.is_panel_active() {
                    match connection.release_name(SERVICE_NAME) {
                        Ok(_) => {
                            owns_name = false;
                            info!(service = SERVICE_NAME, "released kimpanel service name");
                        }
                        Err(error) => {
                            warn!(%error, "failed to release org.kde.impanel");
                        }
                    }
                }
            }
        }
    }
}

fn emit_panel_created(connection: &Connection) {
    let _ = connection.emit_signal(None::<&str>, OBJECT_PATH, IMPANEL_IFACE, "PanelCreated", &());
    let _ = connection.emit_signal(
        None::<&str>,
        OBJECT_PATH,
        IMPANEL2_IFACE,
        "PanelCreated2",
        &(),
    );
}

fn watch_fcitx_owner(
    shared: &SharedState,
    commands: &SyncSender<WorkerCommand>,
) -> zbus::Result<()> {
    let bus = Connection::session()?;
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.DBus")?
        .member("NameOwnerChanged")?
        .arg(0, FCITX_DBUS_NAME)?
        .build();
    for message in zbus::blocking::MessageIterator::for_match_rule(rule, &bus, None)? {
        if shared.stopping.load(Ordering::Acquire) {
            return Ok(());
        }
        let message = message?;
        if let Ok((name, _old_owner, new_owner)) =
            message.body().deserialize::<(String, String, String)>()
            && name == FCITX_DBUS_NAME
            && !new_owner.is_empty()
            && shared.is_panel_active()
        {
            let _ = commands.try_send(WorkerCommand::Reannounce);
        }
    }
    Ok(())
}

fn listen_fcitx_signals(shared: &SharedState) -> zbus::Result<()> {
    let bus = Connection::session()?;
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(FCITX_IM_IFACE)?
        .build();
    for message in zbus::blocking::MessageIterator::for_match_rule(rule, &bus, None)? {
        if shared.stopping.load(Ordering::Acquire) {
            return Ok(());
        }
        let message = message?;
        let header = message.header();
        let Some(member) = header.member() else {
            continue;
        };
        match member.as_str() {
            "ShowLookupTable" => {
                if let Ok(visible) = message.body().deserialize::<bool>() {
                    shared.update(|inner| {
                        inner.lookup_visible = visible;
                    });
                }
            }
            "ShowPreedit" => {
                if let Ok(visible) = message.body().deserialize::<bool>() {
                    shared.update(|inner| {
                        inner.preedit_visible = visible;
                    });
                }
            }
            "ShowAux" => {
                if let Ok(visible) = message.body().deserialize::<bool>() {
                    shared.update(|inner| {
                        inner.aux_visible = visible;
                    });
                }
            }
            "UpdatePreeditText" => {
                if let Ok((text, _attr)) = message.body().deserialize::<(String, String)>() {
                    let clamped = clamp_text(text);
                    shared.update(|inner| {
                        inner.preedit = clamped;
                    });
                }
            }
            "UpdateAux" => {
                if let Ok((text, _attr)) = message.body().deserialize::<(String, String)>() {
                    let clamped = clamp_text(text);
                    shared.update(|inner| {
                        inner.aux = clamped;
                    });
                }
            }
            "UpdateLookupTableCursor" => {
                if let Ok(cursor) = message.body().deserialize::<i32>() {
                    shared.update(|inner| {
                        inner.cursor = cursor;
                    });
                }
            }
            "Enable" => {
                if let Ok(false) = message.body().deserialize::<bool>() {
                    shared.update(|inner| {
                        inner.clear_content();
                    });
                }
            }
            _ => {}
        }
    }
    Ok(())
}
