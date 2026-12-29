//! The window and the tray icon. The connection is another process, so that it
//! goes on without them: this one looks at its state and changes its settings.

slint::include_modules!();

use crate::airplay::Size;
use crate::config::{self, Instance, Settings, Sound, State, Stored};
use crate::desktop::APP;
use crate::discovery::{self, Receiver};
use crate::launch;
use crate::setup::{self, Code, Step};
use crate::trouble::{self, Problem};
use crate::update::{self, Release};
use anyhow::{Context, Result};
use slint::{CloseRequestResponse, ComponentHandle, ModelRc, Timer, TimerMode, VecModel};
use std::cell::{Cell, OnceCell, RefCell};
use std::net::SocketAddr;
use std::time::{Duration, Instant, SystemTime};
use zbus::blocking::Connection as Bus;
use zbus::blocking::connection::Builder;
use zbus::fdo::{RequestNameFlags, RequestNameReply};

const LOOK: Duration = Duration::from_millis(500);
/// Typing a number takes a moment.
const TYPING: Duration = Duration::from_millis(900);
/// How long the program may take to begin. An AppImage is slow the first time.
const BEGINNING: Duration = Duration::from_secs(20);
/// The desktop often answers for the user, and then there is nothing to say.
const QUESTION: Duration = Duration::from_millis(1200);
/// At login, the tray may come up later than this program.
const TRAY: Duration = Duration::from_secs(40);
/// Not at once, since the network may only come up after the login.
const FIRST_LOOK: Duration = Duration::from_secs(20);
const NEXT_LOOK: Duration = Duration::from_secs(24 * 60 * 60);
const LATER_LOOK: Duration = Duration::from_secs(60 * 60);
const PATH: &str = "/io/github/tsarev_is/AirSecond";
const INTERFACE: &str = "org.freedesktop.Application";
/// In the order of the window's list, after the automatic one.
const SIZES: [Size; 4] = [Size::new(3840, 2160), Size::new(2560, 1440), Size::new(1920, 1080), Size::new(1280, 720)];
const LIMITS: std::ops::RangeInclusive<i32> = 2..=150;

thread_local! {
    static APP_HERE: OnceCell<App> = const { OnceCell::new() };
}

/// Runs something in the window's thread, from any thread.
fn later(action: impl FnOnce(&App) + Send + 'static) {
    let result = slint::invoke_from_event_loop(move || here(action));
    if let Err(error) = result {
        log::debug!("the window is gone: {error}");
    }
}

fn here(action: impl FnOnce(&App)) {
    APP_HERE.with(|app| {
        if let Some(app) = app.get() {
            action(app);
        }
    });
}

fn thread(work: impl FnOnce() + Send + 'static) {
    if let Err(error) = std::thread::Builder::new().name("work".into()).spawn(work) {
        log::error!("no thread: {error}");
    }
}

struct App {
    window: MainWindow,
    /// Only there once the desktop has a tray.
    tray: OnceCell<Tray>,
    timer: Timer,
    /// Waits for the rest of a number that is being typed.
    typing: Timer,
    connection: RefCell<Connection>,
    setup: RefCell<Setup>,
    /// The settings file that the window shows.
    shown: Cell<Option<SystemTime>>,
    /// A newer version of this program.
    release: RefCell<Option<Release>>,
    installing: Cell<bool>,
    /// The new version is in place, and waits for this process to end.
    replaced: Cell<bool>,
    /// The user wants this program to end, whatever else happens.
    leaving: Cell<bool>,
}

/// What this process knows about the other one.
#[derive(Default)]
struct Connection {
    /// Since the user asked for it, until it runs.
    beginning: Option<Instant>,
    /// It has been running, so that its end is news.
    seen: bool,
    ending: bool,
    asking: Option<Instant>,
}

/// Choosing a receiver and pairing with it.
#[derive(Default)]
struct Setup {
    active: bool,
    /// Tells answers from ones that nobody waits for any more.
    round: u64,
    found: Vec<Receiver>,
    code: Option<(Box<Code>, SocketAddr)>,
}

