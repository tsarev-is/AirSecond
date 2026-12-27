//! Extra screens, and where they are among the others. Every desktop has its
//! own way for both.

mod kde;
mod mutter;
pub mod place;
mod portal;
pub use portal::{APP, Declined};
mod wlroots;

use crate::airplay::Size;
use anyhow::{Result, bail};
use std::os::fd::OwnedFd;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Where pictures come from.
pub enum Source {
    Screen {
        node: u32,
        /// Access to a PipeWire that only has this screen, or else the user's own.
        remote: Option<OwnedFd>,
    },
    /// A moving picture for tests.
    Pattern,
}

/// An extra screen. Dropping it takes it away.
pub trait Display: Send {
    /// Gives the screen a size before anyone reads it. Returns false on desktops
    /// where the reader decides, and the screen only appears with one.
    fn prepare(&mut self, _size: Size) -> Result<bool> {
        Ok(false)
    }

    /// Opens the screen's picture.
    fn open(&mut self) -> Result<Source>;

    /// Whether the user or the desktop ended the sharing.
    fn closed(&self) -> bool;
}

#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    pub name: String,
    pub size: Size,
    pub scale: f64,
    pub area: place::Area,
}

/// New settings for an extra screen, with the positions of all.
#[derive(Clone, Debug)]
pub struct Arrangement {
    pub size: Size,
    pub scale: f64,
    pub positions: Vec<(String, (i32, i32))>,
}

pub trait Layout: Send + Sync {
    fn outputs(&self) -> Result<Vec<Output>>;

    /// The size that a screen has on the desktop.
    fn logical(&self, size: Size, scale: f64) -> (i32, i32) {
        ((f64::from(size.width) / scale).ceil() as i32, (f64::from(size.height) / scale).ceil() as i32)
    }

    /// The closest scale that the desktop allows.
    fn nearest_scale(&self, _name: &str, _size: Size, scale: f64) -> f64 {
        scale
    }

    fn apply(&self, name: &str, arrangement: &Arrangement) -> Result<()>;

    /// Offers more sizes in the desktop's own settings, where that is possible.
    fn offer(&self, _name: &str, _sizes: &[Size]) -> Result<()> {
        Ok(())
    }

    /// Changes whenever the arrangement may have changed. Desktops where asking
    /// is cheap have none.
    fn revision(&self) -> Option<u64> {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Mutter,
    Portal,
    Sway,
    Hyprland,
}

pub struct Desktop {
    kind: Kind,
    pub layout: Option<Arc<dyn Layout>>,
}

impl Desktop {
    pub fn detect() -> Result<Self> {
        let set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
        if set("SWAYSOCK") {
            return Ok(Self { kind: Kind::Sway, layout: Some(Arc::new(wlroots::Sway)) });
        }
        if set("HYPRLAND_INSTANCE_SIGNATURE") {
            return Ok(Self { kind: Kind::Hyprland, layout: Some(Arc::new(wlroots::Hyprland)) });
        }
        if let Some(layout) = mutter::Layout::connect() {
            return Ok(Self { kind: Kind::Mutter, layout: Some(Arc::new(layout)) });
        }
        if portal::has_virtual_screens() {
            return Ok(Self { kind: Kind::Portal, layout: kde::Layout::connect().map(|layout| Arc::new(layout) as _) });
        }
        bail!(
            "this desktop has no way to add a screen. A Wayland session of KDE Plasma, GNOME, Sway or Hyprland is \
             needed, or another one whose desktop portal offers virtual screens"
        )
    }

    pub fn name(&self) -> &'static str {
        match self.kind {
            Kind::Mutter => "GNOME",
            Kind::Portal if self.layout.is_some() => "KDE Plasma",
            Kind::Portal => "desktop portal",
            Kind::Sway => "Sway",
            Kind::Hyprland => "Hyprland",
        }
    }

    /// Whether the desktop's settings can change the resolution.
    pub fn offers_sizes(&self) -> bool {
        matches!(self.kind, Kind::Portal) && self.layout.is_some()
    }

    /// Adds a screen. The desktop may ask the user first, `token` keeps the answer.
    /// Waiting for the user ends when `stop` becomes true.
    pub fn create(&self, token: &mut Option<String>, stop: &Arc<AtomicBool>) -> Result<Box<dyn Display>> {
        Ok(match self.kind {
            Kind::Mutter => Box::new(mutter::Virtual::create(stop)?),
            Kind::Portal => Box::new(portal::Shared::ask(portal::VIRTUAL, token, stop)?),
            Kind::Sway => Box::new(wlroots::Headless::create(Arc::new(wlroots::Sway), token, stop)?),
            Kind::Hyprland => Box::new(wlroots::Headless::create(Arc::new(wlroots::Hyprland), token, stop)?),
        })
    }
}

/// Runs a desktop's own tool and returns what it printed.
fn tool(name: &str, arguments: &[String]) -> Result<Vec<u8>> {
    log::debug!("{name} {}", arguments.join(" "));
    let output = match Command::new(name).args(arguments).output() {
        Ok(output) => output,
        Err(error) => bail!("cannot run {name}: {error}"),
    };
    if !output.status.success() {
        let text = String::from_utf8_lossy(if output.stderr.is_empty() { &output.stdout } else { &output.stderr });
        bail!("{name} failed: {}", text.trim());
    }
    Ok(output.stdout)
}
