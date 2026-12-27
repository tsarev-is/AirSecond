//! Screens through the desktop portal, which asks the user first.

use super::Source;
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};
use zbus::blocking::{Connection, Proxy};
use zbus::proxy::CacheProperties;
use zbus::zvariant::{OwnedFd as BusFd, OwnedObjectPath, OwnedValue, Value};

pub const APP: &str = "io.github.tsarev_is.AirSecond";
const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PATH: &str = "/org/freedesktop/portal/desktop";
const CAST: &str = "org.freedesktop.portal.ScreenCast";
pub const MONITOR: u32 = 1;
pub const VIRTUAL: u32 = 4;
const CURSOR_IN_PICTURE: u32 = 2;
const UNTIL_REVOKED: u32 = 2;
/// Long enough for the user to find the question.
const PATIENCE: Duration = Duration::from_secs(180);

/// The user said no. Asking again would be a nuisance.
#[derive(Debug)]
pub struct Declined;

impl std::fmt::Display for Declined {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("sharing a screen was declined")
    }
}

impl std::error::Error for Declined {}

type Results = HashMap<String, OwnedValue>;

/// Runs `action` and waits for the first signal of the given name.
pub fn first_signal(
    proxy: &Proxy<'static>,
    name: &'static str,
    timeout: Duration,
    stop: &AtomicBool,
    action: impl FnOnce() -> Result<()>,
) -> Result<zbus::Message> {
    let mut signals = proxy.receive_signal(name)?;
    let (sender, receiver) = channel();
    // For a signal that never comes, it ends when the connection is closed.
    std::thread::Builder::new().name("signal".into()).spawn(move || {
        if let Some(message) = signals.next() {
            let _ = sender.send(message);
        }
    })?;
    action()?;
    let end = Instant::now() + timeout;
    loop {
        if let Ok(message) = receiver.recv_timeout(Duration::from_millis(200)) {
            return Ok(message);
        }
        if stop.load(Ordering::Relaxed) {
            bail!("stopped while waiting for the desktop");
        }
        if Instant::now() > end {
            bail!("the desktop did not answer ({name})");
        }
    }
}

/// A connection of its own for one screen, with calls that do not take forever.
pub fn connect() -> Result<Connection> {
    Ok(zbus::blocking::connection::Builder::session()?.method_timeout(Duration::from_secs(10)).build()?)
}

/// Properties are read when asked for, since zbus would fill its cache without
/// any limit of time.
pub fn proxy<P>(bus: &Connection, service: &'static str, path: P, interface: String) -> Result<Proxy<'static>>
where
    P: TryInto<OwnedObjectPath>,
    P::Error: Into<zbus::Error>,
{
    let path = path.try_into().map_err(Into::into)?;
    let builder = zbus::blocking::proxy::Builder::new(bus).destination(service)?.path(path)?.interface(interface)?;
    Ok(builder.cache_properties(CacheProperties::No).build()?)
}

/// Closes the connection if `make` fails, which ends the threads that listen to it.
pub fn with_connection<T>(make: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    let bus = connect()?;
    let made = make(&bus);
    if made.is_err() {
        let _ = bus.close();
    }
    made
}

/// Becomes true when the session's `Closed` signal arrives.
pub fn watch_closed(session: &Proxy<'static>) -> Result<Arc<AtomicBool>> {
    let mut signals = session.receive_signal("Closed")?;
    let closed = Arc::new(AtomicBool::new(false));
    let flag = closed.clone();
    std::thread::Builder::new().name("closed".into()).spawn(move || {
        if signals.next().is_some() {
            flag.store(true, Ordering::Relaxed);
        }
    })?;
    Ok(closed)
}

fn cast(bus: &Connection) -> Result<Proxy<'static>> {
    proxy(bus, PORTAL, PATH, CAST.into())
}

pub fn has_virtual_screens() -> bool {
    let types = || -> Result<u32> { Ok(cast(&connect()?)?.get_property("AvailableSourceTypes")?) };
    match types() {
        Ok(types) => types & VIRTUAL != 0,
        Err(error) => {
            log::debug!("no desktop portal: {error:#}");
            false
        }
    }
}