impl Connection {
    /// What the window shows for the state of the other process.
    fn phase(&mut self, running: bool, state: &State, now: Instant) -> Phase {
        use config::Phase as Worker;
        if self.ending {
            return Phase::Disconnecting;
        }
        if running {
            self.beginning = None;
            self.seen = true;
            if state.phase != Worker::Asking {
                self.asking = None;
            }
            return match state.phase {
                Worker::Showing => Phase::Connected,
                Worker::Asking if now - *self.asking.get_or_insert(now) >= QUESTION => Phase::Permission,
                _ if state.worked && state.problem.is_some() => Phase::Reconnecting,
                _ => Phase::Connecting,
            };
        }
        let begun = self.beginning.is_some_and(|begin| now - begin < BEGINNING);
        if begun && state.phase != Worker::Stopped {
            return Phase::Connecting;
        }
        // It ended without a reason if the user wanted that.
        let failed = (self.seen || self.beginning.is_some()) && (state.problem.is_some() || !self.seen);
        if failed { Phase::Failed } else { Phase::Idle }
    }
}

impl App {
    fn new() -> Result<Self> {
        let window = MainWindow::new()?;
        // Desktops find the name and the icon by it.
        slint::set_xdg_app_id(APP)?;
        window.on_search(|| here(App::search));
        window.on_select_tv(|id| here(|app| app.select(&id)));
        window.on_pair(|code| here(|app| app.pair(code.into())));
        window.on_back(|| here(App::back));
        window.on_connect(|| here(App::connect));
        window.on_disconnect(|| here(App::disconnect));
        window.on_apply_settings(|| here(App::apply));
        window.on_update(|| here(App::update));
        window.set_updatable(update::possible());
        window.on_apply_limit(|| here(App::apply_soon));
        // This is told while a picture of the window is drawn, whose size has to stay.
        window.on_fit(|| Timer::single_shot(Duration::ZERO, || here(App::fit)));
        window.window().on_close_requested(|| {
            here(App::close);
            CloseRequestResponse::HideWindow
        });
        Ok(Self {
            window,
            tray: OnceCell::new(),
            timer: Timer::default(),
            typing: Timer::default(),
            connection: RefCell::default(),
            setup: RefCell::default(),
            shown: Cell::default(),
            release: RefCell::default(),
            installing: Cell::default(),
            replaced: Cell::default(),
            leaving: Cell::default(),
        })
    }

    /// Shows the window, and brings it to the front if it is open already.
    fn show(&self) {
        let window = self.window.window();
        // Wayland has no other way to do that without the user's click.
        if window.is_visible() && !window.is_minimized() {
            let _ = self.window.hide();
        }
        // Wayland can keep the first size it sees. Measure the actual controls
        // before showing the window, while the search screen is still hidden.
        self.look();
        if let Err(error) = self.window.show() {
            log::error!("no window: {error}");
        }
    }

    fn close(&self) {
        self.finish_typing();
        if self.tray.get().is_none() {
            let _ = slint::quit_event_loop();
        }
    }

    fn fit(&self) {
        self.window.window().set_size(slint::LogicalSize::new(404.0, self.window.get_fitting()));
    }

    /// Without a tray, a window that is closed would be out of reach.
    fn add_tray(&self) -> Result<()> {
        let tray = Tray::new()?;
        tray.on_open_window(|| here(App::show));
        tray.on_connect(|| here(App::connect));
        tray.on_disconnect(|| here(App::disconnect));
        tray.on_update(|| {
            here(|app| {
                app.show();
                app.update();
            });
        });
        tray.on_quit(|| here(App::quit));
        let _ = self.tray.set(tray);
        self.shown.set(None);
        self.look();
        self.show_release();
        Ok(())
    }

    fn quit(&self) {
        self.leaving.set(true);
        let _ = self.window.hide();
        if let Some(tray) = self.tray.get() {
            let _ = tray.hide();
        }
        self.finish_typing();
        thread(|| {
            if let Err(error) = launch::stop() {
                log::warn!("{error:#}");
            }
            let _ = slint::quit_event_loop();
        });
    }

