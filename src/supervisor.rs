//! Keeps the receiver showing the extra screen: connects, follows changes, and
//! recovers when the network or the receiver goes away.

use crate::airplay::{
    Codec, Connection, Ended, Info, NotPaired, OPENING, Pairing, SOUND_LAG, Size, SoundOutput, Stream,
};
use crate::capture::{self, Capture, Choice};
use crate::config::{Known, Phase, Secrets, Settings, Sound, State, Stored};
use crate::desktop::{Arrangement, Declined, Desktop, Display, Source, place};
use crate::discovery;
use crate::follow::{Change, Follower, split};
use crate::governor::Governor;
use crate::speaker::{Plan, Playing, Speaker};
use crate::trouble::{Problem, Silent};
use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::net::TcpStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const FPS: u32 = 60;
/// Sound latency without a picture. Players know about it, and with less, televisions
/// play in pieces or not at all.
const SOUND_LATENCY: Duration = Duration::from_millis(500);
/// When that is really heard: without a picture, televisions add some of their own.
const SOUND_HEARD: Duration = Duration::from_millis(750);
/// After this long without the receiver, sound returns to the computer.
const SILENCE: Duration = Duration::from_secs(5);
/// Windows stay on the screen through interruptions of this length.
const GRACE: Duration = Duration::from_secs(30);
const GIVE_UP: Duration = Duration::from_secs(600);
/// A session that ends sooner than this after the last one was ended on purpose.
const DELIBERATE: Duration = Duration::from_secs(60);
/// Without a picture for this long, the encoder starts again.
const STUCK: Duration = Duration::from_secs(4);
const REPORT: Duration = Duration::from_secs(5);
const SIZES: [Size; 6] = [
    Size::new(3840, 2160),
    Size::new(3200, 1800),
    Size::new(2560, 1440),
    Size::new(1920, 1080),
    Size::new(1600, 900),
    Size::new(1280, 720),
];

pub struct Options {
    /// Wait for the receiver without end, as after logging in.
    pub wait: bool,
    /// Send a moving picture instead of a screen.
    pub pattern: bool,
}

/// The settings, with the receiver they name and the keys for it.
fn selected() -> Result<(Settings, Known, Pairing)> {
    let settings = Settings::load()?;
    let receiver = settings.receiver.clone().context("no receiver is set up, run `airsecond pair`")?;
    let pairing = Secrets::load()?.pairings.remove(&receiver.id);
    let pairing = pairing.with_context(|| format!("{} is not paired, run `airsecond pair`", receiver.name))?;
    Ok((settings, receiver, pairing))
}

/// Why pictures stopped without an error.
enum Outcome {
    Quit,
    /// The user ended the sharing on the desktop.
    Unshared,
    /// Something changed that needs a new session.
    Again,
}

struct Screen {
    display: Option<Box<dyn Display>>,
    before: HashSet<String>,
    name: Option<String>,
    capture: Option<Capture>,
}

/// The receiver as a loudspeaker.
#[derive(Default)]
struct Hearing {
    /// Dropped first, since it reads from the other.
    playing: Option<Playing>,
    speaker: Option<Speaker>,
}

impl Hearing {
    fn stop(&mut self) {
        self.playing = None;
        self.speaker = None;
    }

    /// Sends nothing until there is a new session. The receiver may use the same
    /// port for that, and would take what is left of the old one for its beginning.
    fn pause(&mut self) {
        self.playing = None;
    }

    /// Plays sound where the user wants it, and reports how that went.
    fn follow(&mut self, settings: &Settings, output: Option<&SoundOutput>, state: &mut State) -> Result<()> {
        // Without a screen, there is nothing else to use the receiver for.
        let wanted = match settings.sound {
            Sound::Computer if !settings.screen => Sound::Tv,
            wanted => wanted,
        };
        let delay = if settings.screen { settings.screen_latency() + SOUND_LAG } else { SOUND_HEARD };
        let plan = Plan { both: wanted == Sound::Both, delay, tell: !settings.screen };
        let result = self.play(wanted, plan, &state.receiver, output).context("no sound");
        state.sound = if result.is_ok() { wanted } else { Sound::Computer };
        state.problem = result.as_ref().err().map(Problem::from);
        result
    }

