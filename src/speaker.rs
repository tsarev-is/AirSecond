//! A loudspeaker in the desktop's sound settings that stands for the receiver.
//!
//! Programs play on it like on any other. It is the default one while the
//! receiver is in use, and the previous default comes back afterwards.

use crate::airplay::{Chunk, RATE, SAMPLES, SoundOutput};
use anyhow::{Context, Result, bail};
use pipewire as pw;
use pw::spa;
use spa::param::ParamType;
use spa::param::audio::{AudioFormat, AudioInfoRaw};
use spa::pod::{Object, Pod, Property, Value, serialize::PodSerializer};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, channel, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

const NODE: &str = "airsecond";
const CONFIGURED: &str = "default.configured.audio.sink";
const CURRENT: &str = "default.audio.sink";
/// Chunks between the sound server and the network, half a second.
const WAITING: usize = 64;
/// The sound server's own steps. Longer ones would use up the latency.
const STEP: &str = "1024/48000";
const FRAME: usize = 4;
/// How long the sound server may take to choose another default.
const SUCCESSION: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq)]
pub struct Plan {
    /// Whether the previous loudspeaker goes on playing, late enough to match.
    pub both: bool,
    /// How much later the receiver is heard.
    pub delay: Duration,
    /// Whether players should know, to hold their picture back. They must not if
    /// the picture is late as well.
    pub tell: bool,
}

pub struct Speaker {
    /// Sound to send. Whoever sends it holds the lock.
    sound: Arc<Mutex<Receiver<Chunk>>>,
    pub plan: Plan,
    stop: pw::channel::Sender<()>,
    alive: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Speaker {
    /// Adds the loudspeaker.
    pub fn start(name: &str, plan: Plan) -> Result<Self> {
        let (stop, stopped) = pw::channel::channel();
        let (sender, sound) = sync_channel(WAITING);
        let (ready, started) = channel();
        let alive = Arc::new(AtomicBool::new(true));
        let (name, running) = (name.to_owned(), alive.clone());
        let thread = std::thread::Builder::new().name("speaker".into()).spawn(move || {
            let result = run(&name, plan, sender, stopped, || {
                let _ = ready.send(Ok(()));
            });
            running.store(false, Ordering::Relaxed);
            if let Err(error) = result {
                log::debug!("speaker: {error:#}");
                let _ = ready.send(Err(error));
            }
        })?;
        let speaker = Self { sound: Arc::new(Mutex::new(sound)), plan, stop, alive, thread: Some(thread) };
        match started.recv_timeout(Duration::from_secs(5)) {
            Ok(result) => result.map(|()| speaker),
            Err(_) => bail!("the sound server did not answer"),
        }
    }

    /// False when the sound server has gone.
    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }
}

impl Drop for Speaker {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Sends the loudspeaker's sound to a receiver until dropped.
pub struct Playing {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Playing {
    pub fn start(speaker: &Speaker, output: SoundOutput) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let (sound, stopped) = (speaker.sound.clone(), stop.clone());
        let thread = std::thread::Builder::new().name("sound".into()).spawn(move || {
            let mut output = locked(&output);
            output.play(&locked(&sound), || stopped.load(Ordering::Relaxed));
            log::debug!("{} packets of sound were repeated", output.repeated);
        })?;
        Ok(Self { stop, thread: Some(thread) })
    }
}

impl Drop for Playing {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Sound on its way to the other loudspeaker, delayed.
struct Delay {
    bytes: VecDeque<u8>,
    limit: usize,
}

impl Delay {
    fn new(time: Duration) -> Self {
        let length = (time.as_secs_f64() * f64::from(RATE)) as usize * FRAME;
        Self { bytes: std::iter::repeat_n(0, length).collect(), limit: length + RATE as usize / 5 * FRAME }
    }

    fn put(&mut self, sound: &[u8]) {
        self.bytes.extend(sound);
        // More than was asked for can only pile up when the other end pauses.
        let excess = self.bytes.len().saturating_sub(self.limit);
        self.bytes.drain(..excess);
    }

