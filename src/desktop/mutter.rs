//! GNOME: Mutter adds screens for remote desktops without asking.

use super::{Arrangement, Output, Source, place::Area, portal::proxy};
use crate::airplay::Size;
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

const CAST: &str = "org.gnome.Mutter.ScreenCast";
const CONFIG: &str = "org.gnome.Mutter.DisplayConfig";
/// Settings that are forgotten when the screen goes away.
const TEMPORARY: u32 = 1;
const PHYSICAL_LAYOUT: u32 = 2;
const CURSOR_IN_PICTURE: u32 = 1;

pub struct Virtual {
    session: Proxy<'static>,
    node: u32,
    closed: Arc<AtomicBool>,
}

impl Virtual {
    pub fn create(stop: &AtomicBool) -> Result<Self> {
        super::portal::with_connection(|bus| Self::create_on(bus, stop))
    }

    fn create_on(bus: &Connection, stop: &AtomicBool) -> Result<Self> {
        let cast = proxy(bus, CAST, "/org/gnome/Mutter/ScreenCast", CAST.into())?;
        let session: OwnedObjectPath = cast.call("CreateSession", &HashMap::<&str, Value>::new())?;
        let session = proxy(bus, CAST, session, format!("{CAST}.Session"))?;
        let properties = HashMap::from([("cursor-mode", Value::from(CURSOR_IN_PICTURE))]);
        let stream: OwnedObjectPath = session.call("RecordVirtual", &properties).context("add a screen in GNOME")?;
        let stream = proxy(bus, CAST, stream, format!("{CAST}.Stream"))?;
        let closed = super::portal::watch_closed(&session)?;
        let node = super::portal::first_signal(&stream, "PipeWireStreamAdded", Duration::from_secs(10), stop, || {
            Ok(session.call::<_, _, ()>("Start", &())?)
        })?;
        let node: u32 = node.body().deserialize()?;
        Ok(Self { session, node, closed })
    }
}

impl super::Display for Virtual {
    fn open(&mut self) -> Result<Source> {
        Ok(Source::Screen { node: self.node, remote: None })
    }

    fn closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }
}

impl Drop for Virtual {
    fn drop(&mut self) {
        let _ = self.session.call::<_, _, ()>("Stop", &());
        let _ = self.session.connection().clone().close();
    }
}

type Properties = HashMap<String, OwnedValue>;
type Id = (String, String, String, String);
/// Name, width, height, refresh rate, preferred scale, supported scales.
type Mode = (String, i32, i32, f64, f64, Vec<f64>, Properties);
type Monitor = (Id, Vec<Mode>, Properties);
/// Position, scale, transform, whether it is primary, monitors.
type Logical = (i32, i32, f64, u32, bool, Vec<Id>, Properties);
type State = (u32, Vec<Monitor>, Vec<Logical>, Properties);
type NewLogical<'a> = (i32, i32, f64, u32, bool, Vec<(&'a str, &'a str, HashMap<&'a str, Value<'a>>)>);

fn flag(properties: &Properties, name: &str) -> bool {
    properties.get(name).and_then(|value| bool::try_from(value).ok()).unwrap_or(false)
}

pub struct Layout {
    config: Proxy<'static>,
}

impl Layout {
    pub fn connect() -> Option<Self> {
        let bus = super::portal::connect().ok()?;
        let cast = proxy(&bus, CAST, "/org/gnome/Mutter/ScreenCast", CAST.into()).ok()?;
        cast.get_property::<i32>("Version").ok()?;
        Some(Self { config: proxy(&bus, CONFIG, "/org/gnome/Mutter/DisplayConfig", CONFIG.into()).ok()? })
    }

    fn state(&self) -> Result<State> {
        self.config.call("GetCurrentState", &()).context("ask GNOME for its screens")
    }
}

fn physical(state: &State) -> bool {
    state.3.get("layout-mode").and_then(|mode| u32::try_from(mode).ok()) == Some(PHYSICAL_LAYOUT)
}

fn current<'a>(state: &'a State, connector: &str) -> Option<&'a Mode> {
    let (_, modes, _) = state.1.iter().find(|(id, ..)| id.0 == connector)?;
    modes.iter().find(|mode| flag(&mode.6, "is-current"))
}