    /// Shows what has changed since the last time.
    fn look(&self) {
        self.show_settings();
        let running = Instance::running().is_some();
        let state = State::load().unwrap_or_default();
        let phase = self.connection.borrow_mut().phase(running, &state, Instant::now());
        let active = !matches!(phase, Phase::Idle | Phase::Failed);
        if let Some(tray) = self.tray.get() {
            tray.set_active(active);
        }
        if self.setup.borrow().active && !active {
            return;
        }
        self.setup.borrow_mut().active = false;
        let size = state.resolution.unwrap_or(Size::new(0, 0));
        self.window.set_pixels_x(size.width as i32);
        self.window.set_pixels_y(size.height as i32);
        self.window.set_fps(state.fps.round() as i32);
        self.explain(state.problem.as_ref().filter(|_| !matches!(phase, Phase::Idle | Phase::Disconnecting)));
        self.enter(phase);
    }

    fn enter(&self, phase: Phase) {
        if self.window.get_phase() != phase {
            self.window.set_phase(phase);
        }
    }

    fn explain(&self, problem: Option<&Problem>) {
        let cause = match problem.map(|problem| problem.cause) {
            None => Cause::None,
            Some(trouble::Cause::Unreachable) => Cause::Unreachable,
            Some(trouble::Cause::WrongCode) => Cause::Code,
            Some(trouble::Cause::NotPaired) => Cause::Unpaired,
            Some(trouble::Cause::Declined) => Cause::Declined,
            Some(trouble::Cause::Ended) => Cause::Ended,
            Some(trouble::Cause::Silent) => Cause::Sound,
            Some(trouble::Cause::Other) => Cause::Other,
        };
        self.window.set_cause(cause);
        self.window.set_detail(problem.map(|problem| sentence(&problem.text)).unwrap_or_default().into());
    }

    fn show_settings(&self) {
        let changed = Settings::changed();
        if self.typing.running() || self.shown.get().is_some() && self.shown.get() == changed {
            return;
        }
        let settings = match Settings::load() {
            Ok(settings) => settings,
            Err(error) => return self.explain(Some(&(&error).into())),
        };
        self.shown.set(changed);
        let name = settings.receiver.as_ref().map(|receiver| receiver.name.clone()).unwrap_or_default();
        self.window.set_can_return(settings.receiver.is_some());
        if let Some(tray) = self.tray.get() {
            tray.set_ready(settings.receiver.is_some());
            tray.set_tv(name.clone().into());
        }
        if !self.setup.borrow().active {
            self.window.set_tv(name.into());
        }
        self.window.set_output(match (settings.screen, settings.sound) {
            (true, Sound::Computer) => Output::ScreenComputer,
            (true, Sound::Tv) => Output::ScreenTv,
            (true, Sound::Both) => Output::ScreenBoth,
            (false, Sound::Both) => Output::AudioBoth,
            (false, _) => Output::AudioTv,
        });
        let usual = settings.resolution.map(|size| SIZES.iter().position(|usual| *usual == size));
        let other = settings.resolution.filter(|_| usual == Some(None));
        self.window.set_other_resolution(other.map(|size| size.to_string()).unwrap_or_default().into());
        self.window.set_resolution(match usual {
            None => 0,
            Some(position) => position.unwrap_or(SIZES.len()) as i32 + 1,
        });
        self.window.set_limit(settings.bitrate.unwrap_or_default() as i32);
        self.window.set_low_latency(settings.low_latency);
        self.window.set_at_login(launch::starts_at_login());
        self.window.set_updates(settings.updates);
    }