    fn take(&mut self, out: &mut [u8]) {
        for byte in out {
            *byte = self.bytes.pop_front().unwrap_or(0);
        }
    }
}

/// Cuts what the sound server delivers into packets.
struct Cutter {
    chunk: Chunk,
    filled: usize,
}

impl Cutter {
    fn new() -> Self {
        Self { chunk: Chunk { time: Duration::ZERO, samples: [0; SAMPLES * 2] }, filled: 0 }
    }

    /// Takes sound that has just been played, up to `now`.
    fn cut(&mut self, sound: &[u8], now: Duration, mut put: impl FnMut(&Chunk)) {
        let total = sound.len() / 2;
        for (n, sample) in sound.as_chunks::<2>().0.iter().enumerate() {
            if self.filled == 0 {
                let after = (total - n) as f64 / 2.0 / f64::from(RATE);
                self.chunk.time = now.saturating_sub(Duration::from_secs_f64(after));
            }
            self.chunk.samples[self.filled] = i16::from_le_bytes(*sample);
            self.filled += 1;
            if self.filled == self.chunk.samples.len() {
                self.filled = 0;
                put(&self.chunk);
            }
        }
    }
}

fn pod(object: Object) -> Vec<u8> {
    let written = PodSerializer::serialize(std::io::Cursor::new(vec![]), &Value::Object(object));
    written.expect("a parameter fits into memory").0.into_inner()
}

/// Tells how long sound takes from here to the listener.
fn lateness(delay: Duration) -> Vec<u8> {
    let time = Value::Long(delay.as_nanos() as i64);
    let input = Value::Id(spa::utils::Id(spa::sys::SPA_DIRECTION_INPUT));
    pod(Object {
        type_: spa::utils::SpaTypes::ObjectParamLatency.as_raw(),
        id: ParamType::Latency.as_raw(),
        properties: vec![
            Property::new(spa::sys::SPA_PARAM_LATENCY_direction, input),
            Property::new(spa::sys::SPA_PARAM_LATENCY_minNs, time.clone()),
            Property::new(spa::sys::SPA_PARAM_LATENCY_maxNs, time),
        ],
    })
}

fn format() -> Vec<u8> {
    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::S16LE);
    info.set_rate(RATE);
    info.set_channels(2);
    let mut position = [0; spa::param::audio::MAX_CHANNELS];
    position[..2].copy_from_slice(&[spa::sys::SPA_AUDIO_CHANNEL_FL, spa::sys::SPA_AUDIO_CHANNEL_FR]);
    info.set_position(position);
    pod(Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    })
}

/// The name in the sound server's record of a default, such as `{"name":"x"}`.
fn name_in(value: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(value).ok()?.get("name")?.as_str().map(str::to_owned)
}

/// The user's own choice. It is written down for the case that ours is still in
/// its place, right after another loudspeaker of ours or if the program was killed.
fn remember(configured: Option<&str>) -> Result<Option<String>> {
    let path = crate::config::runtime()?.join("loudspeaker");
    if configured.and_then(name_in).as_deref() == Some(NODE) {
        return Ok(std::fs::read_to_string(path).ok().filter(|value| !value.is_empty()));
    }
    std::fs::write(path, configured.unwrap_or_default()).context("remember the loudspeaker")?;
    Ok(configured.map(str::to_owned))
}

#[derive(Default)]
struct Defaults {
    /// What the user has chosen, as recorded.
    configured: Option<String>,
    current: Option<String>,
}

