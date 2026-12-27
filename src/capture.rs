//! Reads a screen from PipeWire and encodes it.

use crate::airplay::{Codec, Size};
use crate::desktop::Source;
use crate::pace::Pacer;
use anyhow::{Context, Result, anyhow, bail};
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app::{AppSink, AppSrc};
use gstreamer_video as gst_video;
use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// Nothing is lost over TCP, and a 2160p key picture blocks a slow link for
/// 200 ms, so they are as rare as VA encoders allow.
const KEY_DISTANCE: u32 = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Kind {
    Va,
    Nvidia,
    X264,
    OpenH264,
}

struct Encoder {
    name: &'static str,
    codec: Codec,
    kind: Kind,
}

/// In order of preference. The low-power VA encoders leave the GPU to the desktop.
const ENCODERS: [Encoder; 8] = [
    Encoder { name: "vah265lpenc", codec: Codec::Hevc, kind: Kind::Va },
    Encoder { name: "vah265enc", codec: Codec::Hevc, kind: Kind::Va },
    Encoder { name: "nvh265enc", codec: Codec::Hevc, kind: Kind::Nvidia },
    Encoder { name: "vah264lpenc", codec: Codec::H264, kind: Kind::Va },
    Encoder { name: "vah264enc", codec: Codec::H264, kind: Kind::Va },
    Encoder { name: "nvh264enc", codec: Codec::H264, kind: Kind::Nvidia },
    Encoder { name: "x264enc", codec: Codec::H264, kind: Kind::X264 },
    Encoder { name: "openh264enc", codec: Codec::H264, kind: Kind::OpenH264 },
];

impl Encoder {
    /// The encoder with settings that never make a picture wait for a later one.
    fn describe(&self, kbit: u32, fps: u32) -> String {
        let name = self.name;
        match self.kind {
            Kind::Va => format!(
                "{name} name=encoder bitrate={kbit} rate-control=cbr cpb-size={} key-int-max={KEY_DISTANCE} \
                 b-frames=0 ref-frames=1 target-usage=7",
                (kbit / 10).max(500)
            ),
            Kind::Nvidia => format!(
                "{name} name=encoder bitrate={kbit} rc-mode=cbr preset=low-latency-hq zerolatency=true \
                 gop-size={KEY_DISTANCE} bframes=0"
            ),
            Kind::X264 => format!(
                "{name} name=encoder bitrate={kbit} tune=zerolatency speed-preset=ultrafast key-int-max={KEY_DISTANCE} \
                 vbv-buf-capacity={}",
                2000 / fps
            ),
            Kind::OpenH264 => format!(
                "{name} name=encoder bitrate={} rate-control=bitrate usage-type=screen complexity=low \
                 gop-size={KEY_DISTANCE}",
                kbit * 1000
            ),
        }
    }

    /// Colour conversion, and the memory pictures are in after it.
    fn convert(&self) -> (&'static str, &'static str) {
        match self.kind {
            Kind::Va => ("vapostproc disable-passthrough=true", "video/x-raw(memory:VAMemory),format=NV12"),
            Kind::Nvidia => ("videoconvertscale n-threads=4", "video/x-raw,format=NV12"),
            Kind::X264 | Kind::OpenH264 => ("videoconvertscale n-threads=4", "video/x-raw,format=I420"),
        }
    }

