//! AAC output for MediaSource on GStreamer: the counterpart of AVFoundation's `audio_sync.rs`. Coded frames are decoded
//! as they are queued; the sound waits here and goes to the system's output a moment ahead of when it is heard, so that
//! what was queued can be taken back. The output's clock is the media clock the video follows.

use crate::avf::{lock, ready};
use crate::mse::CodedFrame;
use crate::page_sound::{Clock, PageSound};
use crate::vt::VtError;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSrc, AppSrcCallbacks, AppStreamType};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, TryLockError};

/// The sampling frequencies an AudioSpecificConfig indexes (ISO 14496-3 1.6.3.4).
const RATES: [i32; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];
/// Samples in an AAC packet.
const PACKET: f64 = 1024.0;
/// How much sound the output is given ahead, in seconds of its own time.
const AHEAD: gst::ClockTime = gst::ClockTime::from_mseconds(300);
/// Sound this long past is not kept.
const PAST: f64 = 1.0;

const DECODER: &str = "avdec_aac";

/// Whether a MediaSource's AAC decodes here.
pub fn decodes_aac() -> bool {
    static KNOWN: OnceLock<bool> = OnceLock::new();
    *KNOWN.get_or_init(|| ready() && gst::ElementFactory::find(DECODER).is_some())
}

/// An AudioSpecificConfig's sample rate and channel count (explicit rates and channel configuration 0 are not handled:
/// `None`).
fn asc_format(asc: &[u8]) -> Option<(i32, i32)> {
    let bits = u16::from_be_bytes([*asc.first()?, *asc.get(1)?]);
    let rate = *RATES.get(usize::from((bits >> 7) & 0xf))?;
    let channels = i32::from((bits >> 3) & 0xf);
    (channels > 0).then_some((rate, channels))
}

fn nanoseconds(seconds: f64) -> gst::ClockTime {
    gst::ClockTime::from_nseconds((seconds.max(0.0) * 1e9).round() as u64)
}

fn make(name: &str) -> Result<gst::Element, VtError> {
    gst::ElementFactory::make(name).build().map_err(|_| VtError::Os("element", 0))
}

/// The decoder: fed and read on the caller's thread, as the video one.
struct Decoder {
    pipeline: gst::Pipeline,
    input: gst::Pad,
    output: AppSink,
    caps: gst::Caps,
    /// Where the last frame fed ends: one that does not follow is another run.
    end: Option<f64>,
}

/// Decoded sound: interleaved 32-bit floats.
struct Pcm {
    start: f64,
    end: f64,
    buffer: gst::Buffer,
    caps: gst::Caps,
}

impl Decoder {
    fn new(asc: &[u8]) -> Result<Decoder, VtError> {
        let (rate, channels) = asc_format(asc).ok_or(VtError::BadConfig)?;
        if !decodes_aac() {
            return Err(VtError::Os("no decoder", 0));
        }
        let (decoder, convert) = (make(DECODER)?, make("audioconvert")?);
        let float = gst::Caps::builder("audio/x-raw").field("format", "F32LE").field("layout", "interleaved").build();
        let output = AppSink::builder().caps(&float).sync(false).async_(false).build();
        // The end of the stream passes through: what came before it is taken after the call, on this same thread.
        output.set_property("wait-on-eos", false);
        let pipeline = gst::Pipeline::new();
        let elements = [&decoder, &convert, output.upcast_ref::<gst::Element>()];
        pipeline.add_many(elements).map_err(|_| VtError::Os("add", 0))?;
        gst::Element::link_many(elements).map_err(|_| VtError::Os("link", 0))?;
        pipeline.set_state(gst::State::Playing).map_err(|_| VtError::Os("start", 0))?;
        let input = decoder.static_pad("sink").ok_or(VtError::Os("sink", 0))?;
        let caps = gst::Caps::builder("audio/mpeg")
            .field("mpegversion", 4i32)
            .field("stream-format", "raw")
            .field("framed", true)
            .field("rate", rate)
            .field("channels", channels)
            .field("codec_data", gst::Buffer::from_slice(asc.to_vec()))
            .build();
        let this = Decoder { pipeline, input, output, caps, end: None };
        let begun = this.input.send_event(gst::event::StreamStart::new("mse-audio")) && this.begin();
        begun.then_some(this).ok_or(VtError::Os("caps", 0))
    }

