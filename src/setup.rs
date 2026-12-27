//! Setting up a receiver, which shows a code to prove who is in front of it.

use crate::airplay::{Connection, Control, Setup};
use crate::config::{Known, Secrets, Settings, Stored};
use crate::discovery;
use anyhow::{Result, bail};
use std::net::SocketAddr;

pub enum Step {
    /// The receiver knew this computer already.
    Done(Known),
    /// The receiver shows a code now.
    Code(Box<Code>),
}

pub struct Code {
    control: Control,
    setup: Setup,
    receiver: Known,
}

/// Whether a receiver is chosen and its keys are there.
pub fn ready() -> Result<bool> {
    match Settings::load()?.receiver {
        Some(receiver) => Ok(Secrets::load()?.pairings.contains_key(&receiver.id)),
        None => Ok(false),
    }
}

fn choose(receiver: &Known) -> Result<()> {
    Settings::update(|settings| settings.receiver = Some(receiver.clone())).map(drop)
}

pub fn begin(address: SocketAddr) -> Result<Step> {
    let (mut control, info) = discovery::describe(address)?;
    if !info.shows_screens() && !info.plays_sound() {
        bail!("{} can neither show screens nor play sound", info.name);
    }
    if !info.modern_pairing() {
        bail!("{} needs FairPlay, which this program does not support", info.name);
    }
    if info.needs_password() {
        bail!("{} is protected by a password, turn that off in its AirPlay settings", info.name);
    }
    let receiver = Known { id: info.device_id.to_uppercase(), name: info.name.clone(), address };
    let saved = Secrets::load()?.pairings.get(&receiver.id).cloned();
    if saved.is_some_and(|pairing| Connection::open(address, &receiver.id, &pairing).is_ok()) {
        choose(&receiver)?;
        return Ok(Step::Done(receiver));
    }
    let setup = Setup::show_code(&mut control, &info)?;
    Ok(Step::Code(Box::new(Code { control, setup, receiver })))
}

impl Code {
    pub fn name(&self) -> &str {
        &self.receiver.name
    }

    pub fn finish(mut self, code: &str) -> Result<Known> {
        let pairing = self.setup.finish(&mut self.control, code)?;
        Secrets::update(|secrets| {
            secrets.pairings.insert(self.receiver.id.clone(), pairing);
        })?;
        choose(&self.receiver)?;
        Ok(self.receiver)
    }
}
