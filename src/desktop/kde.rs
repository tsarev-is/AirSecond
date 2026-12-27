//! KDE Plasma's screen arrangement, through its command-line tool.

use super::{Arrangement, Output, place::Area, tool};
use crate::airplay::Size;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::PathBuf;
use std::time::UNIX_EPOCH;

const TOOL: &str = "kscreen-doctor";

#[derive(Deserialize)]
struct Config {
    outputs: Vec<Raw>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Raw {
    id: u32,
    name: String,
    /// Virtual screens come without it.
    #[serde(default = "yes")]
    enabled: bool,
    pos: Option<Position>,
    scale: Option<f64>,
    /// Pixels after rotation.
    size: Option<Pixels>,
    current_mode_id: Option<String>,
    #[serde(default)]
    modes: Vec<Mode>,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
struct Position {
    x: i32,
    y: i32,
}

#[derive(Clone, Copy, Deserialize)]
struct Pixels {
    width: u32,
    height: u32,
}

#[derive(Deserialize)]
struct Mode {
    id: String,
    size: Pixels,
}

impl Raw {
    fn mode(&self) -> Option<Pixels> {
        let current = self.current_mode_id.as_deref()?;
        self.modes.iter().find(|mode| mode.id == current).map(|mode| mode.size)
    }

    fn output(&self) -> Option<Output> {
        let (position, pixels, mode) = (self.pos.as_ref()?, self.size?, self.mode()?);
        let scale = self.scale.filter(|scale| *scale > 0.0).unwrap_or(1.0);
        let logical = |length: u32| (f64::from(length) / scale).ceil() as i32;
        let area = Area { x: position.x, y: position.y, width: logical(pixels.width), height: logical(pixels.height) };
        self.enabled.then(|| Output { name: self.name.clone(), size: Size::new(mode.width, mode.height), scale, area })
    }
}

pub struct Layout {
    /// Plasma rewrites it with every change, which is cheaper to watch.
    saved: PathBuf,
}

impl Layout {
    pub fn connect() -> Option<Self> {
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        if !desktop.split(':').any(|name| name == "KDE") {
            return None;
        }
        if let Err(error) = raw() {
            log::warn!("resolution and scale will not follow the settings: {error:#}");
            return None;
        }
        let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|path| path.is_absolute());
        let config = config.or_else(|| Some(std::env::home_dir()?.join(".config")))?;
        Some(Self { saved: config.join("kwinoutputconfig.json") })
    }
}

fn parse(json: &[u8]) -> Result<Vec<Raw>> {
    let config: Config = serde_json::from_slice(json).with_context(|| format!("read what {TOOL} printed"))?;
    Ok(config.outputs)
}

fn raw() -> Result<Vec<Raw>> {
    parse(&tool(TOOL, &["-j".into()])?)
}

/// Outputs are addressed by number, since names may contain dots.
fn number(outputs: &[Raw], name: &str) -> Result<u32> {
    outputs.iter().find(|output| output.name == name).map(|output| output.id).with_context(|| format!("{name} is gone"))
}

impl super::Layout for Layout {
    fn outputs(&self) -> Result<Vec<Output>> {
        Ok(raw()?.iter().filter_map(Raw::output).collect())
    }

    fn apply(&self, name: &str, wanted: &Arrangement) -> Result<()> {
        let outputs = raw()?;
        let id = number(&outputs, name)?;
        let Size { width, height } = wanted.size;
        let mut arguments = vec![];
        if outputs
            .iter()
            .find(|output| output.id == id)
            .and_then(Raw::output)
            .is_none_or(|ours| ours.size != wanted.size)
        {
            arguments.push(format!("output.{id}.mode.{width}x{height}@60"));
        }
        arguments.push(format!("output.{id}.scale.{}", wanted.scale));
        for (name, (x, y)) in &wanted.positions {
            arguments.push(format!("output.{}.position.{x},{y}", number(&outputs, name)?));
        }
        tool(TOOL, &arguments).map(drop)
    }

    fn offer(&self, name: &str, sizes: &[Size]) -> Result<()> {
        let outputs = raw()?;
        let id = number(&outputs, name)?;
        let known: Vec<_> = outputs
            .iter()
            .filter(|output| output.id == id)
            .flat_map(|output| &output.modes)
            .map(|mode| mode.size)
            .collect();
        let missing = sizes
            .iter()
            .filter(|size| !known.iter().any(|mode| (mode.width, mode.height) == (size.width, size.height)));
        let arguments: Vec<_> = missing
            .map(|size| format!("output.{id}.addCustomMode.{}.{}.60000.reduced", size.width, size.height))
            .collect();
        if arguments.is_empty() { Ok(()) } else { tool(TOOL, &arguments).map(drop) }
    }

    fn revision(&self) -> Option<u64> {
        let changed = std::fs::metadata(&self.saved).and_then(|file| file.modified()).ok()?;
        Some(changed.duration_since(UNIX_EPOCH).ok()?.as_nanos() as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_rotated_and_virtual_screens() {
        let json = br#"{"outputs": [
            {"id": 1, "name": "DP-1", "enabled": true, "currentModeId": "1", "pos": {"x": 5206, "y": 0}, "scale": 1.2,
             "size": {"width": 1600, "height": 2560}, "modes": [{"id": "1", "size": {"width": 2560, "height": 1600}}]},
            {"id": 2, "name": "Virtual-a.b", "currentModeId": "66", "pos": {"x": 0, "y": 403}, "scale": 1.25,
             "size": {"width": 3840, "height": 2160}, "modes": [{"id": "66", "size": {"width": 3840, "height": 2160}}]},
            {"id": 3, "name": "HDMI-1", "enabled": false, "modes": []}]}"#;
        let outputs: Vec<_> = parse(json).unwrap().iter().filter_map(Raw::output).collect();
        assert_eq!(outputs.len(), 2);
        assert_eq!(outputs[0].area, Area { x: 5206, y: 0, width: 1334, height: 2134 });
        assert_eq!((outputs[1].size, outputs[1].area.width), (Size::new(3840, 2160), 3072));
    }
}
