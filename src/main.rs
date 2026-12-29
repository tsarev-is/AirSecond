//! Uses an AirPlay receiver, such as a television, as an extra screen.

mod airplay;
mod app;
mod capture;
mod config;
mod desktop;
mod discovery;
mod follow;
mod governor;
mod launch;
mod pace;
mod setup;
mod speaker;
mod supervisor;
mod trouble;
mod update;

use airplay::Size;
use anyhow::{Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use config::{Instance, Known, Phase, Secrets, Settings, Sound, State, Stored};
use discovery::Receiver;
use setup::Step;
use std::io::{BufRead, IsTerminal, Write};
use std::process::ExitCode;
use std::time::{Duration, Instant};
use supervisor::{Options, Supervisor};

/// Use a TV or another AirPlay receiver as an extra screen.
#[derive(Parser)]
#[command(version)]
struct Arguments {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Connect in the background, and set up a receiver first if there is none
    Start {
        /// Wait for the receiver for as long as it takes
        #[arg(long)]
        wait: bool,
    },
    /// Connect as soon as the receiver is on, with nothing but an icon in the tray
    Tray {
        /// Do not connect
        #[arg(long, hide = true)]
        idle: bool,
    },
    /// Load everything and tell the version. Older versions run this before they install a new one, so it has to stay.
    #[command(hide = true)]
    Trial,
    /// Disconnect and remove the screen
    Stop,
    /// Show what the program is doing
    Status,
    /// List the receivers in the network
    List,
    /// Choose a receiver and pair with it, by its name or address if given
    Pair { receiver: Option<String> },
    /// Set the resolution, such as 1920x1080, or `auto` for the receiver's own
    Resolution { value: String },
    /// Limit the bitrate to a number of Mbit/s, or `auto`
    Bitrate { value: String },
    /// Ask the TV to show pictures sooner on a steady connection
    LowLatency { state: Switch },
    /// Use the receiver as a screen, or only for sound
    Screen { state: Switch },
    /// Choose where sound is played
    Sound { place: Sound },
    /// Connect whenever you log in
    Autostart { state: Switch },
    /// Install the newest version, or turn the daily look for one on or off
    Update { state: Option<Switch> },
    /// Check what this computer can do
    Check,
    /// Connect in the foreground, with a log
    Run {
        #[arg(long)]
        wait: bool,
        /// Send a moving picture instead of a screen
        #[arg(long)]
        test_pattern: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Switch {
    On,
    Off,
}

fn main() -> ExitCode {
    let arguments = Arguments::parse();
    launch::inside();
    let level = if matches!(arguments.command, Some(Command::Run { .. })) { "info" } else { "warn" };
    let own = format!("{level},mdns_sd=off,zbus=warn,tracing=warn");
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(own)).init();
    match arguments.command.map_or_else(|| app::run(true, false), execute) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error:#}");
            if !std::io::stderr().is_terminal() {
                launch::notify(&format!("{error:#}"));
            }
            ExitCode::FAILURE
        }
    }
}

fn execute(command: Command) -> Result<()> {
    match command {
        Command::Start { wait } => start(wait),
        Command::Tray { idle } => app::run(false, !idle),
        Command::Trial => trial(),
        Command::Stop => stop(),
        Command::Status => status(),
        Command::List => list(),
        Command::Pair { receiver } => pair(receiver.as_deref()).map(drop),
        Command::Resolution { value } => {
            let resolution = if value == "auto" { None } else { Some(value.parse().map_err(anyhow::Error::msg)?) };
            Settings::update(|settings| settings.resolution = resolution)?;
            announce()
        }
        Command::Bitrate { value } => {
            let bitrate = match value.parse() {
                _ if value == "auto" => None,
                Ok(megabits @ 2..=150) => Some(megabits),
                _ => bail!("the bitrate is a number from 2 to 150, or auto"),
            };
            Settings::update(|settings| settings.bitrate = bitrate)?;
            announce()
        }
        Command::LowLatency { state } => {
            Settings::update(|settings| settings.low_latency = matches!(state, Switch::On))?;
            announce()
        }
        Command::Screen { state } => {
            Settings::update(|settings| settings.screen = matches!(state, Switch::On))?;
            announce()
        }
        Command::Sound { place } => {
            Settings::update(|settings| settings.sound = place)?;
            announce()
        }
        Command::Autostart { state } => {
            let on = matches!(state, Switch::On);
            launch::at_login(on)?;
            println!("{}", if on { "Connects whenever you log in." } else { "Connects only when started." });
            Ok(())
        }
        Command::Update { state: None } => update(),
        Command::Update { state: Some(state) } => {
            let on = matches!(state, Switch::On);
            Settings::update(|settings| settings.updates = on)?;
            println!("{}", if on { "Looks for new versions." } else { "Does not look for new versions by itself." });
            Ok(())
        }
        Command::Check => check(),
        Command::Run { wait, test_pattern } => {
            launch::register()?;
            let Some(_instance) = Instance::claim()? else { bail!("airsecond is running already") };
            let result = Supervisor::new(Options { wait, pattern: test_pattern }).and_then(Supervisor::run);
            if let Err(error) = &result {
                let problem = Some(error.into());
                State { phase: Phase::Stopped, problem, ..State::load().unwrap_or_default() }.save();
            }
            result
        }
    }
}

