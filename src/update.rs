//! New versions from GitHub, for the AppImage only: a package or a build of one's own is not this program's matter.
//!
//! The latest release has `latest.json`, with the size and the hash of its AppImage and a signature of both. The new
//! file only takes the place of the old one after it has started on this computer. A release that does not run here
//! would otherwise leave the user without the program, and without a way to get a better one.

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::time::{Duration, Instant};

/// Someone who builds the program for others gives their own address, and their own key in `update.pub`.
const RELEASES: &str = match option_env!("AIRSECOND_RELEASES") {
    Some(address) => address,
    None => "https://github.com/tsarev-is/AirSecond/releases",
};
const IMAGE: &str = "AirSecond-x86_64.AppImage";
const KEY: &str = include_str!("update.pub");
const LARGEST: u64 = 200 << 20;
const ANSWER: Duration = Duration::from_secs(30);
const DOWNLOAD: Duration = Duration::from_secs(30 * 60);
/// A slow disk may need a while for the first start.
const TRIAL: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version([u32; 3]);

impl Version {
    pub fn own() -> Self {
        env!("CARGO_PKG_VERSION").parse().expect("this program's version")
    }
}

impl FromStr for Version {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let parts: Vec<_> = text.split('.').map(str::parse).collect::<Result<_, _>>().context("an unknown version")?;
        Ok(Self(parts.try_into().ok().context("an unknown version")?))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self([major, minor, patch]) = self;
        write!(f, "{major}.{minor}.{patch}")
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: Version,
    size: u64,
    sha256: String,
}

/// `latest.json`. What is signed is a text in it, so that its form cannot change on the way.
#[derive(Deserialize)]
struct Signed {
    release: String,
    signature: String,
}

impl Release {
    fn read(json: &[u8], key: &str) -> Result<Self> {
        #[derive(Deserialize)]
        struct Content {
            version: String,
            size: u64,
            sha256: String,
        }
        let signed: Signed = serde_json::from_slice(json).context("read the list of releases")?;
        let key = BASE64_STANDARD.decode(key.trim())?;
        let key = VerifyingKey::from_bytes(key.as_slice().try_into()?)?;
        let signature = Signature::from_slice(&BASE64_STANDARD.decode(signed.signature)?)?;
        key.verify_strict(signed.release.as_bytes(), &signature).context("the release has a wrong signature")?;
        let Content { version, size, sha256 } = serde_json::from_str(&signed.release)?;
        ensure!(size <= LARGEST, "the release is too large");
        Ok(Self { version: version.parse()?, size, sha256 })
    }

    fn is(&self, hash: Sha256) -> bool {
        let hash: String = hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
        hash == self.sha256
    }
}

/// The AppImage that this process runs from, not one that has only started it.
fn image() -> Option<PathBuf> {
    let mount = PathBuf::from(std::env::var_os("APPDIR")?);
    let image = std::env::var_os("APPIMAGE")?;
    std::env::current_exe().ok()?.starts_with(mount.canonicalize().ok()?).then_some(image.into())
}

pub fn possible() -> bool {
    image().is_some()
}

fn agent(limit: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .https_only(RELEASES.starts_with("https:"))
        .max_redirects(5)
        .timeout_connect(Some(ANSWER))
        .timeout_recv_response(Some(ANSWER))
        .timeout_global(Some(limit))
        .user_agent(concat!("AirSecond/", env!("CARGO_PKG_VERSION")))
        .build()
        .into()
}

/// The latest release, if it is newer than this program.
pub fn look() -> Result<Option<Release>> {
    let address = format!("{RELEASES}/latest/download/latest.json");
    let mut answer = agent(2 * ANSWER).get(&address).call().context("look for a new version")?;
    let json = answer.body_mut().with_config().limit(64 << 10).read_to_vec().context("look for a new version")?;
    let release = Release::read(&json, KEY)?;
    Ok((release.version > Version::own()).then_some(release))
}

/// Puts the release in this AppImage's place. This process goes on with the old one, which the system keeps for it.
pub fn install(release: &Release, progress: impl FnMut(u8)) -> Result<()> {
    let image = image().context("only the AppImage can update itself")?;
    // The user may have a link to it.
    let image = image.canonicalize().with_context(|| format!("find {}", image.display()))?;
    let _lock = lock(&image)?;
    // Another process may have installed this one or a newer one, which is only to be started then.
    if ask(&image, "--version").context("the installed version does not answer")? >= release.version {
        return Ok(());
    }
    let new = Unfinished::beside(&image)?;
    let result = download(release, &new.0, progress).and_then(|()| try_out(release, &new.0));
    result.and_then(|()| new.replace(&image))
}