    /// Plays the computer's sound there.
    fn play(&mut self, sound: Sound, plan: Plan, name: &str, output: Option<&SoundOutput>) -> Result<()> {
        self.playing = None;
        if self.speaker.as_ref().is_some_and(|speaker| speaker.plan != plan || !speaker.alive()) {
            self.speaker = None;
        }
        if sound == Sound::Computer {
            self.speaker = None;
            return Ok(());
        }
        let Some(output) = output else {
            self.speaker = None;
            return Err(Silent(name.into()).into());
        };
        if self.speaker.is_none() {
            self.speaker = Some(Speaker::start(name, plan)?);
        }
        let speaker = self.speaker.as_ref().context("no loudspeaker")?;
        self.playing = Some(Playing::start(speaker, output.clone())?);
        Ok(())
    }

    /// Whether the sound server has restarted.
    fn broken(&self) -> bool {
        self.speaker.as_ref().is_some_and(|speaker| !speaker.alive())
    }
}

pub struct Supervisor {
    options: Options,
    desktop: Option<Desktop>,
    receiver: Known,
    pairing: Pairing,
    settings: Settings,
    screen: Option<Screen>,
    hearing: Hearing,
    state: State,
    stop: Arc<AtomicBool>,
    /// Failures of the desktop's picture in a row.
    failures: u32,
}

