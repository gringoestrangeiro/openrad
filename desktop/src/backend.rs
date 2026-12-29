use crate::storage::{self, Paths, Settings};
use anyhow::{ensure, Context, Result};
use openrad::{
    chat::ChatRequest,
    daemon::{CustomServer, ServicePreferencePatch, ServicePreferences},
    i18n::LanguagePreference,
    output::ReportDirectory,
    protocol::Identity,
    runtime,
    session::{ProvisionProgress, Session},
};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

/// How often the desktop returns freed heap pages to the operating system.
#[cfg(unix)]
const MEMORY_TRIM_INTERVAL: Duration = Duration::from_secs(30);
#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    Loading,
    Disconnected,
    Provisioning,
    Resetting,
    Connecting,
    Connected,
    Disconnecting,
    Error,
}
impl Phase {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Loading => "Loading",
            Self::Disconnected => "Disconnected",
            Self::Provisioning => "Provisioning",
            Self::Resetting => "Resetting",
            Self::Connecting => "Connecting",
            Self::Connected => "Connected",
            Self::Disconnecting => "Disconnecting",
            Self::Error => "Error",
        }
    }
}
#[derive(Clone)]
pub enum Notice {
    Phase(Phase, String),
    Identity {
        rid: u64,
        name: String,
    },
    /// The active server has no saved identity yet.
    NoIdentity,
    /// The active server's identity could not be read.
    IdentityUnavailable,
    /// The server this profile uses; None is the official server.
    Server(Option<CustomServer>),
    Settings(Settings),
    Engine(runtime::Update),
    Stopped,
    CloseBlocked(String),
    ReplacementPending(bool),
    Release(openrad::releases::Release),
    DiagnosticBundle(Result<String, String>),
    CatalogGeneration(Option<u64>),
    CatalogResult {
        id: Option<u64>,
        generation: Option<u64>,
        query: String,
        networks: Vec<openrad::protocol::PublicNetwork>,
        cursor: u64,
        append: bool,
    },
    SearchFailed {
        id: Option<u64>,
        query: String,
        message: String,
    },
    NodeName(String),
    ConnectionPreferences(Settings),
    BroadcastPreference(runtime::BroadcastSelection),
    BlockList(runtime::BlockList),
    Chat(ChatNotice),
}
/// Chat replies and events. Chat uses the service's own commands and event
/// polling, so it never waits behind network operations or status polls.
#[derive(Clone, Debug)]
pub enum ChatNotice {
    Reply {
        request: ChatRequest,
        ok: bool,
        message: String,
        data: serde_json::Value,
    },
    Events(Vec<serde_json::Value>),
}
pub enum Action {
    Connect,
    Disconnect,
    ResetIdentity,
    /// Switch to a custom server, or back to the official one with None.
    SetServer(Option<ServerChoice>),
    Save {
        next: Settings,
        previous: Settings,
    },
    BroadcastPeers {
        targets: Vec<String>,
        exclude: bool,
    },
    StealthBlock(openrad::daemon::BlockChange),
    Import(PathBuf),
    Engine(runtime::Command),
    DiagnosticBundle,
    Chat(ChatRequest),
    Shutdown,
}
/// A custom server entered in Settings. The modulus file may be omitted when
/// switching back to a server whose modulus this profile already holds.
pub struct ServerChoice {
    pub host: std::net::Ipv4Addr,
    pub port: u16,
    pub modulus: Option<PathBuf>,
}
/// Coalesce consecutive state snapshots while preserving phase/operation order.
#[derive(Clone, Default)]
pub struct Notices(Arc<Mutex<VecDeque<Notice>>>);
impl Notices {
    /// The queue holds plain notices; if a producer panicked while holding the
    /// lock, the UI thread must keep running rather than panic on every poll.
    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<Notice>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    pub(crate) fn send(&self, notice: Notice) {
        let replaced = {
            let mut queue = self.lock();
            let can_replace = match (&notice, queue.back()) {
                (
                    Notice::Engine(runtime::Update::State(_)),
                    Some(Notice::Engine(runtime::Update::State(_))),
                ) => true,
                (Notice::Phase(phase, message), Some(Notice::Phase(old_phase, old_message))) => {
                    phase == old_phase && message == old_message
                }
                _ => false,
            };
            if can_replace {
                // Drop superseded data outside the lock, including large
                // snapshots. Operation results and phase transitions remain
                // strictly ordered and are never silently discarded.
                queue
                    .back_mut()
                    .map(|previous| std::mem::replace(previous, notice))
            } else {
                queue.push_back(notice);
                None
            }
        };
        // Large rosters are freed after unlocking, so producers/consumers never
        // wait for all of a superseded snapshot's strings and maps to be freed.
        drop(replaced);
    }
    pub fn try_iter(&self) -> std::collections::vec_deque::IntoIter<Notice> {
        std::mem::take(&mut *self.lock()).into_iter()
    }
}
pub struct Backend {
    sender: Sender<Action>,
    pub notices: Notices,
    cancel: Cancellation,
    update_stop: Arc<AtomicBool>,
}
#[derive(Clone, Default)]
struct Cancellation {
    connection: Arc<AtomicBool>,
    replacement: Arc<AtomicBool>,
}
impl Backend {
    #[cfg(test)]
    pub fn fixture() -> Self {
        Self::recording_fixture().0
    }
    #[cfg(test)]
    pub fn recording_fixture() -> (Self, Receiver<Action>) {
        let (sender, receiver) = mpsc::channel();
        (
            Self {
                sender,
                notices: Notices::default(),
                cancel: Cancellation::default(),
                update_stop: Arc::new(AtomicBool::new(false)),
            },
            receiver,
        )
    }
    pub fn spawn(
        paths: Paths,
        import: Option<PathBuf>,
        language_override: Option<LanguagePreference>,
        options: runtime::Options,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let (sender, actions) = mpsc::channel();
        let notices = Notices::default();
        let updates = notices.clone();
        let cancel = Cancellation::default();
        let worker_cancel = cancel.clone();
        let release_notices = notices.clone();
        let update_stop = Arc::new(AtomicBool::new(false));
        let update_cancel = update_stop.clone();
        let wake = Arc::new(wake);
        let release_wake = wake.clone();
        thread::spawn(move || {
            while !update_cancel.load(Ordering::Relaxed) {
                if let Ok(Some(release)) = openrad::releases::latest(env!("CARGO_PKG_VERSION")) {
                    release_notices.send(Notice::Release(release));
                    release_wake();
                }
                let until = Instant::now() + openrad::releases::CHECK_INTERVAL;
                while !update_cancel.load(Ordering::Relaxed) && Instant::now() < until {
                    thread::sleep(Duration::from_millis(250));
                }
            }
        });
        thread::spawn(move || {
            let report = {
                let wake = wake.clone();
                move |n| {
                    updates.send(n);
                    wake();
                }
            };
            manager(
                paths,
                import,
                language_override,
                options,
                actions,
                worker_cancel,
                Arc::new(report),
            );
        });
        Self {
            sender,
            notices,
            cancel,
            update_stop,
        }
    }
    pub fn send(&self, action: Action) {
        match action {
            Action::Connect => self.cancel.connection.store(false, Ordering::Relaxed),
            Action::ResetIdentity => {
                self.cancel.connection.store(true, Ordering::Relaxed);
                self.cancel.replacement.store(false, Ordering::Relaxed);
            }
            Action::Disconnect | Action::Shutdown => {
                self.cancel.connection.store(true, Ordering::Relaxed);
                self.cancel.replacement.store(true, Ordering::Relaxed);
            }
            _ => {}
        }
        let _ = self.sender.send(action);
    }
}
impl Drop for Backend {
    fn drop(&mut self) {
        self.update_stop.store(true, Ordering::Relaxed);
        self.send(Action::Shutdown);
    }
}
type Report = Arc<dyn Fn(Notice) + Send + Sync>;
/// Fresh profiles must finish onboarding before background auto-connect.
fn should_autoconnect(settings: &Settings, identity_ready: bool, service_running: bool) -> bool {
    settings.onboarding_complete && settings.auto_connect && identity_ready && !service_running
}