    fn parser(&self) -> &'static str {
        match self.codec {
            Codec::H264 => "h264parse config-interval=-1 ! video/x-h264,stream-format=byte-stream,alignment=au",
            Codec::Hevc => "h265parse config-interval=-1 ! video/x-h265,stream-format=byte-stream,alignment=au",
        }
    }

    /// Pictures per second at the given size, or an error if it does not work.
    ///
    /// A receiver can only start with a key picture, and older versions of some
    /// encoders ignore the request for one.
    fn measure(&self, size: Size, kbit: u32) -> Result<f64> {
        const PICTURES: u32 = 45;
        const ASKED: u32 = 10;
        let (convert, memory) = self.convert();
        let Size { width, height } = size;
        let pipeline = parse(&format!(
            "videotestsrc num-buffers=1 ! video/x-raw,format=BGRA,width={width},height={height} \
             ! imagefreeze num-buffers={PICTURES} ! {convert} ! {memory},width={width},height={height} \
             ! {} ! appsink name=sink sync=false max-buffers=1",
            self.describe(kbit, 60)
        ))?;
        let sink = sink(&pipeline)?;
        let encoder = pipeline.by_name("encoder").context("the pipeline has no encoder")?;
        let _stop = Stop(pipeline.clone());
        pipeline.set_state(gst::State::Playing).map_err(|_| failure(&pipeline))?;
        let mut count = 0;
        let mut first = None;
        let mut answered = false;
        while let Some(picture) = sink.try_pull_sample(gst::ClockTime::from_seconds(3)) {
            first.get_or_insert_with(Instant::now);
            count += 1;
            if count == ASKED {
                ask_for_key(&encoder);
            } else if count > ASKED {
                answered |= picture.buffer().is_some_and(is_key);
            }
        }
        match first {
            Some(_) if count == PICTURES && !answered => bail!("it ignores requests for a key picture"),
            Some(first) if count == PICTURES => Ok(f64::from(count - 1) / first.elapsed().as_secs_f64()),
            _ => Err(failure(&pipeline)),
        }
    }
}

/// Whether decoding can start with a picture.
fn is_key(buffer: &gst::BufferRef) -> bool {
    !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT)
}

fn ask_for_key(encoder: &gst::Element) {
    let request = gst_video::UpstreamForceKeyUnitEvent::builder().all_headers(true).build();
    if !encoder.static_pad("src").is_some_and(|pad| pad.send_event(request)) {
        log::debug!("the encoder ignored a request for a key picture");
    }
}

struct Stop(gst::Pipeline);

impl Drop for Stop {
    fn drop(&mut self) {
        let _ = self.0.set_state(gst::State::Null);
    }
}

fn parse(description: &str) -> Result<gst::Pipeline> {
    log::debug!("pipeline: {description}");
    let element = gst::parse::launch(description).context("GStreamer cannot process the picture")?;
    element.downcast().map_err(|_| anyhow!("the description is not a pipeline"))
}

fn sink(pipeline: &gst::Pipeline) -> Result<AppSink> {
    let sink = pipeline.by_name("sink").context("the pipeline has no sink")?;
    sink.downcast().map_err(|_| anyhow!("the pipeline's sink is not an appsink"))
}

/// The error that the pipeline has reported, if any.
fn reported(pipeline: &gst::Pipeline) -> Option<anyhow::Error> {
    let message = pipeline.bus()?.pop_filtered(&[gst::MessageType::Error])?;
    match message.view() {
        gst::MessageView::Error(error) => Some(anyhow!("{}", error.error())),
        _ => None,
    }
}

fn failure(pipeline: &gst::Pipeline) -> anyhow::Error {
    reported(pipeline).unwrap_or_else(|| anyhow!("the pipeline stopped"))
}

/// An encoder that was tried at a size.
#[derive(Clone, Copy)]
pub struct Choice {
    index: usize,
    pub codec: Codec,
    /// Pictures per second it managed on its own.
    pub speed: u32,
}

impl Choice {
    pub fn name(&self) -> &'static str {
        ENCODERS[self.index].name
    }
}

/// Another program may use the GPU during a measurement.
const ATTEMPTS: u32 = 3;

/// Whether an encoder is worth taking although one before it is better otherwise.
fn much_faster(speed: u32, than: u32) -> bool {
    speed * 2 > than * 3
}

/// Finds the first encoder that keeps up, or else a clearly faster one.
pub fn choose(size: Size, fps: u32, hevc: bool) -> Result<Choice> {
    static TRIED: Mutex<Option<HashMap<(Size, bool), Choice>>> = Mutex::new(None);
    gst::init()?;
    let mut tried = TRIED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let tried = tried.get_or_insert_default();
    if let Some(choice) = tried.get(&(size, hevc)) {
        return Ok(*choice);
    }
    let mut best: Option<Choice> = None;
    for (index, encoder) in ENCODERS.iter().enumerate() {
        if encoder.codec == Codec::Hevc && !hevc || gst::ElementFactory::find(encoder.name).is_none() {
            continue;
        }
        let mut speed = 0;
        for _ in 0..ATTEMPTS {
            match encoder.measure(size, bitrate(size) / 1000) {
                Ok(measured) => speed = speed.max(measured as u32),
                Err(error) => {
                    log::info!("{} does not work at {size}: {error:#}", encoder.name);
                    break;
                }
            }
            if speed >= fps {
                break;
            }
        }
        if speed == 0 {
            continue;
        }
        log::info!("{} encodes {size} at {speed} pictures per second", encoder.name);
        if best.is_none_or(|best| much_faster(speed, best.speed)) {
            best = Some(Choice { index, codec: encoder.codec, speed });
        }
        // No other could be clearly better than this one, and the slow ones take
        // long to try.
        if best.is_some_and(|best| !much_faster(fps, best.speed)) {
            break;
        }
    }
    let choice = best.context("no working video encoder, see `airsecond check`")?;
    tried.insert((size, hevc), choice);
    Ok(choice)
}