fn run(
    name: &str,
    plan: Plan,
    sound: SyncSender<Chunk>,
    stopped: pw::channel::Receiver<()>,
    ready: impl FnOnce(),
) -> Result<()> {
    pw::init();
    let main = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&main, None)?;
    let core = context.connect_rc(None).context("connect to the sound server")?;
    let registry = core.get_registry_rc()?;
    let broken = Rc::new(Cell::new(false));

    // Waits until the server has answered everything so far.
    let pending = Rc::new(Cell::new(None));
    let _core = core
        .add_listener_local()
        .done({
            let (main, pending) = (main.clone(), pending.clone());
            move |_, sequence| {
                if pending.get() == Some(sequence) {
                    pending.set(None);
                    main.quit();
                }
            }
        })
        .error({
            let (main, broken) = (main.clone(), broken.clone());
            move |id, _, _, message| {
                log::debug!("sound server: {message}");
                if id == pw::core::PW_ID_CORE {
                    broken.set(true);
                    main.quit();
                }
            }
        })
        .register();
    let settle = || -> Result<()> {
        pending.set(Some(core.sync(0)?));
        main.run();
        if broken.get() { bail!("the sound server has gone") } else { Ok(()) }
    };

    let metadata = Rc::new(RefCell::new(None));
    let _registry = registry
        .add_listener_local()
        .global({
            let (registry, metadata) = (registry.clone(), metadata.clone());
            move |global| {
                let named = global.props.and_then(|props| props.get("metadata.name")) == Some("default");
                if named && global.type_ == pw::types::ObjectType::Metadata {
                    *metadata.borrow_mut() = registry.bind::<pw::metadata::Metadata, _>(global).ok();
                }
            }
        })
        .register();
    settle()?;
    let metadata = metadata.borrow_mut().take().context("the sound server has no default loudspeaker")?;
    let defaults = Rc::new(RefCell::new(Defaults::default()));
    let _metadata = metadata
        .add_listener_local()
        .property({
            let defaults = defaults.clone();
            move |_, key, _, value| {
                let mut defaults = defaults.borrow_mut();
                match key {
                    Some(CONFIGURED) => defaults.configured = value.map(str::to_owned),
                    Some(CURRENT) => defaults.current = value.and_then(name_in),
                    _ => {}
                }
                0
            }
        })
        .register();
    settle()?;
    let before = remember(defaults.borrow().configured.as_deref())?;
    let mut other = None;
    if plan.both {
        // Right after the last loudspeaker of ours, its place is not filled yet.
        let end = Instant::now() + SUCCESSION;
        loop {
            other = defaults.borrow().current.clone().filter(|name| name != NODE);
            if other.is_some() || Instant::now() > end {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
            settle()?;
        }
        if other.is_none() {
            log::warn!("this computer has no loudspeaker of its own");
        }
    }

    let delay = other.is_some().then(|| Arc::new(Mutex::new(Delay::new(plan.delay))));
    let mut properties = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CLASS => "Audio/Sink",
        *pw::keys::NODE_NAME => NODE,
        *pw::keys::NODE_DESCRIPTION => name,
        *pw::keys::NODE_VIRTUAL => "true",
        *pw::keys::NODE_LATENCY => STEP,
        // Receivers want sound without pauses, also when nothing plays.
        *pw::keys::NODE_ALWAYS_PROCESS => "true",
        "node.want-driver" => "true",
        "node.pause-on-idle" => "false",
        "session.suspend-timeout-seconds" => "0",
        "device.icon-name" => "video-television",
    };
    if delay.is_some() {
        // Both ends share a clock, and are never connected to each other.
        properties.insert("node.group", NODE);
        properties.insert("node.link-group", NODE);
    }
    let input = pw::stream::StreamBox::new(&core, NODE, properties)?;
    let _input = input
        .add_local_listener_with_user_data((Cutter::new(), sound, delay.clone()))
        .process(|stream, (cutter, sound, delay)| {
            while let Some(mut buffer) = stream.dequeue_buffer() {
                let Some(data) = buffer.datas_mut().first_mut() else { continue };
                let (offset, size) = (data.chunk().offset() as usize, data.chunk().size() as usize);
                let Some(bytes) = data.data().and_then(|bytes| bytes.get(offset..offset + size)) else { continue };
                if let Some(delay) = delay {
                    locked(delay).put(bytes);
                }
                cutter.cut(bytes, crate::airplay::since_boot(), |chunk| {
                    let _ = sound.try_send(chunk.clone());
                });
            }
        })
        .register()?;
    let format = format();
    let mut parameters = [Pod::from_bytes(&format).context("a sound format")?];
    let flags = pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::RT_PROCESS;
    input.connect(spa::utils::Direction::Input, None, flags, &mut parameters)?;
    if plan.tell {
        let late = lateness(plan.delay);
        input.update_params(&mut [Pod::from_bytes(&late).context("a delay")?])?;
    }

    let mut output = None;
    if let (Some(delay), Some(other)) = (delay, &other) {
        let stream = pw::stream::StreamBox::new(
            &core,
            "airsecond-both",
            pw::properties::properties! {
                *pw::keys::MEDIA_TYPE => "Audio",
                *pw::keys::MEDIA_CATEGORY => "Playback",
                *pw::keys::NODE_NAME => "airsecond-both",
                *pw::keys::NODE_DESCRIPTION => name,
                *pw::keys::NODE_LATENCY => STEP,
                "target.object" => other.as_str(),
                "node.dont-reconnect" => "true",
                "state.restore-props" => "false",
                "state.restore-target" => "false",
                "node.group" => NODE,
                "node.link-group" => NODE,
            },
        )?;
        let listener = stream
            .add_local_listener_with_user_data(delay)
            .process(|stream, delay| {
                let Some(mut buffer) = stream.dequeue_buffer() else { return };
                let wanted = buffer.requested() as usize * FRAME;
                let Some(data) = buffer.datas_mut().first_mut() else { return };
                let Some(bytes) = data.data() else { return };
                let room = bytes.len() / FRAME * FRAME;
                let size = if wanted == 0 { room } else { wanted.min(room) };
                locked(delay).take(&mut bytes[..size]);
                let chunk = data.chunk_mut();
                *chunk.offset_mut() = 0;
                *chunk.stride_mut() = FRAME as i32;
                *chunk.size_mut() = size as u32;
            })
            .register()?;
        let flags = flags | pw::stream::StreamFlags::AUTOCONNECT;
        stream.connect(spa::utils::Direction::Output, None, flags, &mut parameters)?;
        output = Some((stream, listener));
    }
    settle()?;

    let ours = serde_json::json!({ "name": NODE }).to_string();
    metadata.set_property(0, CONFIGURED, Some("Spa:String:JSON"), Some(&ours));
    settle()?;
    ready();
    let _stopped = stopped.attach(main.loop_(), {
        let main = main.clone();
        move |()| main.quit()
    });
    main.run();
    if broken.get() {
        bail!("the sound server has gone");
    }
    drop(output);
    // Not if the user has chosen another one meanwhile.
    if defaults.borrow().configured.as_deref().and_then(name_in).as_deref() == Some(NODE) {
        metadata.set_property(0, CONFIGURED, before.as_ref().map(|_| "Spa:String:JSON"), before.as_deref());
        settle()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_know_when_they_were_played() {
        let mut cutter = Cutter::new();
        let mut times = vec![];
        let now = Duration::from_secs(10);
        // One second in steps that do not fit into packets.
        for step in 0..100u32 {
            let sound: Vec<u8> = (0..441u32).flat_map(|n| ((step * 441 + n) as u16).to_le_bytes().repeat(2)).collect();
            cutter.cut(&sound, now + Duration::from_millis(10) * (step + 1), |chunk| {
                times.push((chunk.samples[0] as u16, chunk.samples[SAMPLES * 2 - 1] as u16, chunk.time));
            });
        }
        assert_eq!(times.len(), 44_100 / SAMPLES);
        for (first, last, time) in times {
            assert_eq!(last - first, SAMPLES as u16 - 1);
            let expected = 10.0 + f64::from(first) / 44_100.0;
            assert!((time.as_secs_f64() - expected).abs() < 1e-6, "{first}: {time:?}");
        }
    }

    #[test]
    fn the_other_loudspeaker_gets_the_same_sound_later() {
        let mut delay = Delay::new(Duration::from_millis(10));
        let mut out = [1; 441 * FRAME];
        delay.put(&[7; 441 * FRAME]);
        delay.take(&mut out);
        assert!(out.iter().all(|byte| *byte == 0));
        delay.take(&mut out);
        assert!(out.iter().all(|byte| *byte == 7));
        delay.take(&mut out);
        assert!(out.iter().all(|byte| *byte == 0));
    }

    #[test]
    fn default_loudspeakers_are_read() {
        assert_eq!(name_in(r#"{"name":"alsa_output.x"}"#).as_deref(), Some("alsa_output.x"));
        assert_eq!(name_in("nonsense"), None);
    }
}