#[cfg(test)]
fn reconnect_delay(settings: &Settings, attempt: u32) -> Duration {
    Duration::from_secs(
        settings
            .reconnect_base_delay_seconds
            .saturating_mul(1u64 << attempt.saturating_sub(1).min(9))
            .min(300),
    )
}
fn manager(
    paths: Paths,
    import: Option<PathBuf>,
    language_override: Option<LanguagePreference>,
    mut options: runtime::Options,
    actions: Receiver<Action>,
    cancel: Cancellation,
    report: Report,
) {
    use openrad::daemon::{self, DataDir, Request};
    let dir = match DataDir::open(Some(paths.directory.clone())) {
        Ok(dir) => dir,
        Err(error) => {
            report(Notice::Phase(Phase::Error, error.to_string()));
            report(Notice::Stopped);
            return;
        }
    };
    let executable = options.helper.take().unwrap_or_else(|| {
        std::env::current_exe()
            .unwrap_or_default()
            .with_file_name(if cfg!(windows) {
                "openrad.exe"
            } else {
                "openrad"
            })
    });
    #[cfg(windows)]
    let dir = dir.with_service_executable(&executable);
    crate::startup_log::checkpoint(crate::startup_log::Stage::BackendSettings);
    let mut settings = match paths.settings() {
        Ok(settings) => settings,
        Err(_) => {
            report(Notice::Phase(
                Phase::Error,
                "Settings could not be loaded. Repair settings.json and restart.".into(),
            ));
            report(Notice::Stopped);
            return;
        }
    };
    if let Some(language) = language_override {
        settings.language = language;
    }
    let mut broadcast_selection = runtime::BroadcastSelection::All;
    let mut blocked = runtime::BlockList::new();
    if dir.path.join("service.json").exists() {
        match dir.preferences() {
            Ok(preferences) => {
                apply_service_preferences(&mut settings, &preferences);
                broadcast_selection = preferences.broadcast_selection();
                blocked = preferences.blocked.clone();
            }
            Err(error) => {
                report(Notice::Phase(Phase::Error, error.to_string()));
                report(Notice::Stopped);
                return;
            }
        }
    }
    if let Some(traffic_peers) = options.traffic_peers.clone() {
        if service_status(&dir).is_ok() {
            let request = Request::PatchPreferences {
                patch: ServicePreferencePatch {
                    traffic_peers: Some(traffic_peers),
                    ..Default::default()
                },
            };
            if let Err(error) = checked_request(&dir, &request) {
                report(Notice::Phase(Phase::Error, error.to_string()));
                report(Notice::Stopped);
                return;
            }
        }
    }
    let mut identity = None;
    let mut replacement = storage::Replacement::default();
    let mut service_running = service_status(&dir).is_ok();
    let loaded = (|| -> Result<()> {
        crate::startup_log::checkpoint(crate::startup_log::Stage::BackendVault);
        crate::startup_log::checkpoint(crate::startup_log::Stage::BackendIdentity);
        if dir.identity_file_present() {
            identity = Some(dir.load_identity()?);
        } else if !service_running {
            identity = if import.is_some() {
                storage::load_for_import(&paths.entry(&dir)?)?
            } else {
                storage::load(&paths.entry(&dir)?)?
            };
        }
        if let Some(path) = import {
            let imported = Identity::load(&path)?;
            ensure!(!service_running, "Disconnect before importing an identity");
            identity = Some(import_identity(&paths, &dir, imported)?);
        }
        if let Some(id) = &identity {
            settings.node_name = id.node_name.clone();
            report(Notice::Identity {
                rid: id.rid,
                name: id.node_name.clone(),
            });
        }
        Ok(())
    })();
    crate::startup_log::checkpoint(crate::startup_log::Stage::BackendIdentityReady);
    crate::startup_log::checkpoint(crate::startup_log::Stage::BackendReady);
    let mut persisted = identity.is_some();
    let mut current_server = dir.server();
    let mut shown_server = current_server.clone();
    report(Notice::Server(current_server.clone()));
    report(Notice::Settings(settings.clone()));
    report(Notice::BroadcastPreference(broadcast_selection.clone()));
    report(Notice::BlockList(blocked.clone()));
    if let Err(error) = &loaded {
        report(Notice::Phase(Phase::Error, error.to_string()));
    } else if !service_running {
        report(Notice::Phase(
            Phase::Disconnected,
            "Ready when you are".into(),
        ));
    }
    let operation = |result: Result<()>| {
        if let Err(error) = result {
            report(Notice::Engine(runtime::Update::Operation {
                message: format!("{error:#}"),
                error: true,
            }));
        }
    };
    // Implicit logon-task registration runs at most once per frontend session;
    // explicit Settings changes always apply.
    #[cfg(windows)]
    let mut startup_task_checked = false;
    #[cfg(windows)]
    if loaded.is_ok() {
        operation(register_startup_task_once(
            &paths,
            &settings,
            persisted || (service_running && dir.load_identity().is_ok()),
            &mut startup_task_checked,
        ));
    }
    let mut connect = should_autoconnect(&settings, loaded.is_ok(), service_running);
    let mut chat_poller: Option<Arc<AtomicBool>> = None;
    let mut next_status = Instant::now();
    #[cfg(unix)]
    let mut next_trim = Instant::now() + MEMORY_TRIM_INTERVAL;
    let mut last_phase = None;
    let mut catalog_generation = None;
    let mut last_identity: Option<(u64, String)> = None;
    let mut reset_failed = false;
    loop {
        if connect {
            connect = false;
            let result = (|| -> Result<()> {
                if cancel.connection.load(Ordering::Relaxed) {
                    return Ok(());
                }
                // Another frontend may have started while the GUI was loading.
                if let Ok(reply) = service_status(&dir) {
                    if reply.data["phase"] == "error" {
                        let reply = daemon::request(&dir, &Request::Reconnect)?;
                        ensure!(reply.ok, "{}", reply.message);
                    }
                    return Ok(());
                }
                let profile_lock = dir.try_profile_lock()?;
                // The lock refreshed the server; the CLI may have switched it.
                sync_server(
                    &dir,
                    &mut current_server,
                    &mut identity,
                    &mut persisted,
                    &report,
                )?;
                if dir.identity_file_present() {
                    identity = Some(dir.load_identity()?);
                } else if identity.is_none() {
                    identity = storage::load(&paths.entry(&dir)?)?;
                }
                if identity.is_none() {
                    report(Notice::Phase(
                        Phase::Provisioning,
                        "Preparing your private device identity…".into(),
                    ));
                    let vault = paths.entry(&dir)?;
                    let endpoint = dir.use_server()?;
                    identity = Some(storage::provision_once(&vault, |commit| {
                        Session::provision_controlled_at_port(
                            &endpoint.modulus,
                            &settings.node_name,
                            &endpoint.host,
                            endpoint.port,
                            &ReportDirectory::disabled(),
                            commit,
                            Some(cancel.connection.clone()),
                            &mut |progress| {
                                provision_progress(&report, Phase::Provisioning, progress)
                            },
                        )
                    })?);
                    persisted = false;
                }
                if !persisted {
                    if dir.identity_file_present() {
                        persisted = true;
                    } else {
                        storage::save_initial(&paths.entry(&dir)?, identity.as_ref().unwrap())?;
                        persisted = true;
                    }
                }
                if cancel.connection.load(Ordering::Relaxed) {
                    return Ok(());
                }
                report(Notice::Phase(
                    Phase::Connecting,
                    "Authenticating your saved identity…".into(),
                ));
                {
                    let _service_lock = dir.stopped_lock()?;
                    // Existing shared preferences belong to the daemon and all
                    // frontends. Seed them once for legacy desktop-only profiles.
                    let initial = !dir.path.join("service.json").try_exists()?;
                    let mut patch = if initial {
                        desktop_preferences_patch(&settings, None).unwrap()
                    } else {
                        ServicePreferencePatch::default()
                    };
                    patch.traffic_peers = options.traffic_peers.clone();
                    if initial || patch.traffic_peers.is_some() {
                        dir.patch_preferences(&patch)?;
                    }
                }
                drop(profile_lock);
                daemon::spawn_with_executable(&dir, options.disable_interface, &executable)?;
                service_running = true;
                #[cfg(windows)]
                operation(register_startup_task_once(
                    &paths,
                    &settings,
                    persisted,
                    &mut startup_task_checked,
                ));
                Ok(())
            })();
            if let Err(error) = result {
                report(Notice::Phase(Phase::Error, format!("{error:#}")));
            }
            next_status = Instant::now();
        }
        if !reset_failed && Instant::now() >= next_status {
            // Full-roster status requests are expensive for large networks;
            // pace the UI with the engine's published snapshot interval.
            // Packets and keepalives are not throttled by this status poll.
            next_status = Instant::now() + runtime::SNAPSHOT_REPORT_INTERVAL;
            match service_status(&dir) {
                Ok(mut reply) => {
                    service_running = true;
                    let generation = reply.data["session_generation"].as_u64();
                    if generation != catalog_generation {
                        catalog_generation = generation;
                        report(Notice::CatalogGeneration(generation));
                    }
                    let name = reply.data["node_name"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    if let Some(rid) = reply.data["rid"].as_u64() {
                        let current = (rid, name.clone());
                        if last_identity.as_ref() != Some(&current) {
                            last_identity = Some(current);
                            settings.node_name = name.clone();
                            report(Notice::NodeName(name.clone()));
                            report(Notice::Identity { rid, name });
                        }
                    }
                    if let Ok(preferences) = serde_json::from_value::<daemon::ServicePreferences>(
                        take_reply_field(&mut reply.data, "preferences"),
                    ) {
                        if apply_service_preferences(&mut settings, &preferences) {
                            report(Notice::ConnectionPreferences(settings.clone()));
                        }
                        let selection = preferences.broadcast_selection();
                        if broadcast_selection != selection {
                            broadcast_selection = selection;
                            report(Notice::BroadcastPreference(broadcast_selection.clone()));
                        }
                        if blocked != preferences.blocked {
                            blocked = preferences.blocked;
                            report(Notice::BlockList(blocked.clone()));
                        }
                    }
                    let phase = match reply.data["phase"].as_str() {
                        Some("connected") => Phase::Connected,
                        Some("error") => Phase::Error,
                        _ => Phase::Connecting,
                    };
                    let message = reply.data["error"]
                        .as_str()
                        .unwrap_or("Using the shared VPN session")
                        .to_owned();
                    let key = (phase.clone(), message.clone());
                    if phase == Phase::Connected && chat_poller.is_none() {
                        let stop = Arc::new(AtomicBool::new(false));
                        let (dir, stop_poll, publish) = (dir.clone(), stop.clone(), report.clone());
                        thread::spawn(move || poll_chat_events(&dir, &stop_poll, &publish));
                        chat_poller = Some(stop);
                    }
                    if last_phase.as_ref() != Some(&key) {
                        last_phase = Some(key);
                        report(Notice::Phase(phase, message));
                    }
                    if !reply.data["snapshot"].is_null() {
                        match serde_json::from_value(take_reply_field(&mut reply.data, "snapshot"))
                        {
                            Ok(snapshot) if reply.data["phase"] == "connected" => {
                                report(Notice::Engine(runtime::Update::State(snapshot)))
                            }
                            Ok(_) => {}
                            Err(error) => operation(Err(error.into())),
                        }
                    }
                }
                Err(_) if service_running => {
                    service_running = false;
                    catalog_generation = None;
                    report(Notice::CatalogGeneration(None));
                    last_phase = None;
                    if let Some(stop) = chat_poller.take() {
                        stop.store(true, Ordering::Relaxed);
                    }
                    report(Notice::Phase(
                        Phase::Disconnected,
                        "Disconnected · interface removed".into(),
                    ));
                    report(Notice::Engine(runtime::Update::State(
                        runtime::Snapshot::default(),
                    )));
                    // A disconnected snapshot must not mark the UI connected.
                    report(Notice::Phase(
                        Phase::Disconnected,
                        "Ready when you are".into(),
                    ));
                }
                _ => {}
            }
            // Keep offline CLI edits visible without blocking the UI thread.
            if !service_running && dir.path.join("service.json").exists() {
                if let Ok(preferences) = dir.preferences() {
                    if apply_service_preferences(&mut settings, &preferences) {
                        report(Notice::ConnectionPreferences(settings.clone()));
                    }
                    let selection = preferences.broadcast_selection();
                    if broadcast_selection != selection {
                        broadcast_selection = selection;
                        report(Notice::BroadcastPreference(broadcast_selection.clone()));
                    }
                    if blocked != preferences.blocked {
                        blocked = preferences.blocked;
                        report(Notice::BlockList(blocked.clone()));
                    }
                }
            }
        }
        // Full-roster status replies are parsed and dropped every poll; give the
        // freed pages back instead of holding the largest roster ever seen.
        #[cfg(unix)]
        if Instant::now() >= next_trim {
            next_trim = Instant::now() + MEMORY_TRIM_INTERVAL;
            openrad::resource_limits::release_free_memory();
        }
        match actions.recv_timeout(Duration::from_millis(50)) {
            Ok(Action::Connect) if !replacement.is_pending() => {
                reset_failed = false;
                connect = true;
                next_status = Instant::now();
            }
            Ok(Action::Disconnect) => {
                reset_failed = false;
                connect = false;
                operation(stop_service(&dir));
                next_status = Instant::now();
            }
            Ok(Action::Chat(request)) => {
                let (dir, publish) = (dir.clone(), report.clone());
                thread::spawn(move || {
                    let result = daemon::request_with_timeout(
                        &dir,
                        &Request::Chat {
                            request: request.clone(),
                        },
                        daemon::CHAT_REQUEST_TIMEOUT,
                    );
                    let (ok, message, data) = match result {
                        Ok(reply) => (reply.ok, reply.message, reply.data),
                        Err(error) => (false, format!("{error:#}"), serde_json::Value::Null),
                    };
                    publish(Notice::Chat(ChatNotice::Reply {
                        request,
                        ok,
                        message,
                        data,
                    }));
                });
            }
            received @ (Ok(Action::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected)) => {
                if let Some(stop) = chat_poller.take() {
                    stop.store(true, Ordering::Relaxed);
                }
                // Closing a frontend leaves the shared service available to CLI
                // clients. Only an interactive close can be kept open for retry.
                let saved = (|| -> Result<()> {
                    if replacement.is_pending() {
                        commit_shutdown_replacement(&paths, &dir, &mut replacement, &mut identity)?;
                    }
                    if let Some(id) = identity.as_ref().filter(|_| !persisted) {
                        commit_shutdown_initial_identity(&dir, &paths.entry(&dir)?, id)?;
                    }
                    Ok(())
                })();
                if let Err(error) = saved {
                    if received.is_ok() {
                        report(Notice::CloseBlocked(error.to_string()));
                        continue;
                    }
                    crate::startup_log::event(format_args!(
                        "Could not finish saving after the frontend closed: {error:#}"
                    ));
                }
                report(Notice::Stopped);
                break;
            }
            Ok(Action::ResetIdentity) => {
                connect = false;
                reset_failed = false;
                last_phase = None;
                let started = Instant::now();
                crate::startup_log::event(format_args!(
                    "Identity reset requested; pending_save={}",
                    replacement.is_pending()
                ));
                report(Notice::Phase(
                    Phase::Resetting,
                    "Stopping the VPN service before resetting identity…".into(),
                ));
                let result = (|| -> Result<()> {
                    ensure!(
                        !cancel.replacement.load(Ordering::Relaxed),
                        "Identity reset cancelled"
                    );
                    let _profile_lock = dir.try_profile_lock()?;
                    stop_service(&dir)?;
                    service_running = false;
                    let _service_lock = dir.stopped_lock()?;
                    if !replacement.is_pending() {
                        sync_server(
                            &dir,
                            &mut current_server,
                            &mut identity,
                            &mut persisted,
                            &report,
                        )?;
                        identity = Some(
                            dir.load_identity()
                                .context("Loading the saved identity before reset")?,
                        );
                    } else {
                        // A pending replacement belongs to the server it was
                        // issued by; never save it into another server's slot.
                        ensure!(
                            dir.server() == current_server,
                            "The server changed in another frontend. Keep this window open to recover the pending replacement."
                        );
                    }
                    let prior_rid = identity.as_ref().context("No saved identity to reset")?.rid;
                    let pending_path = dir.identity_root().join("reset-registration.pending");
                    if !replacement.is_pending() {
                        check_reset_registration(&pending_path, prior_rid)?;
                    }
                    report(Notice::Phase(
                        Phase::Resetting,
                        "Creating your replacement identity…".into(),
                    ));
                    let endpoint = dir.use_server()?;
                    replacement.prepare(|| {
                        let mut sent = false;
                        Session::provision_controlled_at_port(
                            &endpoint.modulus,
                            &settings.node_name,
                            &endpoint.host,
                            endpoint.port,
                            &ReportDirectory::disabled(),
                            &mut || {
                                // An explicit server redirect may register a second endpoint
                                // within the same controlled attempt.
                                if !sent {
                                    mark_reset_registration(&pending_path, prior_rid)?;
                                    sent = true;
                                }
                                Ok(())
                            },
                            Some(cancel.replacement.clone()),
                            &mut |progress| provision_progress(&report, Phase::Resetting, progress),
                        )
                    })?;
                    report(Notice::Phase(
                        Phase::Resetting,
                        "Saving your replacement identity securely…".into(),
                    ));
                    crate::startup_log::event(format_args!(
                        "Identity reset saving replacement; elapsed_ms={}",
                        started.elapsed().as_millis()
                    ));
                    if dir.identity_file_present() {
                        commit_replacement(
                            &mut replacement,
                            &ProfileVault(dir.clone()),
                            &mut identity,
                            &report,
                        )?;
                    } else {
                        commit_replacement(
                            &mut replacement,
                            &paths.entry(&dir)?,
                            &mut identity,
                            &report,
                        )?;
                    }
                    let id = identity.as_ref().unwrap();
                    remove_reset_registration(&pending_path);
                    persisted = true;
                    report(Notice::Identity {
                        rid: id.rid,
                        name: id.node_name.clone(),
                    });
                    report(Notice::Engine(runtime::Update::State(
                        runtime::Snapshot::default(),
                    )));
                    report(Notice::Phase(
                        Phase::Disconnected,
                        "Identity reset and saved securely. Connect to use your new device.".into(),
                    ));
                    Ok(())
                })();
                report(Notice::ReplacementPending(replacement.is_pending()));
                if let Err(error) = &result {
                    // Status from the old service must not hide a failed reset
                    // behind another Connecting snapshot. Explicit actions
                    // resume service polling after the user has seen the error.
                    reset_failed = true;
                    let message = format!("Identity reset failed: {error:#}");
                    crate::startup_log::event(format_args!(
                        "{message}; elapsed_ms={}; pending_save={}",
                        started.elapsed().as_millis(),
                        replacement.is_pending()
                    ));
                    report(Notice::Phase(Phase::Error, message));
                } else {
                    crate::startup_log::event(format_args!(
                        "Identity reset completed; elapsed_ms={}",
                        started.elapsed().as_millis()
                    ));
                }
                operation(result);
                next_status = Instant::now();
            }
            Ok(Action::SetServer(choice)) => {
                connect = false;
                reset_failed = false;
                last_phase = None;
                let custom = choice.is_some();
                let result = (|| -> Result<()> {
                    ensure!(
                        !replacement.is_pending(),
                        "Finish saving the replacement identity before changing servers"
                    );
                    ensure!(
                        persisted || identity.is_none(),
                        "The saved identity changed in another frontend. Keep this window open to recover the pending identity."
                    );
                    // Validate everything before stopping the VPN.
                    let change = choice
                        .map(|choice| -> Result<_> {
                            Ok((
                                CustomServer::new(choice.host, choice.port)?,
                                choice
                                    .modulus
                                    .as_deref()
                                    .map(openrad::daemon::read_modulus_file)
                                    .transpose()?,
                            ))
                        })
                        .transpose()?;
                    let _profile_lock = dir.try_profile_lock()?;
                    dir.validate_server_change(change.as_ref())?;
                    report(Notice::Phase(
                        Phase::Disconnecting,
                        "Stopping the VPN service before changing servers…".into(),
                    ));
                    stop_service(&dir)?;
                    service_running = false;
                    let _service_lock = dir.stopped_lock()?;
                    // Only the selection changes. Every server keeps its own
                    // identity slot, so the previous identity stays saved.
                    dir.set_server(change).context(
                        "The VPN was stopped. Connect to restart it using the saved server selection",
                    )?;
                    current_server = dir.server();
                    identity = None;
                    persisted = false;
                    last_identity = None;
                    shown_server = current_server.clone();
                    report(Notice::Server(current_server.clone()));
                    report(Notice::Engine(runtime::Update::State(
                        runtime::Snapshot::default(),
                    )));
                    let loaded = if dir.identity_file_present() {
                        dir.load_identity().map(Some)
                    } else {
                        paths.entry(&dir).and_then(|entry| storage::load(&entry))
                    };
                    match loaded {
                        Ok(loaded) => identity = loaded,
                        Err(error) => {
                            report(Notice::IdentityUnavailable);
                            return Err(error).context(
                                "The server was saved. Its identity could not be read. Resolve the storage error and choose Connect to retry",
                            );
                        }
                    }
                    persisted = identity.is_some();
                    report(match &identity {
                        Some(id) => Notice::Identity {
                            rid: id.rid,
                            name: id.node_name.clone(),
                        },
                        None => Notice::NoIdentity,
                    });
                    report(Notice::Phase(
                        Phase::Disconnected,
                        if custom {
                            "Custom server saved. Connect to use it."
                        } else {
                            "Official server restored. Connect to use it."
                        }
                        .into(),
                    ));
                    Ok(())
                })();
                if let Err(error) = &result {
                    report(Notice::Phase(
                        Phase::Error,
                        format!("Could not change servers: {error:#}"),
                    ));
                }
                operation(result);
                next_status = Instant::now();
            }
            Ok(Action::BroadcastPeers { targets, exclude }) => {
                let result = (|| -> Result<()> {
                    let reply = daemon::broadcast_peers(&dir, Some(targets), exclude)?;
                    ensure!(reply.ok, "{}", reply.message);
                    broadcast_selection =
                        serde_json::from_value(reply.data["broadcast_peers"].clone())?;
                    report(Notice::BroadcastPreference(broadcast_selection.clone()));
                    report(Notice::Engine(runtime::Update::Operation {
                        message: reply.message,
                        error: false,
                    }));
                    Ok(())
                })();
                operation(result);
            }
            Ok(Action::StealthBlock(change)) => {
                let result = (|| -> Result<()> {
                    let reply = daemon::stealth_block(&dir, Some(change))?;
                    ensure!(reply.ok, "{}", reply.message);
                    blocked = serde_json::from_value(reply.data["blocked"].clone())?;
                    report(Notice::BlockList(blocked.clone()));
                    report(Notice::Engine(runtime::Update::Operation {
                        message: reply.message,
                        error: false,
                    }));
                    Ok(())
                })();
                operation(result);
            }
            Ok(Action::Save { mut next, previous }) => {
                #[cfg(windows)]
                let startup_change = crate::windows_startup::requested_change(
                    &settings,
                    &next,
                    persisted || (service_running && dir.load_identity().is_ok()),
                );
                let result = (|| -> Result<()> {
                    let rename = next.node_name != previous.node_name;
                    if rename {
                        openrad::protocol::validate_node_name(&next.node_name)?;
                    } else {
                        next.node_name.clone_from(&settings.node_name);
                    }
                    let patch = desktop_preferences_patch(&next, Some(&previous));
                    #[cfg(windows)]
                    if let Some(enabled) = startup_change {
                        crate::windows_startup::set_start_with_windows(&paths, enabled)?;
                        startup_task_checked |= enabled;
                    }
                    let mut applied = Vec::new();
                    let saved = (|| -> Result<()> {
                        if service_running {
                            if let Some(patch) = patch {
                                checked_request(&dir, &Request::PatchPreferences { patch })?;
                                applied.push("VPN preferences");
                            }
                            if rename {
                                checked_request(
                                    &dir,
                                    &Request::Rename {
                                        node_name: next.node_name.clone(),
                                    },
                                )?;
                                applied.push("device name");
                                settings.node_name.clone_from(&next.node_name);
                                report(Notice::NodeName(next.node_name.clone()));
                            }
                        } else if patch.is_some()
                            || (rename && (identity.is_some() || last_identity.is_some()))
                        {
                            let _profile_lock = dir.try_profile_lock()?;
                            let _service_lock = dir.stopped_lock()?;
                            if let Some(patch) = patch {
                                let initial = !dir.path.join("service.json").try_exists()?;
                                let patch = if initial {
                                    desktop_preferences_patch(&next, None).unwrap()
                                } else {
                                    patch
                                };
                                dir.patch_preferences(&patch)?;
                                applied.push("VPN preferences");
                            }
                            if rename && (identity.is_some() || last_identity.is_some()) {
                                let mut renamed = dir.load_identity()?;
                                renamed.node_name.clone_from(&next.node_name);
                                dir.save_identity(&renamed)?;
                                settings.node_name.clone_from(&next.node_name);
                                report(Notice::NodeName(next.node_name.clone()));
                                identity = Some(renamed);
                                applied.push("device name");
                            }
                        }
                        if dir.path.join("service.json").try_exists()? {
                            apply_service_preferences(&mut next, &dir.preferences()?);
                        }
                        paths.save_settings(&next)
                    })();
                    if let Err(error) = saved {
                        #[cfg(windows)]
                        if let Some(enabled) = startup_change {
                            if let Err(rollback) =
                                crate::windows_startup::set_start_with_windows(&paths, !enabled)
                            {
                                applied.push("Windows startup task");
                                return Err(error.context(format!(
                                    "Settings only partly saved ({}). The Windows startup task could not be restored: {rollback:#}",
                                    applied.join(", ")
                                )));
                            }
                        }
                        if !applied.is_empty() {
                            return Err(error.context(format!(
                                "Settings only partly saved. Applied: {}",
                                applied.join(", ")
                            )));
                        }
                        return Err(error);
                    }
                    settings = next.clone();
                    report(Notice::Settings(next));
                    if let Some(id) = &mut identity {
                        id.node_name = settings.node_name.clone();
                        report(Notice::Identity {
                            rid: id.rid,
                            name: id.node_name.clone(),
                        });
                    }
                    report(Notice::Engine(runtime::Update::Operation {
                        message: "Settings saved".into(),
                        error: false,
                    }));
                    Ok(())
                })();
                operation(result);
                next_status = Instant::now();
            }
            Ok(Action::Import(path)) if !service_running && !replacement.is_pending() => {
                let result = (|| -> Result<()> {
                    let imported = Identity::load(&path)?;
                    let imported = import_identity(&paths, &dir, imported)?;
                    settings.node_name = imported.node_name.clone();
                    report(Notice::NodeName(imported.node_name.clone()));
                    report(Notice::Identity {
                        rid: imported.rid,
                        name: imported.node_name.clone(),
                    });
                    identity = Some(imported);
                    persisted = true;
                    #[cfg(windows)]
                    operation(register_startup_task_once(
                        &paths,
                        &settings,
                        persisted,
                        &mut startup_task_checked,
                    ));
                    report(Notice::Phase(
                        Phase::Disconnected,
                        "Identity imported securely. Ready to connect.".into(),
                    ));
                    Ok(())
                })();
                operation(result);
            }
            Ok(Action::DiagnosticBundle) => {
                let (dir, publish) = (dir.clone(), report.clone());
                thread::spawn(move || {
                    let result = daemon::support_bundle(&dir)
                        .and_then(|bundle| Ok(serde_json::to_string_pretty(&bundle)?))
                        .map_err(|error| format!("{error:#}"));
                    publish(Notice::DiagnosticBundle(result));
                });
            }
            Ok(Action::Engine(command)) => {
                let (client_id, command) = match command {
                    runtime::Command::Tagged { id, command } => (Some(id), *command),
                    command => (None, command),
                };
                let (dir, publish) = (dir.clone(), report.clone());
                thread::spawn(move || {
                    let search = match &command {
                        runtime::Command::Search { query, cursor } => {
                            Some((query.clone(), *cursor))
                        }
                        _ => None,
                    };
                    let ping = match &command {
                        runtime::Command::Ping { peer } => Some(*peer),
                        _ => None,
                    };
                    let result = daemon::Request::from_runtime(command)
                        .and_then(|request| daemon::request(&dir, &request));
                    if let Some(peer) = ping {
                        let (rtt_ms, error) = match result {
                            Ok(reply) if reply.ok => (reply.data["rtt_ms"].as_f64(), None),
                            Ok(reply) => (None, Some(reply.message)),
                            Err(error) => (None, Some(error.to_string())),
                        };
                        publish(Notice::Engine(runtime::Update::Ping {
                            peer,
                            id: client_id,
                            rtt_ms,
                            error,
                        }));
                    } else if let Some((query, cursor)) = search {
                        match result.and_then(|mut reply| {
                            ensure!(reply.ok, "{}", reply.message);
                            Ok((
                                serde_json::from_value(take_reply_field(
                                    &mut reply.data,
                                    "networks",
                                ))?,
                                reply.data["cursor"].as_u64().unwrap_or(0),
                                reply.data["session_generation"].as_u64(),
                            ))
                        }) {
                            Ok((networks, next, generation)) => publish(Notice::CatalogResult {
                                id: client_id,
                                generation,
                                query,
                                networks,
                                cursor: next,
                                append: cursor != 0,
                            }),
                            Err(error) => publish(Notice::SearchFailed {
                                id: client_id,
                                query,
                                message: error.to_string(),
                            }),
                        }
                    } else {
                        let (message, error) = match result {
                            Ok(reply) => (reply.message, !reply.ok),
                            Err(error) => (error.to_string(), true),
                        };
                        publish(Notice::Engine(match client_id {
                            Some(id) => runtime::Update::CommandResult {
                                id,
                                message,
                                error,
                                catalog: None,
                            },
                            None => runtime::Update::Operation { message, error },
                        }));
                    }
                });
            }
            _ => {}
        }
    }
}

/// Follow a server switch made by another frontend. The cached identity
/// belongs to the previous server's slot and must be reloaded, but an issued
/// identity that is not saved yet is never dropped.
fn sync_server(
    dir: &openrad::daemon::DataDir,
    current: &mut Option<CustomServer>,
    identity: &mut Option<Identity>,
    persisted: &mut bool,
    report: &Report,
) -> Result<()> {
    let server = dir.server();
    if server == *current {
        return Ok(());
    }
    ensure!(
        *persisted || identity.is_none(),
        "The saved identity changed in another frontend. Keep this window open to recover the pending identity."
    );
    *current = server.clone();
    *identity = None;
    *persisted = false;
    report(Notice::Server(server));
    report(Notice::NoIdentity);
    Ok(())
}

/// Import only while this frontend exclusively owns the stopped profile.
/// Reload under the locks: a cached identity/status may predate a CLI reset.
fn import_identity(
    paths: &Paths,
    dir: &openrad::daemon::DataDir,
    imported: Identity,
) -> Result<Identity> {
    let _profile_lock = dir.try_profile_lock()?;
    let _service_lock = dir.stopped_lock()?;
    let current = if dir.identity_file_present() {
        Some(dir.load_identity()?)
    } else {
        storage::load_for_import(&paths.entry(dir)?)?
    };
    ensure!(
        current.as_ref().is_none_or(|id| id.rid == imported.rid),
        "This profile already has an identity; use another data directory to import a different one"
    );
    if dir.identity_file_present() {
        dir.save_identity(&imported)?;
    } else {
        storage::save(&paths.entry(dir)?, &imported)?;
    }
    Ok(imported)
}

fn commit_shutdown_initial_identity(
    dir: &openrad::daemon::DataDir,
    vault: &impl storage::Vault,
    identity: &Identity,
) -> Result<()> {
    let _profile_lock = dir.try_profile_lock()?;
    let _service_lock = dir.stopped_lock()?;
    ensure!(
        !dir.identity_file_present(),
        "The saved identity changed in another frontend. Keep this window open to recover the pending identity."
    );
    storage::save_initial(vault, identity)
}

/// Register the logon task once per frontend session after an identity is
/// saved. Installs outside Program Files are skipped: the elevated task would
/// be refused there, and the user did not explicitly request it.
#[cfg(windows)]
fn register_startup_task_once(
    paths: &Paths,
    settings: &Settings,
    identity_persisted: bool,
    checked: &mut bool,
) -> Result<()> {
    if *checked || !crate::windows_startup::ready_to_register(settings, identity_persisted) {
        return Ok(());
    }
    *checked = true;
    if !crate::windows_startup::install_supported() {
        crate::startup_log::event(format_args!(
            "Windows startup task skipped; the desktop is not installed under Program Files"
        ));
        return Ok(());
    }
    crate::windows_startup::set_start_with_windows(paths, true)
}

fn commit_shutdown_replacement(
    paths: &Paths,
    dir: &openrad::daemon::DataDir,
    replacement: &mut storage::Replacement,
    identity: &mut Option<Identity>,
) -> Result<()> {
    let _profile_lock = dir.try_profile_lock()?;
    let _service_lock = dir.stopped_lock()?;
    let saved = if dir.identity_file_present() {
        Some(dir.load_identity()?)
    } else {
        storage::load_for_import(&paths.entry(dir)?)?
    };
    let unchanged = match (saved.as_ref(), identity.as_ref()) {
        (None, None) => true,
        (Some(saved), Some(expected)) => {
            saved.rid == expected.rid
                && zeroize::Zeroizing::new(saved.password()?)
                    == zeroize::Zeroizing::new(expected.password()?)
        }
        _ => false,
    };
    ensure!(unchanged, "The saved identity changed in another frontend. Keep this window open to recover the pending replacement.");
    if dir.identity_file_present() {
        replacement.commit(&ProfileVault(dir.clone()), identity)?;
    } else {
        replacement.commit(&paths.entry(dir)?, identity)?;
    }
    remove_reset_registration(&dir.identity_root().join("reset-registration.pending"));
    Ok(())
}

// The marker is separate from the identity credential, which remains usable
// while the result of a replacement registration is unknown.
fn check_reset_registration(path: &std::path::Path, prior_rid: u64) -> Result<()> {
    let Some(saved) = openrad::file_io::read_optional_bounded(path, 8)? else {
        return Ok(());
    };
    let recorded_rid = u64::from_le_bytes(saved.as_slice().try_into().context(
        "The replacement registration receipt is invalid. Reconnect with your saved identity",
    )?);
    ensure!(
        recorded_rid != prior_rid,
        "An earlier replacement registration did not finish. Reconnect with your saved identity or import a backed-up identity"
    );
    // A replacement was saved or a different identity was imported.
    std::fs::remove_file(path)?;
    Ok(())
}

fn mark_reset_registration(path: &std::path::Path, prior_rid: u64) -> Result<()> {
    openrad::file_io::atomic_write(path, &prior_rid.to_le_bytes())
        .context("Recording replacement registration before contacting the server")?;
    #[cfg(unix)]
    std::fs::File::open(
        path.parent()
            .context("Replacement registration directory missing")?,
    )?
    .sync_all()
    .context("Syncing the replacement registration receipt")?;
    Ok(())
}

fn remove_reset_registration(path: &std::path::Path) {
    if let Err(error) = std::fs::remove_file(path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            crate::startup_log::event(format_args!(
                "Could not remove the saved replacement registration receipt: {error}"
            ));
        }
    }
}

