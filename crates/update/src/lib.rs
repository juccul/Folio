//! User-initiated updates. Polling reads small signed metadata; it never fetches packages.
mod download;
#[cfg(target_os = "linux")]
pub mod flatpak;
mod http;
pub mod manifest;
mod windows;
#[cfg(test)]
mod worker_tests;

use http::Client;
use manifest::{Channel, Release};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Checking,
    Current,
    Available {
        version: String,
    },
    Downloading {
        version: String,
        percent: u8,
    },
    Ready {
        version: String,
    },
    Preparing {
        version: String,
    },
    Failed {
        version: String,
        error: String,
        ready: bool,
    },
    Exit,
}
impl State {
    pub fn version(&self) -> Option<&str> {
        match self {
            Self::Available { version }
            | Self::Downloading { version, .. }
            | Self::Ready { version }
            | Self::Preparing { version }
            | Self::Failed { version, .. } => Some(version),
            _ => None,
        }
    }
    pub fn can_download(&self) -> bool {
        matches!(
            self,
            Self::Available { .. } | Self::Failed { ready: false, .. }
        )
    }
    pub fn can_restart(&self) -> bool {
        matches!(self, Self::Ready { .. } | Self::Failed { ready: true, .. })
    }
    pub fn busy(&self) -> bool {
        matches!(self, Self::Downloading { .. } | Self::Preparing { .. })
    }
}
enum Command {
    Check,
    Download,
    Restart(PathBuf),
}
pub type Wakeup = Arc<dyn Fn() + Send + Sync>;

#[derive(Clone)]
struct EventSink {
    tx: Sender<Event>,
    wakeup: Arc<std::sync::Mutex<Option<Wakeup>>>,
}
impl EventSink {
    fn send(&self, event: Event) -> Result<(), mpsc::SendError<Event>> {
        let result = self.tx.send(event);
        if result.is_ok() {
            let wake = self.wakeup.lock().ok().and_then(|g| g.clone());
            if let Some(wake) = wake {
                wake();
            }
        }
        result
    }
}