/// Names of the installed encoders, for diagnosis.
pub fn installed() -> Result<Vec<&'static str>> {
    gst::init()?;
    Ok(ENCODERS.iter().map(|encoder| encoder.name).filter(|name| gst::ElementFactory::find(name).is_some()).collect())
}

pub fn has_element(name: &str) -> bool {
    gst::init().is_ok() && gst::ElementFactory::find(name).is_some()
}

/// Bits per second that look good at a size and still pass over ordinary Wi-Fi.
pub fn bitrate(size: Size) -> u32 {
    match u64::from(size.width) * u64::from(size.height) {
        0..=1_000_000 => 15_000_000,
        1_000_001..=1_600_000 => 20_000_000,
        1_600_001..=4_000_000 => 30_000_000,
        _ => 25_000_000,
    }
}

/// One encoded picture.
pub struct Encoded {
    buffer: gst::MappedBuffer<gst::buffer::Readable>,
    /// Time since the screen showed it.
    pub age: Duration,
    /// Pictures skipped before this one, because the previous ones took too long.
    pub missing: u32,
}

impl std::ops::Deref for Encoded {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.buffer
    }
}

pub struct Capture {
    /// Dropped first, so that the pipeline stops before the rest goes.
    _running: Stop,
    pipeline: gst::Pipeline,
    encoder: gst::Element,
    kind: Kind,
    sink: AppSink,
    /// Since when a key picture has been waited for.
    key_wanted: Option<Instant>,
    pub size: Size,
    pub choice: Choice,
    pacer: Pacer,
    /// Closed last, after the pipeline that reads from it.
    _source: Source,
}

impl Capture {
    pub fn start(source: Source, size: Size, fps: u32, bits: u32, choice: Choice) -> Result<Self> {
        gst::init()?;
        let encoder = &ENCODERS[choice.index];
        let Size { width, height } = size;
        let input = match &source {
            Source::Screen { node, remote, .. } => {
                let fd = remote.as_ref().map(|fd| format!("fd={} ", fd.as_raw_fd())).unwrap_or_default();
                format!("pipewiresrc name=source {fd}path={node} do-timestamp=true")
            }
            Source::Pattern => "videotestsrc is-live=true do-timestamp=true pattern=ball".into(),
        };
        // A virtual screen takes the size that its reader asks for. Memory
        // outside the GPU only comes in handy for encoders that need it.
        let (convert, memory) = encoder.convert();
        let raw = match (&source, encoder.kind) {
            (Source::Pattern, _) => format!("video/x-raw,format=NV12,framerate={fps}/1"),
            (_, Kind::Va) => "video/x-raw(ANY)".into(),
            _ => "video/x-raw".into(),
        };
        let pipeline = parse(&format!(
            "{input} ! {raw},width={width},height={height},pixel-aspect-ratio=1/1 \
             ! {convert} ! {memory},width={width},height={height},pixel-aspect-ratio=1/1 \
             ! appsink name=screen sync=false async=false max-buffers=1 drop=true \
             appsrc name=paced format=time is-live=true \
             ! {} ! {} ! appsink name=sink sync=false async=false",
            encoder.describe(bits / 1000, fps),
            encoder.parser()
        ))?;
        pipeline.use_clock(Some(&gst::SystemClock::obtain()));
        let part = |name: &str| pipeline.by_name(name).with_context(|| format!("the pipeline has no {name}"));
        let screen: AppSink = part("screen")?.downcast().map_err(|_| anyhow!("the screen is not an appsink"))?;
        let paced: AppSrc = part("paced")?.downcast().map_err(|_| anyhow!("the pacer is not an appsrc"))?;
        // Otherwise the pacer would go on with the last picture of a screen that is
        // gone. Older versions always report it.
        if let Some(source) = pipeline.by_name("source").filter(|source| source.has_property("on-disconnect")) {
            source.set_property_from_str("on-disconnect", "error");
        }
        let running = Stop(pipeline.clone());
        pipeline
            .set_state(gst::State::Playing)
            .map_err(|_| failure(&pipeline).context(format!("the desktop did not share a screen of {size}")))?;
        let capture = Self {
            _running: running,
            encoder: part("encoder")?,
            kind: encoder.kind,
            sink: sink(&pipeline)?,
            key_wanted: None,
            size,
            choice,
            pacer: Pacer::start(screen, paced, fps)?,
            _source: source,
            pipeline,
        };
        let end = Instant::now() + Duration::from_secs(10);
        let refused = || format!("the desktop did not share a screen of {size}");
        while capture.pull(gst::ClockTime::from_mseconds(200)).with_context(refused)?.is_none() {
            if Instant::now() > end {
                bail!("the desktop sent no picture");
            }
        }
        Ok(capture)
    }