fn desktop_preferences_patch(
    next: &Settings,
    previous: Option<&Settings>,
) -> Option<ServicePreferencePatch> {
    let patch = ServicePreferencePatch {
        interface_name: previous
            .is_none_or(|old| old.interface_name != next.interface_name)
            .then(|| next.interface_name.clone()),
        force_relay: previous
            .is_none_or(|old| old.force_relay != next.force_relay)
            .then_some(next.force_relay),
        auto_reconnect: previous
            .is_none_or(|old| old.auto_reconnect != next.auto_reconnect)
            .then_some(next.auto_reconnect),
        reconnect_attempts: previous
            .is_none_or(|old| old.reconnect_attempts != next.reconnect_attempts)
            .then_some(next.reconnect_attempts),
        reconnect_base_delay_seconds: previous
            .is_none_or(|old| old.reconnect_base_delay_seconds != next.reconnect_base_delay_seconds)
            .then_some(next.reconnect_base_delay_seconds),
        ..Default::default()
    };
    (patch.interface_name.is_some()
        || patch.force_relay.is_some()
        || patch.auto_reconnect.is_some()
        || patch.reconnect_attempts.is_some()
        || patch.reconnect_base_delay_seconds.is_some())
    .then_some(patch)
}

fn apply_service_preferences(settings: &mut Settings, preferences: &ServicePreferences) -> bool {
    let changed = settings.force_relay != preferences.force_relay
        || settings.interface_name != preferences.interface_name
        || settings.auto_reconnect != preferences.auto_reconnect
        || settings.reconnect_attempts != preferences.reconnect_attempts
        || settings.reconnect_base_delay_seconds != preferences.reconnect_base_delay_seconds;
    settings.force_relay = preferences.force_relay;
    settings
        .interface_name
        .clone_from(&preferences.interface_name);
    settings.auto_reconnect = preferences.auto_reconnect;
    settings.reconnect_attempts = preferences.reconnect_attempts;
    settings.reconnect_base_delay_seconds = preferences.reconnect_base_delay_seconds;
    changed
}