fn announce() -> Result<()> {
    let when = if Instance::running().is_some() { "in a few seconds" } else { "from the next start" };
    println!("Takes effect {when}.");
    Ok(())
}

fn start(wait: bool) -> Result<()> {
    if Instance::running().is_some() {
        return status();
    }
    if !setup::ready()? {
        if !std::io::stdin().is_terminal() {
            bail!("no receiver is set up yet, run `airsecond pair` in a terminal");
        }
        pair(None)?;
    }
    launch::background(wait)?;
    if wait { Ok(()) } else { follow_start() }
}

/// Tells how the start goes until the screen is there.
fn follow_start() -> Result<()> {
    let begin = Instant::now();
    let mut told = Phase::Starting;
    while begin.elapsed() < Duration::from_secs(240) {
        std::thread::sleep(Duration::from_millis(300));
        let running = Instance::running().is_some();
        let state = State::load().unwrap_or_default();
        if !running && begin.elapsed() > Duration::from_secs(3) {
            bail!("{}", state.problem.map_or("it stopped at once".into(), |problem| problem.text));
        }
        if !running || state.phase == told {
            continue;
        }
        told = state.phase;
        match told {
            Phase::Connecting => println!("Connecting to {}…", state.receiver),
            Phase::Asking => println!("Adding a screen. If the desktop asks for permission, allow it."),
            Phase::Showing => {
                print_state(&state);
                return Ok(());
            }
            Phase::Starting | Phase::Stopped => {}
        }
    }
    println!("Still trying in the background, see `airsecond status`.");
    Ok(())
}

fn stop() -> Result<()> {
    println!("{}", if launch::stop()? { "Stopped." } else { "Not running." });
    Ok(())
}

fn print_state(state: &State) {
    if let Some(size) = state.resolution {
        let megabits = state.bitrate / 1_000_000;
        println!("Showing {size} on {} with {}, up to {megabits} Mbit/s.", state.receiver, state.encoder);
    }
    match state.sound {
        Sound::Computer => {}
        Sound::Tv => println!("Playing sound on {}.", state.receiver),
        Sound::Both => println!("Playing sound on {} and on this computer.", state.receiver),
    }
}

fn status() -> Result<()> {
    if Instance::running().is_none() {
        println!("Not running.");
        return Ok(());
    }
    let state = State::load().unwrap_or_default();
    match state.phase {
        Phase::Showing => {
            print_state(&state);
            if state.fps > 0.0 && state.resolution.is_some() {
                println!("{} pictures per second, {} skipped in this session.", state.fps, state.missing);
            }
        }
        Phase::Asking => println!("Waiting for the desktop's permission to add a screen."),
        _ => println!("Connecting to {}.", state.receiver),
    }
    if let Some(problem) = state.problem {
        println!("Last problem: {problem}");
    }
    Ok(())
}

fn receivers() -> Result<Vec<Receiver>> {
    eprintln!("Searching the network…");
    discovery::all(|_| {})
}