/// Keeps other processes from installing something at the same time. The lock is on the AppImage itself, which the
/// one who had it before may have replaced meanwhile.
fn lock(image: &Path) -> Result<File> {
    loop {
        let file = File::open(image)?;
        match file.try_lock() {
            Err(TryLockError::WouldBlock) => bail!("an update is being installed already"),
            // Some network file systems have no locks.
            Err(TryLockError::Error(error)) => log::info!("no lock: {error}"),
            Ok(()) => {}
        }
        let (ours, there) = (file.metadata()?, fs::metadata(image)?);
        if (ours.dev(), ours.ino()) == (there.dev(), there.ino()) {
            return Ok(file);
        }
    }
}

/// The new file, until it is in its place.
struct Unfinished(PathBuf);

impl Unfinished {
    /// In the same directory, since a file can only be moved at once within a file system.
    fn beside(image: &Path) -> Result<Self> {
        let mut name = std::ffi::OsString::from(".");
        name.push(image.file_name().context("the AppImage has no name")?);
        name.push(".new");
        let path = image.with_file_name(name);
        // Left by a process that was killed.
        match fs::remove_file(&path) {
            Err(error) if error.kind() != ErrorKind::NotFound => {
                Err(error).with_context(|| format!("write to the directory of {}", image.display()))
            }
            _ => Ok(Self(path)),
        }
    }

    fn replace(self, image: &Path) -> Result<()> {
        let mode = fs::metadata(image)?.permissions().mode();
        fs::set_permissions(&self.0, fs::Permissions::from_mode(mode | 0o100))?;
        fs::rename(&self.0, image).with_context(|| format!("replace {}", image.display()))?;
        // Its old name may be another process's by now.
        std::mem::forget(self);
        if let Some(directory) = image.parent().and_then(|directory| File::open(directory).ok()) {
            let _ = directory.sync_all();
        }
        Ok(())
    }
}

impl Drop for Unfinished {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn download(release: &Release, path: &Path, progress: impl FnMut(u8)) -> Result<()> {
    let address = format!("{RELEASES}/download/v{}/{IMAGE}", release.version);
    let answer = agent(DOWNLOAD).get(&address).call().context("download the new version")?;
    let content = answer.into_body().into_with_config().limit(release.size + 1).reader();
    save(release, content, path, progress)
}

fn save(release: &Release, mut content: impl Read, path: &Path, mut progress: impl FnMut(u8)) -> Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).mode(0o700).open(path);
    let file = file.as_mut().map_err(|error| anyhow::anyhow!("write {}: {error}", path.display()))?;
    let mut hash = Sha256::new();
    let (mut done, mut told) = (0, None);
    let mut part = vec![0; 128 << 10];
    loop {
        let length = match content.read(&mut part) {
            Ok(0) => break,
            Ok(length) => length,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).context("download the new version"),
        };
        done += length as u64;
        ensure!(done <= release.size, "the download is larger than the release");
        file.write_all(&part[..length]).context("save the new version")?;
        hash.update(&part[..length]);
        let percent = (done * 100 / release.size) as u8;
        if told.replace(percent) != Some(percent) {
            progress(percent);
        }
    }
    ensure!(done == release.size && release.is(hash), "the download is damaged");
    file.sync_all().context("save the new version")
}

/// Lets the new version load everything that it needs.
fn try_out(release: &Release, path: &Path) -> Result<()> {
    let version = ask(path, "trial").context("the new version does not work on this computer")?;
    ensure!(version == release.version, "the new version says that it is {version}");
    Ok(())
}