    fn begin(&self) -> bool {
        self.input.send_event(gst::event::Caps::new(&self.caps))
            && self.input.send_event(gst::event::Segment::new(&gst::FormattedSegment::<gst::ClockTime>::new()))
    }

    fn decode(&mut self, frame: &CodedFrame) -> Result<Vec<Pcm>, VtError> {
        if self.end.is_some_and(|end| (frame.pts - end).abs() > 0.005) {
            self.input.send_event(gst::event::FlushStart::new());
            self.input.send_event(gst::event::FlushStop::new(true));
            self.begin();
        }
        self.end = Some(frame.pts + frame.duration);
        let mut buffer = gst::Buffer::from_slice(Arc::clone(&frame.data));
        if let Some(buffer) = buffer.get_mut() {
            buffer.set_pts(nanoseconds(frame.pts));
            buffer.set_duration(nanoseconds(frame.duration));
        }
        self.input.chain(buffer).map_err(|_| VtError::Os("decode", 0))?;
        let mut out = Vec::new();
        while let Some(sample) = self.output.try_pull_sample(gst::ClockTime::ZERO) {
            let (Some(buffer), Some(caps)) = (sample.buffer_owned(), sample.caps_owned()) else { continue };
            let (Some(start), Some(length)) = (buffer.pts(), buffer.duration()) else { continue };
            let start = start.nseconds() as f64 / 1e9;
            out.push(Pcm { start, end: start + length.nseconds() as f64 / 1e9, buffer, caps });
        }
        let bus = self.pipeline.bus().ok_or(VtError::Os("bus", 0))?;
        match bus.pop_filtered(&[gst::MessageType::Error]) {
            Some(_) => Err(VtError::Os("decode", 0)),
            None => Ok(out),
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

/// Decodes AAC `packets` of the stream `asc` describes to interleaved 32-bit float PCM.
pub fn decode_aac(asc: &[u8], packets: &[&[u8]]) -> Result<Vec<f32>, VtError> {
    let (rate, _) = asc_format(asc).ok_or(VtError::BadConfig)?;
    let mut decoder = Decoder::new(asc)?;
    let length = PACKET / f64::from(rate);
    let mut out = Vec::new();
    for (i, packet) in packets.iter().enumerate() {
        let pts = i as f64 * length;
        let frame = CodedFrame { pts, dts: pts, duration: length, sync: true, config: 0, nr: 0, data: Arc::from(*packet) };
        for pcm in decoder.decode(&frame)? {
            let Ok(map) = pcm.buffer.map_readable() else { continue };
            out.extend(map.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])));
        }
    }
    Ok(out)
}

/// Where the clock is: at `time` of the media, which is heard at `heard_from` on the output's own clock.
#[derive(Clone, Copy)]
struct Anchor {
    rate: f32,
    time: f64,
    heard_from: gst::ClockTime,
}

struct Waiting {
    /// Decoded sound in order of time, kept until it is past: a new start gives it again.
    sound: VecDeque<Pcm>,
    /// How many of `sound`'s first were given to the output since it was last emptied.
    given: usize,
    anchor: Anchor,
    /// The media's time in the output's.
    segment: gst::FormattedSegment<gst::ClockTime>,
}

/// The output and its clock, which the window's thread may stop (see [`PageSound`]).
struct Output {
    pipeline: gst::Pipeline,
    source: AppSrc,
    volume: gst::Element,
    waiting: Mutex<Waiting>,
    /// The output has room.
    hungry: AtomicBool,
    failed: AtomicBool,
    /// Stopped by a call or by the window since the last [`AacOutput::take_stopped`].
    stopped: AtomicBool,
}

