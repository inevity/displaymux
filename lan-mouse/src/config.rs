use crate::capture_test::TestCaptureArgs;
use crate::emulation_test::TestEmulationArgs;
use crate::private_fs;
use clap::{Parser, Subcommand, ValueEnum};
use notify::event::ModifyKind;
use notify::{EventKind, RecommendedWatcher, Watcher};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::env::{self, VarError};
use std::fmt::Display;
use std::fs;
use std::io::{self, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use thiserror::Error;
use toml;
use toml_edit::{self, DocumentMut};

use lan_mouse_cli::CliArgs;
use lan_mouse_ipc::{DEFAULT_PORT, Position, SwitchHost};

use input_event::scancode::{
    self,
    Linux::{KeyLeftAlt, KeyLeftCtrl, KeyLeftMeta, KeyLeftShift},
};

use shadow_rs::shadow;

shadow!(build);

/// Local build's 8-byte ASCII short commit hash, suitable for use
/// in [`lan_mouse_proto::ProtoEvent::Hello`]. Pads with `'?'` if
/// shadow_rs returns an unexpected length so the field is always
/// well-formed on the wire.
pub fn local_commit() -> [u8; 8] {
    let bytes = build::SHORT_COMMIT.as_bytes();
    let mut out = [b'?'; 8];
    let n = bytes.len().min(8);
    out[..n].copy_from_slice(&bytes[..n]);
    out
}

const CONFIG_FILE_NAME: &str = "config.toml";
const CERT_FILE_NAME: &str = "lan-mouse.pem";

fn default_path() -> Result<PathBuf, VarError> {
    #[cfg(unix)]
    let default_path = {
        let xdg_config_home =
            env::var("XDG_CONFIG_HOME").unwrap_or(format!("{}/.config", env::var("HOME")?));
        format!("{xdg_config_home}/lan-mouse/")
    };

    #[cfg(not(unix))]
    let default_path = {
        let app_data =
            env::var("LOCALAPPDATA").unwrap_or(format!("{}/.config", env::var("USERPROFILE")?));
        format!("{app_data}\\lan-mouse\\")
    };
    Ok(PathBuf::from(default_path))
}

const DEFAULT_CLIPBOARD_MAX_BYTES: usize = 3 * 1024 * 1024;

#[derive(Serialize, Deserialize, Clone, PartialEq)]
struct ConfigToml {
    capture_backend: Option<CaptureBackend>,
    emulation_backend: Option<EmulationBackend>,
    emulation_display: Option<String>,
    port: Option<u16>,
    release_bind: Option<Vec<scancode::Linux>>,
    cert_path: Option<PathBuf>,
    clients: Option<Vec<TomlClient>>,
    authorized_fingerprints: Option<HashMap<String, String>>,
    switch_controller: Option<SwitchControllerToml>,
    clipboard: Option<ClipboardToml>,
}

impl Default for ConfigToml {
    fn default() -> Self {
        Self {
            capture_backend: None,
            emulation_backend: None,
            emulation_display: None,
            port: None,
            release_bind: None,
            cert_path: None,
            clients: None,
            authorized_fingerprints: None,
            switch_controller: None,
            clipboard: Some(ClipboardToml::default()),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
struct ClipboardToml {
    enabled: bool,
    max_bytes: usize,
}

impl Default for ClipboardToml {
    fn default() -> Self {
        Self {
            enabled: true,
            max_bytes: DEFAULT_CLIPBOARD_MAX_BYTES,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ClipboardConfig {
    pub(crate) enabled: bool,
    pub(crate) max_bytes: usize,
}

impl TryFrom<ClipboardToml> for ClipboardConfig {
    type Error = ConfigError;

    fn try_from(config: ClipboardToml) -> Result<Self, Self::Error> {
        if config.max_bytes == 0
            || config.max_bytes.checked_add(1).is_none()
            || u64::try_from(config.max_bytes).is_err()
        {
            return Err(ConfigError::Clipboard(
                "max_bytes must be non-zero and representable by the wire protocol".to_string(),
            ));
        }
        Ok(Self {
            enabled: config.enabled,
            max_bytes: config.max_bytes,
        })
    }
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
struct SwitchControllerToml {
    url: String,
    token: String,
    local_host: SwitchHost,
    server_host: SwitchHost,
    http_timeout_ms: u64,
    request_timeout_ms: u64,
    poll_interval_ms: u64,
    edge_double_tap_ms: u64,
    lease_ttl_ms: u64,
    renew_interval_ms: u64,
}

#[derive(Clone)]
pub(crate) struct SwitchControllerConfig {
    pub(crate) url: reqwest::Url,
    pub(crate) token: String,
    pub(crate) local_host: SwitchHost,
    pub(crate) server_host: SwitchHost,
    pub(crate) http_timeout_ms: u64,
    pub(crate) request_timeout_ms: u64,
    pub(crate) poll_interval_ms: u64,
    pub(crate) edge_double_tap_ms: u64,
    pub(crate) lease_ttl_ms: u64,
    pub(crate) renew_interval_ms: u64,
}

impl TryFrom<SwitchControllerToml> for SwitchControllerConfig {
    type Error = ConfigError;

    fn try_from(config: SwitchControllerToml) -> Result<Self, Self::Error> {
        let mut url = reqwest::Url::parse(&config.url)
            .map_err(|error| ConfigError::SwitchController(error.to_string()))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(ConfigError::SwitchController(
                "url must be an http(s) base URL without credentials, query, or fragment"
                    .to_string(),
            ));
        }
        if !url.path().ends_with('/') {
            let path = format!("{}/", url.path());
            url.set_path(&path);
        }
        if config.token.is_empty() {
            return Err(ConfigError::SwitchController(
                "token must not be empty".to_string(),
            ));
        }
        if config.http_timeout_ms == 0
            || config.request_timeout_ms == 0
            || config.poll_interval_ms == 0
            || config.edge_double_tap_ms == 0
            || config.lease_ttl_ms == 0
            || config.renew_interval_ms == 0
        {
            return Err(ConfigError::SwitchController(
                "all controller timing values must be non-zero".to_string(),
            ));
        }
        if config.http_timeout_ms > config.request_timeout_ms {
            return Err(ConfigError::SwitchController(
                "http_timeout_ms must not exceed request_timeout_ms".to_string(),
            ));
        }
        if config.poll_interval_ms >= config.request_timeout_ms {
            return Err(ConfigError::SwitchController(
                "poll_interval_ms must be less than request_timeout_ms".to_string(),
            ));
        }
        if config.request_timeout_ms >= config.lease_ttl_ms {
            return Err(ConfigError::SwitchController(
                "lease_ttl_ms must exceed request_timeout_ms".to_string(),
            ));
        }
        if config.renew_interval_ms >= config.lease_ttl_ms {
            return Err(ConfigError::SwitchController(
                "renew_interval_ms must be less than lease_ttl_ms".to_string(),
            ));
        }

        Ok(Self {
            url,
            token: config.token,
            local_host: config.local_host,
            server_host: config.server_host,
            http_timeout_ms: config.http_timeout_ms,
            request_timeout_ms: config.request_timeout_ms,
            poll_interval_ms: config.poll_interval_ms,
            edge_double_tap_ms: config.edge_double_tap_ms,
            lease_ttl_ms: config.lease_ttl_ms,
            renew_interval_ms: config.renew_interval_ms,
        })
    }
}

#[derive(Clone, Serialize, Deserialize, Debug, Eq, PartialEq)]
struct TomlClient {
    hostname: Option<String>,
    host_name: Option<String>,
    ips: Option<Vec<IpAddr>>,
    port: Option<u16>,
    position: Option<Position>,
    activate_on_startup: Option<bool>,
    switch_target: Option<SwitchHost>,
}

impl ConfigToml {
    fn new(path: &Path) -> Result<ConfigToml, ConfigError> {
        let config = fs::read_to_string(path)?;
        Ok(toml::from_str::<_>(&config)?)
    }
}

#[derive(Parser, Debug)]
#[command(author, version=build::CLAP_LONG_VERSION, about, long_about = None)]
struct Args {
    /// the listen port for lan-mouse
    #[arg(short, long)]
    port: Option<u16>,

    /// non-default config file location
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// capture backend override
    #[arg(long)]
    capture_backend: Option<CaptureBackend>,

    /// emulation backend override
    #[arg(long)]
    emulation_backend: Option<EmulationBackend>,

    /// path to non-default certificate location
    #[arg(long)]
    cert_path: Option<PathBuf>,

    /// subcommands
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Clone, Debug, Eq, PartialEq)]
pub enum Command {
    /// test input emulation
    TestEmulation(TestEmulationArgs),
    /// test input capture
    TestCapture(TestCaptureArgs),
    /// Lan Mouse commandline interface
    Cli(CliArgs),
    /// run in daemon mode
    Daemon,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
pub enum CaptureBackend {
    #[cfg(libei_capture)]
    #[serde(rename = "input-capture-portal")]
    InputCapturePortal,
    #[cfg(layer_shell_capture)]
    #[serde(rename = "layer-shell")]
    LayerShell,
    #[cfg(x11_capture)]
    #[serde(rename = "x11")]
    X11,
    #[cfg(windows)]
    #[serde(rename = "windows")]
    Windows,
    #[cfg(target_os = "macos")]
    #[serde(rename = "macos")]
    MacOs,
    #[serde(rename = "dummy")]
    Dummy,
}

impl Display for CaptureBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(libei_capture)]
            CaptureBackend::InputCapturePortal => write!(f, "input-capture-portal"),
            #[cfg(layer_shell_capture)]
            CaptureBackend::LayerShell => write!(f, "layer-shell"),
            #[cfg(x11_capture)]
            CaptureBackend::X11 => write!(f, "X11"),
            #[cfg(windows)]
            CaptureBackend::Windows => write!(f, "windows"),
            #[cfg(target_os = "macos")]
            CaptureBackend::MacOs => write!(f, "MacOS"),
            CaptureBackend::Dummy => write!(f, "dummy"),
        }
    }
}

impl From<CaptureBackend> for input_capture::Backend {
    fn from(backend: CaptureBackend) -> Self {
        match backend {
            #[cfg(libei_capture)]
            CaptureBackend::InputCapturePortal => Self::InputCapturePortal,
            #[cfg(layer_shell_capture)]
            CaptureBackend::LayerShell => Self::LayerShell,
            #[cfg(x11_capture)]
            CaptureBackend::X11 => Self::X11,
            #[cfg(windows)]
            CaptureBackend::Windows => Self::Windows,
            #[cfg(target_os = "macos")]
            CaptureBackend::MacOs => Self::MacOs,
            CaptureBackend::Dummy => Self::Dummy,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
pub enum EmulationBackend {
    #[cfg(wlroots_emulation)]
    #[serde(rename = "wlroots")]
    Wlroots,
    #[cfg(libei_emulation)]
    #[serde(rename = "libei")]
    Libei,
    #[cfg(rdp_emulation)]
    #[serde(rename = "xdp")]
    Xdp,
    #[cfg(x11_emulation)]
    #[serde(rename = "x11")]
    X11,
    #[cfg(windows)]
    #[serde(rename = "windows")]
    Windows,
    #[cfg(target_os = "macos")]
    #[serde(rename = "macos")]
    MacOs,
    #[serde(rename = "dummy")]
    Dummy,
}

impl From<EmulationBackend> for input_emulation::Backend {
    fn from(backend: EmulationBackend) -> Self {
        match backend {
            #[cfg(wlroots_emulation)]
            EmulationBackend::Wlroots => Self::Wlroots,
            #[cfg(libei_emulation)]
            EmulationBackend::Libei => Self::Libei,
            #[cfg(rdp_emulation)]
            EmulationBackend::Xdp => Self::Xdp,
            #[cfg(x11_emulation)]
            EmulationBackend::X11 => Self::X11,
            #[cfg(windows)]
            EmulationBackend::Windows => Self::Windows,
            #[cfg(target_os = "macos")]
            EmulationBackend::MacOs => Self::MacOs,
            EmulationBackend::Dummy => Self::Dummy,
        }
    }
}

impl Display for EmulationBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(wlroots_emulation)]
            EmulationBackend::Wlroots => write!(f, "wlroots"),
            #[cfg(libei_emulation)]
            EmulationBackend::Libei => write!(f, "libei"),
            #[cfg(rdp_emulation)]
            EmulationBackend::Xdp => write!(f, "xdg-desktop-portal"),
            #[cfg(x11_emulation)]
            EmulationBackend::X11 => write!(f, "X11"),
            #[cfg(windows)]
            EmulationBackend::Windows => write!(f, "windows"),
            #[cfg(target_os = "macos")]
            EmulationBackend::MacOs => write!(f, "macos"),
            EmulationBackend::Dummy => write!(f, "dummy"),
        }
    }
}

#[derive(Clone)]
struct PendingWrite {
    seq: u64,
    config_toml: ConfigToml,
    serialized: String,
}

#[derive(Default)]
struct WriteTracker {
    /// Snapshots currently being written or recently written by the background writer.
    active_or_recent: VecDeque<(u64, ConfigToml)>,
    completed_seq: u64,
}

impl WriteTracker {
    fn record_start(&mut self, seq: u64, config_toml: ConfigToml) {
        self.active_or_recent.push_back((seq, config_toml));
        while self.active_or_recent.len() > 16
            && self
                .active_or_recent
                .front()
                .is_some_and(|(s, _)| *s < self.completed_seq)
        {
            self.active_or_recent.pop_front();
        }
    }

    fn mark_completed(&mut self, seq: u64) {
        if seq > self.completed_seq {
            self.completed_seq = seq;
        }
    }

    fn contains(&self, config: &ConfigToml) -> bool {
        self.active_or_recent.iter().any(|(_, snap)| snap == config)
    }

    fn prune_superseded(&mut self) {
        while self
            .active_or_recent
            .front()
            .is_some_and(|(s, _)| *s < self.completed_seq)
        {
            self.active_or_recent.pop_front();
        }
    }
}

struct ConfigWriter {
    tx: Option<tokio::sync::watch::Sender<Option<PendingWrite>>>,
    completed_rx: tokio::sync::watch::Receiver<u64>,
    tracker: Arc<Mutex<WriteTracker>>,
    task: Option<tokio::task::JoinHandle<()>>,
    last_enqueued_seq: u64,
}

#[cfg(test)]
#[derive(Clone, Default)]
struct TestIoHooks {
    write_delay: std::time::Duration,
    read_delay: std::time::Duration,
    read_count: Arc<std::sync::atomic::AtomicUsize>,
    write_count: Arc<std::sync::atomic::AtomicUsize>,
}

async fn execute_background_write(
    snapshot: PendingWrite,
    config_dir: &Path,
    config_path: &Path,
    tracker: &Arc<Mutex<WriteTracker>>,
    completed_tx: &tokio::sync::watch::Sender<u64>,
    #[cfg(test)] test_hooks: &TestIoHooks,
) -> u64 {
    let seq = snapshot.seq;
    if let Ok(mut guard) = tracker.lock() {
        guard.record_start(seq, snapshot.config_toml);
    }
    let dir = config_dir.to_path_buf();
    let path = config_path.to_path_buf();
    let serialized = snapshot.serialized;
    #[cfg(test)]
    let hooks = test_hooks.clone();

    let res = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        {
            hooks
                .write_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if !hooks.write_delay.is_zero() {
                std::thread::sleep(hooks.write_delay);
            }
        }
        atomic_write_config(&dir, &path, &serialized, seq)
    })
    .await;

    match res {
        Ok(Ok(())) => {}
        Ok(Err(e)) => {
            log::warn!("failed to write config to {config_path:?}: {e}");
        }
        Err(join_err) => {
            log::warn!("config writer task failed: {join_err}");
        }
    }

    if let Ok(mut guard) = tracker.lock() {
        guard.mark_completed(seq);
    }
    let _ = completed_tx.send(seq);
    seq
}