/// Starts a program that tells its version and ends.
fn ask(path: &Path, argument: &str) -> Result<Version> {
    let begin = Instant::now();
    let mut child = loop {
        let mut command = Command::new(path);
        command.arg(argument).env_remove("RUST_LOG").env_remove("GST_DEBUG");
        command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        match command.spawn() {
            // Another process that is just being started may still have the file open for a moment.
            Err(error) if error.kind() == ErrorKind::ExecutableFileBusy && begin.elapsed() < ANSWER => {
                std::thread::sleep(Duration::from_millis(50));
            }
            child => break child?,
        }
    };
    while child.try_wait()?.is_none() {
        if begin.elapsed() > TRIAL {
            let _ = child.kill();
            let _ = child.wait();
            bail!("no answer");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        let reason = String::from_utf8_lossy(&output.stderr);
        bail!("{}", reason.lines().last().unwrap_or("no reason given"));
    }
    let told = String::from_utf8_lossy(&output.stdout);
    told.split_whitespace().last().unwrap_or_default().parse()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn signed(content: &str, key: &SigningKey) -> Vec<u8> {
        let signature = BASE64_STANDARD.encode(key.sign(content.as_bytes()).to_bytes());
        serde_json::to_vec(&serde_json::json!({ "release": content, "signature": signature })).unwrap()
    }

    fn release(content: &[u8], version: &str) -> Release {
        let sha256 = Sha256::digest(content).iter().map(|byte| format!("{byte:02x}")).collect();
        Release { version: version.parse().unwrap(), size: content.len() as u64, sha256 }
    }

    fn directory(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("airsecond-{name}-{}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn versions_are_compared_by_number() {
        let version = |text: &str| text.parse::<Version>().unwrap();
        assert!(version("1.0.10") > version("1.0.9"));
        assert!(version("2.0.0") > version("1.9.9"));
        for wrong in ["1.0", "1.0.0.0", "v1.0.0", "1.0.0-beta", ""] {
            assert!(wrong.parse::<Version>().is_err(), "{wrong}");
        }
    }

    #[test]
    fn only_our_signature_counts() {
        let (ours, other) = (SigningKey::from_bytes(&[1; 32]), SigningKey::from_bytes(&[2; 32]));
        let key = BASE64_STANDARD.encode(ours.verifying_key().to_bytes());
        let content = r#"{"version":"1.2.3","size":5,"sha256":"ab"}"#;
        let read = Release::read(&signed(content, &ours), &key).unwrap();
        assert_eq!(read, Release { version: Version([1, 2, 3]), size: 5, sha256: "ab".into() });
        assert!(Release::read(&signed(content, &other), &key).is_err());
        let changed = String::from_utf8(signed(content, &ours)).unwrap().replace("1.2.3", "1.2.4");
        assert!(Release::read(changed.as_bytes(), &key).is_err());
    }

    #[test]
    fn the_key_in_the_program_is_valid() {
        let key = BASE64_STANDARD.decode(KEY.trim()).unwrap();
        VerifyingKey::from_bytes(key.as_slice().try_into().unwrap()).unwrap();
    }

    #[test]
    fn only_one_process_installs_at_a_time() {
        let path = directory("lock");
        let image = path.join("image");
        fs::write(&image, "old").unwrap();
        let first = lock(&image).unwrap();
        assert!(lock(&image).is_err());
        // The first one has replaced it, so that the next one gets the lock of the new one.
        fs::write(path.join("new"), "new").unwrap();
        fs::rename(path.join("new"), &image).unwrap();
        let second = lock(&image).unwrap();
        assert!(lock(&image).is_err());
        drop((first, second));
        assert!(lock(&image).is_ok());
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn a_damaged_download_is_refused() {
        let path = directory("damaged");
        let release = release(b"content", "1.0.1");
        let save = |content: &[u8], name| save(&release, content, &path.join(name), |_| {});
        assert!(save(b"content", "whole").is_ok());
        assert_eq!(fs::read(path.join("whole")).unwrap(), b"content");
        for (content, name) in [(&b"conten"[..], "short"), (b"content+", "long"), (b"cOntent", "other")] {
            assert!(save(content, name).is_err(), "{name}");
        }
        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn only_a_version_that_starts_takes_the_place() {
        let path = directory("trial");
        let image = path.join("image");
        fs::write(&image, "old").unwrap();
        fs::set_permissions(&image, fs::Permissions::from_mode(0o644)).unwrap();
        let attempt = |script: &str| {
            let release = release(script.as_bytes(), "1.0.1");
            let new = Unfinished::beside(&image).unwrap();
            save(&release, script.as_bytes(), &new.0, |_| {})
                .and_then(|()| try_out(&release, &new.0))
                .and_then(|()| new.replace(&image))
        };
        let error = attempt("#!/bin/sh\necho 'GLIBC_2.99 not found' >&2\nexit 1\n").unwrap_err();
        assert!(format!("{error:#}").contains("GLIBC_2.99 not found"), "{error:#}");
        assert!(attempt("#!/bin/sh\necho airsecond 1.0.0\n").is_err());
        assert_eq!(fs::read_to_string(&image).unwrap(), "old");
        attempt("#!/bin/sh\necho airsecond 1.0.1\n").unwrap();
        assert!(fs::read_to_string(&image).unwrap().contains("1.0.1"));
        assert_eq!(fs::metadata(&image).unwrap().permissions().mode() & 0o777, 0o744);
        assert_eq!(fs::read_dir(&path).unwrap().count(), 1);
        fs::remove_dir_all(path).unwrap();
    }
}