fn outputs(state: &State) -> Vec<Output> {
    let physical = physical(state);
    let output = |(x, y, scale, transform, _, monitors, _): &Logical| {
        let name = monitors.first()?.0.clone();
        let &(_, width, height, ..) = current(state, &name)?;
        let logical = |length: i32| if physical { length } else { (f64::from(length) / scale).round() as i32 };
        let turned = transform % 2 == 1;
        let (w, h) = if turned { (height, width) } else { (width, height) };
        let area = Area { x: *x, y: *y, width: logical(w), height: logical(h) };
        Some(Output { name, size: Size::new(width as u32, height as u32), scale: *scale, area })
    };
    state.2.iter().filter_map(output).collect()
}

/// Settings of a monitor that GNOME would reset if they were left out.
fn kept<'a>(state: &'a State, connector: &str) -> HashMap<&'a str, Value<'a>> {
    let Some((_, _, properties)) = state.1.iter().find(|(id, ..)| id.0 == connector) else { return HashMap::new() };
    let mut kept = HashMap::new();
    for name in ["color-mode", "rgb-range"] {
        if let Some(value) = properties.get(name).and_then(|value| u32::try_from(value).ok()) {
            kept.insert(name, Value::from(value));
        }
    }
    if flag(properties, "is-underscanning") {
        kept.insert("underscanning", Value::from(true));
    }
    kept
}

/// Every screen's new settings. GNOME wants to be told about all at once.
fn rearranged<'a>(state: &'a State, name: &str, wanted: &Arrangement) -> Result<Vec<NewLogical<'a>>> {
    let position = |connector: &str| wanted.positions.iter().find(|(name, _)| name == connector).map(|(_, at)| *at);
    let mut all = vec![];
    for (x, y, scale, transform, primary, monitors, _) in &state.2 {
        let first = monitors.first().context("GNOME has a screen without a monitor")?;
        let mut settings = vec![];
        for (connector, ..) in monitors {
            let mode = if connector == name {
                let (_, modes, _) = state.1.iter().find(|(id, ..)| id.0 == name).context("the screen is gone")?;
                modes
                    .iter()
                    .find(|mode| (mode.1, mode.2) == (wanted.size.width as i32, wanted.size.height as i32))
                    .with_context(|| format!("the screen is not {} yet", wanted.size))?
            } else {
                current(state, connector).with_context(|| format!("{connector} has no mode"))?
            };
            settings.push((connector.as_str(), mode.0.as_str(), kept(state, connector)));
        }
        let scale = if first.0 == name { wanted.scale } else { *scale };
        let (x, y) = position(&first.0).unwrap_or((*x, *y));
        all.push((x, y, scale, *transform, *primary, settings));
    }
    Ok(all)
}

impl super::Layout for Layout {
    fn outputs(&self) -> Result<Vec<Output>> {
        Ok(outputs(&self.state()?))
    }

    fn logical(&self, size: Size, scale: f64) -> (i32, i32) {
        let scale = if self.state().is_ok_and(|state| physical(&state)) { 1.0 } else { scale };
        ((f64::from(size.width) / scale).round() as i32, (f64::from(size.height) / scale).round() as i32)
    }

    fn nearest_scale(&self, name: &str, size: Size, scale: f64) -> f64 {
        let Ok(state) = self.state() else { return scale };
        let modes = state.1.iter().filter(|(id, ..)| id.0 == name).flat_map(|(_, modes, _)| modes);
        let mut scales = modes
            .filter(|mode| (mode.1, mode.2) == (size.width as i32, size.height as i32))
            .flat_map(|mode| mode.5.iter().copied());
        let first = scales.next().unwrap_or(scale);
        scales.fold(first, |best, other| if (other - scale).abs() < (best - scale).abs() { other } else { best })
    }

    fn apply(&self, name: &str, wanted: &Arrangement) -> Result<()> {
        let state = self.state()?;
        let screens = rearranged(&state, name, wanted)?;
        let mut properties = HashMap::<&str, Value>::new();
        if flag(&state.3, "supports-changing-layout-mode")
            && let Some(mode) = state.3.get("layout-mode").and_then(|mode| u32::try_from(mode).ok())
        {
            properties.insert("layout-mode", Value::from(mode));
        }
        self.config
            .call::<_, _, ()>("ApplyMonitorsConfig", &(state.0, TEMPORARY, screens, properties))
            .context("arrange the screens in GNOME")
    }
}