    /// The next encoded picture, and when the screen showed it.
    fn pull(&self, timeout: gst::ClockTime) -> Result<Option<(gst::Buffer, gst::ClockTime)>> {
        // The pacer repeats the last picture of a screen that has failed, so
        // pictures alone do not mean that all is well.
        if let Some(error) = reported(&self.pipeline) {
            return Err(error);
        }
        let Some(sample) = self.sink.try_pull_sample(timeout) else {
            if self.sink.is_eos() {
                bail!("the desktop closed the screen");
            }
            return Ok(None);
        };
        let buffer = sample.buffer_owned().context("the encoder sent an empty sample")?;
        // Encoders shift their time stamps by a large offset, which only the
        // segment tells.
        let taken = sample
            .segment()
            .and_then(|segment| segment.downcast_ref::<gst::format::Time>()?.to_running_time(buffer.pts()))
            .context("the encoder sent a picture without a time")?;
        self.pacer.flow.came_out(taken);
        Ok(Some((buffer, taken)))
    }

    /// Prepares for a new receiver, which can only start with a key picture.
    pub fn restart(&mut self) {
        self.key_wanted = Some(Instant::now());
        self.pacer.flow.skipped.store(0, Ordering::Relaxed);
        ask_for_key(&self.encoder);
    }

    /// The next picture, or nothing if there was none to show for a moment.
    pub fn next(&mut self) -> Result<Option<Encoded>> {
        let pulled =
            self.pull(gst::ClockTime::from_mseconds(500)).context("the desktop stopped sending its picture")?;
        let Some((buffer, taken)) = pulled else { return Ok(None) };
        let key = is_key(&buffer);
        if let Some(since) = self.key_wanted.filter(|_| !key) {
            if since.elapsed() > Duration::from_millis(500) {
                self.restart();
            }
            return Ok(None);
        }
        self.key_wanted = None;
        let now = self.pipeline.current_running_time().unwrap_or(taken);
        let buffer = buffer.into_mapped_buffer_readable().map_err(|_| anyhow!("cannot read an encoded picture"))?;
        log::trace!("picture {taken}, now {now}");
        let missing = self.pacer.flow.skipped.swap(0, Ordering::Relaxed);
        Ok(Some(Encoded { buffer, age: now.saturating_sub(taken).into(), missing }))
    }

    pub fn set_bitrate(&self, bits: u32) {
        match self.kind {
            Kind::OpenH264 => self.encoder.set_property("bitrate", bits),
            _ => self.encoder.set_property("bitrate", bits / 1000),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_busy_gpu_does_not_change_the_encoder() {
        assert!(!much_faster(70, 58));
        assert!(much_faster(29, 8));
        assert!(!much_faster(60, 58));
    }

    #[test]
    fn large_pictures_get_what_wifi_can_carry() {
        assert_eq!(bitrate(Size::new(3840, 2160)), 25_000_000);
        assert_eq!(bitrate(Size::new(1920, 1080)), 30_000_000);
        assert_eq!(bitrate(Size::new(1280, 720)), 15_000_000);
    }
}
