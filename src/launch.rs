//! Starting in the background, at login, and from the application menu.

use crate::config::{self, Instance};
use crate::desktop::APP;
use anyhow::{Context, Result, bail};
use std::fs::{self, File};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// What a program in the background needs to reach the desktop.
const ENVIRONMENT: [&str; 12] = [
    "PATH",
    "WAYLAND_DISPLAY",
    "DISPLAY",
    "XDG_CURRENT_DESKTOP",
    "XDG_SESSION_TYPE",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "SWAYSOCK",
    "HYPRLAND_INSTANCE_SIGNATURE",
    "DBUS_SESSION_BUS_ADDRESS",
    "RUST_LOG",
    "LANG",
];

/// This program's file. An AppImage is mounted at another place every time, so
/// that only the image itself can be started again.
fn program() -> Result<PathBuf> {
    if let Some(image) = std::env::var_os("APPIMAGE").filter(|_| std::env::var_os("APPDIR").is_some()) {
        return Ok(image.into());
    }
    std::env::current_exe().context("find this program's file")
}

/// Quotes a path for the `Exec` line of a desktop entry.
fn quoted(path: &str) -> String {
    let escaped: String = path
        .chars()
        .flat_map(|c| match c {
            '"' | '`' | '$' | '\\' => vec!['\\', '\\', c],
            '%' => vec!['%', '%'],
            _ => vec![c],
        })
        .collect();
    format!("\"{escaped}\"")
}

fn entry(argument: &str) -> Result<String> {
    let program = program()?;
    let program = quoted(program.to_str().context("this program's path is not valid text")?);
    Ok(format!(
        "[Desktop Entry]\nType=Application\nName=AirSecond\nComment=Use a TV as an extra screen or loudspeaker\n\
         Comment[ru]=Телевизор как второй экран или колонка\n\
         Exec={program}{argument}\nIcon={APP}\nTerminal=false\nCategories=Utility;\n"
    ))
}

/// Writes a file, unless it is like that already.
fn install(directory: &Path, name: String, content: &str) -> Result<()> {
    let path = directory.join(name);
    if fs::read_to_string(&path).is_ok_and(|old| old == content) {
        return Ok(());
    }
    fs::create_dir_all(directory)?;
    fs::write(&path, content).with_context(|| format!("write {}", path.display()))
}

/// Adds the menu entry and its icon. Desktop portals only know programs that have one.
pub fn register() -> Result<()> {
    let data = config::data()?;
    install(&data.join("icons/hicolor/scalable/apps"), format!("{APP}.svg"), include_str!("../ui/icons/app.svg"))?;
    install(&data.join("applications"), format!("{APP}.desktop"), &entry("")?)
}

fn login_entry() -> Result<PathBuf> {
    Ok(config::autostart()?.join(format!("{APP}.desktop")))
}

pub fn starts_at_login() -> bool {
    login_entry().is_ok_and(|path| path.exists())
}

pub fn at_login(on: bool) -> Result<()> {
    if on {
        return install(&config::autostart()?, format!("{APP}.desktop"), &entry(" tray")?);
    }
    let path = login_entry()?;
    if path.exists() {
        fs::remove_file(&path).with_context(|| format!("remove {}", path.display()))?;
    }
    Ok(())
}

/// Starts `run` so that it outlives the terminal.
pub fn background(wait: bool) -> Result<()> {
    let mut run = vec!["run"];
    if wait {
        run.push("--wait");
    }
    // With systemd it gets a log, and a place of its own among the processes.
    let mut systemd = Command::new("systemd-run");
    systemd.args(["--user", "--quiet", "--collect", "--unit=airsecond", "--property=TimeoutStopSec=20"]);
    for name in ENVIRONMENT {
        if std::env::var_os(name).is_some() {
            systemd.arg(format!("--setenv={name}"));
        }
    }
    let started = systemd.arg("--").arg(program()?).args(&run).stdout(Stdio::null()).stderr(Stdio::piped()).output();
    match started {
        Ok(output) if output.status.success() => return Ok(()),
        Ok(output) => log::info!("systemd-run: {}", String::from_utf8_lossy(&output.stderr).trim()),
        Err(error) => log::info!("systemd-run: {error}"),
    }
    let log = File::create(config::runtime()?.join("log"))?;
    let mut command = Command::new(program()?);
    command.args(run).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    // SAFETY: setsid is safe to call between fork and exec.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    match command.spawn() {
        Ok(_) => Ok(()),
        Err(error) => bail!("start in the background: {error}"),
    }
}

/// Ends the program that is running, if there is one.
pub fn stop() -> Result<bool> {
    let Some(process) = Instance::running() else { return Ok(false) };
    // SAFETY: a plain system call. The process holds our lock, so the number is current.
    if unsafe { libc::kill(process, libc::SIGTERM) } != 0 {
        return Err(std::io::Error::last_os_error()).context("stop the running program");
    }
    let begin = Instant::now();
    while Instance::running().is_some() {
        if begin.elapsed() > Duration::from_secs(15) {
            bail!("it is still running");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(true)
}

/// Shows a desktop notification, for problems that nobody would see otherwise.
pub fn notify(text: &str) {
    let show = || -> zbus::Result<()> {
        let bus = zbus::blocking::connection::Builder::session()?.method_timeout(Duration::from_secs(5)).build()?;
        let name = "org.freedesktop.Notifications";
        let hints = std::collections::HashMap::<&str, zbus::zvariant::Value>::new();
        let message = ("AirSecond", 0u32, APP, "AirSecond", text, Vec::<&str>::new(), hints, -1i32);
        bus.call_method(Some(name), "/org/freedesktop/Notifications", Some(name), "Notify", &message).map(drop)
    };
    if let Err(error) = show() {
        log::debug!("no notification: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_quoted_for_desktop_entries() {
        assert_eq!(quoted("/opt/air second/100%"), "\"/opt/air second/100%%\"");
        assert_eq!(quoted("/a$b"), "\"/a\\\\$b\"");
    }
}