pub struct Updater {
    pub state: State,
    pub check_error: Option<String>,
    command: Option<Sender<Command>>,
    events: Receiver<Event>,
    wakeup: Arc<std::sync::Mutex<Option<Wakeup>>>,
    cancel: Arc<AtomicBool>,
}
enum Event {
    State(State),
    CheckState(State),
    CheckError(Option<String>),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    WindowsInstaller,
    WindowsPortable,
    Flatpak,
    Unsupported,
}
impl Backend {
    fn detect() -> Self {
        if cfg!(windows) {
            let installed = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent()?.parent().map(Path::to_path_buf))
                .is_some_and(|p| p.join("unins000.exe").is_file());
            if installed {
                Self::WindowsInstaller
            } else {
                Self::WindowsPortable
            }
        } else if Path::new("/.flatpak-info").is_file() {
            Self::Flatpak
        } else {
            Self::Unsupported
        }
    }
    fn asset(self, release: &Release) -> &manifest::Asset {
        if self == Self::WindowsPortable {
            &release.windows_portable
        } else {
            &release.windows_installer
        }
    }
}
impl Updater {
    pub fn set_wakeup(&self, wakeup: Wakeup) {
        if let Ok(mut slot) = self.wakeup.lock() {
            *slot = Some(wakeup);
        }
    }
    pub fn disabled() -> Self {
        let (_, events) = mpsc::channel();
        Self {
            state: State::Current,
            check_error: None,
            command: None,
            events,
            wakeup: Arc::new(std::sync::Mutex::new(None)),
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }
    pub fn new() -> Self {
        let (commands, receive) = mpsc::channel();
        let (tx, incoming) = mpsc::channel();
        let wakeup = Arc::new(std::sync::Mutex::new(None));
        let events = EventSink {
            tx,
            wakeup: wakeup.clone(),
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let backend = Backend::detect();
        let command = if backend == Backend::Unsupported {
            None
        } else {
            let stop = cancel.clone();
            thread::Builder::new()
                .name("folio-updates".into())
                .spawn(move || {
                    if let Err(error) = worker(receive, events.clone(), stop, backend) {
                        let _ = events.send(Event::CheckError(Some(error)));
                    }
                })
                .ok()
                .map(|_| commands)
        };
        Self {
            state: if command.is_some() {
                State::Checking
            } else {
                State::Current
            },
            check_error: None,
            command,
            events: incoming,
            wakeup,
            cancel,
        }
    }
    pub fn supported(&self) -> bool {
        self.command.is_some()
    }
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        for event in self.events.try_iter() {
            match event {
                Event::State(state) => self.state = state,
                Event::CheckState(state) => {
                    if !matches!(
                        self.state,
                        State::Downloading { .. } | State::Preparing { .. } | State::Exit
                    ) {
                        self.state = state;
                    }
                }
                Event::CheckError(error) => {
                    self.check_error = error;
                    if self.state == State::Checking {
                        self.state = State::Current;
                    }
                }
            }
            changed = true;
        }
        changed
    }
    pub fn check(&mut self) {
        if !self.state.busy()
            && let Some(command) = &self.command
        {
            self.check_error = None;
            if self.state == State::Current {
                self.state = State::Checking;
            }
            if command.send(Command::Check).is_err() {
                // The update service stopped; say so rather than check forever.
                self.command = None;
                self.check_error = Some("The update service stopped. Restart Folio to check again.".into());
                if self.state == State::Checking {
                    self.state = State::Current;
                }
            }
        }
    }
    pub fn download(&mut self) {
        if self.state.can_download()
            && let Some(command) = &self.command
        {
            let version = self.state.version().unwrap().to_owned();
            // Change state before sending so double clicks cannot enqueue two operations.
            self.state = State::Downloading {
                version: version.clone(),
                percent: 0,
            };
            if command.send(Command::Download).is_err() {
                self.command = None;
                self.state = State::Failed {
                    version,
                    error: "The update service stopped. Restart Folio to try again.".into(),
                    ready: false,
                };
            }
        }
    }
    pub fn restart(&mut self, data: PathBuf) -> bool {
        if self.state.can_restart()
            && let Some(command) = &self.command
        {
            let version = self.state.version().unwrap().to_owned();
            self.state = State::Preparing {
                version: version.clone(),
            };
            if command.send(Command::Restart(data)).is_ok() {
                return true;
            }
            self.command = None;
            self.state = State::Failed {
                version,
                error: "The update service stopped. Restart Folio to try again.".into(),
                ready: true,
            };
        }
        false
    }
}
impl Default for Updater {
    fn default() -> Self {
        Self::new()
    }
}
impl Drop for Updater {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}
fn cache_dir() -> PathBuf {
    // Keep packages outside custom libraries and outside the installation being replaced.
    cache_dir_at(&folio_platform::default_data_dir())
}
fn cache_dir_at(data: &Path) -> PathBuf {
    // The 0.1.0 distribution reset starts a new version sequence. Legacy metadata
    // may pin 0.1.4 and its deleted assets; retain it for recovery but never load it
    // into this sequence. Keep this namespace stable for subsequent releases.
    data.join("updates").join("v2")
}
fn cached_release(cache: &Path, channel: &Channel, current: &str) -> Option<Release> {
    fs::read(cache.join("release.json"))
        .ok()
        .and_then(|bytes| manifest::verify(&bytes, channel).ok())
        .filter(|release| release.newer_than(current).unwrap_or(false))
}
fn package_path(cache: &Path, backend: Backend, release: &Release) -> PathBuf {
    cache.join(format!(
        "folio-{}-{}.{}",
        release.version,
        backend.asset(release).sha256,
        if backend == Backend::WindowsPortable {
            "zip"
        } else {
            "exe"
        }
    ))
}
fn client() -> Result<Client, String> {
    Client::builder()
        .https_only(true)
        .user_agent(concat!("Folio/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(60 * 60))
        .build()
}
fn read_manifest(client: &Client, channel: &Channel) -> Result<Vec<u8>, String> {
    let response = client
        .get(channel.manifest_url())
        .header("Cache-Control", "no-cache")
        .timeout(Duration::from_secs(30))
        .send()?
        .error_for_status()?;
    let mut bytes = Vec::new();
    response
        .take(65537)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    Ok(bytes)
}
// A signed Flatpak-only repair can replace metadata that has not been staged.
// Keep every Windows payload and an already verified restart target pinned.
fn accepts_flatpak_repair(
    backend: Backend,
    ready: bool,
    previous: &Release,
    candidate: &Release,
) -> bool {
    backend == Backend::Flatpak
        && !ready
        && previous.schema == candidate.schema
        && previous.version == candidate.version
        && previous.windows_installer == candidate.windows_installer
        && previous.windows_portable == candidate.windows_portable
        && previous.windows_binary_sha256 == candidate.windows_binary_sha256
        && previous.flatpak_commit != candidate.flatpak_commit
}
// Only freshly verified channel metadata can authorize an offer. A current
// channel withdraws an obsolete cached offer, including a staged restart.
fn checked_offer(
    current: &str,
    candidate: &Release,
    previous: Option<&Release>,
    backend: Backend,
    ready: bool,
) -> Result<bool, String> {
    if !candidate.newer_than(current)? {
        return Ok(false);
    }
    if let Some(previous) = previous {
        let ordering = semver::Version::parse(&candidate.version)
            .map_err(|e| e.to_string())?
            .cmp(&semver::Version::parse(&previous.version).map_err(|e| e.to_string())?);
        if ordering.is_lt() {
            return Err("The update channel returned an older update than the verified cache. Try checking again later".into());
        }
        if ordering.is_eq()
            && previous != candidate
            && !accepts_flatpak_repair(backend, ready, previous, candidate)
        {
            return Err("The published release changed without increasing its version. Waiting for a new immutable release".into());
        }
    }
    Ok(true)
}
fn store_manifest(metadata: &Path, bytes: &[u8]) -> Result<(), String> {
    let partial = metadata.with_extension(format!("{}.tmp", std::process::id()));
    fs::write(&partial, bytes).map_err(|e| e.to_string())?;
    folio_platform::publish_file(&partial, metadata).map_err(|e| e.to_string())
}
struct WorkerConfig {
    backend: Backend,
    channel: Channel,
    cache: PathBuf,
    current: &'static str,
}
fn worker(
    commands: Receiver<Command>,
    events: EventSink,
    cancel: Arc<AtomicBool>,
    backend: Backend,
) -> Result<(), String> {
    // Defer TLS root loading, HTTP client setup, and initial network check out
    // of the cold launch critical path unless the user explicitly triggers one.
    let mut pending_command = None;
    match commands.recv_timeout(Duration::from_secs(8)) {
        Ok(cmd) => pending_command = Some(cmd),
        Err(mpsc::RecvTimeoutError::Timeout) => {}
        Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
    }
    if cancel.load(Ordering::Relaxed) {
        return Ok(());
    }
    let client = client()?;
    let channel = Channel::bundled();
    let fetch_channel = channel.clone();
    let fetch_client = client.clone();
    worker_session_with_initial(
        commands,
        events,
        cancel,
        WorkerConfig {
            backend,
            channel,
            cache: cache_dir(),
            current: env!("CARGO_PKG_VERSION"),
        },
        client,
        pending_command,
        || read_manifest(&fetch_client, &fetch_channel),
    )
}
#[cfg(test)]
fn worker_session(
    commands: Receiver<Command>,
    events: EventSink,
    cancel: Arc<AtomicBool>,
    config: WorkerConfig,
    client: Client,
    fetch_manifest: impl FnMut() -> Result<Vec<u8>, String>,
) -> Result<(), String> {
    worker_session_with_initial(commands, events, cancel, config, client, None, fetch_manifest)
}
fn worker_session_with_initial(
    commands: Receiver<Command>,
    events: EventSink,
    cancel: Arc<AtomicBool>,
    config: WorkerConfig,
    client: Client,
    mut initial_command: Option<Command>,
    mut fetch_manifest: impl FnMut() -> Result<Vec<u8>, String>,
) -> Result<(), String> {
    let WorkerConfig {
        backend,
        channel,
        cache,
        current,
    } = config;
    fs::create_dir_all(&cache).map_err(|e| e.to_string())?;
    let metadata = cache.join("release.json");
    let mut release = cached_release(&cache, &channel, current);
    let mut ready = false;
    if let Some(r) = &release {
        ready = backend != Backend::Flatpak
            && download::verified(&package_path(&cache, backend, r), backend.asset(r));
        // Do not display cached offers until the channel confirms them. The
        // referenced release may have been withdrawn since the last session.
    }
    let mut next_check = Instant::now();
    let mut error_streak: u32 = 0;
    #[cfg(target_os = "linux")]
    let mut flatpak_ready = None;
    loop {
        let command = if let Some(cmd) = initial_command.take() {
            cmd
        } else {
            match commands.try_recv() {
                Ok(command) => command,
                Err(mpsc::TryRecvError::Disconnected) => break,
                Err(mpsc::TryRecvError::Empty) => {
                    if Instant::now() >= next_check {
                        Command::Check
                    } else {
                        match commands
                            .recv_timeout(next_check.saturating_duration_since(Instant::now()))
                        {
                            Ok(command) => command,
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(mpsc::RecvTimeoutError::Timeout) => Command::Check,
                        }
                    }
                }
            }
        };
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        match command {
            Command::Check => {
                match fetch_manifest()
                    .and_then(|bytes| manifest::verify(&bytes, &channel).map(|r| (bytes, r)))
                {
                    Ok((bytes, candidate)) => {
                        error_streak = 0;
                        next_check = Instant::now() + Duration::from_secs(6 * 60 * 60);
                        let offer = match checked_offer(
                            current,
                            &candidate,
                            release.as_ref(),
                            backend,
                            ready,
                        ) {
                            Ok(offer) => offer,
                            Err(error) => {
                                let _ = events.send(Event::CheckError(Some(error)));
                                continue;
                            }
                        };
                        let _ = events.send(Event::CheckError(None));
                        if offer {
                            if release.as_ref().is_none_or(|r| r != &candidate) {
                                #[cfg(target_os = "linux")]
                                {
                                    flatpak_ready = None;
                                }
                                ready = backend != Backend::Flatpak
                                    && download::verified(
                                        &package_path(&cache, backend, &candidate),
                                        backend.asset(&candidate),
                                    );
                            }
                            let _ = events.send(Event::CheckState(if ready {
                                State::Ready {
                                    version: candidate.version.clone(),
                                }
                            } else {
                                State::Available {
                                    version: candidate.version.clone(),
                                }
                            }));
                            release = Some(candidate);
                        } else {
                            release = None;
                            ready = false;
                            #[cfg(target_os = "linux")]
                            {
                                flatpak_ready = None;
                            }
                            let _ = events.send(Event::CheckState(State::Current));
                        }
                        // Persist current metadata too, so an obsolete offer cannot
                        // return on restart. Preserve staged packages/recovery jobs.
                        if let Err(error) = store_manifest(&metadata, &bytes) {
                            let _ = events.send(Event::CheckError(Some(format!(
                                "Could not save the checked update metadata: {error}"
                            ))));
                        }
                    }
                    Err(error) => {
                        let backoff_secs = match error_streak {
                            0 => 15 * 60,
                            1 => 60 * 60,
                            _ => 6 * 60 * 60,
                        };
                        error_streak = error_streak.saturating_add(1);
                        next_check = Instant::now() + Duration::from_secs(backoff_secs);
                        let _ = events.send(Event::CheckError(Some(format!(
                            "Could not check for updates: {error}"
                        ))));
                    }
                }
            }
            Command::Download => {
                let Some(r) = &release else {
                    let _ = events.send(Event::State(State::Current));
                    continue;
                };
                if ready {
                    let _ = events.send(Event::State(State::Ready {
                        version: r.version.clone(),
                    }));
                    continue;
                }
                let version = r.version.clone();
                let progress = |percent| {
                    let _ = events.send(Event::State(State::Downloading {
                        version: version.clone(),
                        percent,
                    }));
                };
                let cache_lock = if backend == Backend::Flatpak {
                    None
                } else {
                    match folio_platform::lock_data_dir(&cache) {
                        Ok(lock) => Some(lock),
                        Err(_) => {
                            let _ = events.send(Event::State(State::Failed { version, error: "Another Folio window is preparing an update. Wait for it to finish, then retry".into(), ready: false }));
                            continue;
                        }
                    }
                };
                let result = if backend == Backend::Flatpak {
                    #[cfg(target_os = "linux")]
                    {
                        flatpak::download(&r.flatpak_commit, &cancel, progress).map(|monitor| {
                            flatpak_ready = Some(monitor);
                        })
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        Err("Flatpak updates require Linux".into())
                    }
                } else {
                    download::fetch(
                        &client,
                        backend.asset(r),
                        &package_path(&cache, backend, r),
                        &cancel,
                        progress,
                    )
                };
                drop(cache_lock);
                ready = result.is_ok();
                let _ = events.send(Event::State(match result {
                    Ok(()) => State::Ready { version },
                    Err(error) => State::Failed {
                        version,
                        error,
                        ready: false,
                    },
                }));
            }
            Command::Restart(data) => {
                let Some(r) = &release else {
                    let _ = events.send(Event::State(State::Current));
                    continue;
                };
                if !ready {
                    let _ = events.send(Event::State(State::Available {
                        version: r.version.clone(),
                    }));
                    continue;
                }
                if backend != Backend::Flatpak
                    && !download::verified(&package_path(&cache, backend, r), backend.asset(r))
                {
                    ready = false;
                    let _ = events.send(Event::State(State::Failed {
                        version: r.version.clone(),
                        error: "The staged update changed; click Update to download it again"
                            .into(),
                        ready: false,
                    }));
                    continue;
                }
                let result = if backend == Backend::Flatpak {
                    #[cfg(target_os = "linux")]
                    {
                        flatpak_ready
                            .as_ref()
                            .ok_or_else(|| "Flatpak update is not ready".to_owned())
                            .and_then(|m| m.restart(&data))
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        Err("Flatpak updates require Linux".into())
                    }
                } else {
                    windows::prepare(
                        &cache,
                        &package_path(&cache, backend, r),
                        r,
                        backend == Backend::WindowsPortable,
                        &data,
                    )
                };
                if result.is_err() && backend == Backend::Flatpak {
                    ready = false;
                    #[cfg(target_os = "linux")]
                    {
                        flatpak_ready = None;
                    }
                    next_check = Instant::now() + Duration::from_secs(10 * 60);
                }
                let _ = events.send(Event::State(match result {
                    Ok(()) => State::Exit,
                    Err(error) => State::Failed {
                        version: r.version.clone(),
                        error,
                        ready,
                    },
                }));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use ring::{
        rand::SystemRandom,
        signature::{Ed25519KeyPair, KeyPair},
    };

    #[test]
    fn reset_ignores_legacy_signed_cache_without_removing_recovery_files() {
        let data = tempfile::tempdir().unwrap();
        let legacy = data.path().join("updates");
        let current = cache_dir_at(data.path());
        let key = Ed25519KeyPair::from_pkcs8(
            Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
                .unwrap()
                .as_ref(),
        )
        .unwrap();
        let channel = Channel {
            repository: "example/Folio".into(),
            public_key: STANDARD.encode(key.public_key().as_ref()),
        };
        let signed = |version: &str| {
            let mut release = release();
            release.version = version.into();
            for (asset, suffix) in [
                (&mut release.windows_installer, "windows-x64-setup.exe"),
                (&mut release.windows_portable, "windows-x64.zip"),
            ] {
                asset.url = format!(
                    "https://github.com/{}/releases/download/v{version}/folio-{version}-{suffix}",
                    channel.repository
                );
                asset.size = 4096;
            }
            let payload = serde_json::to_vec(&release).unwrap();
            serde_json::to_vec(&manifest::Envelope {
                signature: STANDARD.encode(key.sign(&payload).as_ref()),
                payload: STANDARD.encode(payload),
            })
            .unwrap()
        };
        fs::create_dir_all(legacy.join("job-existing")).unwrap();
        let original = signed("0.1.4");
        fs::write(legacy.join("release.json"), &original).unwrap();
        fs::write(legacy.join("job-existing/intent.json"), b"recovery").unwrap();
        fs::write(legacy.join("folio-0.1.4.exe"), b"staged package").unwrap();
        assert_eq!(
            cached_release(&legacy, &channel, "0.1.0").unwrap().version,
            "0.1.4"
        );
        assert!(cached_release(&current, &channel, "0.1.0").is_none());

        fs::create_dir_all(&current).unwrap();
        fs::write(current.join("release.json"), signed("0.1.0")).unwrap();
        assert!(cached_release(&current, &channel, "0.1.0").is_none());
        fs::write(current.join("release.json"), signed("0.1.1")).unwrap();
        assert_eq!(
            cached_release(&current, &channel, "0.1.0").unwrap().version,
            "0.1.1"
        );
        assert!(cached_release(&current, &channel, "0.1.1").is_none());
        assert!(cached_release(&current, &channel, "0.1.2").is_none());
        fs::write(current.join("release.json"), b"invalid metadata").unwrap();
        assert!(cached_release(&current, &channel, "0.1.0").is_none());

        assert_eq!(fs::read(legacy.join("release.json")).unwrap(), original);
        assert_eq!(
            fs::read(legacy.join("job-existing/intent.json")).unwrap(),
            b"recovery"
        );
        assert_eq!(
            fs::read(legacy.join("folio-0.1.4.exe")).unwrap(),
            b"staged package"
        );
    }

    fn release() -> Release {
        let asset = manifest::Asset {
            url: "https://github.com/juccul/Folio/releases/download/v0.1.4/package".into(),
            sha256: "a".repeat(64),
            size: 10,
        };
        Release {
            schema: 1,
            version: "0.1.4".into(),
            windows_installer: asset.clone(),
            windows_portable: asset,
            windows_binary_sha256: "b".repeat(64),
            flatpak_commit: "c".repeat(64),
        }
    }
    #[test]
    fn signed_flatpak_repair_refreshes_only_unstaged_flatpak_metadata() {
        let previous = release();
        let mut candidate = previous.clone();
        candidate.flatpak_commit = "d".repeat(64);
        assert!(accepts_flatpak_repair(
            Backend::Flatpak,
            false,
            &previous,
            &candidate
        ));
        for backend in [
            Backend::WindowsInstaller,
            Backend::WindowsPortable,
            Backend::Unsupported,
        ] {
            assert!(!accepts_flatpak_repair(
                backend, false, &previous, &candidate
            ));
        }
        assert!(!accepts_flatpak_repair(
            Backend::Flatpak,
            true,
            &previous,
            &candidate
        ));
        for changed in 0..5 {
            let mut unsafe_candidate = candidate.clone();
            match changed {
                0 => unsafe_candidate.schema += 1,
                1 => unsafe_candidate.version = "0.1.5".into(),
                2 => unsafe_candidate.windows_installer.size += 1,
                3 => unsafe_candidate.windows_portable.url.push_str("-changed"),
                _ => unsafe_candidate.windows_binary_sha256 = "e".repeat(64),
            }
            assert!(!accepts_flatpak_repair(
                Backend::Flatpak,
                false,
                &previous,
                &unsafe_candidate
            ));
        }
        assert!(!accepts_flatpak_repair(
            Backend::Flatpak,
            false,
            &previous,
            &previous
        ));
    }
    #[test]
    fn actions_require_available_or_verified_ready_state_and_double_clicks_are_ignored() {
        let (tx, commands) = mpsc::channel();
        let (_, events) = mpsc::channel();
        let mut updater = Updater {
            state: State::Current,
            check_error: None,
            command: Some(tx),
            events,
            wakeup: Arc::new(std::sync::Mutex::new(None)),
            cancel: Arc::new(AtomicBool::new(false)),
        };
        updater.download();
        assert!(!updater.restart("notes".into()));
        assert!(commands.try_recv().is_err());
        updater.state = State::Available {
            version: "0.1.4".into(),
        };
        assert!(!updater.restart("notes".into()));
        assert!(commands.try_recv().is_err());
        updater.download();
        updater.download();
        assert!(matches!(commands.try_recv(), Ok(Command::Download)));
        assert!(commands.try_recv().is_err());
        updater.restart("notes".into());
        assert!(commands.try_recv().is_err());
        updater.state = State::Ready {
            version: "0.1.4".into(),
        };
        updater.download();
        assert!(commands.try_recv().is_err());
        updater.restart("custom notes".into());
        updater.restart("notes".into());
        assert!(
            matches!(commands.try_recv(), Ok(Command::Restart(path)) if path == Path::new("custom notes"))
        );
        assert!(commands.try_recv().is_err());
    }
}