fn checked_request(
    dir: &openrad::daemon::DataDir,
    request: &openrad::daemon::Request,
) -> Result<()> {
    let reply = openrad::daemon::request(dir, request)?;
    ensure!(reply.ok, "{}", reply.message);
    Ok(())
}

// Move owned JSON subtrees into deserialization. Missing fields retain the
// read-only indexing behavior (null), including malformed non-object replies.
/// Long-poll the service's chat events while it runs. The cursor starts at
/// the newest event, so a frontend never replays chat it did not observe.
fn poll_chat_events(dir: &openrad::daemon::DataDir, stop: &AtomicBool, report: &Report) {
    use openrad::daemon::{request_with_timeout, Request};
    let mut cursor = None;
    while !stop.load(Ordering::Relaxed) {
        let wait_ms = if cursor.is_some() { 10_000 } else { 0 };
        match request_with_timeout(
            dir,
            &Request::ChatEvents {
                after: cursor,
                wait_ms,
            },
            Duration::from_secs(20),
        ) {
            Ok(mut reply) if reply.ok => {
                cursor = reply.data["next"].as_u64().or(cursor);
                if let serde_json::Value::Array(events) =
                    take_reply_field(&mut reply.data, "events")
                {
                    if !events.is_empty() && !stop.load(Ordering::Relaxed) {
                        report(Notice::Chat(ChatNotice::Events(events)));
                    }
                }
            }
            _ => {
                let until = Instant::now() + Duration::from_secs(1);
                while Instant::now() < until && !stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }
}
fn take_reply_field(data: &mut serde_json::Value, field: &str) -> serde_json::Value {
    data.as_object_mut()
        .and_then(|object| object.remove(field))
        .unwrap_or(serde_json::Value::Null)
}

fn service_status(dir: &openrad::daemon::DataDir) -> Result<openrad::daemon::Reply> {
    openrad::daemon::request_with_timeout(
        dir,
        &openrad::daemon::Request::Status,
        Duration::from_secs(1),
    )
}

fn commit_replacement(
    replacement: &mut storage::Replacement,
    vault: &impl storage::Vault,
    identity: &mut Option<Identity>,
    report: &Report,
) -> Result<()> {
    for attempt in 1..=3 {
        match replacement.commit(vault, identity) {
            Ok(()) => return Ok(()),
            Err(error) if attempt < 3 => {
                crate::startup_log::event(format_args!("Identity save retry; attempt={attempt}; error={error:#}"));
                report(Notice::Phase(Phase::Resetting,
                    format!("Saving new identity failed (attempt {attempt}/3): {error:#}. Retrying…")));
                thread::sleep(Duration::from_millis(250 * attempt));
            }
            Err(error) => return Err(error).context("Could not save the new identity after 3 attempts. Keep the window open and retry saving."),
        }
    }
    unreachable!()
}

fn stop_service(dir: &openrad::daemon::DataDir) -> Result<()> {
    use openrad::daemon::{request_with_timeout, Request};
    if !dir.endpoint_exists() {
        return Ok(());
    }
    crate::startup_log::event(format_args!("Stopping VPN service; timeout_seconds=10"));
    let until = Instant::now() + Duration::from_secs(10);
    let mut retry_at = Instant::now();
    let mut attempts = 0;
    let mut last_error = None;
    while dir.endpoint_exists() && Instant::now() < until {
        if Instant::now() >= retry_at {
            attempts += 1;
            let result = request_with_timeout(
                dir,
                &Request::Stop,
                until
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_secs(1)),
            )
            .and_then(|reply| {
                ensure!(reply.ok, "{}", reply.message);
                Ok(())
            });
            if let Err(error) = result {
                crate::startup_log::event(format_args!(
                    "VPN stop request failed; attempt={attempts}; error={error:#}"
                ));
                last_error = Some(error);
                let unavailable = last_error.as_ref().unwrap().chain().any(|error| {
                    error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                        matches!(
                            error.kind(),
                            std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                        )
                    })
                });
                if unavailable && dir.cleanup_stopped_endpoint()? {
                    crate::startup_log::event(format_args!("Recovered stale VPN service endpoint"));
                    return Ok(());
                }
            }
            retry_at = Instant::now() + Duration::from_millis(250);
        }
        thread::sleep(Duration::from_millis(50));
    }
    if dir.endpoint_exists() {
        return Err(last_error.unwrap_or_else(|| anyhow::anyhow!("VPN service is still stopping")))
            .context("VPN service did not stop within 10 seconds. Try again shortly.");
    }
    crate::startup_log::event(format_args!("VPN service stopped; attempts={attempts}"));
    Ok(())
}

