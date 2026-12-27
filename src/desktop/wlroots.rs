//! Sway and Hyprland: their tools add a headless screen, and the desktop portal
//! shares it like any other.

use super::portal::{MONITOR, Shared};
use super::{Arrangement, Display, Layout, Output, Source, place::Area, tool};
use crate::airplay::Size;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

pub trait Compositor: Layout {
    fn add(&self) -> Result<()>;
    fn remove(&self, name: &str) -> Result<()>;
    fn resize(&self, name: &str, size: Size) -> Result<()>;
}

pub struct Headless {
    compositor: Arc<dyn Compositor>,
    name: String,
    token: Option<String>,
    shared: Option<Shared>,
    opened: bool,
    stop: Arc<AtomicBool>,
}

impl Headless {
    pub fn create(compositor: Arc<dyn Compositor>, token: &mut Option<String>, stop: &Arc<AtomicBool>) -> Result<Self> {
        let before = compositor.outputs()?;
        compositor.add()?;
        for _ in 0..20 {
            if let Some(new) =
                compositor.outputs()?.into_iter().find(|new| !before.iter().any(|old| old.name == new.name))
            {
                log::warn!("if a question about sharing appears, choose {}", new.name);
                let mut screen = Self {
                    compositor,
                    name: new.name,
                    token: token.clone(),
                    shared: None,
                    opened: false,
                    stop: stop.clone(),
                };
                screen.shared = Some(Shared::ask(MONITOR, &mut screen.token, stop)?);
                *token = screen.token.clone();
                return Ok(screen);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        bail!("the new screen did not appear")
    }
}

impl Display for Headless {
    fn prepare(&mut self, size: Size) -> Result<bool> {
        // The portal does not say which screen was chosen. A wrong one cannot be
        // read, since the size has to match, unless there are two of that size.
        if let Some(same) =
            self.compositor.outputs()?.into_iter().find(|output| output.name != self.name && output.size == size)
        {
            bail!(
                "{} is {size} too, so it could be shown by mistake. Choose a slightly different size, for example \
                 `airsecond resolution {}`",
                same.name,
                Size::new(size.width, size.height - 4)
            );
        }
        self.compositor.resize(&self.name, size)?;
        Ok(true)
    }

    fn open(&mut self) -> Result<Source> {
        // The shared stream does not survive a change of size.
        if std::mem::replace(&mut self.opened, true) {
            self.shared = None;
            self.shared = Some(Shared::ask(MONITOR, &mut self.token, &self.stop)?);
        }
        self.shared.as_mut().context("the screen is not shared")?.open()
    }

    fn closed(&self) -> bool {
        self.shared.as_ref().is_some_and(Display::closed)
    }
}

impl Drop for Headless {
    fn drop(&mut self) {
        self.shared = None;
        if let Err(error) = self.compositor.remove(&self.name) {
            log::warn!("{} stays: {error:#}", self.name);
        }
    }
}

fn find(positions: &[(String, (i32, i32))], name: &str) -> (i32, i32) {
    positions.iter().find(|(other, _)| other == name).map_or((0, 0), |(_, position)| *position)
}

pub struct Sway;

#[derive(Deserialize)]
struct SwayOutput {
    name: String,
    active: bool,
    scale: Option<f64>,
    rect: SwayArea,
    current_mode: Option<SwayMode>,
}

#[derive(Deserialize)]
struct SwayArea {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

#[derive(Deserialize)]
struct SwayMode {
    width: u32,
    height: u32,
}

impl Sway {
    fn command(&self, command: String) -> Result<()> {
        tool("swaymsg", &["-q".into(), "--".into(), command]).map(drop)
    }
}

impl Layout for Sway {
    fn outputs(&self) -> Result<Vec<Output>> {
        let json = tool("swaymsg", &["-r".into(), "-t".into(), "get_outputs".into()])?;
        let outputs: Vec<SwayOutput> = serde_json::from_slice(&json).context("read Sway's screens")?;
        let output = |output: SwayOutput| {
            let mode = output.current_mode.filter(|_| output.active)?;
            let SwayArea { x, y, width, height } = output.rect;
            Some(Output {
                name: output.name,
                size: Size::new(mode.width, mode.height),
                scale: output.scale.unwrap_or(1.0),
                area: Area { x, y, width, height },
            })
        };
        Ok(outputs.into_iter().filter_map(output).collect())
    }

    fn apply(&self, name: &str, wanted: &Arrangement) -> Result<()> {
        self.command(format!("output {name} scale {}", wanted.scale))?;
        for (name, (x, y)) in &wanted.positions {
            self.command(format!("output {name} position {x} {y}"))?;
        }
        Ok(())
    }
}

impl Compositor for Sway {
    fn add(&self) -> Result<()> {
        self.command("create_output".into())
    }

    fn remove(&self, name: &str) -> Result<()> {
        self.command(format!("output {name} unplug"))
    }

    fn resize(&self, name: &str, size: Size) -> Result<()> {
        self.command(format!("output {name} mode --custom {size}@60Hz"))
    }
}

pub struct Hyprland;

#[derive(Deserialize)]
struct HyprlandOutput {
    name: String,
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    scale: f64,
    #[serde(default)]
    transform: u32,
}

impl Hyprland {
    fn monitor(&self, name: &str, size: Size, position: &str, scale: f64) -> Result<()> {
        tool("hyprctl", &["keyword".into(), "monitor".into(), format!("{name},{size}@60,{position},{scale}")]).map(drop)
    }
}

impl Layout for Hyprland {
    fn outputs(&self) -> Result<Vec<Output>> {
        let json = tool("hyprctl", &["-j".into(), "monitors".into()])?;
        let outputs: Vec<HyprlandOutput> = serde_json::from_slice(&json).context("read Hyprland's screens")?;
        let output = |output: HyprlandOutput| {
            let size = Size::new(output.width, output.height);
            let (mut width, mut height) = self.logical(size, output.scale);
            if output.transform % 2 == 1 {
                std::mem::swap(&mut width, &mut height);
            }
            Output {
                name: output.name,
                size,
                scale: output.scale,
                area: Area { x: output.x, y: output.y, width, height },
            }
        };
        Ok(outputs.into_iter().map(output).collect())
    }

    /// Only moves our own screen: Hyprland has no command that moves another
    /// without repeating all of its settings.
    fn apply(&self, name: &str, wanted: &Arrangement) -> Result<()> {
        let (x, y) = find(&wanted.positions, name);
        let before = self.outputs()?;
        let moved = wanted.positions.iter().filter(|(other, _)| other != name).find_map(|(other, to)| {
            let from = before.iter().find(|output| output.name == *other)?.area;
            Some((from.x - to.0, from.y - to.1))
        });
        let (dx, dy) = moved.unwrap_or_default();
        self.monitor(name, wanted.size, &format!("{}x{}", x + dx, y + dy), wanted.scale)
    }
}

impl Compositor for Hyprland {
    fn add(&self) -> Result<()> {
        tool("hyprctl", &["output".into(), "create".into(), "headless".into()]).map(drop)
    }

    fn remove(&self, name: &str) -> Result<()> {
        tool("hyprctl", &["output".into(), "remove".into(), name.into()]).map(drop)
    }

    fn resize(&self, name: &str, size: Size) -> Result<()> {
        let scale = self.outputs()?.into_iter().find(|output| output.name == name).map_or(1.0, |output| output.scale);
        self.monitor(name, size, "auto", scale)
    }
}