    /// Saves what the user has chosen. The running program notices by itself.
    fn apply(&self) {
        self.typing.stop();
        let (screen, sound) = match self.window.get_output() {
            Output::ScreenComputer => (true, Sound::Computer),
            Output::ScreenTv => (true, Sound::Tv),
            Output::ScreenBoth => (true, Sound::Both),
            Output::AudioTv => (false, Sound::Tv),
            Output::AudioBoth => (false, Sound::Both),
        };
        let resolution = self.window.get_resolution() as usize;
        let limit = Some(self.window.get_limit()).filter(|limit| *limit > 0);
        let limit = limit.map(|limit| limit.clamp(*LIMITS.start(), *LIMITS.end()));
        self.window.set_limit(limit.unwrap_or_default());
        let updates = self.window.get_updates();
        let saved = Settings::update(|settings| {
            settings.updates = updates;
            (settings.screen, settings.sound) = (screen, sound);
            settings.bitrate = limit.map(|limit| limit as u32);
            settings.low_latency = self.window.get_low_latency();
            match resolution.checked_sub(1).map(|index| SIZES.get(index)) {
                None => settings.resolution = None,
                Some(Some(size)) => settings.resolution = Some(*size),
                // The unusual one, which is there already.
                Some(None) => {}
            }
        });
        let login = self.window.get_at_login();
        let saved =
            saved.and_then(|_| if login == launch::starts_at_login() { Ok(()) } else { launch::at_login(login) });
        if let Err(error) = saved {
            self.explain(Some(&(&error).into()));
        }
    }

    fn apply_soon(&self) {
        self.typing.start(TimerMode::SingleShot, TYPING, || here(App::apply));
    }

    fn finish_typing(&self) {
        if self.typing.running() {
            self.apply();
        }
    }

    fn connect(&self) {
        self.finish_typing();
        if !setup::ready().unwrap_or(false) {
            self.show();
            return self.search();
        }
        *self.connection.borrow_mut() = Connection { beginning: Some(Instant::now()), ..Connection::default() };
        // The last one may have left the reason for its end.
        State::default().save();
        self.look();
        thread(|| {
            if let Err(error) = launch::background(false) {
                State { phase: config::Phase::Stopped, problem: Some((&error).into()), ..State::default() }.save();
                later(App::look);
            }
        });
    }

    fn disconnect(&self) {
        let begun = {
            let mut connection = self.connection.borrow_mut();
            let begun = connection.beginning.is_some();
            *connection = Connection { ending: true, ..Connection::default() };
            begun
        };
        self.look();
        thread(move || {
            let end = Instant::now() + if begun { BEGINNING / 4 } else { Duration::ZERO };
            let result = loop {
                match launch::stop() {
                    // It may be on its way still.
                    Ok(false) if Instant::now() < end => std::thread::sleep(Duration::from_millis(100)),
                    result => break result,
                }
            };
            if let Err(error) = result {
                log::warn!("{error:#}");
            }
            later(|app| {
                app.connection.borrow_mut().ending = false;
                app.look();
            });
        });
    }

    fn show_release(&self) {
        let version = self.release.borrow().as_ref().map(|release| release.version.to_string()).unwrap_or_default();
        if let Some(tray) = self.tray.get() {
            tray.set_version(version.as_str().into());
        }
        self.window.set_version(version.into());
    }

    /// Gets the new version and starts it. A connection is another process, and goes on with the old one until it ends.
    fn update(&self) {
        let Some(release) = self.release.borrow().clone() else { return };
        if self.installing.replace(true) {
            return;
        }
        self.finish_typing();
        self.window.set_update_problem("".into());
        self.window.set_update_percent(0);
        thread(move || {
            let result = update::install(&release, |percent| {
                later(move |app| app.window.set_update_percent(percent.into()));
            });
            later(move |app| match result {
                Ok(()) if app.leaving.get() => {}
                Ok(()) => {
                    app.replaced.set(true);
                    let _ = slint::quit_event_loop();
                }
                Err(error) => {
                    log::warn!("no update: {error:#}");
                    app.installing.set(false);
                    app.window.set_update_percent(-1);
                    app.window.set_update_problem(sentence(&format!("{error:#}")).into());
                }
            });
        });
    }