impl Supervisor {
    pub fn new(options: Options) -> Result<Self> {
        let (settings, receiver, pairing) = selected()?;
        let stop = Arc::new(AtomicBool::new(false));
        for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT, signal_hook::consts::SIGHUP] {
            signal_hook::flag::register(signal, stop.clone())?;
        }
        let state = State { receiver: receiver.name.clone(), ..State::default() };
        state.save();
        let hearing = Hearing::default();
        let screen = None;
        Ok(Self { options, desktop: None, receiver, pairing, settings, screen, hearing, state, stop, failures: 0 })
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn sleep(&self, time: Duration) {
        let end = Instant::now() + time;
        while !self.stopping() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn enter(&mut self, phase: Phase) {
        self.state.phase = phase;
        self.state.save();
    }

    /// Shows the screen until told to stop, or until there is no point.
    pub fn run(mut self) -> Result<()> {
        let result = self.serve();
        self.hearing.stop();
        self.screen = None;
        self.state.problem = result.as_ref().err().map(Problem::from);
        self.enter(Phase::Stopped);
        result
    }

    fn serve(&mut self) -> Result<()> {
        let mut lost: Option<Instant> = None;
        let mut ended: Option<Instant> = None;
        let mut pause = Duration::from_secs(1);
        while !self.stopping() {
            self.enter(Phase::Connecting);
            let before = self.state.missing;
            let mut showing = false;
            let result = self.show(&mut showing);
            self.hearing.pause();
            let error = match result {
                Ok(Outcome::Quit) => return Ok(()),
                Ok(Outcome::Unshared) => {
                    log::info!("the desktop ended the sharing");
                    return Ok(());
                }
                Ok(Outcome::Again) => {
                    (lost, pause) = (None, Duration::from_secs(1));
                    continue;
                }
                Err(error) => error,
            };
            log::warn!("{error:#}");
            log::debug!("{} pictures were skipped", self.state.missing - before);
            if self.stopping() {
                return Ok(());
            }
            if error.is::<NotPaired>() || error.is::<Declined>() || self.failures >= 3 {
                return Err(error);
            }
            self.state.problem = Some(Problem::from(&error));
            if showing {
                (lost, pause) = (None, Duration::from_secs(1));
            }
            if error.is::<Ended>() {
                // Once may be a fault. Coming back again and again would keep
                // the user from doing anything else with the receiver.
                if ended.is_some_and(|last| last.elapsed() < DELIBERATE) {
                    self.screen = None;
                    if !self.options.wait {
                        return Err(error);
                    }
                    self.rest();
                    ended = None;
                    continue;
                }
                ended = Some(Instant::now());
            }
            let since = *lost.get_or_insert_with(Instant::now);
            if since.elapsed() > SILENCE {
                self.hearing.stop();
            }
            if since.elapsed() > GRACE && self.screen.take().is_some() {
                log::info!("the screen goes away until the receiver is back");
            }
            if since.elapsed() > GIVE_UP && !self.options.wait {
                return Err(error);
            }
            self.enter(Phase::Connecting);
            self.sleep(pause);
            pause = (pause * 2).min(Duration::from_secs(if since.elapsed() > GRACE { 20 } else { 5 }));
        }
        Ok(())
    }

    /// Waits until the receiver was off and is on again.
    fn rest(&self) {
        log::info!("waiting for {} to be turned off and on again", self.receiver.name);
        let reachable = || TcpStream::connect_timeout(&self.receiver.address, Duration::from_secs(3)).is_ok();
        while !self.stopping() && reachable() {
            self.sleep(Duration::from_secs(10));
        }
    }

    fn connect(&mut self) -> Result<Connection> {
        let id = self.receiver.id.clone();
        let first = match Connection::open(self.receiver.address, &id, &self.pairing) {
            Ok(connection) => return Ok(connection),
            Err(error) => error,
        };
        let found = discovery::search(|receiver| receiver.id == id).unwrap_or_default();
        match found.into_iter().find(|receiver| receiver.id == id) {
            Some(receiver) if receiver.address != self.receiver.address => {
                log::info!("{} moved to {}", receiver.name, receiver.address);
                let connection = Connection::open(receiver.address, &id, &self.pairing)?;
                self.receiver.address = receiver.address;
                self.settings = Settings::update(|settings| {
                    if let Some(known) = settings.receiver.as_mut().filter(|known| known.id == id) {
                        known.address = receiver.address;
                    }
                })?;
                Ok(connection)
            }
            _ => Err(first),
        }
    }

    fn size(&self, canvas: Size) -> Size {
        self.settings.resolution.filter(|size| size.fits(canvas)).unwrap_or(canvas)
    }

    /// The size to show, and an encoder for it.
    fn choose(&self, info: &Info) -> Result<(Size, Choice)> {
        let hevc = info.hevc();
        let size = self.size(info.canvas(hevc));
        let choice = capture::choose(size, FPS, hevc)?;
        // Receivers take smaller pictures in H.264.
        let limit = self.size(info.canvas(choice.codec == Codec::Hevc));
        if limit == size { Ok((size, choice)) } else { Ok((limit, capture::choose(limit, FPS, false)?)) }
    }

    /// One session, from connecting to its end.
    fn show(&mut self, showing: &mut bool) -> Result<Outcome> {
        (self.settings, self.receiver, self.pairing) = selected()?;
        self.state.receiver = self.receiver.name.clone();
        if self.screen.as_ref().and_then(|screen| screen.display.as_ref()).is_some_and(|display| display.closed()) {
            return Ok(Outcome::Unshared);
        }
        if !self.settings.screen {
            return self.listen(showing);
        }
        let connection = self.connect()?;
        // Trying encoders takes a moment, which receivers would not wait for later.
        self.choose(&connection.info)?;
        let connection = if self.screen.is_none() {
            // The desktop may ask the user, for longer than receivers wait.
            drop(connection);
            self.create()?;
            self.enter(Phase::Connecting);
            self.connect()?
        } else {
            connection
        };
        if self.stopping() {
            return Ok(Outcome::Quit);
        }
        if replaced(&self.receiver, &Settings::load()?) {
            return Ok(Outcome::Again);
        }
        let latency = self.settings.screen_latency();
        let reserved = connection.reserve(latency)?;
        // Some receivers only know their display once they are reserved.
        let (size, choice) = self.choose(&reserved.info)?;
        let limit = self.limit(size);
        let canvas = reserved.info.canvas(choice.codec == Codec::Hevc);
        if let Err(error) = self.capture(size, limit, choice, canvas) {
            self.failures += 1;
            if self.failures > 1 {
                // The screen itself may be what is broken.
                self.screen = None;
            }
            return Err(error);
        }
        let mut stream = reserved.stream(choice.codec)?;
        log::info!(
            "showing {size} at up to {} Mbit/s with {}, requested latency {} ms",
            limit / 1_000_000,
            choice.name(),
            latency.as_millis()
        );
        self.state.resolution = Some(size);
        self.state.encoder = choice.name().into();
        self.state.missing = 0;
        self.state.bitrate = limit;
        // The picture goes on without sound.
        if let Err(error) = self.hear(stream.sound.as_ref()) {
            log::warn!("{error:#}");
        }
        self.feed(&mut stream, size, limit, showing)
    }

    fn hear(&mut self, output: Option<&SoundOutput>) -> Result<()> {
        self.hearing.follow(&self.settings, output, &mut self.state)
    }

    /// One session with sound only.
    fn listen(&mut self, showing: &mut bool) -> Result<Outcome> {
        self.screen = None;
        let connection = self.connect()?;
        if !connection.info.plays_sound() {
            return Err(Silent(self.receiver.name.clone()).into());
        }
        let listening = connection.listen(SOUND_LATENCY)?;
        self.hear(Some(&listening.sound))?;
        log::info!("playing sound");
        self.state.resolution = None;
        self.state.worked = true;
        self.enter(Phase::Showing);
        let follower = Follower::start(None, None, Size::new(0, 0))?;
        let opened = Instant::now();
        while !self.stopping() {
            if let Ok(Change::Settings) = follower.changes.recv_timeout(Duration::from_millis(200)) {
                let new = Settings::load()?;
                let changed = new.sound != self.settings.sound;
                self.settings = new;
                if self.settings.screen || replaced(&self.receiver, &self.settings) {
                    return Ok(Outcome::Again);
                }
                if changed {
                    self.hear(Some(&listening.sound))?;
                    self.state.save();
                }
            }
            if listening.lost() {
                return Err(Ended.into());
            }
            if self.hearing.broken() {
                bail!("the sound server has restarted");
            }
            *showing |= opened.elapsed() > REPORT;
        }
        Ok(Outcome::Quit)
    }

    fn limit(&self, size: Size) -> u32 {
        self.settings.bitrate.map_or_else(|| capture::bitrate(size), |megabits| megabits * 1_000_000)
    }

    fn create(&mut self) -> Result<()> {
        let mut screen = Screen { display: None, before: HashSet::new(), name: None, capture: None };
        if self.desktop.is_none() && !self.options.pattern {
            self.desktop = Some(Desktop::detect()?);
        }
        if let Some(desktop) = &self.desktop {
            if let Some(layout) = &desktop.layout {
                screen.before = layout.outputs()?.into_iter().map(|output| output.name).collect();
            }
            self.state.phase = Phase::Asking;
            self.state.save();
            let old = Secrets::load()?.portal;
            let mut token = old.clone();
            screen.display = Some(desktop.create(&mut token, &self.stop)?);
            if token != old {
                Secrets::update(|secrets| secrets.portal = token)?;
            }
        }
        self.screen = Some(screen);
        Ok(())
    }

    /// Reads the screen at the given size, and puts it where the user had it.
    fn capture(&mut self, size: Size, bits: u32, choice: Choice, canvas: Size) -> Result<()> {
        let screen = self.screen.as_mut().context("no screen")?;
        if screen.capture.as_ref().is_some_and(|capture| capture.size == size && capture.choice.name() == choice.name())
        {
            return Ok(());
        }
        // The old reader has to be gone, or the screen keeps its size.
        screen.capture = None;
        let ready = match &mut screen.display {
            Some(display) => display.prepare(size)?,
            None => false,
        };
        if ready {
            // Changes would interrupt the reader here.
            self.arrange_or_warn(size, canvas);
        }
        let screen = self.screen.as_mut().context("no screen")?;
        let source = match &mut screen.display {
            Some(display) => display.open()?,
            None => Source::Pattern,
        };
        screen.capture = Some(Capture::start(source, size, FPS, bits, choice)?);
        if !ready {
            self.arrange_or_warn(size, canvas);
        }
        Ok(())
    }

    fn arrange_or_warn(&mut self, size: Size, canvas: Size) {
        if let Err(error) = self.arrange(size, canvas) {
            log::warn!("the screen was not arranged: {error:#}");
        }
    }

    fn arrange(&mut self, size: Size, canvas: Size) -> Result<()> {
        let (Some(screen), Some(desktop)) = (&mut self.screen, &self.desktop) else { return Ok(()) };
        let Some(layout) = &desktop.layout else { return Ok(()) };
        let end = Instant::now() + Duration::from_secs(4);
        let (name, others) = loop {
            let outputs = layout.outputs()?;
            let ours = outputs.iter().find(|output| match &screen.name {
                Some(name) => output.name == *name,
                None => !screen.before.contains(&output.name),
            });
            if let Some(ours) = ours.filter(|ours| ours.size == size || Instant::now() > end) {
                let name = ours.name.clone();
                break (name.clone(), split(outputs, &name).1);
            }
            if Instant::now() > end {
                bail!("the desktop does not list it");
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        log::info!("the screen is {name}");
        screen.name = Some(name.clone());
        let sizes: Vec<_> = SIZES.into_iter().filter(|size| size.fits(canvas)).collect();
        if let Err(error) = layout.offer(&name, &sizes) {
            log::warn!("the settings will not offer all resolutions: {error:#}");
        }
        let scale = layout.nearest_scale(&name, size, self.settings.scale(size));
        let place = self.settings.place.as_ref();
        let (ours, theirs) = place::arrange(layout.logical(size, scale), &others, place);
        let mut positions = vec![(name.clone(), ours)];
        positions.extend(others.into_iter().map(|(name, _)| name).zip(theirs));
        layout.apply(&name, &Arrangement { size, scale, positions })
    }

    /// Sends pictures until something ends it.
    fn feed(&mut self, stream: &mut Stream, size: Size, limit: u32, showing: &mut bool) -> Result<Outcome> {
        let layout = self.desktop.as_ref().and_then(|desktop| desktop.layout.clone());
        let screen = self.screen.as_mut().context("no screen")?;
        let capture = screen.capture.as_mut().context("no picture")?;
        let follower = Follower::start(layout, screen.name.clone(), size)?;
        capture.set_bitrate(limit);
        capture.restart();
        let mut governor = Governor::new(limit, Instant::now());
        let mut report = Report::new();
        let opened = Instant::now();
        let mut progress = opened;
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return Ok(Outcome::Quit);
            }
            if screen.display.as_ref().is_some_and(|display| display.closed()) {
                return Ok(Outcome::Unshared);
            }
            if progress.elapsed() > STUCK {
                screen.capture = None;
                self.failures += 1;
                bail!("the encoder has stopped");
            }
            match follower.changes.try_recv() {
                Ok(Change::Resolution(new)) => {
                    log::info!("the desktop changed the resolution to {new}");
                    self.settings.take_resolution(new)?;
                    return Ok(Outcome::Again);
                }
                Ok(Change::Settings) => {
                    let new = Settings::load()?;
                    let changed = replaced(&self.receiver, &new)
                        || new.resolution != self.settings.resolution
                        || new.screen != self.settings.screen
                        || new.low_latency != self.settings.low_latency;
                    let sound = new.sound != self.settings.sound;
                    let bitrate = new.bitrate != self.settings.bitrate;
                    self.settings = new;
                    if changed {
                        return Ok(Outcome::Again);
                    }
                    if sound {
                        let output = stream.sound.as_ref();
                        if let Err(error) = self.hearing.follow(&self.settings, output, &mut self.state) {
                            log::warn!("{error:#}");
                        }
                        self.state.save();
                    }
                    if bitrate {
                        let limit = self.settings.bitrate.map_or_else(|| capture::bitrate(size), |n| n * 1_000_000);
                        log::info!("the bitrate is up to {} Mbit/s", limit / 1_000_000);
                        capture.set_bitrate(limit);
                        governor = Governor::new(limit, Instant::now());
                        self.state.bitrate = limit;
                        self.state.save();
                    }
                }
                Err(_) => {}
            }
            let picture = match capture.next() {
                Ok(Some(picture)) => picture,
                Ok(None) => continue,
                Err(error) => {
                    // A change of resolution ends the picture too, and the
                    // follower says which one it is.
                    screen.capture = None;
                    if let Ok(Change::Resolution(new)) = follower.changes.recv_timeout(Duration::from_secs(4)) {
                        log::info!("the desktop changed the resolution to {new}");
                        self.settings.take_resolution(new)?;
                        return Ok(Outcome::Again);
                    }
                    if screen.display.as_ref().is_some_and(|display| display.closed()) {
                        return Ok(Outcome::Unshared);
                    }
                    self.failures += 1;
                    return Err(error);
                }
            };
            let started = Instant::now();
            let Some(bytes) = stream.send(&picture, picture.age)? else { continue };
            let sending = started.elapsed();
            progress = Instant::now();
            if self.state.phase != Phase::Showing {
                self.state.phase = Phase::Showing;
                self.state.worked = true;
                self.state.save();
            }
            report.count(&picture, bytes, sending);
            if opened.elapsed() > OPENING {
                self.state.missing += u64::from(picture.missing);
            }
            if let Some(bits) = governor.count(picture.missing, sending, Instant::now()) {
                log::info!(
                    "{} the bitrate to {} Mbit/s",
                    if bits < self.state.bitrate { "lowering" } else { "raising" },
                    bits / 1_000_000
                );
                capture.set_bitrate(bits);
                self.state.bitrate = bits;
            }
            if let Some(fps) = report.due() {
                self.failures = 0;
                *showing = true;
                self.state.fps = fps;
                self.state.save();
            }
        }
    }
}

/// Whether the user has chosen another receiver since.
fn replaced(receiver: &Known, settings: &Settings) -> bool {
    settings.receiver.as_ref().is_some_and(|known| known.id != receiver.id)
}

/// How evenly pictures leave.
struct Report {
    since: Instant,
    last: Instant,
    pictures: u32,
    missing: u32,
    bytes: usize,
    gap: Duration,
    age: Duration,
}

impl Report {
    fn new() -> Self {
        let now = Instant::now();
        Self { since: now, last: now, pictures: 0, missing: 0, bytes: 0, gap: Duration::ZERO, age: Duration::ZERO }
    }

    fn count(&mut self, picture: &capture::Encoded, bytes: usize, sending: Duration) {
        let now = Instant::now();
        self.gap = self.gap.max(now - self.last);
        self.last = now;
        self.age = self.age.max(picture.age + sending);
        self.pictures += 1;
        self.missing += picture.missing;
        self.bytes += bytes;
    }

    /// Pictures per second, when enough time has passed.
    fn due(&mut self) -> Option<f64> {
        let time = self.since.elapsed();
        if time < REPORT {
            return None;
        }
        let fps = f64::from(self.pictures) / time.as_secs_f64();
        log::info!(
            "{fps:.1} pictures per second, {} skipped, longest gap {} ms, oldest {} ms, {:.1} Mbit/s",
            self.missing,
            self.gap.as_millis(),
            self.age.as_millis(),
            self.bytes as f64 * 8e-6 / time.as_secs_f64()
        );
        *self = Self::new();
        Some((fps * 10.0).round() / 10.0)
    }
}
