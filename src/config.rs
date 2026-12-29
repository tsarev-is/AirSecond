//! Settings, secrets and the state of the running program, each in a file.

use crate::airplay::{Pairing, Size};
use crate::desktop::place::Place;
use crate::trouble::Problem;
use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const NAME: &str = "airsecond";

fn directory(variable: &str, otherwise: &str) -> Result<PathBuf> {
    let path = std::env::var_os(variable).map(PathBuf::from).filter(|path| path.is_absolute());
    match path {
        Some(path) => Ok(path),
        None => Ok(std::env::home_dir().context("no home directory")?.join(otherwise)),
    }
}

fn private(path: PathBuf) -> Result<PathBuf> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&path)
        .with_context(|| format!("create {}", path.display()))?;
    Ok(path)
}

pub fn runtime() -> Result<PathBuf> {
    private(directory("XDG_RUNTIME_DIR", ".cache")?.join(NAME))
}

pub fn data() -> Result<PathBuf> {
    directory("XDG_DATA_HOME", ".local/share")
}

pub fn autostart() -> Result<PathBuf> {
    Ok(directory("XDG_CONFIG_HOME", ".config")?.join("autostart"))
}

/// Replaces a file at once, so that a reader never sees half of it.
fn write(path: &Path, content: &[u8]) -> Result<()> {
    let new = path.with_extension(format!("new{}", std::process::id()));
    let mut file = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&new)?;
    file.write_all(content)?;
    file.sync_all()?;
    fs::rename(&new, path).with_context(|| format!("write {}", path.display()))
}

/// A JSON file in the program's configuration directory.
pub trait Stored: Default + Serialize + DeserializeOwned {
    const FILE: &'static str;

    fn path() -> Result<PathBuf> {
        Ok(private(directory("XDG_CONFIG_HOME", ".config")?.join(NAME))?.join(Self::FILE))
    }

    fn load() -> Result<Self> {
        let path = Self::path()?;
        match fs::read(&path) {
            Ok(json) => serde_json::from_slice(&json).with_context(|| format!("read {}", path.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).with_context(|| format!("read {}", path.display())),
        }
    }

    /// Changes the file. The running program and the command line both do.
    fn update(change: impl FnOnce(&mut Self)) -> Result<Self> {
        let path = Self::path()?;
        let lock = File::create(path.with_extension("lock"))?;
        lock.lock()?;
        let mut value = Self::load()?;
        change(&mut value);
        write(&path, &serde_json::to_vec_pretty(&value)?)?;
        Ok(value)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Known {
    pub id: String,
    pub name: String,
    pub address: SocketAddr,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub receiver: Option<Known>,
    /// The receiver's own resolution if absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolution: Option<Size>,
    /// Upper limit in Mbit/s, by resolution if absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitrate: Option<u32>,
    /// Ask the receiver to show pictures sooner on a steady connection.
    pub low_latency: bool,
    /// By resolution, since a size that suits one is unreadable at another.
    pub scales: BTreeMap<Size, f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub place: Option<Place>,
    /// Whether the receiver is an extra screen, or only a loudspeaker.
    pub screen: bool,
    pub sound: Sound,
    /// Whether to look for new versions of this program.
    pub updates: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            receiver: None,
            resolution: None,
            bitrate: None,
            low_latency: false,
            scales: BTreeMap::new(),
            place: None,
            screen: true,
            sound: Sound::Computer,
            updates: true,
        }
    }
}

impl Stored for Settings {
    const FILE: &'static str = "config.json";
}

impl Settings {
    /// Time allowed for encoding, delivery and decoding. The usual value
    /// leaves more room for uneven Wi-Fi.
    pub fn screen_latency(&self) -> Duration {
        Duration::from_millis(if self.low_latency { 60 } else { 112 })
    }

    /// Without a remembered one, text gets as large as at 1080p.
    pub fn scale(&self, size: Size) -> f64 {
        let usual = (f64::from(size.height) / 1080.0 * 4.0).round() / 4.0;
        self.scales.get(&size).copied().filter(|scale| (0.25..=8.0).contains(scale)).unwrap_or(usual.max(1.0))
    }

    /// Saves the resolution chosen in the desktop's settings, unless a command
    /// has set another one since these settings were read.
    pub fn take_resolution(&self, size: Size) -> Result<()> {
        Self::update(|settings| {
            if settings.resolution == self.resolution {
                settings.resolution = Some(size);
            }
        })
        .map(drop)
    }

