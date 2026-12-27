//! Turns the irregular pictures of a desktop into an even stream.
//!
//! Desktops only send a picture when something has changed. Encoders and
//! receivers want them all the time, so the last one is repeated, and pictures
//! are skipped before the encoder when the network is behind. After it, every
//! picture is needed to decode the next.

use anyhow::{Context, Result};
use gst::prelude::*;
use gstreamer as gst;
use gstreamer_app::{AppSink, AppSrc};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Pictures between here and the network: one being encoded, one being sent,
/// and one that evens out the two.
const BACKLOG: usize = 3;

/// Shared by both ends of the encoder.
#[derive(Default)]
pub struct Flow {
    /// Times of the pictures that have not come out yet.
    waiting: Mutex<VecDeque<gst::ClockTime>>,
    pub skipped: AtomicU32,
    stop: AtomicBool,
}

impl Flow {
    fn waiting(&self) -> MutexGuard<'_, VecDeque<gst::ClockTime>> {
        self.waiting.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Notes that the picture of this time came out. Encoders may drop some, so
    /// those before it are not waited for either.
    pub fn came_out(&self, time: gst::ClockTime) {
        // Some encoders round the time.
        let time = time + gst::ClockTime::from_mseconds(1);
        self.waiting().retain(|waiting| *waiting > time);
    }
}

pub struct Pacer {
    pub flow: Arc<Flow>,
    thread: Option<JoinHandle<()>>,
}

/// When to repeat a picture if no new one comes.
fn patience(interval: Duration, repeated: bool) -> Duration {
    // While things move, a new picture may be a little late. A repeat would
    // take its place.
    if repeated { interval } else { interval * 3 / 2 }
}

impl Pacer {
    pub fn start(screen: AppSink, encoder: AppSrc, fps: u32) -> Result<Self> {
        let flow = Arc::new(Flow::default());
        let shared = flow.clone();
        let interval = Duration::from_secs(1) / fps;
        let thread = std::thread::Builder::new().name("pace".into()).spawn(move || {
            if let Err(error) = run(&screen, &encoder, fps, interval, &shared) {
                log::debug!("pacing ended: {error:#}");
            }
            let _ = encoder.end_of_stream();
        })?;
        Ok(Self { flow, thread: Some(thread) })
    }
}

impl Drop for Pacer {
    /// The pipeline has to be stopped first, which wakes the thread.
    fn drop(&mut self) {
        self.flow.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn run(screen: &AppSink, encoder: &AppSrc, fps: u32, interval: Duration, flow: &Flow) -> Result<()> {
    let mut last: Option<gst::Buffer> = None;
    let mut caps: Option<gst::Caps> = None;
    let mut sent = Instant::now();
    // When the next picture would come at an even pace. It may be half a picture
    // early, but on average there are never many more than the receiver shows.
    // The pace is a little faster, since the desktop's clock is not ours.
    let mut due = sent;
    let mut repeated = false;
    let mut stamp = gst::ClockTime::ZERO;
    while !flow.stop.load(Ordering::Relaxed) {
        let repeat = sent + patience(interval, repeated);
        let wait = match last {
            Some(_) => repeat.saturating_duration_since(Instant::now()),
            None => Duration::from_millis(200),
        };
        let mut sample = screen.try_pull_sample(gst::ClockTime::try_from(wait)?);
        if sample.is_none() && screen.is_eos() {
            return Ok(());
        }
        repeated = sample.is_none();
        let early = due.checked_sub(interval / 2).and_then(|due| due.checked_duration_since(Instant::now()));
        if let Some(early) = early.filter(|_| sample.is_some()) {
            std::thread::sleep(early);
            sample = screen.try_pull_sample(gst::ClockTime::ZERO).or(sample);
        }
        if let Some(sample) = sample {
            let new = sample.caps_owned().context("a picture without a format")?;
            if caps.as_ref() != Some(&new) {
                let mut paced = new.clone();
                paced.make_mut().set("framerate", gst::Fraction::new(fps as i32, 1));
                encoder.set_caps(Some(&paced));
                caps = Some(new);
            }
            last = Some(sample.buffer_owned().context("a sample without a picture")?);
        }
        let Some(picture) = &last else { continue };
        sent = Instant::now();
        if repeated && sent.saturating_duration_since(repeat) < interval {
            // Being woken a little late every time must not add up.
            sent = repeat;
        }
        due = due.max(sent) + interval * 31 / 32;
        if flow.waiting().len() >= BACKLOG {
            flow.skipped.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let now = encoder.current_running_time().context("the pipeline has stopped")?;
        stamp = now.max(stamp + gst::ClockTime::NSECOND);
        let mut picture = picture.copy();
        let details = picture.make_mut();
        details.set_pts(stamp);
        details.set_dts(None);
        details.set_duration(gst::ClockTime::try_from(interval)?);
        flow.waiting().push_back(stamp);
        encoder.push_buffer(picture).map_err(|error| anyhow::anyhow!("{error}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Returns how many pictures come out, and how many were skipped.
    fn count(source: &str, time: Duration, taking: bool) -> (u32, u32) {
        gst::init().unwrap();
        let pipeline = gst::parse::launch(&format!(
            "{source} ! video/x-raw,width=16,height=16 ! appsink name=screen sync=false async=false max-buffers=1 \
             drop=true appsrc name=paced format=time is-live=true ! appsink name=sink sync=false async=false"
        ))
        .unwrap()
        .downcast::<gst::Pipeline>()
        .unwrap();
        let screen = pipeline.by_name("screen").unwrap().downcast().unwrap();
        let paced = pipeline.by_name("paced").unwrap().downcast().unwrap();
        let sink: AppSink = pipeline.by_name("sink").unwrap().downcast().unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let pacer = Pacer::start(screen, paced, 60).unwrap();
        let end = Instant::now() + time;
        let mut out = 0;
        while Instant::now() < end {
            if let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(20)) {
                out += 1;
                if taking {
                    pacer.flow.came_out(sample.buffer().unwrap().pts().unwrap());
                }
            }
        }
        pipeline.set_state(gst::State::Null).unwrap();
        (out, pacer.flow.skipped.load(Ordering::Relaxed))
    }

    #[test]
    fn a_still_picture_is_repeated() {
        let (out, skipped) =
            count("videotestsrc is-live=true ! video/x-raw,framerate=1/1 ! identity", Duration::from_secs(1), true);
        assert!((57..=61).contains(&out), "{out}");
        assert_eq!(skipped, 0);
    }

    #[test]
    fn pictures_are_skipped_while_nobody_takes_them() {
        let (out, skipped) = count("videotestsrc is-live=true", Duration::from_millis(500), false);
        assert_eq!(out, BACKLOG as u32);
        assert!(skipped > 5, "{skipped}");
    }

    #[test]
    fn a_faster_screen_does_not_get_more_pictures() {
        // The allowance for clocks makes 62, and the start adds two.
        for rate in [60, 90, 144] {
            let source = format!("videotestsrc is-live=true ! video/x-raw,framerate={rate}/1 ! identity");
            let (out, skipped) = count(&source, Duration::from_secs(1), true);
            assert!((57..=65).contains(&out), "{out} at {rate}");
            assert_eq!(skipped, 0);
        }
    }

    #[test]
    fn pictures_that_the_encoder_drops_do_not_wait_forever() {
        let flow = Flow::default();
        flow.waiting().extend([10, 20, 30].map(gst::ClockTime::from_mseconds));
        flow.came_out(gst::ClockTime::from_mseconds(20));
        assert_eq!(flow.waiting().len(), 1);
    }
}