    /// Begins another round of choosing, which makes answers to the last one void.
    fn turn(&self, phase: Phase, problem: Option<&Problem>) -> u64 {
        self.explain(problem);
        self.enter(phase);
        let mut setup = self.setup.borrow_mut();
        setup.active = true;
        setup.code = None;
        setup.round += 1;
        setup.round
    }

    fn during(&self, round: u64) -> bool {
        let setup = self.setup.borrow();
        setup.active && setup.round == round
    }

    fn search(&self) {
        let round = self.turn(Phase::Searching, None);
        self.setup.borrow_mut().found.clear();
        self.list();
        thread(move || {
            let result = discovery::all(|receiver| later(move |app| app.add(round, receiver)));
            later(move |app| {
                if app.during(round) {
                    app.explain(result.err().map(|error| Problem::from(&error)).as_ref());
                    app.enter(Phase::Choose);
                }
            });
        });
    }

    fn add(&self, round: u64, receiver: Receiver) {
        if self.during(round) {
            {
                let found = &mut self.setup.borrow_mut().found;
                if found.iter().any(|known| known.id == receiver.id) {
                    return;
                }
                found.push(receiver);
            }
            self.list();
        }
    }

    fn list(&self) {
        let found: Vec<_> = self.setup.borrow().found.iter().map(row).collect();
        self.window.set_tvs(ModelRc::new(VecModel::from(found)));
    }

    fn select(&self, id: &str) {
        let receiver = self.setup.borrow().found.iter().find(|receiver| receiver.id == id).cloned();
        let Some(receiver) = receiver else { return };
        self.window.set_tv(receiver.name.into());
        let round = self.turn(Phase::Waiting, None);
        thread(move || introduce(receiver.address, round, None));
    }

    fn pair(&self, answer: String) {
        let Some((code, address)) = self.setup.borrow_mut().code.take() else { return };
        let round = self.turn(Phase::Pairing, None);
        thread(move || match code.finish(&answer) {
            Ok(_) => later(move |app| app.paired(round)),
            Err(error) => {
                let problem = Problem::from(&error);
                if problem.cause == trouble::Cause::WrongCode {
                    introduce(address, round, Some(problem));
                } else {
                    later(move |app| app.refused(round, &problem));
                }
            }
        });
    }

    fn paired(&self, round: u64) {
        if self.during(round) {
            self.setup.borrow_mut().active = false;
            *self.connection.borrow_mut() = Connection::default();
            self.shown.set(None);
            self.look();
        }
    }

    fn refused(&self, round: u64, problem: &Problem) {
        if self.during(round) {
            self.turn(Phase::Choose, Some(problem));
        }
    }

    fn back(&self) {
        if matches!(self.window.get_phase(), Phase::Waiting | Phase::Code | Phase::Pairing) {
            self.turn(Phase::Choose, None);
        } else {
            self.setup.borrow_mut().active = false;
            self.shown.set(None);
            self.look();
        }
    }
}

/// Looks for a new version every day, or some time later when the network is gone.
fn watch_releases() {
    let mut next = Instant::now() + FIRST_LOOK;
    loop {
        std::thread::sleep(FIRST_LOOK);
        if Instant::now() < next || !Settings::load().is_ok_and(|settings| settings.updates) {
            continue;
        }
        next = Instant::now()
            + match update::look() {
                Ok(release) => {
                    later(|app| {
                        if !app.installing.get() {
                            app.release.replace(release);
                            app.show_release();
                        }
                    });
                    NEXT_LOOK
                }
                Err(error) => {
                    log::info!("{error:#}");
                    LATER_LOOK
                }
            };
    }
}

/// Makes the receiver show a code, after a wrong one again.
fn introduce(address: SocketAddr, round: u64, problem: Option<Problem>) {
    match setup::begin(address) {
        Ok(Step::Done(_)) => later(move |app| app.paired(round)),
        Ok(Step::Code(code)) => later(move |app| {
            if app.during(round) {
                app.setup.borrow_mut().code = Some((code, address));
                app.explain(problem.as_ref());
                app.enter(Phase::Code);
            }
        }),
        Err(error) => {
            let problem = Problem::from(&error);
            later(move |app| app.refused(round, &problem));
        }
    }
}