impl Output {
    fn new() -> Result<Arc<Output>, VtError> {
        if !ready() {
            return Err(VtError::Os("init", 0));
        }
        let source = AppSrc::builder()
            .format(gst::Format::Time)
            .stream_type(AppStreamType::Stream)
            .is_live(true)
            .build();
        // Since 1.18: each start has a segment of its own.
        if !source.has_property("handle-segment-change", None) {
            return Err(VtError::Os("appsrc", 0));
        }
        source.set_property("handle-segment-change", true);
        source.set_property("max-bytes", 0u64);
        if source.has_property("max-time", None) {
            source.set_property("max-time", AHEAD.nseconds());
        }
        let volume = make("volume")?;
        let mut elements = vec![source.clone().upcast::<gst::Element>(), make("audioconvert")?, make("audioresample")?];
        // Keeps the pitch at other rates, where the plugin is installed.
        if let Ok(tempo) = make("scaletempo") {
            elements.extend([tempo, make("audioconvert")?, make("audioresample")?]);
        }
        elements.extend([volume.clone(), make("autoaudiosink")?]);
        let pipeline = gst::Pipeline::new();
        pipeline.add_many(&elements).map_err(|_| VtError::Os("add", 0))?;
        gst::Element::link_many(&elements).map_err(|_| VtError::Os("link", 0))?;
        // The system's clock, not the device's: it runs whatever the device does.
        pipeline.use_clock(Some(&gst::SystemClock::obtain()));
        let output = Arc::new(Output {
            pipeline,
            source,
            volume,
            waiting: Mutex::new(Waiting {
                sound: VecDeque::new(),
                given: 0,
                anchor: Anchor { rate: 0.0, time: 0.0, heard_from: gst::ClockTime::ZERO },
                segment: gst::FormattedSegment::new(),
            }),
            hungry: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
        });
        let (needs, full) = (Arc::downgrade(&output), Arc::downgrade(&output));
        output.source.set_callbacks(
            AppSrcCallbacks::builder()
                .need_data(move |_, _| {
                    if let Some(output) = needs.upgrade() {
                        output.hungry.store(true, Ordering::Release);
                        output.feed();
                    }
                })
                .enough_data(move |_| {
                    if let Some(output) = full.upgrade() {
                        output.hungry.store(false, Ordering::Release);
                    }
                })
                .build(),
        );
        output.pipeline.set_state(gst::State::Playing).map_err(|_| VtError::Os("start", 0))?;
        Ok(output)
    }

    /// The output's own time: it goes on for as long as the output is there.
    fn now(&self) -> gst::ClockTime {
        self.pipeline.current_running_time().unwrap_or(gst::ClockTime::ZERO)
    }

    /// The media's time that is heard now.
    fn time(&self, anchor: &Anchor) -> f64 {
        let since = self.now().saturating_sub(anchor.heard_from);
        anchor.time + f64::from(anchor.rate) * since.nseconds() as f64 / 1e9
    }

    /// What changes the queue or the clock goes through here.
    fn change<R>(&self, change: impl FnOnce(&mut Waiting) -> R) -> R {
        let changed = change(&mut lock(&self.waiting));
        self.feed();
        changed
    }

    /// Give the output sound while it has room. It asks for some on its own thread, which a flush waits for: that thread
    /// never waits for the lock. Whoever has it feeds the output when done.
    fn feed(&self) {
        while self.hungry.load(Ordering::Acquire) {
            let mut waiting = match self.waiting.try_lock() {
                Ok(waiting) => waiting,
                Err(TryLockError::Poisoned(e)) => e.into_inner(),
                Err(TryLockError::WouldBlock) => return,
            };
            if !self.give(&mut waiting) {
                return;
            }
        }
    }