fn provision_progress(report: &Report, phase: Phase, progress: ProvisionProgress) {
    let message = match progress {
        ProvisionProgress::Authenticating { endpoint, attempt } => {
            format!("Connecting to identity server {endpoint} (attempt {attempt}/3)…")
        }
        ProvisionProgress::Retry {
            attempt,
            delay_secs,
            error,
        } => format!(
            "Identity connection attempt {attempt}/3 failed: {error}. Retrying in {delay_secs} s…"
        ),
        ProvisionProgress::Registering => "Registering your new device identity…".into(),
        ProvisionProgress::Redirect { endpoint } => {
            format!("Identity server redirected registration to {endpoint}…")
        }
        ProvisionProgress::ReceivingIdentity => "Receiving your new device identity…".into(),
        ProvisionProgress::Complete => "New device identity received; preparing to save…".into(),
    };
    report(Notice::Phase(phase, message));
}

struct ProfileVault(openrad::daemon::DataDir);
impl storage::Vault for ProfileVault {
    fn get(&self) -> Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
        Ok(Some(zeroize::Zeroizing::new(serde_json::to_vec(
            &self.0.load_identity()?,
        )?)))
    }
    fn set(&self, secret: &[u8]) -> Result<()> {
        self.0.save_identity(&Identity::from_secret(secret)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct InitialMemoryVault {
        bytes: std::cell::RefCell<Option<Vec<u8>>>,
        fail: std::cell::Cell<bool>,
    }
    impl storage::Vault for InitialMemoryVault {
        fn get(&self) -> Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
            Ok(self.bytes.borrow().clone().map(zeroize::Zeroizing::new))
        }
        fn set(&self, bytes: &[u8]) -> Result<()> {
            ensure!(!self.fail.get(), "synthetic vault unavailable");
            *self.bytes.borrow_mut() = Some(bytes.to_vec());
            Ok(())
        }
    }
    fn issued_initial_identity(vault: &InitialMemoryVault) -> Identity {
        let issued = storage::provision_once(vault, |commit| {
            commit()?;
            Identity::from_secret(br#"{"format":"openrad-identity-v1","rid":123,"vip":"26.0.0.5","node_name":"issued","address":"00000000000000000000000000000000","credential":"010203040506","server_address":"192.0.2.1"}"#)
        })
        .unwrap();
        vault.fail.set(true);
        assert!(storage::save(vault, &issued).is_err());
        vault.fail.set(false);
        issued
    }

    #[test]
    fn shutdown_initial_identity_preserves_pending_state_under_profile_and_service_locks() {
        for service_owned in [false, true] {
            let directory = std::env::temp_dir().join(format!(
                "openrad-initial-shutdown-{}-{}",
                std::process::id(),
                u64::from_le_bytes(openrad::crypto::random_array())
            ));
            let dir = openrad::daemon::DataDir::open(Some(directory.clone())).unwrap();
            let vault = InitialMemoryVault::default();
            let issued = issued_initial_identity(&vault);
            let before = vault.bytes.borrow().clone();
            let held = if service_owned {
                dir.stopped_lock()
            } else {
                dir.try_profile_lock()
            }
            .unwrap();
            let result = commit_shutdown_initial_identity(&dir, &vault, &issued);
            drop(held);
            assert!(result.is_err(), "initial save bypassed ownership lock");
            assert_eq!(*vault.bytes.borrow(), before);
            assert_eq!(issued.rid, 123);
            commit_shutdown_initial_identity(&dir, &vault, &issued).unwrap();
            assert_eq!(storage::load(&vault).unwrap().unwrap().rid, issued.rid);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn shutdown_initial_identity_preserves_a_concurrently_imported_identity() {
        let directory = std::env::temp_dir().join(format!(
            "openrad-initial-concurrent-{}-{}",
            std::process::id(),
            u64::from_le_bytes(openrad::crypto::random_array())
        ));
        let dir = openrad::daemon::DataDir::open(Some(directory.clone())).unwrap();
        let vault = InitialMemoryVault::default();
        let issued = issued_initial_identity(&vault);
        let mut concurrent = issued.clone();
        concurrent.rid = 456;
        storage::save(&vault, &concurrent).unwrap();
        let before = vault.bytes.borrow().clone();
        let result = commit_shutdown_initial_identity(&dir, &vault, &issued);
        assert!(
            result.is_err(),
            "initial save overwrote a concurrent identity"
        );
        assert_eq!(*vault.bytes.borrow(), before);
        assert_eq!(issued.rid, 123);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn shutdown_initial_identity_cannot_save_behind_a_new_file_profile() {
        let directory = std::env::temp_dir().join(format!(
            "openrad-initial-file-profile-{}-{}",
            std::process::id(),
            u64::from_le_bytes(openrad::crypto::random_array())
        ));
        let dir = openrad::daemon::DataDir::open(Some(directory.clone())).unwrap();
        let vault = InitialMemoryVault::default();
        let issued = issued_initial_identity(&vault);
        let mut imported = issued.clone();
        imported.rid = 456;
        imported
            .save(&ReportDirectory::new(&directory.join("profile")).unwrap())
            .unwrap();
        let vault_before = vault.bytes.borrow().clone();
        let file_before = std::fs::read(dir.identity()).unwrap();
        assert!(commit_shutdown_initial_identity(&dir, &vault, &issued).is_err());
        assert_eq!(*vault.bytes.borrow(), vault_before);
        assert_eq!(std::fs::read(dir.identity()).unwrap(), file_before);
        assert_eq!(issued.rid, 123);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn shutdown_replacement_waits_for_profile_ownership_and_retries_the_same_identity() {
        for service_owned in [false, true] {
            let directory = std::env::temp_dir().join(format!(
                "openrad-shutdown-replacement-{}-{}",
                std::process::id(),
                u64::from_le_bytes(openrad::crypto::random_array())
            ));
            let paths = Paths::new(Some(directory.clone())).unwrap();
            let dir = openrad::daemon::DataDir::open(Some(directory.clone())).unwrap();
            let original = Identity::from_secret(br#"{"format":"openrad-identity-v1","rid":123,"vip":"26.0.0.5","node_name":"original","address":"00000000000000000000000000000000","credential":"010203040506","server_address":"192.0.2.1"}"#).unwrap();
            original
                .save(&ReportDirectory::new(&directory.join("profile")).unwrap())
                .unwrap();
            let before = std::fs::read(dir.identity()).unwrap();
            let mut next = original.clone();
            next.rid = 456;
            let mut replacement = storage::Replacement::default();
            replacement.prepare(|| Ok(next)).unwrap();
            let mut current = Some(original.clone());
            let held = if service_owned {
                dir.stopped_lock()
            } else {
                dir.try_profile_lock()
            }
            .unwrap();
            assert!(
                commit_shutdown_replacement(&paths, &dir, &mut replacement, &mut current).is_err()
            );
            assert!(replacement.is_pending());
            assert_eq!(current.as_ref().unwrap().rid, 123);
            assert_eq!(std::fs::read(dir.identity()).unwrap(), before);
            drop(held);
            commit_shutdown_replacement(&paths, &dir, &mut replacement, &mut current).unwrap();
            assert!(!replacement.is_pending());
            assert_eq!(current.as_ref().unwrap().rid, 456);
            assert_eq!(dir.load_identity().unwrap().rid, 456);

            // Another frontend may have replaced the old identity between retries.
            let mut concurrent = original.clone();
            concurrent.rid = 789;
            dir.save_identity(&concurrent).unwrap();
            replacement.prepare(|| Ok(original)).unwrap();
            assert!(
                commit_shutdown_replacement(&paths, &dir, &mut replacement, &mut current).is_err()
            );
            assert!(replacement.is_pending());
            assert_eq!(dir.load_identity().unwrap().rid, 789);
            assert_eq!(current.as_ref().unwrap().rid, 456);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn startup_import_preserves_identity_when_another_frontend_owns_the_profile() {
        for service_owned in [false, true] {
            let directory = std::env::temp_dir().join(format!(
                "openrad-import-lock-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let paths = Paths::new(Some(directory.clone())).unwrap();
            paths
                .save_settings(&Settings {
                    auto_connect: false,
                    ..Settings::default()
                })
                .unwrap();
            let dir = openrad::daemon::DataDir::open(Some(directory.clone())).unwrap();
            let original = Identity::from_secret(br#"{"format":"openrad-identity-v1","rid":123,"vip":"26.0.0.5","node_name":"original","address":"00000000000000000000000000000000","credential":"010203040506","server_address":"192.0.2.1"}"#).unwrap();
            original
                .save(&ReportDirectory::new(&directory.join("profile")).unwrap())
                .unwrap();
            let before = std::fs::read(dir.identity()).unwrap();
            let mut imported = original.clone();
            imported.node_name = "imported".into();
            let import_dir = ReportDirectory::new(&directory.join("import")).unwrap();
            imported.save(&import_dir).unwrap();
            let lock = if service_owned {
                dir.stopped_lock()
            } else {
                dir.try_profile_lock()
            }
            .unwrap();
            let (sender, actions) = mpsc::channel();
            sender.send(Action::Shutdown).unwrap();
            let notices = Notices::default();
            let published = notices.clone();
            manager(
                paths,
                Some(directory.join("import/identity.json")),
                None,
                runtime::Options::default(),
                actions,
                Cancellation::default(),
                Arc::new(move |notice| published.send(notice)),
            );
            assert_eq!(
                std::fs::read(dir.identity()).unwrap(),
                before,
                "an import must not bypass another frontend's lock"
            );
            assert!(notices
                .try_iter()
                .any(|notice| matches!(notice, Notice::Phase(Phase::Error, _))));
            drop(lock);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn offline_settings_preserve_identity_when_another_frontend_owns_the_profile() {
        for service_owned in [false, true] {
            let directory = std::env::temp_dir().join(format!(
                "openrad-rename-lock-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let paths = Paths::new(Some(directory.clone())).unwrap();
            let settings = Settings {
                auto_connect: false,
                node_name: "original".into(),
                ..Settings::default()
            };
            paths.save_settings(&settings).unwrap();
            let dir = openrad::daemon::DataDir::open(Some(directory.clone())).unwrap();
            let original = Identity::from_secret(br#"{"format":"openrad-identity-v1","rid":123,"vip":"26.0.0.5","node_name":"original","address":"00000000000000000000000000000000","credential":"010203040506","server_address":"192.0.2.1"}"#).unwrap();
            original
                .save(&ReportDirectory::new(&directory.join("profile")).unwrap())
                .unwrap();
            let before = std::fs::read(dir.identity()).unwrap();
            let lock = if service_owned {
                dir.stopped_lock()
            } else {
                dir.try_profile_lock()
            }
            .unwrap();
            let (sender, actions) = mpsc::channel();
            sender
                .send(Action::Save {
                    next: Settings {
                        node_name: "renamed".into(),
                        ..settings.clone()
                    },
                    previous: settings,
                })
                .unwrap();
            sender.send(Action::Shutdown).unwrap();
            let notices = Notices::default();
            let published = notices.clone();
            manager(
                paths,
                None,
                None,
                runtime::Options::default(),
                actions,
                Cancellation::default(),
                Arc::new(move |notice| published.send(notice)),
            );
            assert_eq!(
                std::fs::read(dir.identity()).unwrap(),
                before,
                "offline settings must not bypass another frontend's lock"
            );
            assert!(notices.try_iter().any(|notice| matches!(
                notice,
                Notice::Engine(runtime::Update::Operation { error: true, .. })
            )));
            drop(lock);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn the_notice_queue_keeps_working_after_a_producer_panics_while_holding_it() {
        let notices = Notices::default();
        let producer = notices.clone();
        let panicked = thread::spawn(move || {
            let _held = producer.0.lock().unwrap();
            panic!("synthetic fault while holding the notice queue");
        })
        .join();
        assert!(panicked.is_err());
        assert!(notices.0.is_poisoned());
        notices.send(Notice::NodeName("after the fault".into()));
        let received: Vec<_> = notices.try_iter().collect();
        assert!(matches!(
            received.as_slice(),
            [Notice::NodeName(name)] if name == "after the fault"
        ));
        assert_eq!(notices.try_iter().count(), 0);
    }

    #[test]
    fn reply_fields_move_without_losing_other_status_fields() {
        let mut data = serde_json::json!({
            "phase": "connected",
            "snapshot": runtime::Snapshot::default(),
            "cursor": 9,
        });
        let _: runtime::Snapshot =
            serde_json::from_value(take_reply_field(&mut data, "snapshot")).unwrap();
        assert_eq!(data["phase"], "connected");
        assert_eq!(data["cursor"], 9);
        assert!(take_reply_field(&mut data, "missing").is_null());
        for mut malformed in [serde_json::Value::Null, serde_json::json!([1, 2])] {
            assert!(take_reply_field(&mut malformed, "snapshot").is_null());
        }
    }

    #[test]
    fn reset_cancels_queued_connections_and_later_shutdown_cancels_reset() {
        let (backend, actions) = Backend::recording_fixture();
        backend.send(Action::Disconnect);
        backend.send(Action::Connect);
        backend.send(Action::ResetIdentity);
        assert!(backend.cancel.connection.load(Ordering::Relaxed));
        assert!(!backend.cancel.replacement.load(Ordering::Relaxed));
        assert!(matches!(actions.recv().unwrap(), Action::Disconnect));
        assert!(matches!(actions.recv().unwrap(), Action::Connect));
        assert!(matches!(actions.recv().unwrap(), Action::ResetIdentity));
        backend.send(Action::Shutdown);
        assert!(backend.cancel.replacement.load(Ordering::Relaxed));
    }

    #[test]
    fn replacement_save_retries_keep_the_issued_identity() {
        use std::cell::{Cell, RefCell};
        struct Vault {
            attempts: Cell<u32>,
            secret: RefCell<Option<Vec<u8>>>,
        }
        impl storage::Vault for Vault {
            fn get(&self) -> Result<Option<zeroize::Zeroizing<Vec<u8>>>> {
                Ok(self.secret.borrow().clone().map(zeroize::Zeroizing::new))
            }
            fn set(&self, secret: &[u8]) -> Result<()> {
                let attempt = self.attempts.get() + 1;
                self.attempts.set(attempt);
                ensure!(attempt >= 3, "temporarily locked");
                *self.secret.borrow_mut() = Some(secret.to_vec());
                Ok(())
            }
        }
        let vault = Vault {
            attempts: Cell::new(0),
            secret: RefCell::new(None),
        };
        let next = Identity::from_secret(br#"{"format":"openrad-identity-v1","rid":456,"vip":"26.0.0.6","node_name":"synthetic","address":"00000000000000000000000000000000","credential":"010203040506","server_address":"192.0.2.1"}"#).unwrap();
        let mut replacement = storage::Replacement::default();
        replacement.prepare(|| Ok(next)).unwrap();
        let mut current = None;
        let report: Report = Arc::new(|_| {});
        commit_replacement(&mut replacement, &vault, &mut current, &report).unwrap();
        assert_eq!(vault.attempts.get(), 3);
        assert_eq!(current.unwrap().rid, 456);
        assert_eq!(storage::load(&vault).unwrap().unwrap().rid, 456);
        assert!(!replacement.is_pending());
    }

    #[test]
    fn snapshots_stay_bounded_without_crossing_phase_or_operation_events() {
        let notices = Notices::default();
        let state = |n| {
            Notice::Engine(runtime::Update::State(runtime::Snapshot {
                elapsed_secs: n,
                ..Default::default()
            }))
        };
        for n in 0..10_000 {
            notices.send(state(n));
        }
        notices.send(Notice::Engine(runtime::Update::Operation {
            message: "keep this result".into(),
            error: false,
        }));
        for n in 10_000..20_000 {
            notices.send(state(n));
        }
        notices.send(Notice::Phase(Phase::Disconnected, "finished".into()));
        let mut queued = notices.try_iter();
        assert_eq!(queued.len(), 4);
        assert!(
            matches!(queued.next(), Some(Notice::Engine(runtime::Update::State(s))) if s.elapsed_secs == 9999)
        );
        assert!(
            matches!(queued.next(), Some(Notice::Engine(runtime::Update::Operation { message, .. })) if message == "keep this result")
        );
        assert!(
            matches!(queued.next(), Some(Notice::Engine(runtime::Update::State(s))) if s.elapsed_secs == 19999)
        );
        assert!(matches!(
            queued.next(),
            Some(Notice::Phase(Phase::Disconnected, _))
        ));
        assert_eq!(notices.try_iter().count(), 0);
    }

    #[test]
    fn identical_adjacent_phases_are_coalesced_without_losing_transitions() {
        let notices = Notices::default();
        notices.send(Notice::Phase(Phase::Connecting, "dialing".into()));
        notices.send(Notice::Phase(Phase::Connecting, "dialing".into()));
        notices.send(Notice::Phase(Phase::Connected, "ready".into()));
        notices.send(Notice::Engine(runtime::Update::Operation {
            message: "joined".into(),
            error: false,
        }));
        notices.send(Notice::Phase(Phase::Connected, "ready".into()));
        let received: Vec<_> = notices.try_iter().collect();
        assert_eq!(received.len(), 4);
        assert!(matches!(
            &received[0],
            Notice::Phase(Phase::Connecting, message) if message == "dialing"
        ));
        assert!(matches!(
            &received[1],
            Notice::Phase(Phase::Connected, message) if message == "ready"
        ));
        assert!(matches!(
            &received[2],
            Notice::Engine(runtime::Update::Operation { message, .. }) if message == "joined"
        ));
        assert!(matches!(
            &received[3],
            Notice::Phase(Phase::Connected, message) if message == "ready"
        ));
    }

    #[test]
    fn onboarding_blocks_background_autoconnect_until_preferences_are_saved() {
        let mut settings = Settings::default();
        assert!(settings.auto_connect);
        assert!(!should_autoconnect(&settings, true, false));
        settings.onboarding_complete = true;
        assert!(should_autoconnect(&settings, true, false));
        assert!(!should_autoconnect(&settings, false, false));
        assert!(!should_autoconnect(&settings, true, true));
        settings.auto_connect = false;
        assert!(!should_autoconnect(&settings, true, false));
    }

    #[test]
    fn configurable_reconnect_delay_doubles_and_caps() {
        let settings = Settings::default();
        assert_eq!(reconnect_delay(&settings, 1), Duration::from_secs(2));
        assert_eq!(reconnect_delay(&settings, 2), Duration::from_secs(4));
        assert_eq!(reconnect_delay(&settings, 10), Duration::from_secs(300));
    }
    #[cfg(unix)]
    #[test]
    fn failed_reset_cancels_connect_and_cannot_be_hidden_by_old_service_status() {
        use openrad::daemon::{DataDir, Reply, Request};
        use std::{
            io::{Read, Write},
            os::unix::net::UnixListener,
        };
        for running in [false, true] {
            let directory = std::env::temp_dir().join(format!(
                "openrad-reset-{}-{}",
                std::process::id(),
                rand_suffix()
            ));
            let paths = Paths::new(Some(directory.clone())).unwrap();
            paths
                .save_settings(&Settings {
                    auto_connect: false,
                    ..Settings::default()
                })
                .unwrap();
            let dir = DataDir::open(Some(directory.clone())).unwrap();
            let old = Identity::from_secret(br#"{"format":"openrad-identity-v1","rid":123,"vip":"26.0.0.5","node_name":"synthetic","address":"00000000000000000000000000000000","credential":"010203040506","server_address":"192.0.2.1"}"#).unwrap();
            old.save(&ReportDirectory::new(&directory.join("profile")).unwrap())
                .unwrap();
            let saved = std::fs::read(dir.identity()).unwrap();
            let lock = dir.try_profile_lock().unwrap();
            let stop_server = Arc::new(AtomicBool::new(false));
            let server = running.then(|| {
                let listener = UnixListener::bind(dir.socket()).unwrap();
                listener.set_nonblocking(true).unwrap();
                let stop = stop_server.clone();
                thread::spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        match listener.accept() {
                            Ok((mut stream, _)) => {
                                stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                                let mut bytes = Vec::new();
                                stream.read_to_end(&mut bytes).unwrap();
                                assert!(matches!(serde_json::from_slice::<Request>(&bytes).unwrap(), Request::Status | Request::Stop));
                                let reply = Reply { ok: true, message: "connecting".into(), data: serde_json::json!({"phase":"connecting", "rid":123, "node_name":"synthetic"}) };
                                stream.write_all(&serde_json::to_vec(&reply).unwrap()).unwrap();
                            }
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
                            Err(error) => panic!("{error}"),
                        }
                    }
                })
            });
            let (backend, actions) = Backend::recording_fixture();
            let cancel = backend.cancel.clone();
            let (publish, notices) = mpsc::channel();
            // With no service this exactly exercises Disconnect -> queued
            // Connect -> Reset. An old service is left running in the second
            // case so its Connecting status must not overwrite the reset error.
            if !running {
                backend.send(Action::Disconnect);
                backend.send(Action::Connect);
            }
            backend.send(Action::ResetIdentity);
            let worker = thread::spawn(move || {
                manager(
                    paths,
                    None,
                    None,
                    runtime::Options::default(),
                    actions,
                    cancel,
                    Arc::new(move |notice| {
                        publish.send(notice).unwrap();
                    }),
                )
            });
            let until = Instant::now() + Duration::from_secs(3);
            loop {
                assert!(
                    Instant::now() < until,
                    "reset must leave its busy phase promptly"
                );
                if let Notice::Phase(phase, message) =
                    notices.recv_timeout(Duration::from_millis(500)).unwrap()
                {
                    if phase == Phase::Error {
                        assert!(message.contains("Identity reset failed"));
                        assert!(message.contains("Another frontend"));
                        break;
                    }
                    if !running {
                        assert_ne!(phase, Phase::Connecting);
                    }
                }
            }
            let until = Instant::now() + Duration::from_millis(600);
            while Instant::now() < until {
                if let Ok(Notice::Phase(phase, _)) =
                    notices.recv_timeout(Duration::from_millis(100))
                {
                    assert_eq!(
                        phase,
                        Phase::Error,
                        "old status must not obscure the failure"
                    );
                }
            }
            assert_eq!(std::fs::read(dir.identity()).unwrap(), saved);
            backend.send(Action::Shutdown);
            while !matches!(
                notices.recv_timeout(Duration::from_secs(3)).unwrap(),
                Notice::Stopped
            ) {}
            worker.join().unwrap();
            stop_server.store(true, Ordering::Relaxed);
            if let Some(server) = server {
                server.join().unwrap();
            }
            drop(lock);
            std::fs::remove_dir_all(directory).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn switching_servers_restores_each_servers_identity_without_deleting_any() {
        use openrad::daemon::DataDir;
        let directory = std::env::temp_dir().join(format!(
            "openrad-server-{}-{}",
            std::process::id(),
            rand_suffix()
        ));
        let paths = Paths::new(Some(directory.clone())).unwrap();
        paths
            .save_settings(&Settings {
                auto_connect: false,
                ..Settings::default()
            })
            .unwrap();
        let identity = |rid: u64| {
            Identity::from_secret(format!(r#"{{"format":"openrad-identity-v1","rid":{rid},"vip":"26.0.0.5","node_name":"synthetic","address":"00000000000000000000000000000000","credential":"010203040506","server_address":"192.0.2.1"}}"#).as_bytes()).unwrap()
        };
        identity(123)
            .save(&ReportDirectory::new(&directory.join("profile")).unwrap())
            .unwrap();
        let slot = directory.join("servers/192.0.2.10-18301");
        std::fs::create_dir_all(&slot).unwrap();
        identity(456)
            .save(&ReportDirectory::new(&slot.join("profile")).unwrap())
            .unwrap();
        let modulus = directory.join("synthetic-modulus.bin");
        std::fs::write(&modulus, openrad::SERVER_MODULUS).unwrap();
        let (backend, actions) = Backend::recording_fixture();
        let cancel = backend.cancel.clone();
        let (publish, notices) = mpsc::channel();
        let worker = thread::spawn(move || {
            manager(
                paths,
                None,
                None,
                runtime::Options::default(),
                actions,
                cancel,
                Arc::new(move |notice| {
                    publish.send(notice).unwrap();
                }),
            )
        });
        let choice = |modulus: Option<PathBuf>| ServerChoice {
            host: std::net::Ipv4Addr::new(192, 0, 2, 10),
            port: 18301,
            modulus,
        };
        // Wait for the result of one switch: the server, its identity and phase.
        let switched = |expected_server: Option<u16>, expected_rid: Option<u64>| {
            let (mut server, mut rid) = (None, None);
            let until = Instant::now() + Duration::from_secs(5);
            loop {
                assert!(Instant::now() < until, "server switch must finish promptly");
                match notices.recv_timeout(Duration::from_millis(500)) {
                    Ok(Notice::Server(value)) => server = Some(value.map(|s| s.port)),
                    Ok(Notice::Identity { rid: value, .. }) => rid = Some(Some(value)),
                    Ok(Notice::NoIdentity) => rid = Some(None),
                    Ok(Notice::Phase(Phase::Error, message)) => return Err(message),
                    Ok(Notice::Phase(Phase::Disconnected, message))
                        if message.contains("server") =>
                    {
                        assert_eq!(server, Some(expected_server));
                        assert_eq!(rid, Some(expected_rid));
                        return Ok(());
                    }
                    _ => {}
                }
            }
        };
        backend.send(Action::SetServer(Some(choice(Some(modulus.clone())))));
        switched(Some(18301), Some(456)).unwrap();
        backend.send(Action::SetServer(None));
        switched(None, Some(123)).unwrap();
        // The saved modulus is reused; an invalid one is refused before saving.
        backend.send(Action::SetServer(Some(choice(None))));
        switched(Some(18301), Some(456)).unwrap();
        std::fs::write(&modulus, [1, 2, 3]).unwrap();
        backend.send(Action::SetServer(None));
        switched(None, Some(123)).unwrap();
        backend.send(Action::SetServer(Some(choice(Some(modulus)))));
        assert!(switched(None, None)
            .unwrap_err()
            .contains("Could not change servers"));
        let dir = DataDir::open(Some(directory.clone())).unwrap();
        assert!(dir.server().is_none());
        assert_eq!(dir.load_identity().unwrap().rid, 123);
        assert_eq!(
            Identity::load(&slot.join("profile/identity.json"))
                .unwrap()
                .rid,
            456
        );
        backend.send(Action::Shutdown);
        while !matches!(
            notices.recv_timeout(Duration::from_secs(3)).unwrap(),
            Notice::Stopped
        ) {}
        worker.join().unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    fn rand_suffix() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    }

    #[cfg(unix)]
    #[test]
    fn stopping_service_retries_a_rejected_request_until_endpoint_disappears() {
        use openrad::daemon::{DataDir, Reply, Request};
        use std::{
            io::{Read, Write},
            os::unix::net::UnixListener,
        };
        let directory = std::env::temp_dir().join(format!(
            "openrad-stop-{}-{}",
            std::process::id(),
            rand_suffix()
        ));
        let dir = DataDir::open(Some(directory.clone())).unwrap();
        let socket = dir.socket();
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            for attempt in 1..=3 {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut bytes = Vec::new();
                stream.read_to_end(&mut bytes).unwrap();
                assert!(matches!(
                    serde_json::from_slice::<Request>(&bytes).unwrap(),
                    Request::Stop
                ));
                stream
                    .write_all(
                        &serde_json::to_vec(&Reply {
                            ok: attempt == 3,
                            message: "busy".into(),
                            data: serde_json::Value::Null,
                        })
                        .unwrap(),
                    )
                    .unwrap();
            }
            drop(listener);
            std::fs::remove_file(socket).unwrap();
        });
        stop_service(&dir).unwrap();
        server.join().unwrap();
        assert!(!dir.endpoint_exists());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn crashed_service_socket_is_removed_before_reset_without_deleting_other_files() {
        use openrad::daemon::DataDir;
        use std::os::unix::net::UnixListener;
        let directory = std::env::temp_dir().join(format!(
            "openrad-stale-{}-{}",
            std::process::id(),
            rand_suffix()
        ));
        let dir = DataDir::open(Some(directory.clone())).unwrap();
        let listener = UnixListener::bind(dir.socket()).unwrap();
        let service_lock = dir.stopped_lock().unwrap();
        drop(listener);
        assert!(
            !dir.cleanup_stopped_endpoint().unwrap(),
            "an owned service must never be cleaned up"
        );
        assert!(dir.endpoint_exists());
        drop(service_lock);
        stop_service(&dir).unwrap();
        assert!(!dir.endpoint_exists());
        std::fs::write(dir.socket(), b"unrelated file").unwrap();
        assert!(dir.cleanup_stopped_endpoint().is_err());
        assert_eq!(std::fs::read(dir.socket()).unwrap(), b"unrelated file");
        std::fs::remove_dir_all(directory).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn desktop_inherits_a_cli_session_without_reading_the_vault_and_closes_without_stopping_it() {
        use openrad::{
            daemon::{DataDir, Reply, Request},
            protocol::Network,
        };
        use serde_json::json;
        use std::{
            io::{Read, Write},
            os::unix::net::UnixListener,
        };
        let directory = std::env::temp_dir().join(format!(
            "openrad-shared-ui-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let paths = Paths::new(Some(directory.clone())).unwrap();
        let dir = DataDir::open(Some(directory.clone())).unwrap();
        let listener = UnixListener::bind(dir.socket()).unwrap();
        listener.set_nonblocking(true).unwrap();
        let server_stop = Arc::new(AtomicBool::new(false));
        let cancel = server_stop.clone();
        let stopped_by_gui = Arc::new(AtomicBool::new(false));
        let stopped = stopped_by_gui.clone();
        let server = thread::spawn(move || {
            while !cancel.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        let mut bytes = Vec::new();
                        stream.read_to_end(&mut bytes).unwrap();
                        let request: Request = serde_json::from_slice(&bytes).unwrap();
                        let data = match request {
                            Request::Status => {
                                json!({"phase":"connected", "rid":123, "node_name":"cli-device",
                                "preferences": openrad::daemon::ServicePreferences::default(),
                                "snapshot":runtime::Snapshot { vip: Some("26.0.0.5".parse().unwrap()),
                                    networks:vec![Network { name:"Inherited LAN".into(), network_id:"a".into() }],
                                    ..Default::default() }})
                            }
                            Request::Search { query, .. } => {
                                assert_eq!(query, "friends");
                                json!({"networks":[{"name":"Friends","reported_count":4}],"cursor":0})
                            }
                            Request::Stop => {
                                stopped.store(true, Ordering::Relaxed);
                                serde_json::Value::Null
                            }
                            _ => serde_json::Value::Null,
                        };
                        stream
                            .write_all(
                                &serde_json::to_vec(&Reply {
                                    ok: true,
                                    message: "Requested".into(),
                                    data,
                                })
                                .unwrap(),
                            )
                            .unwrap();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5))
                    }
                    Err(error) => panic!("{error}"),
                }
            }
        });
        let (send, actions) = mpsc::channel();
        let (publish, notices) = mpsc::channel();
        let worker = thread::spawn(move || {
            manager(
                paths,
                None,
                None,
                runtime::Options::default(),
                actions,
                Cancellation::default(),
                Arc::new(move |notice| {
                    publish.send(notice).unwrap();
                }),
            )
        });
        let until = Instant::now() + Duration::from_secs(3);
        let mut inherited = false;
        let mut named = false;
        while Instant::now() < until && !(inherited && named) {
            match notices.recv_timeout(Duration::from_millis(200)).unwrap() {
                Notice::Identity { rid: 123, name } => {
                    assert_eq!(name, "cli-device");
                    named = true;
                }
                Notice::Engine(runtime::Update::State(snapshot)) => {
                    assert_eq!(snapshot.networks[0].name, "Inherited LAN");
                    inherited = true;
                }
                Notice::Phase(Phase::Error, message) => {
                    panic!("must inherit before accessing the vault: {message}")
                }
                _ => {}
            }
        }
        assert!(inherited && named);
        send.send(Action::Engine(runtime::Command::Search {
            query: "friends".into(),
            cursor: 0,
        }))
        .unwrap();
        loop {
            if let Notice::CatalogResult {
                query, networks, ..
            } = notices.recv_timeout(Duration::from_secs(3)).unwrap()
            {
                assert_eq!(query, "friends");
                assert_eq!(networks[0].name, "Friends");
                break;
            }
        }
        send.send(Action::Shutdown).unwrap();
        while !matches!(
            notices.recv_timeout(Duration::from_secs(3)).unwrap(),
            Notice::Stopped
        ) {}
        worker.join().unwrap();
        assert!(!stopped_by_gui.load(Ordering::Relaxed));
        server_stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }
}