fn row(receiver: &Receiver) -> Television {
    Television { id: receiver.id.clone().into(), name: receiver.name.clone().into() }
}

/// Error messages begin in lower case and have no full stop.
fn sentence(text: &str) -> String {
    let mut letters = text.chars();
    let Some(first) = letters.next() else { return String::new() };
    let end = if text.ends_with(['.', '!', '?']) { "" } else { "." };
    format!("{}{}{end}", first.to_uppercase(), letters.as_str())
}

/// Lets a second start show the window of the first.
struct Door;

#[zbus::interface(name = "org.freedesktop.Application")]
impl Door {
    fn activate(&self, _platform: std::collections::HashMap<String, zbus::zvariant::OwnedValue>) {
        later(App::show);
    }
}

/// The bus with our name on it, or nothing if another window has that.
fn alone(visible: bool) -> zbus::Result<Option<Bus>> {
    let bus = Builder::session()?.method_timeout(Duration::from_secs(5)).serve_at(PATH, Door)?.build()?;
    let name = zbus::names::WellKnownName::from_static_str(APP)?;
    match bus.request_name_with_flags(name, RequestNameFlags::DoNotQueue.into()) {
        Ok(RequestNameReply::PrimaryOwner) => return Ok(Some(bus)),
        Ok(_) | Err(zbus::Error::NameTaken) => {}
        Err(error) => return Err(error),
    }
    if visible {
        let nothing = std::collections::HashMap::<&str, zbus::zvariant::Value>::new();
        bus.call_method(Some(APP), PATH, Some(INTERFACE), "Activate", &(nothing,))?;
    }
    Ok(None)
}

/// Whether something would show a tray icon.
fn has_tray(bus: &Bus) -> bool {
    let watcher = "org.kde.StatusNotifierWatcher";
    let proxy = zbus::blocking::Proxy::new(bus, watcher, "/StatusNotifierWatcher", watcher);
    proxy.and_then(|proxy| proxy.get_property::<bool>("IsStatusNotifierHostRegistered")).unwrap_or(false)
}

/// Opens the way to the desktop, without anything to see.
pub fn trial() -> Result<()> {
    let window = MainWindow::new().context("open a window")?;
    window.window().scale_factor();
    Ok(())
}