fn list() -> Result<()> {
    let found = receivers()?;
    if found.is_empty() {
        println!("No receivers found. They have to be on, and in the same network.");
    }
    let secrets = Secrets::load()?;
    for Receiver { id, name, address } in found {
        println!("{name}\t{address}{}", if secrets.pairings.contains_key(&id) { "\tpaired" } else { "" });
    }
    Ok(())
}

fn ask(question: &str) -> Result<String> {
    print!("{question}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line)? == 0 {
        bail!("no answer");
    }
    Ok(line.trim().to_owned())
}

/// Never picks one by itself: neighbours' receivers may be in reach too.
fn choose() -> Result<Receiver> {
    let mut found = receivers()?;
    if found.is_empty() {
        bail!("no receivers found. They have to be on, and in the same network");
    }
    for (number, receiver) in found.iter().enumerate() {
        println!("{}. {} ({})", number + 1, receiver.name, receiver.address.ip());
    }
    let answer = ask("Which one is yours? Number: ")?;
    match answer.parse::<usize>() {
        Ok(number) if (1..=found.len()).contains(&number) => Ok(found.swap_remove(number - 1)),
        _ => bail!("there is no receiver {answer:?}"),
    }
}

fn find(text: &str) -> Result<std::net::SocketAddr> {
    if let Some(address) = discovery::address(text) {
        return Ok(address);
    }
    let same = |receiver: &Receiver| receiver.name.eq_ignore_ascii_case(text);
    let mut found = receivers()?.into_iter().filter(same);
    match (found.next(), found.next()) {
        (Some(receiver), None) => Ok(receiver.address),
        (Some(_), Some(_)) => bail!("several receivers are called {text:?}, use an address from `airsecond list`"),
        _ => bail!("no receiver is called {text:?}, see `airsecond list`"),
    }
}

fn pair(receiver: Option<&str>) -> Result<Known> {
    let address = match receiver {
        Some(text) => find(text)?,
        None => choose()?.address,
    };
    let known = match setup::begin(address)? {
        Step::Done(known) => known,
        Step::Code(code) => {
            println!("{} shows a code now.", code.name());
            let answer = ask("Code: ")?;
            code.finish(&answer)?
        }
    };
    println!("Paired with {}.", known.name);
    Ok(known)
}

fn update() -> Result<()> {
    if !update::possible() {
        bail!("only the AppImage can update itself, get the new version the way you got this one");
    }
    let Some(release) = update::look()? else {
        println!("{} is the newest version.", update::Version::own());
        return Ok(());
    };
    let terminal = std::io::stdout().is_terminal();
    update::install(&release, |percent| {
        if terminal {
            print!("\rGetting {}… {percent} %", release.version);
            let _ = std::io::stdout().flush();
        }
    })?;
    println!("{}Installed {}. It takes effect at the next start.", if terminal { "\r" } else { "" }, release.version);
    Ok(())
}

fn trial() -> Result<()> {
    let elements = ["pipewiresrc", "imagefreeze", "videoconvertscale", "capsfilter", "x264enc", "h264parse", "appsink"];
    for name in elements {
        if !capture::has_element(name) {
            bail!("{name} cannot be loaded");
        }
    }
    if ["WAYLAND_DISPLAY", "DISPLAY"].iter().any(|name| std::env::var_os(name).is_some_and(|name| !name.is_empty())) {
        app::trial()?;
    }
    println!("airsecond {}", update::Version::own());
    Ok(())
}

fn check() -> Result<()> {
    match desktop::Desktop::detect() {
        Ok(desktop) => {
            println!("Desktop: {}", desktop.name());
            let settings = if desktop.offers_sizes() { "the desktop's settings or " } else { "" };
            println!("Resolution: with {settings}`airsecond resolution`");
        }
        Err(error) => println!("Desktop: {error:#}"),
    }
    let present = |name| if capture::has_element(name) { "present" } else { "MISSING" };
    println!("Reading the screen (GStreamer pipewiresrc): {}", present("pipewiresrc"));
    println!("Encoders: {}", capture::installed()?.join(", "));
    for size in [Size::new(3840, 2160), Size::new(1920, 1080)] {
        match capture::choose(size, 60, true) {
            Ok(choice) => println!("Fastest at {size}: {}, {} pictures per second", choice.name(), choice.speed),
            Err(error) => println!("At {size}: {error:#}"),
        }
    }
    Ok(())
}