/// Calls a portal method that answers through a request object. `call` gets the
/// token that names the request.
fn request(bus: &Connection, stop: &AtomicBool, call: impl FnOnce(&str) -> Result<OwnedObjectPath>) -> Result<Results> {
    static NUMBER: AtomicU32 = AtomicU32::new(0);
    let token = format!("airsecond_{}_{}", std::process::id(), NUMBER.fetch_add(1, Ordering::Relaxed));
    let sender = bus.unique_name().context("no name on the bus")?.trim_start_matches(':').replace('.', "_");
    let path = format!("{PATH}/request/{sender}/{token}");
    let proxy = proxy(bus, PORTAL, path, "org.freedesktop.portal.Request".into())?;
    let answer = first_signal(&proxy, "Response", PATIENCE, stop, || call(&token).map(drop))?;
    let (code, results): (u32, Results) = answer.body().deserialize()?;
    match code {
        0 => Ok(results),
        1 => Err(Declined.into()),
        _ => bail!("the desktop portal could not share a screen"),
    }
}

/// A screen that the user agreed to share.
pub struct Shared {
    bus: Connection,
    session: OwnedObjectPath,
    node: u32,
    closed: Arc<AtomicBool>,
}

impl Shared {
    pub fn ask(kind: u32, token: &mut Option<String>, stop: &AtomicBool) -> Result<Self> {
        with_connection(|bus| Self::ask_on(bus, kind, token, stop))
    }

    fn ask_on(bus: &Connection, kind: u32, token: &mut Option<String>, stop: &AtomicBool) -> Result<Self> {
        // Gives permissions and the screen a name of their own. Without it they
        // belong to whatever started the program.
        let registry = proxy(bus, PORTAL, PATH, "org.freedesktop.host.portal.Registry".into())?;
        if let Err(error) = registry.call::<_, _, ()>("Register", &(APP, HashMap::<&str, Value>::new())) {
            log::debug!("the portal did not take our name: {error}");
        }
        let cast = cast(bus)?;
        let version: u32 = cast.get_property("version").context("no desktop portal")?;
        let types: u32 = cast.get_property("AvailableSourceTypes")?;
        if types & kind == 0 {
            bail!("the desktop portal cannot share this kind of screen");
        }
        let created = request(bus, stop, |handle| {
            let session = format!("{handle}_session");
            let options =
                HashMap::from([("handle_token", Value::from(handle)), ("session_handle_token", session.into())]);
            Ok(cast.call("CreateSession", &options)?)
        })?;
        let session: String = created.get("session_handle").context("no session")?.try_clone()?.try_into()?;
        let session = OwnedObjectPath::try_from(session)?;
        let closed = watch_closed(&proxy(bus, PORTAL, session.clone(), "org.freedesktop.portal.Session".into())?)?;

        request(bus, stop, |handle| {
            let mut options = HashMap::from([("handle_token", Value::from(handle)), ("types", kind.into())]);
            if cast.get_property::<u32>("AvailableCursorModes").unwrap_or_default() & CURSOR_IN_PICTURE != 0 {
                options.insert("cursor_mode", CURSOR_IN_PICTURE.into());
            }
            if version >= 4 {
                options.insert("persist_mode", UNTIL_REVOKED.into());
                if let Some(token) = token.as_deref() {
                    options.insert("restore_token", token.into());
                }
            }
            Ok(cast.call("SelectSources", &(&session, options))?)
        })?;
        let started = request(bus, stop, |handle| {
            Ok(cast.call("Start", &(&session, "", HashMap::from([("handle_token", Value::from(handle))])))?)
        })?;
        if let Some(new) = started.get("restore_token") {
            *token = Some(new.try_clone()?.try_into()?);
        }
        let streams: Vec<(u32, Results)> =
            started.get("streams").context("the desktop shared nothing")?.try_clone()?.try_into()?;
        let node = streams.first().context("the desktop shared nothing")?.0;
        Ok(Self { bus: bus.clone(), session, node, closed })
    }
}

impl super::Display for Shared {
    fn open(&mut self) -> Result<Source> {
        let options = HashMap::<&str, Value>::new();
        let remote: BusFd = cast(&self.bus)?.call("OpenPipeWireRemote", &(&self.session, options))?;
        Ok(Source::Screen { node: self.node, remote: Some(OwnedFd::from(remote)) })
    }

    fn closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        if let Ok(session) = proxy(&self.bus, PORTAL, self.session.clone(), "org.freedesktop.portal.Session".into()) {
            let _ = session.call::<_, _, ()>("Close", &());
        }
        let _ = self.bus.clone().close();
    }
}