    /// Give the output what is next, while it has room. With the lock held: sound goes in order. False: nothing was left
    /// to give.
    fn give(&self, waiting: &mut Waiting) -> bool {
        while waiting.anchor.rate > 0.0 && self.hungry.load(Ordering::Acquire) {
            let Some(pcm) = waiting.sound.get(waiting.given) else { return false };
            waiting.given += 1;
            if pcm.end <= waiting.anchor.time {
                continue;
            }
            let sample = gst::Sample::builder().buffer(&pcm.buffer).caps(&pcm.caps).segment(&waiting.segment).build();
            if self.source.push_sample(&sample).is_err() {
                return false;
            }
        }
        waiting.anchor.rate > 0.0
    }

    /// Silence, and the clock at `time`, running at `rate`.
    fn set(&self, waiting: &mut Waiting, rate: f32, time: f64) {
        self.source.send_event(gst::event::FlushStart::new());
        self.source.send_event(gst::event::FlushStop::new(false));
        let now = self.now();
        let mut latency = gst::query::Latency::new();
        let latency = if self.pipeline.query(&mut latency) { latency.result().1 } else { gst::ClockTime::ZERO };
        waiting.anchor = Anchor { rate, time, heard_from: now + latency };
        while waiting.sound.front().is_some_and(|pcm| pcm.end < time - PAST) {
            waiting.sound.pop_front();
        }
        waiting.given = 0;
        if rate > 0.0 {
            let mut segment = gst::FormattedSegment::new();
            segment.set_rate(f64::from(rate));
            segment.set_start(nanoseconds(time));
            segment.set_time(nanoseconds(time));
            segment.set_position(nanoseconds(time));
            segment.set_base(now);
            waiting.segment = segment;
            self.hungry.store(true, Ordering::Release);
        }
    }

    fn stand(&self) {
        self.change(|waiting| {
            let time = self.time(&waiting.anchor);
            self.set(waiting, 0.0, time);
        });
    }
}

impl Clock for Output {
    fn run(&self, rate: f32, time: f64) {
        self.change(|waiting| self.set(waiting, rate.max(0.0), time));
    }

    fn stop(&self) {
        self.stand();
        self.stopped.store(true, Ordering::Release);
    }
}

/// One AAC stream's sound.
pub struct AacOutput {
    decoder: Mutex<Decoder>,
    packet_seconds: f64,
    output: Arc<Output>,
    muted: AtomicBool,
    page: Arc<PageSound>,
}

impl crate::mse::Sound for AacOutput {
    fn stop_now(&self) {
        self.output.stop();
    }

    fn mute_now(&self) {
        self.set_muted(true);
    }

    fn clock(&self) -> f64 {
        self.time()
    }
}

impl AacOutput {
    /// An output for the AAC stream `asc` (the AudioSpecificConfig) describes, paused at 0.
    pub fn new(asc: &[u8]) -> Result<AacOutput, VtError> {
        Self::of_page(asc, &Arc::default())
    }

    /// [`AacOutput::new`], one of `page`'s sounds.
    pub fn of_page(asc: &[u8], page: &Arc<PageSound>) -> Result<AacOutput, VtError> {
        let (rate, _) = asc_format(asc).ok_or(VtError::BadConfig)?;
        let decoder = Mutex::new(Decoder::new(asc)?);
        let output = Output::new()?;
        let clock: Arc<dyn Clock> = output.clone();
        page.add(&clock);
        Ok(AacOutput { decoder, packet_seconds: PACKET / f64::from(rate), output, muted: AtomicBool::new(false), page: page.clone() })
    }

