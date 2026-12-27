//! Watches the desktop's settings for our screen, and our own file for changes
//! from the command line.

use crate::airplay::Size;
use crate::config::{Settings, Stored};
use crate::desktop::{Layout, Output, place};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

const PAUSE: Duration = Duration::from_secs(1);

pub enum Change {
    /// The user chose another resolution in the desktop's settings.
    Resolution(Size),
    /// The settings file was changed.
    Settings,
}

/// Ends the watching when dropped.
pub struct Follower {
    pub changes: Receiver<Change>,
    _running: Sender<()>,
}

/// The screen of the given name, and the areas of the others.
pub fn split(outputs: Vec<Output>, name: &str) -> (Option<Output>, Vec<(String, place::Area)>) {
    let (ours, others): (Vec<_>, Vec<_>) = outputs.into_iter().partition(|output| output.name == name);
    (ours.into_iter().next(), others.into_iter().map(|output| (output.name, output.area)).collect())
}

/// Keeps what the user changed about the screen for the next time.
fn remember(size: Size, scale: f64, place: Option<place::Place>) {
    let result = Settings::load().and_then(|settings| {
        let place = place.or_else(|| settings.place.clone());
        if settings.scales.get(&size) == Some(&scale) && settings.place == place {
            return Ok(());
        }
        log::info!("remembering scale {scale} for {size}, place {place:?}");
        Settings::update(|settings| {
            settings.scales.insert(size, scale);
            settings.place = place;
        })
        .map(drop)
    });
    if let Err(error) = result {
        log::warn!("the screen's place was not saved: {error:#}");
    }
}

impl Follower {
    pub fn start(layout: Option<Arc<dyn Layout>>, name: Option<String>, size: Size) -> std::io::Result<Self> {
        let (sender, changes) = channel();
        let (running, ended) = channel::<()>();
        std::thread::Builder::new().name("follow".into()).spawn(move || {
            let watched = layout.zip(name);
            let mut file = Settings::changed();
            let mut revision = None;
            let mut previous: Option<Output> = None;
            // How the screen was at first. That may be a makeshift, for example
            // while its neighbour is missing, and must not replace the user's own.
            let mut known: Option<(f64, Option<place::Place>)> = None;
            // The file may have changed since the supervisor read it.
            let _ = sender.send(Change::Settings);
            while ended.recv_timeout(PAUSE) == Err(RecvTimeoutError::Timeout) {
                let now = Settings::changed();
                if now != file {
                    file = now;
                    if sender.send(Change::Settings).is_err() {
                        break;
                    }
                }
                let Some((layout, name)) = &watched else { continue };
                let new = layout.revision();
                let settled = previous.is_some();
                if new.is_some() && new == revision && settled {
                    continue;
                }
                let (ours, others) = match layout.outputs() {
                    Ok(outputs) => split(outputs, name),
                    Err(error) => {
                        log::debug!("no answer about the screens: {error:#}");
                        continue;
                    }
                };
                // The desktop passes through other states while it changes, so
                // only what is seen twice counts.
                if ours != previous || ours.is_none() {
                    previous = ours;
                    revision = None;
                    continue;
                }
                revision = new;
                let Some(ours) = ours else { continue };
                let now = (ours.scale, place::describe(ours.area, &others));
                if ours.size != size {
                    if known.as_ref().is_some_and(|known| known.0 != now.0) {
                        remember(ours.size, now.0, now.1);
                    }
                    let _ = sender.send(Change::Resolution(ours.size));
                    break;
                }
                if known.as_ref().is_some_and(|known| *known != now) {
                    remember(size, now.0, now.1.clone());
                }
                known = Some(now);
            }
        })?;
        Ok(Self { changes, _running: running })
    }
}