    pub fn changed() -> Option<SystemTime> {
        fs::metadata(Self::path().ok()?).and_then(|file| file.modified()).ok()
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Secrets {
    /// By the receiver's device ID.
    pub pairings: BTreeMap<String, Pairing>,
    /// The desktop portal's record of the user's permission.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub portal: Option<String>,
}

impl Stored for Secrets {
    const FILE: &'static str = "secrets.json";
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    #[default]
    Starting,
    Connecting,
    /// The desktop is asking the user for permission.
    Asking,
    Showing,
    Stopped,
}

/// Where the computer's sound is played.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Sound {
    #[default]
    Computer,
    Tv,
    Both,
}

/// What the running program is doing.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub phase: Phase,
    pub receiver: String,
    pub resolution: Option<Size>,
    pub encoder: String,
    /// Bits per second.
    pub bitrate: u32,
    pub fps: f64,
    /// Pictures skipped since the start of the session.
    pub missing: u64,
    /// Where the sound is played now.
    pub sound: Sound,
    /// Whether the receiver has shown or played anything since the start.
    pub worked: bool,
    pub problem: Option<Problem>,
}

impl State {
    fn path() -> Result<PathBuf> {
        Ok(runtime()?.join("state.json"))
    }

    pub fn load() -> Option<Self> {
        serde_json::from_slice(&fs::read(Self::path().ok()?).ok()?).ok()
    }

    pub fn save(&self) {
        let result = Self::path().and_then(|path| write(&path, &serde_json::to_vec(self)?));
        if let Err(error) = result {
            log::debug!("the state was not saved: {error:#}");
        }
    }
}

/// Held by the running program.
pub struct Instance {
    _lock: File,
}

fn lock_file() -> Result<File> {
    let path = runtime()?.join("lock");
    Ok(OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).open(path)?)
}

/// A record lock on the whole file. The kernel knows its owner, so that no
/// process number has to be written down, which could be out of date.
fn record_lock(file: &File, command: libc::c_int) -> std::io::Result<libc::flock> {
    // SAFETY: all-zero bytes are a valid flock.
    let mut lock: libc::flock = unsafe { std::mem::zeroed() };
    lock.l_type = libc::F_WRLCK as libc::c_short;
    lock.l_whence = libc::SEEK_SET as libc::c_short;
    // SAFETY: both commands used here take a flock, which outlives the call.
    match unsafe { libc::fcntl(file.as_raw_fd(), command, &raw mut lock) } {
        0 => Ok(lock),
        _ => Err(std::io::Error::last_os_error()),
    }
}

impl Instance {
    /// Nothing if the program is running already.
    pub fn claim() -> Result<Option<Self>> {
        let lock = lock_file()?;
        Ok(record_lock(&lock, libc::F_SETLK).is_ok().then_some(Self { _lock: lock }))
    }

    /// The process that is running, if there is one.
    pub fn running() -> Option<i32> {
        let lock = record_lock(&lock_file().ok()?, libc::F_GETLK).ok()?;
        // Other kinds of locks have no owner, and the number -1 would mean everyone.
        (lock.l_type != libc::F_UNLCK as libc::c_short).then_some(lock.l_pid).filter(|process| *process > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_the_round_trip_and_unknown_fields() {
        let mut settings = Settings { bitrate: Some(20), ..Default::default() };
        settings.scales.insert(Size::new(3840, 2160), 1.25);
        let json = serde_json::to_string(&settings).unwrap();
        assert!(json.contains("\"3840x2160\":1.25"), "{json}");
        assert_eq!(serde_json::from_str::<Settings>(&json).unwrap(), settings);
        assert_eq!(serde_json::from_str::<Settings>(r#"{"later": 1}"#).unwrap(), Settings::default());
    }

    #[test]
    fn shorter_latency_is_opt_in() {
        let mut settings: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings.screen_latency(), Duration::from_millis(112));
        settings.low_latency = true;
        let saved = serde_json::to_string(&settings).unwrap();
        let loaded: Settings = serde_json::from_str(&saved).unwrap();
        assert_eq!(loaded.screen_latency(), Duration::from_millis(60));
    }

    #[test]
    fn text_is_readable_without_a_remembered_scale() {
        let settings = Settings::default();
        assert_eq!(settings.scale(Size::new(3840, 2160)), 2.0);
        assert_eq!(settings.scale(Size::new(1280, 720)), 1.0);
    }
}