/// Runs the window and the tray icon, or only the icon.
pub fn run(visible: bool, connect: bool) -> Result<()> {
    launch::register()?;
    let bus = match alone(visible) {
        Ok(Some(bus)) => Some(bus),
        Ok(None) => return Ok(()),
        Err(error) => {
            log::warn!("no session bus: {error}");
            None
        }
    };
    if connect && setup::ready()? && Instance::running().is_none() {
        launch::background(true)?;
    }
    let app = App::new().context("open a window")?;
    app.timer.start(TimerMode::Repeated, LOOK, || here(App::look));
    if visible {
        if Settings::load()?.receiver.is_none() {
            app.search();
        }
        app.show();
    }
    APP_HERE.with(|here| here.set(app).ok().context("a second window"))?;
    let watching = bus.clone();
    thread(move || {
        let end = Instant::now() + TRAY;
        while let Some(bus) = &watching {
            if has_tray(bus) {
                return later(|app| {
                    if let Err(error) = app.add_tray() {
                        log::warn!("no tray icon: {error:#}");
                    }
                });
            }
            if Instant::now() > end {
                break;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
        if !visible {
            log::warn!("this desktop has no tray");
            let _ = slint::quit_event_loop();
        }
    });
    if update::possible() {
        thread(watch_releases);
    }
    let result = slint::run_event_loop_until_quit().context("run the window");
    if let Some(bus) = bus {
        // The next one would take this process for one that stays.
        let _ = bus.release_name(APP);
    }
    let replaced = APP_HERE.with(|app| {
        app.get().filter(|app| app.replaced.get() && !app.leaving.get()).map(|app| app.window.window().is_visible())
    });
    match replaced {
        Some(visible) => result.and_then(|()| launch::again(visible)),
        None => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Phase as Worker;

    #[test]
    fn moving_between_scales_repaints_both_buffers() {
        use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType, Rgb565Pixel};
        use slint::platform::{self, Platform, WindowAdapter, WindowEvent};
        use std::rc::Rc;

        struct Desktop(Rc<MinimalSoftwareWindow>);
        impl Platform for Desktop {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
                Ok(self.0.clone())
            }
        }

        let window = MinimalSoftwareWindow::new(RepaintBufferType::SwappedBuffers);
        platform::set_platform(Box::new(Desktop(window.clone()))).unwrap();
        let ui = MainWindow::new().unwrap();
        ui.set_phase(Phase::Connected);
        ui.show().unwrap();
        for scale_factor in [1.0, 2.0, 1.25, 1.0] {
            window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
            window.set_size(slint::LogicalSize::new(404.0, 560.0));
            let size = window.size();
            let mut pixels = vec![Rgb565Pixel::default(); (size.width * size.height) as usize];
            // After a move the old rows no longer line up in either buffer.
            for _ in 0..2 {
                window.request_redraw();
                assert!(window.draw_if_needed(|renderer| {
                    let region = renderer.render(&mut pixels, size.width as usize);
                    let painted: u32 = region.iter().map(|(_, rect)| rect.width * rect.height).sum();
                    assert_eq!(painted, size.width * size.height, "scale {scale_factor}");
                }));
            }
        }
        ui.hide().unwrap();
    }

    fn state(phase: Worker, worked: bool, problem: bool) -> State {
        let problem = problem.then(|| Problem { cause: trouble::Cause::Other, text: "x".into() });
        State { phase, worked, problem, ..State::default() }
    }

    #[test]
    fn a_start_that_fails_is_told_from_one_that_takes_long() {
        let now = Instant::now();
        let mut connection = Connection { beginning: Some(now), ..Connection::default() };
        assert_eq!(connection.phase(false, &state(Worker::Starting, false, false), now), Phase::Connecting);
        assert_eq!(connection.phase(false, &state(Worker::Stopped, false, true), now), Phase::Failed);
        let late = now + BEGINNING;
        assert_eq!(connection.phase(false, &state(Worker::Starting, false, false), late), Phase::Failed);
    }

    #[test]
    fn an_end_is_a_failure_only_with_a_reason() {
        let now = Instant::now();
        let mut connection = Connection::default();
        // Whatever happened before this window was opened is old news.
        assert_eq!(connection.phase(false, &state(Worker::Stopped, true, true), now), Phase::Idle);
        assert_eq!(connection.phase(true, &state(Worker::Showing, true, false), now), Phase::Connected);
        assert_eq!(connection.phase(false, &state(Worker::Stopped, true, false), now), Phase::Idle);
        assert_eq!(connection.phase(false, &state(Worker::Stopped, true, true), now), Phase::Failed);
    }

    #[test]
    fn interruptions_and_questions_are_named() {
        let now = Instant::now();
        let mut connection = Connection::default();
        assert_eq!(connection.phase(true, &state(Worker::Connecting, false, true), now), Phase::Connecting);
        assert_eq!(connection.phase(true, &state(Worker::Connecting, true, true), now), Phase::Reconnecting);
        // A new resolution also needs a new session, but nothing is wrong.
        assert_eq!(connection.phase(true, &state(Worker::Connecting, true, false), now), Phase::Connecting);
        let asking = state(Worker::Asking, false, false);
        assert_eq!(connection.phase(true, &asking, now), Phase::Connecting);
        assert_eq!(connection.phase(true, &asking, now + QUESTION), Phase::Permission);
    }

    #[test]
    fn messages_become_sentences() {
        assert_eq!(sentence("no route"), "No route.");
        assert_eq!(sentence("Really?"), "Really?");
        assert_eq!(sentence(""), "");
    }
}