    /// Silences the output (the element's `muted`); the clock runs the same.
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
        self.output.volume.set_property("mute", muted);
    }

    /// The output volume, 0 to 1 (the element's `volume`).
    pub fn set_volume(&self, volume: f32) {
        self.output.volume.set_property("volume", f64::from(volume.clamp(0.0, 1.0)));
    }

    /// Plays from `time` at `rate` (0 pauses there). False while the window keeps the page silent: nothing was started.
    pub fn set_rate_at(&self, rate: f32, time: f64) -> bool {
        self.page.run(&*self.output, rate, time)
    }

    /// Pauses.
    pub fn pause(&self) {
        self.output.stand();
    }

    pub fn take_stopped(&self) -> bool {
        self.output.stopped.swap(false, Ordering::AcqRel)
    }

    /// The rate the clock runs at (0: stopped).
    pub fn rate(&self) -> f32 {
        lock(&self.output.waiting).anchor.rate
    }

    pub fn muted(&self) -> bool {
        self.muted.load(Ordering::Acquire)
    }

    /// The media clock, in seconds.
    pub fn time(&self) -> f64 {
        let anchor = lock(&self.output.waiting).anchor;
        self.output.time(&anchor)
    }

    /// A seek: pauses at `time` and drops everything queued; the caller enqueues the frames from `time` on.
    pub fn seek(&self, time: f64) {
        self.output.change(|waiting| {
            waiting.sound.clear();
            self.output.set(waiting, 0.0, time);
        });
    }

    /// The output plays what it was given (not failed, not idle).
    pub fn rendering(&self) -> bool {
        !self.failed() && !lock(&self.output.waiting).sound.is_empty()
    }

    /// The output gave up.
    pub fn failed(&self) -> bool {
        let error = self.output.pipeline.bus().and_then(|bus| bus.pop_filtered(&[gst::MessageType::Error]));
        if let Some(error) = error {
            tracing::info!(?error, "media: the sound output failed");
            self.output.failed.store(true, Ordering::Release);
        }
        self.output.failed.load(Ordering::Acquire)
    }

    /// Queues `frames`, several packets a buffer. `queued(start, end)` is told each buffer, and a frame with no data as
    /// one of no length: nothing plays there, and it is passed.
    pub fn enqueue_all(&self, mut frames: &[&CodedFrame], mut queued: impl FnMut(f64, f64)) -> Result<(), VtError> {
        let mut decoder = lock(&self.decoder);
        while let Some(first) = frames.first() {
            let n = crate::audio_queue::batch_len(frames, self.packet_seconds);
            let (batch, rest) = frames.split_at(n.max(1));
            let end = batch.last().map_or(first.pts, |last| last.pts + last.duration);
            if n == 0 {
                queued(end, end);
            } else {
                let mut sound = Vec::new();
                for frame in batch {
                    sound.extend(decoder.decode(frame)?);
                }
                self.output.change(|waiting| waiting.sound.extend(sound));
                queued(first.pts, end);
            }
            frames = rest;
        }
        Ok(())
    }

    /// Takes back what is queued from `time` on, the start of a buffer; what is before plays on. Refused where the
    /// output was given it already.
    pub fn cut_from(&self, time: f64) -> Cut {
        Cut(self.output.change(|waiting| {
            let at = waiting.sound.iter().position(|pcm| pcm.start >= time - 1e-3).unwrap_or(waiting.sound.len());
            let gone = at >= waiting.given;
            if gone {
                waiting.sound.truncate(at);
            }
            gone
        }))
    }
}

impl Drop for AacOutput {
    fn drop(&mut self) {
        let pipeline = self.output.pipeline.clone();
        let down = move || {
            let _ = pipeline.set_state(gst::State::Null);
        };
        if let Err(error) = std::thread::Builder::new().name("media-stop".into()).spawn(down) {
            tracing::warn!(%error, "media: no thread to stop an output on");
        }
    }
}

/// The answer to [`AacOutput::cut_from`].
pub struct Cut(bool);

impl Cut {
    /// Whether what was queued from there on went. Here it is known at once.
    pub fn answer(&self) -> Option<bool> {
        Some(self.0)
    }
}