fn atomic_write_config(
    config_dir: &Path,
    config_path: &Path,
    serialized: &str,
    seq: u64,
) -> io::Result<()> {
    private_fs::create_private_dir_all(config_dir)?;
    let file_name = config_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(CONFIG_FILE_NAME);
    let tmp_path = config_dir.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    let write_result = (|| -> io::Result<()> {
        let mut f = private_fs::open_private_file_for_write(&tmp_path, 0o600)?;
        f.write_all(serialized.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp_path, config_path)?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_result
}

fn read_and_validate_config_file(config_path: &Path) -> Result<Option<ConfigToml>, io::Error> {
    log::info!("reading config from {config_path:?}");

    let current_config = fs::read_to_string(config_path)?;
    let current_config = match current_config.parse::<DocumentMut>() {
        Ok(c) => c,
        Err(e) => {
            log::warn!("{config_path:?} {e}");
            return Ok(None);
        }
    };
    match toml_edit::de::from_document::<ConfigToml>(current_config) {
        Ok(current_config) => {
            if let Some(controller) = current_config.switch_controller.clone() {
                if let Err(error) = SwitchControllerConfig::try_from(controller) {
                    log::warn!("{config_path:?}: {error}");
                    return Ok(None);
                }
            }
            if let Some(clipboard) = current_config.clipboard {
                if let Err(error) = ClipboardConfig::try_from(clipboard) {
                    log::warn!("{config_path:?}: {error}");
                    return Ok(None);
                }
            }
            Ok(Some(current_config))
        }
        Err(e) => {
            log::warn!("{config_path:?} {e}");
            Ok(None)
        }
    }
}

pub struct Config {
    /// command line arguments
    args: Args,
    /// path to the certificate file used
    cert_path: PathBuf,
    /// path to the config file used
    config_path: PathBuf,
    /// path to config directory (parent of above)
    config_dir: PathBuf,
    /// the (optional) toml config and it's path
    config_toml: Option<ConfigToml>,
    // filesystem watcher
    watcher: Option<notify::RecommendedWatcher>,
    // channel for filesystem events
    watch_rx: Option<tokio::sync::mpsc::Receiver<Result<notify::Event, notify::Error>>>,
    // serialized background writer
    writer: Option<ConfigWriter>,
    // in-flight background read task stored on self for cancellation safety in tokio::select!
    pending_read: Option<tokio::task::JoinHandle<Result<Option<ConfigToml>, io::Error>>>,
    // set if a relevant watcher event arrives while `pending_read` is in flight
    reload_pending: bool,
    #[cfg(test)]
    test_hooks: TestIoHooks,
}

#[derive(Clone)]
pub(crate) struct ConfigClient {
    pub ips: HashSet<IpAddr>,
    pub hostname: Option<String>,
    pub port: u16,
    pub pos: Position,
    pub active: bool,
    pub switch_target: Option<SwitchHost>,
}

impl From<TomlClient> for ConfigClient {
    fn from(toml: TomlClient) -> Self {
        let active = toml.activate_on_startup.unwrap_or(false);
        let switch_target = toml.switch_target;
        let hostname = toml.hostname;
        let ips = HashSet::from_iter(toml.ips.into_iter().flatten());
        let port = toml.port.unwrap_or(DEFAULT_PORT);
        let pos = toml.position.unwrap_or_default();
        Self {
            ips,
            hostname,
            port,
            pos,
            active,
            switch_target,
        }
    }
}

impl From<ConfigClient> for TomlClient {
    fn from(client: ConfigClient) -> Self {
        let hostname = client.hostname;
        let host_name = None;
        let mut ips = client.ips.into_iter().collect::<Vec<_>>();
        ips.sort();
        let ips = Some(ips);
        let port = if client.port == DEFAULT_PORT {
            None
        } else {
            Some(client.port)
        };
        let position = Some(client.pos);
        let activate_on_startup = if client.active { Some(true) } else { None };
        let switch_target = client.switch_target;
        Self {
            hostname,
            host_name,
            ips,
            port,
            position,
            activate_on_startup,
            switch_target,
        }
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error(transparent)]
    Toml(#[from] toml::de::Error),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Var(#[from] VarError),
    #[error(transparent)]
    Watcher(#[from] notify::Error),
    #[error("invalid switch controller configuration: {0}")]
    SwitchController(String),
    #[error("invalid clipboard configuration: {0}")]
    Clipboard(String),
}

const DEFAULT_RELEASE_KEYS: [scancode::Linux; 4] =
    [KeyLeftCtrl, KeyLeftShift, KeyLeftMeta, KeyLeftAlt];

impl Config {
    pub fn load() -> Result<Self, ConfigError> {
        Self::load_from_args(Args::parse())
    }

    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self {
            args: Args::parse_from(["lan-mouse"]),
            cert_path: PathBuf::from("/tmp/lan-mouse-test.pem"),
            config_path: PathBuf::from("/tmp/lan-mouse-test.toml"),
            config_dir: PathBuf::from("/tmp"),
            config_toml: None,
            watcher: None,
            watch_rx: None,
            writer: None,
            pending_read: None,
            reload_pending: false,
            test_hooks: TestIoHooks::default(),
        }
    }

    fn load_from_args(args: Args) -> Result<Self, ConfigError> {
        // --config <file> overrules default location
        let config_path = match args.config.clone() {
            Some(path) => path,
            None => default_path()?.join(CONFIG_FILE_NAME),
        };
        let config_dir = config_path
            .parent()
            .expect("config directory")
            .to_path_buf();

        let config_toml = match ConfigToml::new(&config_path) {
            Ok(c) => Some(c),
            Err(ConfigError::Io(e)) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        if let Some(controller) = config_toml
            .as_ref()
            .and_then(|config| config.switch_controller.clone())
        {
            SwitchControllerConfig::try_from(controller)?;
        }
        if let Some(clipboard) = config_toml.as_ref().and_then(|config| config.clipboard) {
            ClipboardConfig::try_from(clipboard)?;
        }

        // --cert-path <file> overrules default location
        let cert_path = match args
            .cert_path
            .clone()
            .or_else(|| config_toml.as_ref().and_then(|c| c.cert_path.clone()))
        {
            Some(path) => path,
            None => default_path()?.join(CERT_FILE_NAME),
        };

        Ok(Config {
            args,
            cert_path,
            config_path,
            config_dir,
            config_toml,
            watcher: None,
            watch_rx: None,
            writer: None,
            pending_read: None,
            reload_pending: false,
            #[cfg(test)]
            test_hooks: TestIoHooks::default(),
        })
    }

    /// Ensure the config directory and default config file exist, then start
    /// watching the config directory for live reloads. Intended for daemon mode.
    pub fn enable_watching(&mut self) -> Result<(), ConfigError> {
        if self.watcher.is_some() {
            return Ok(());
        }

        private_fs::create_private_dir_all(&self.config_dir)?;
        if !self.config_path.exists() {
            let default_toml = toml::to_string_pretty(&ConfigToml::default())
                .expect("default ConfigToml serialization cannot fail");
            match private_fs::create_new_private_file(&self.config_path, 0o600) {
                Ok(mut f) => {
                    f.write_all(default_toml.as_bytes())?;
                    f.sync_all()?;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }

        let (tx, watch_rx) = tokio::sync::mpsc::channel(16);
        let mut watcher = RecommendedWatcher::new(
            move |res| {
                let _ = tx.blocking_send(res);
            },
            notify::Config::default(),
        )?;
        watcher.watch(&self.config_dir, notify::RecursiveMode::NonRecursive)?;
        self.watcher = Some(watcher);
        self.watch_rx = Some(watch_rx);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn for_test_in_dir(dir: &Path) -> Self {
        let config_path = dir.join(CONFIG_FILE_NAME);
        let cert_path = dir.join(CERT_FILE_NAME);
        Self {
            args: Args::parse_from(["lan-mouse"]),
            cert_path,
            config_path,
            config_dir: dir.to_path_buf(),
            config_toml: None,
            watcher: None,
            watch_rx: None,
            writer: None,
            pending_read: None,
            reload_pending: false,
            test_hooks: TestIoHooks::default(),
        }
    }

    fn is_relevant_watch_event(&self, event: &notify::Event) -> bool {
        event.paths.contains(&self.config_path)
            && matches!(
                event.kind,
                EventKind::Create(_)
                    | EventKind::Modify(ModifyKind::Data(_))
                    | EventKind::Modify(ModifyKind::Name(_))
                    | EventKind::Remove(_)
            )
    }

    fn start_background_read(&mut self) {
        let config_path = self.config_path.clone();
        #[cfg(test)]
        let test_hooks = self.test_hooks.clone();
        self.pending_read = Some(tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            {
                test_hooks
                    .read_count
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if !test_hooks.read_delay.is_zero() {
                    std::thread::sleep(test_hooks.read_delay);
                }
            }
            read_and_validate_config_file(&config_path)
        }));
    }

    fn apply_loaded_config(&mut self, loaded: Option<ConfigToml>) -> bool {
        let changed = match loaded {
            Some(current_config) => {
                let matches_current = self
                    .config_toml
                    .as_ref()
                    .is_some_and(|c| c == &current_config);
                let matches_self_write = self
                    .writer
                    .as_ref()
                    .and_then(|writer| writer.tracker.lock().ok())
                    .is_some_and(|tracker| tracker.contains(&current_config));

                if matches_current || matches_self_write {
                    false
                } else {
                    self.config_toml.replace(current_config);
                    true
                }
            }
            None => false,
        };

        if !self.reload_pending {
            if let Some(writer) = &self.writer {
                if let Ok(mut tracker) = writer.tracker.lock() {
                    tracker.prune_superseded();
                }
            }
        }

        if changed {
            log::info!("config changed");
        } else {
            log::info!("config unchanged");
        }
        changed
    }

    pub async fn changed(&mut self) -> Result<(), notify::Error> {
        loop {
            if self.pending_read.is_none() && self.reload_pending {
                self.reload_pending = false;
                self.start_background_read();
            }

            if self.pending_read.is_some() {
                let read_handle = self.pending_read.as_mut().expect("pending read");
                let watch_rx = &mut self.watch_rx;
                let config_path = &self.config_path;

                tokio::select! {
                    res = read_handle => {
                        self.pending_read = None;
                        match res {
                            Ok(Ok(loaded)) => {
                                if self.apply_loaded_config(loaded) {
                                    return Ok(());
                                }
                            }
                            Ok(Err(io_err)) => {
                                return Err(notify::Error::io(io_err));
                            }
                            Err(join_err) => {
                                return Err(notify::Error::generic(&format!(
                                    "config reload task failed: {join_err}"
                                )));
                            }
                        }
                    }
                    maybe_event = async {
                        match watch_rx.as_mut() {
                            Some(rx) => rx.recv().await,
                            None => futures::future::pending().await,
                        }
                    } => {
                        match maybe_event {
                            Some(Ok(event)) => {
                                if event.paths.contains(config_path)
                                    && matches!(
                                        event.kind,
                                        EventKind::Create(_)
                                            | EventKind::Modify(ModifyKind::Data(_))
                                            | EventKind::Modify(ModifyKind::Name(_))
                                            | EventKind::Remove(_)
                                    )
                                {
                                    self.reload_pending = true;
                                }
                            }
                            Some(Err(err)) => return Err(err),
                            None => {
                                self.watch_rx = None;
                                self.watcher = None;
                                return Err(notify::Error::generic("config watcher channel closed"));
                            }
                        }
                    }
                }
            } else {
                let Some(watch_rx) = self.watch_rx.as_mut() else {
                    return futures::future::pending().await;
                };
                let Some(event) = watch_rx.recv().await else {
                    self.watch_rx = None;
                    self.watcher = None;
                    return Err(notify::Error::generic("config watcher channel closed"));
                };
                let event = event?;
                if self.is_relevant_watch_event(&event) {
                    self.start_background_read();
                }
            }
        }
    }

    /// the command to run
    pub fn command(&self) -> Option<Command> {
        self.args.command.clone()
    }

    pub fn config_path(&self) -> &Path {
        &self.config_path
    }

    /// public key fingerprints authorized for connection
    pub fn authorized_fingerprints(&self) -> HashMap<String, String> {
        self.config_toml
            .as_ref()
            .and_then(|c| c.authorized_fingerprints.clone())
            .unwrap_or_default()
    }

    /// path to certificate
    pub fn cert_path(&self) -> &Path {
        &self.cert_path
    }

    /// optional input-capture backend override
    pub fn capture_backend(&self) -> Option<CaptureBackend> {
        self.args
            .capture_backend
            .or(self.config_toml.as_ref().and_then(|c| c.capture_backend))
    }

    /// optional input-emulation backend override
    pub fn emulation_backend(&self) -> Option<EmulationBackend> {
        self.args
            .emulation_backend
            .or(self.config_toml.as_ref().and_then(|c| c.emulation_backend))
    }

    /// Optional backend-specific display selector used for pointer placement.
    pub fn emulation_display(&self) -> Option<String> {
        self.config_toml
            .as_ref()
            .and_then(|config| config.emulation_display.clone())
    }

    /// the port to use (initially)
    pub fn port(&self) -> u16 {
        self.args
            .port
            .or(self.config_toml.as_ref().and_then(|c| c.port))
            .unwrap_or(DEFAULT_PORT)
    }

    /// list of configured clients
    pub(crate) fn clients(&self) -> Vec<ConfigClient> {
        self.config_toml
            .as_ref()
            .map(|c| c.clients.clone())
            .unwrap_or_default()
            .into_iter()
            .flatten()
            .map(From::<TomlClient>::from)
            .collect()
    }

    pub(crate) fn switch_controller(&self) -> Option<SwitchControllerConfig> {
        self.config_toml
            .as_ref()
            .and_then(|config| config.switch_controller.clone())
            .map(SwitchControllerConfig::try_from)
            .transpose()
            .expect("switch controller was validated before installation")
    }

    pub(crate) fn clipboard(&self) -> ClipboardConfig {
        self.config_toml
            .as_ref()
            .and_then(|config| config.clipboard)
            .unwrap_or_default()
            .try_into()
            .expect("clipboard configuration was validated before installation")
    }

    /// release bind for returning control to the host
    pub fn release_bind(&self) -> Vec<scancode::Linux> {
        self.config_toml
            .as_ref()
            .and_then(|c| c.release_bind.clone())
            .unwrap_or(Vec::from_iter(DEFAULT_RELEASE_KEYS.iter().cloned()))
    }

    /// set configured clients
    pub(crate) fn set_clients(&mut self, clients: Vec<ConfigClient>) {
        if clients.is_empty() {
            return;
        }
        if self.config_toml.is_none() {
            self.config_toml = Some(Default::default());
        }
        self.config_toml.as_mut().expect("config").clients =
            Some(clients.into_iter().map(|c| c.into()).collect::<Vec<_>>());
    }

    /// set authorized keys
    pub fn set_authorized_keys(&mut self, fingerprints: HashMap<String, String>) {
        if self.config_toml.is_none() {
            self.config_toml = Some(Default::default());
        }
        self.config_toml
            .as_mut()
            .expect("config")
            .authorized_fingerprints = Some(fingerprints);
    }

    pub async fn read_from_disk(&mut self) -> Result<bool, io::Error> {
        let config_path = self.config_path.clone();
        #[cfg(test)]
        let test_hooks = self.test_hooks.clone();
        let loaded = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            {
                test_hooks
                    .read_count
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if !test_hooks.read_delay.is_zero() {
                    std::thread::sleep(test_hooks.read_delay);
                }
            }
            read_and_validate_config_file(&config_path)
        })
        .await
        .map_err(|join_err| io::Error::other(format!("config reload task failed: {join_err}")))??;
        Ok(self.apply_loaded_config(loaded))
    }

    fn ensure_writer(&mut self, handle: &tokio::runtime::Handle) -> &mut ConfigWriter {
        if self.writer.is_none() {
            let (tx, mut rx) = tokio::sync::watch::channel::<Option<PendingWrite>>(None);
            let (completed_tx, completed_rx) = tokio::sync::watch::channel(0u64);
            let tracker = Arc::new(Mutex::new(WriteTracker::default()));
            let tracker_task = tracker.clone();
            let config_dir = self.config_dir.clone();
            let config_path = self.config_path.clone();
            #[cfg(test)]
            let test_hooks = self.test_hooks.clone();

            let task = handle.spawn(async move {
                let mut last_processed_seq = 0u64;
                loop {
                    let pending = rx.borrow_and_update().clone();
                    if let Some(snapshot) = pending {
                        if snapshot.seq > last_processed_seq {
                            last_processed_seq = execute_background_write(
                                snapshot,
                                &config_dir,
                                &config_path,
                                &tracker_task,
                                &completed_tx,
                                #[cfg(test)]
                                &test_hooks,
                            )
                            .await;
                            continue;
                        }
                    }

                    if rx.changed().await.is_err() {
                        let final_pending = rx.borrow_and_update().clone();
                        if let Some(snapshot) = final_pending {
                            if snapshot.seq > last_processed_seq {
                                let _ = execute_background_write(
                                    snapshot,
                                    &config_dir,
                                    &config_path,
                                    &tracker_task,
                                    &completed_tx,
                                    #[cfg(test)]
                                    &test_hooks,
                                )
                                .await;
                            }
                        }
                        break;
                    }
                }
            });

            self.writer = Some(ConfigWriter {
                tx: Some(tx),
                completed_rx,
                tracker,
                task: Some(task),
                last_enqueued_seq: 0,
            });
        }

        self.writer.as_mut().expect("config writer initialized")
    }

    pub fn enqueue_write(&mut self) -> Result<(), ConfigError> {
        log::info!("writing config to {:?}", &self.config_path);
        /* the new config */
        let new_config = self.config_toml.clone().unwrap_or_default();
        let serialized = toml_edit::ser::to_string_pretty(&new_config).expect("config");

        /*
         * TODO merge with current config file to preserve comments
         * => eventually we might want to split this up into clients configured
         * via the config file and clients managed through the GUI / frontend.
         * The latter should be saved to $XDG_DATA_HOME instead of $XDG_CONFIG_HOME,
         * and clients configured through .config could be made permanent.
         * For now we just override the config file.
         */

        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let writer = self.ensure_writer(&handle);
            writer.last_enqueued_seq += 1;
            let seq = writer.last_enqueued_seq;
            if let Some(tx) = writer.tx.as_ref() {
                tx.send_replace(Some(PendingWrite {
                    seq,
                    config_toml: new_config,
                    serialized,
                }));
            }
            return Ok(());
        }

        atomic_write_config(&self.config_dir, &self.config_path, &serialized, 0)?;
        Ok(())
    }

    pub fn write_back(&mut self) -> Result<(), ConfigError> {
        self.enqueue_write()
    }

    pub async fn flush_writes(&mut self) {
        let Some(writer) = self.writer.as_mut() else {
            return;
        };
        let target = writer.last_enqueued_seq;
        if target == 0 {
            return;
        }
        let _ = writer.completed_rx.wait_for(|&done| done >= target).await;
    }

    pub async fn shutdown(&mut self) {
        if let Some(handle) = self.pending_read.take() {
            handle.abort();
        }
        self.reload_pending = false;
        self.watch_rx = None;
        self.watcher = None;
        if let Some(mut writer) = self.writer.take() {
            // Dropping `tx` signals the writer loop to drain any final unseen snapshot and exit.
            writer.tx.take();
            if let Some(task) = writer.task.take() {
                if let Err(e) = task.await {
                    log::warn!("config writer shutdown join error: {e}");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn controller_toml() -> SwitchControllerToml {
        SwitchControllerToml {
            url: "http://127.0.0.1:9876".to_string(),
            token: "test-token".to_string(),
            local_host: SwitchHost::Controller,
            server_host: SwitchHost::Controller,
            http_timeout_ms: 500,
            request_timeout_ms: 2_000,
            poll_interval_ms: 100,
            edge_double_tap_ms: 500,
            lease_ttl_ms: 5_000,
            renew_interval_ms: 1_000,
        }
    }

    #[test]
    fn validates_complete_switch_controller() {
        let controller = SwitchControllerConfig::try_from(controller_toml()).unwrap();

        assert_eq!(controller.url.as_str(), "http://127.0.0.1:9876/");
        assert_eq!(controller.server_host, SwitchHost::Controller);
    }

    #[test]
    fn rejects_lease_that_can_expire_before_request_deadline() {
        let mut config = controller_toml();
        config.lease_ttl_ms = config.request_timeout_ms;

        assert!(matches!(
            SwitchControllerConfig::try_from(config),
            Err(ConfigError::SwitchController(_))
        ));
    }

    #[test]
    fn rejects_disabled_edge_intent_deadline() {
        let mut config = controller_toml();
        config.edge_double_tap_ms = 0;

        assert!(matches!(
            SwitchControllerConfig::try_from(config),
            Err(ConfigError::SwitchController(_))
        ));
    }

    #[test]
    fn rejects_url_with_embedded_credentials() {
        let mut config = controller_toml();
        config.url = "http://user:secret@127.0.0.1:9876".to_string();

        assert!(matches!(
            SwitchControllerConfig::try_from(config),
            Err(ConfigError::SwitchController(_))
        ));
    }

    #[test]
    fn clipboard_defaults_to_enabled_with_three_megabyte_limit() {
        assert_eq!(
            ClipboardConfig::try_from(ClipboardToml::default()).unwrap(),
            ClipboardConfig {
                enabled: true,
                max_bytes: 3 * 1024 * 1024,
            }
        );
    }

    #[test]
    fn rejects_zero_clipboard_limit() {
        assert!(matches!(
            ClipboardConfig::try_from(ClipboardToml {
                enabled: true,
                max_bytes: 0,
            }),
            Err(ConfigError::Clipboard(_))
        ));
    }

    #[test]
    fn rejects_clipboard_limit_without_oversize_sentinel() {
        assert!(matches!(
            ClipboardConfig::try_from(ClipboardToml {
                enabled: true,
                max_bytes: usize::MAX,
            }),
            Err(ConfigError::Clipboard(_))
        ));
    }

    #[test]
    fn partial_clipboard_table_uses_documented_defaults() {
        let config: ConfigToml = toml::from_str("[clipboard]\nenabled = false\n").unwrap();

        assert_eq!(
            config.clipboard,
            Some(ClipboardToml {
                enabled: false,
                max_bytes: 3 * 1024 * 1024,
            })
        );
    }

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = env::temp_dir().join(format!(
                "lan-mouse-config-test-{label}-{}-{id}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn test_args(config_path: PathBuf, cert_path: PathBuf) -> Args {
        Args {
            port: None,
            config: Some(config_path),
            capture_backend: None,
            emulation_backend: None,
            cert_path: Some(cert_path),
            command: None,
        }
    }

    #[test]
    fn load_skips_disk_writes_when_config_is_absent() {
        let root = TestDir::new("absent");
        let missing_dir = root.path().join("nested");
        let config_path = missing_dir.join(CONFIG_FILE_NAME);
        let cert_path = root.path().join(CERT_FILE_NAME);

        let config = Config::load_from_args(test_args(config_path.clone(), cert_path)).unwrap();

        assert!(!missing_dir.exists());
        assert!(!config_path.exists());
        assert!(config.config_toml.is_none());
        assert!(config.watcher.is_none());
        assert!(config.watch_rx.is_none());
    }

    #[test]
    fn load_fails_with_toml_error_on_malformed_config() {
        let root = TestDir::new("malformed");
        let config_path = root.path().join(CONFIG_FILE_NAME);
        let cert_path = root.path().join(CERT_FILE_NAME);
        fs::write(&config_path, "port = \"not-a-port\"\n").unwrap();

        let err = Config::load_from_args(test_args(config_path, cert_path))
            .err()
            .expect("malformed config must fail to load");

        assert!(matches!(err, ConfigError::Toml(_)));
    }

    #[test]
    fn enable_watching_creates_default_config_and_starts_watcher() {
        let root = TestDir::new("enable-watching");
        let config_dir = root.path().join("daemon-dir");
        let config_path = config_dir.join(CONFIG_FILE_NAME);
        let cert_path = root.path().join(CERT_FILE_NAME);

        let mut config = Config::load_from_args(test_args(config_path.clone(), cert_path)).unwrap();
        assert!(!config_path.exists());

        config.enable_watching().unwrap();

        assert!(config_path.exists());
        assert!(config.watcher.is_some());
        assert!(config.watch_rx.is_some());
    }

    #[tokio::test]
    async fn changed_propagates_watcher_error_and_handles_closed_channel() {
        let root = TestDir::new("watcher-error");
        let config_path = root.path().join(CONFIG_FILE_NAME);
        let cert_path = root.path().join(CERT_FILE_NAME);

        let mut config = Config::load_from_args(test_args(config_path, cert_path)).unwrap();
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        config.watch_rx = Some(rx);

        tx.send(Err(notify::Error::generic("simulated watcher failure")))
            .await
            .unwrap();
        let err = config
            .changed()
            .await
            .expect_err("notify error should propagate");
        assert!(err.to_string().contains("simulated watcher failure"));

        drop(tx);
        let err = config
            .changed()
            .await
            .expect_err("closed watcher channel should return an error instead of panicking");
        assert!(err.to_string().contains("closed"));
        assert!(config.watch_rx.is_none());
    }

    #[test]
    fn background_write_and_reload_do_not_stall_local_set_ticker() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();

        local.block_on(&rt, async {
            let root = TestDir::new("non-blocking-ticker");
            let config_path = root.path().join(CONFIG_FILE_NAME);
            let cert_path = root.path().join(CERT_FILE_NAME);
            let mut config =
                Config::load_from_args(test_args(config_path.clone(), cert_path)).unwrap();
            let injected_latency = Duration::from_millis(60);
            config.test_hooks.write_delay = injected_latency;
            config.test_hooks.read_delay = injected_latency;
            config.enable_watching().unwrap();

            let stop = Arc::new(AtomicBool::new(false));
            let stop_tick = stop.clone();
            let ticker = tokio::task::spawn_local(async move {
                let mut interval = tokio::time::interval(Duration::from_millis(1));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                interval.tick().await;
                let mut last = Instant::now();
                let mut max_lag = Duration::ZERO;
                while !stop_tick.load(Ordering::Relaxed) {
                    interval.tick().await;
                    let now = Instant::now();
                    let delta = now.saturating_duration_since(last);
                    let lag = delta.saturating_sub(Duration::from_millis(1));
                    if lag > max_lag {
                        max_lag = lag;
                    }
                    last = now;
                }
                max_lag
            });

            tokio::time::sleep(Duration::from_millis(10)).await;

            // Background write with 60ms simulated disk flush
            let mut keys = HashMap::new();
            keys.insert("fp-slow".to_string(), "host-slow".to_string());
            config.set_authorized_keys(keys);
            config.write_back().unwrap();
            config.flush_writes().await;

            // External edit + background live reload with 60ms simulated read latency
            let write_path = config_path.clone();
            tokio::task::spawn_blocking(move || {
                fs::write(
                    &write_path,
                    "port = 4321\n[clipboard]\nenabled = true\nmax_bytes = 3145728\n",
                )
                .unwrap();
            })
            .await
            .unwrap();

            tokio::time::timeout(Duration::from_secs(2), config.changed())
                .await
                .expect("reload timed out")
                .expect("reload failed");
            assert_eq!(config.port(), 4321);

            stop.store(true, Ordering::Relaxed);
            let max_lag = ticker.await.unwrap();
            println!(
                "DELAYED_IO_MAX_TICK_LAG_US={} ({:.3} ms)",
                max_lag.as_micros(),
                max_lag.as_secs_f64() * 1000.0
            );
            assert!(
                max_lag < Duration::from_millis(25),
                "LocalSet ticker stalled by {max_lag:?} during {injected_latency:?} disk I/O"
            );

            config.shutdown().await;
        });
    }

    #[test]
    fn rapid_burst_of_ten_updates_persists_tenth_snapshot_in_order() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();

        local.block_on(&rt, async {
            let root = TestDir::new("burst-ordering");
            let config_path = root.path().join(CONFIG_FILE_NAME);
            let cert_path = root.path().join(CERT_FILE_NAME);
            let mut config =
                Config::load_from_args(test_args(config_path.clone(), cert_path)).unwrap();
            config.test_hooks.write_delay = Duration::from_millis(15);

            for i in 1..=10u16 {
                let mut keys = HashMap::new();
                keys.insert(format!("fp-{i}"), format!("host-{i}"));
                config.set_authorized_keys(keys);
                config.set_clients(vec![ConfigClient {
                    ips: HashSet::new(),
                    hostname: Some(format!("peer-{i}.local")),
                    port: 4242 + i,
                    pos: Position::Left,
                    active: i % 2 == 0,
                    switch_target: None,
                }]);
                config.write_back().unwrap();
            }

            config.flush_writes().await;

            let persisted = ConfigToml::new(&config_path).expect("persisted config must be valid TOML");
            let expected_keys = HashMap::from([("fp-10".to_string(), "host-10".to_string())]);
            assert_eq!(persisted.authorized_fingerprints, Some(expected_keys));
            let clients = persisted.clients.expect("clients must be persisted");
            assert_eq!(clients.len(), 1);
            assert_eq!(clients[0].hostname.as_deref(), Some("peer-10.local"));
            assert_eq!(clients[0].port, Some(4252));
            assert_eq!(clients[0].activate_on_startup, Some(true));

            // Coalescing should have collapsed intermediate writes while first write was in flight.
            let writes = config.test_hooks.write_count.load(Ordering::SeqCst);
            assert!(
                (1..10).contains(&writes),
                "expected coalesced writes, got {writes}"
            );

            // Ensure no leftover temporary files remain in config_dir.
            let entries: Vec<_> = fs::read_dir(root.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(entries, vec![CONFIG_FILE_NAME.to_string()]);

            config.shutdown().await;
        });
    }

    #[tokio::test]
    async fn self_writes_do_not_trigger_reload_while_external_inplace_and_atomic_rename_edits_do() {
        use std::time::Duration;

        let root = TestDir::new("reload-coordination");
        let config_path = root.path().join(CONFIG_FILE_NAME);
        let cert_path = root.path().join(CERT_FILE_NAME);
        let mut config =
            Config::load_from_args(test_args(config_path.clone(), cert_path)).unwrap();
        config.enable_watching().unwrap();

        // 1. Self-initiated write must NOT trigger `changed()`.
        let mut keys = HashMap::new();
        keys.insert("fp-self".to_string(), "self-host".to_string());
        config.set_authorized_keys(keys);
        config.write_back().unwrap();
        config.flush_writes().await;

        let self_reload = tokio::time::timeout(Duration::from_millis(250), config.changed()).await;
        assert!(
            self_reload.is_err(),
            "self-initiated write must not trigger reload"
        );

        // 2. External in-place edit MUST trigger `changed()`.
        let inplace_path = config_path.clone();
        tokio::task::spawn_blocking(move || {
            fs::write(
                &inplace_path,
                "port = 4250\n[clipboard]\nenabled = true\nmax_bytes = 3145728\n",
            )
            .unwrap();
        })
        .await
        .unwrap();

        tokio::time::timeout(Duration::from_secs(2), config.changed())
            .await
            .expect("in-place reload timed out")
            .expect("in-place reload failed");
        assert_eq!(config.port(), 4250);

        // 3. External atomic-rename edit MUST trigger `changed()`.
        let rename_dir = root.path().to_path_buf();
        let rename_target = config_path.clone();
        tokio::task::spawn_blocking(move || {
            let tmp = rename_dir.join(".external-editor.tmp");
            fs::write(
                &tmp,
                "port = 4251\n[clipboard]\nenabled = true\nmax_bytes = 3145728\n",
            )
            .unwrap();
            fs::rename(&tmp, &rename_target).unwrap();
        })
        .await
        .unwrap();

        tokio::time::timeout(Duration::from_secs(2), config.changed())
            .await
            .expect("atomic-rename reload timed out")
            .expect("atomic-rename reload failed");
        assert_eq!(config.port(), 4251);

        config.shutdown().await;
    }

    #[tokio::test]
    async fn self_write_suppression_preserves_newer_memory_state_and_allows_later_external_revert() {
        use std::time::Duration;

        let root = TestDir::new("self-write-revert");
        let config_path = root.path().join(CONFIG_FILE_NAME);
        let cert_path = root.path().join(CERT_FILE_NAME);
        let mut config =
            Config::load_from_args(test_args(config_path.clone(), cert_path)).unwrap();
        config.test_hooks.write_delay = Duration::from_millis(20);
        config.enable_watching().unwrap();

        // Write C1 then immediately C2 so C1 completes while C2 is in memory.
        let c1_keys = HashMap::from([("fp-1".to_string(), "host-1".to_string())]);
        config.set_authorized_keys(c1_keys.clone());
        let c1_toml = toml_edit::ser::to_string_pretty(
            config.config_toml.as_ref().expect("c1 config"),
        )
        .unwrap();
        config.write_back().unwrap();

        tokio::time::sleep(Duration::from_millis(5)).await;

        let c2_keys = HashMap::from([("fp-2".to_string(), "host-2".to_string())]);
        config.set_authorized_keys(c2_keys.clone());
        config.write_back().unwrap();
        config.flush_writes().await;

        // Self-triggered events from C1/C2 must not trigger reload or revert memory to C1.
        let self_reload = tokio::time::timeout(Duration::from_millis(250), config.changed()).await;
        assert!(self_reload.is_err(), "self writes must be suppressed");
        assert_eq!(config.authorized_fingerprints(), c2_keys);

        // Later external edit reverting disk back to C1 MUST trigger reload.
        let revert_path = config_path.clone();
        tokio::task::spawn_blocking(move || {
            fs::write(&revert_path, c1_toml).unwrap();
        })
        .await
        .unwrap();

        tokio::time::timeout(Duration::from_secs(2), config.changed())
            .await
            .expect("external revert reload timed out")
            .expect("external revert reload failed");
        assert_eq!(config.authorized_fingerprints(), c1_keys);

        config.shutdown().await;
    }

    #[tokio::test]
    async fn changed_is_cancellation_safe_under_select_and_avoids_duplicate_reads() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        let root = TestDir::new("cancel-safe-select");
        let config_path = root.path().join(CONFIG_FILE_NAME);
        let cert_path = root.path().join(CERT_FILE_NAME);
        fs::write(
            &config_path,
            "port = 4260\n[clipboard]\nenabled = true\nmax_bytes = 3145728\n",
        )
        .unwrap();

        let mut config =
            Config::load_from_args(test_args(config_path.clone(), cert_path)).unwrap();
        config.test_hooks.read_delay = Duration::from_millis(40);
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        config.watch_rx = Some(rx);

        // Update file on disk and inject a watcher event.
        fs::write(
            &config_path,
            "port = 4261\n[clipboard]\nenabled = true\nmax_bytes = 3145728\n",
        )
        .unwrap();
        let event = notify::Event::new(EventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(config_path.clone());
        tx.send(Ok(event)).await.unwrap();

        // Repeatedly cancel and re-poll `config.changed()` in a `tokio::select!` loop.
        let mut cancel_ticks = 0usize;
        let mut ticker = tokio::time::interval(Duration::from_millis(1));
        loop {
            tokio::select! {
                res = config.changed() => {
                    res.expect("reload should succeed after repeated select! cancellations");
                    break;
                }
                _ = ticker.tick() => {
                    cancel_ticks += 1;
                    assert!(cancel_ticks < 1000, "changed() never completed");
                }
            }
        }

        assert!(
            cancel_ticks >= 3,
            "expected multiple select! cancellations while read was in flight, got {cancel_ticks}"
        );
        assert_eq!(config.port(), 4261);
        assert_eq!(
            config.test_hooks.read_count.load(Ordering::SeqCst),
            1,
            "cancellation must not spawn duplicate blocking reads"
        );

        config.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_drains_queued_write_before_returning() {
        use std::time::Duration;

        let root = TestDir::new("shutdown-drain");
        let config_path = root.path().join(CONFIG_FILE_NAME);
        let cert_path = root.path().join(CERT_FILE_NAME);
        let mut config =
            Config::load_from_args(test_args(config_path.clone(), cert_path)).unwrap();
        config.test_hooks.write_delay = Duration::from_millis(50);

        let expected_keys = HashMap::from([("fp-final".to_string(), "final-host".to_string())]);
        config.set_authorized_keys(expected_keys.clone());
        config.write_back().unwrap();

        // Write was offloaded and should not have finished synchronously yet.
        assert!(
            !config_path.exists(),
            "write_back must not synchronously write on caller thread"
        );

        config.shutdown().await;

        let persisted = ConfigToml::new(&config_path)
            .expect("shutdown must drain pending write before returning");
        assert_eq!(persisted.authorized_fingerprints, Some(expected_keys));
    }

    #[test]
    fn bench_event_loop_tick_lag_after() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();

        local.block_on(&rt, async {
            let root = TestDir::new("bench-after");
            let config_path = root.path().join(CONFIG_FILE_NAME);
            let cert_path = root.path().join(CERT_FILE_NAME);
            let mut config =
                Config::load_from_args(test_args(config_path.clone(), cert_path)).unwrap();
            config.enable_watching().unwrap();

            let stop = Arc::new(AtomicBool::new(false));
            let stop_tick = stop.clone();
            let ticker = tokio::task::spawn_local(async move {
                let mut interval = tokio::time::interval(Duration::from_millis(1));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                interval.tick().await;
                let mut last = Instant::now();
                let mut max_lag = Duration::ZERO;
                while !stop_tick.load(Ordering::Relaxed) {
                    interval.tick().await;
                    let now = Instant::now();
                    let delta = now.saturating_duration_since(last);
                    let lag = delta.saturating_sub(Duration::from_millis(1));
                    if lag > max_lag {
                        max_lag = lag;
                    }
                    last = now;
                }
                max_lag
            });

            tokio::time::sleep(Duration::from_millis(10)).await;

            // Measure 10 write_back calls + background flush
            for i in 0..10u16 {
                let mut keys = HashMap::new();
                keys.insert(format!("fp-{i}"), format!("host-{i}"));
                config.set_authorized_keys(keys);
                config.write_back().unwrap();
                tokio::task::yield_now().await;
            }
            config.flush_writes().await;

            // Measure 5 live reloads from external edits
            for i in 0..5u16 {
                let content = format!(
                    "port = {}\n[clipboard]\nenabled = true\nmax_bytes = 3145728\n",
                    4243 + i
                );
                let write_path = config_path.clone();
                tokio::task::spawn_blocking(move || {
                    fs::write(&write_path, content).unwrap();
                })
                .await
                .unwrap();
                tokio::time::timeout(Duration::from_secs(2), config.changed())
                    .await
                    .expect("reload timed out")
                    .expect("reload failed");
            }

            stop.store(true, Ordering::Relaxed);
            let max_lag = ticker.await.unwrap();
            println!(
                "AFTER_MAX_TICK_LAG_US={} ({:.3} ms)",
                max_lag.as_micros(),
                max_lag.as_secs_f64() * 1000.0
            );
            config.shutdown().await;
        });
    }

    #[cfg(unix)]
    #[test]
    fn enable_watching_creates_config_dir_and_file_with_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let root = TestDir::new("enable-watching-perms");
        let config_dir = root.path().join("private-config-dir");
        let config_path = config_dir.join(CONFIG_FILE_NAME);
        let cert_path = root.path().join(CERT_FILE_NAME);

        let mut config = Config::load_from_args(test_args(config_path.clone(), cert_path)).unwrap();
        config.enable_watching().unwrap();

        let dir_mode = fs::metadata(&config_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            dir_mode & 0o077,
            0,
            "config dir should have no group/other bits, got {dir_mode:o}"
        );
        assert_eq!(dir_mode, 0o700);

        let file_mode = fs::metadata(&config_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            file_mode & 0o077,
            0,
            "config file should have no group/other bits, got {file_mode:o}"
        );
        assert_eq!(file_mode, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn write_back_creates_private_config_and_tightens_existing_permissive_file() {
        use std::os::unix::fs::PermissionsExt;

        let root = TestDir::new("write-back-perms");
        let config_dir = root.path().join("private-write-back-dir");
        let config_path = config_dir.join(CONFIG_FILE_NAME);
        let cert_path = root.path().join(CERT_FILE_NAME);

        // 1. Fresh creation via write_back
        let mut config =
            Config::load_from_args(test_args(config_path.clone(), cert_path.clone())).unwrap();
        config.write_back().unwrap();

        let dir_mode = fs::metadata(&config_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode & 0o077, 0);
        assert_eq!(dir_mode, 0o700);

        let file_mode = fs::metadata(&config_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode & 0o077, 0);
        assert_eq!(file_mode, 0o600);

        // 2. Pre-existing permissive 0644 file is tightened on write_back
        fs::set_permissions(&config_path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            fs::metadata(&config_path).unwrap().permissions().mode() & 0o777,
            0o644
        );

        let mut config = Config::load_from_args(test_args(config_path.clone(), cert_path)).unwrap();
        config.write_back().unwrap();

        let tightened_mode = fs::metadata(&config_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            tightened_mode & 0o077,
            0,
            "rewritten config should have no group/other bits, got {tightened_mode:o}"
        );
        assert_eq!(tightened_mode, 0o600);
    }
}
