//! GStreamer, as the system has it, under a media element with a plain `src`: the counterpart of AVFoundation's
//! `avf.rs`. Nothing is bundled. What plays depends on the plugins installed; a type without its demuxer or decoder is
//! one RustKit does not play.
//!
//! Every byte comes from the engine ([`MediaSource`]), through a source element of our own ([`FeedSrc`]): GStreamer
//! opens no file and no connection for a page.

use crate::source::MediaSource as Source;
pub use crate::source::{MediaSource, CHUNK};
use gstreamer as gst;
use gstreamer::glib;
use gstreamer::prelude::*;
use gstreamer::subclass::prelude::*;
use gstreamer_base::prelude::*;
use gstreamer_base::subclass::base_src::CreateSuccess;
use gstreamer_base::subclass::prelude::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// Whether GStreamer runs here.
pub(crate) fn ready() -> bool {
    static READY: OnceLock<bool> = OnceLock::new();
    *READY.get_or_init(|| match gst::init() {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(%error, "media: GStreamer does not start, nothing plays");
            false
        }
    })
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether an installed element of `kind` takes `caps`.
fn takes(kind: gst::ElementFactoryType, caps: &str) -> bool {
    let Ok(caps) = caps.parse::<gst::Caps>() else { return false };
    gst::ElementFactory::factories_with_type(kind, gst::Rank::Marginal).iter().any(|factory| factory.can_sink_any_caps(&caps))
}

fn decodes(caps: &str) -> bool {
    takes(gst::ElementFactoryType::DECODER, caps)
}

const H264: &str = "video/x-h264";
const AAC: &str = "audio/mpeg, mpegversion=(int)4";
const MP3: &str = "audio/mpeg, mpegversion=(int)1, layer=(int)3";
const VP8: &str = "video/x-vp8";
const VP9: &str = "video/x-vp9";
const OPUS: &str = "audio/x-opus";
const VORBIS: &str = "audio/x-vorbis";
const FLAC: &str = "audio/x-flac";

/// The caps of a codec as the `codecs` parameter names it. `None`: one we do not know.
fn codec_caps(codec: &str) -> Option<&'static str> {
    let codec = codec.trim().to_ascii_lowercase();
    Some(match codec.split('.').next()? {
        "avc1" | "avc3" => H264,
        "hvc1" | "hev1" => "video/x-h265",
        "av01" => "video/x-av1",
        "vp8" | "vp08" => VP8,
        "vp9" | "vp09" => VP9,
        "mp4a" if matches!(codec.as_str(), "mp4a.69" | "mp4a.6b" | "mp4a.40.34") => MP3,
        "mp4a" => AAC,
        "mp3" => MP3,
        "opus" => OPUS,
        "vorbis" => VORBIS,
        "flac" | "fl" => FLAC,
        _ => return None,
    })
}

/// Whether GStreamer can play `mime`, an extended MIME type (`video/mp4; codecs="avc1.42E01E"`): there is a demuxer for
/// the container and a decoder for every codec named. With none named, a decoder for one of the container's usual codecs.
pub fn is_playable_extended_mime_type(mime: &str) -> bool {
    let mut parts = mime.split(';');
    let essence = parts.next().unwrap_or("").trim().to_ascii_lowercase();
    // The demuxer's caps (none: the stream is the codec's own), and the codecs usual in it.
    let (container, usual): (Option<&str>, &[&str]) = match essence.as_str() {
        "video/mp4" | "video/x-m4v" | "video/quicktime" => (Some("video/quicktime"), &[H264]),
        "audio/mp4" | "audio/x-m4a" => (Some("video/quicktime"), &[AAC]),
        "video/webm" => (Some("video/webm"), &[VP8, VP9]),
        "audio/webm" => (Some("audio/webm"), &[OPUS, VORBIS]),
        "application/ogg" | "audio/ogg" | "video/ogg" => (Some("application/ogg"), &[VORBIS, OPUS]),
        "audio/mpeg" | "audio/mp3" => (None, &[MP3]),
        "audio/aac" => (None, &[AAC]),
        "audio/flac" | "audio/x-flac" => (None, &[FLAC]),
        "audio/wav" | "audio/wave" | "audio/x-wav" => (Some("audio/x-wav"), &[]),
        _ => return false,
    };
    if !ready() || container.is_some_and(|caps| !takes(gst::ElementFactoryType::DEMUXER, caps)) {
        return false;
    }
    let codecs = parts.find_map(|part| {
        let (name, value) = part.split_once('=')?;
        name.trim().eq_ignore_ascii_case("codecs").then(|| value.trim().trim_matches('"').to_string())
    });
    match codecs {
        // PCM, which needs no decoder.
        Some(codecs) if usual.is_empty() => codecs.trim() == "1",
        Some(codecs) => codecs.split(',').all(|codec| codec_caps(codec).is_some_and(decodes)),
        None => usual.is_empty() || usual.iter().any(|caps| decodes(caps)),
    }
}

/// What makes a pipeline read its bytes from a [`MediaSource`]. Each pipeline gets a feed of its own.
pub struct Feed {
    pub(crate) source: Arc<Source>,
    state: Mutex<FeedState>,
    changed: Condvar,
}

#[derive(Default)]
struct FeedState {
    cancelled: bool,
    /// The pipeline waits for bytes that are not here.
    waiting: bool,
    /// When it last asked for some.
    asked: Option<Instant>,
}

/// A pipeline that has not settled, waits for nothing and has read nothing for this long never will: a demuxer may come
/// to the end of a broken file without a word.
const STUCK: Duration = Duration::from_secs(5);

/// What a read from a [`Feed`] gave.
enum Read {
    Bytes(Vec<u8>),
    End,
    Failed,
    Stopped,
}

impl Feed {
    pub fn new(source: Arc<Source>) -> Arc<Feed> {
        Arc::new(Feed { source, state: Mutex::default(), changed: Condvar::new() })
    }

    /// Ask for the resource's start, which tells its length.
    pub(crate) fn ask(&self) {
        if !self.known() {
            self.source.want(0, CHUNK);
        }
    }

    /// The resource's length is known, or that it does not come.
    pub(crate) fn known(&self) -> bool {
        self.source.info().is_some() || self.source.failed()
    }

    /// Bytes came, or the fetch failed: a waiting read goes on.
    pub fn bytes_changed(&self) {
        let _state = lock(&self.state);
        self.changed.notify_all();
    }

    /// The pipeline is going away: nothing waits any longer.
    pub(crate) fn cancel(&self) {
        lock(&self.state).cancelled = true;
        self.changed.notify_all();
    }

    pub(crate) fn waiting(&self) -> bool {
        lock(&self.state).waiting
    }

    /// Whether the pipeline that reads from here, which has not settled, never will.
    pub(crate) fn stuck(&self) -> bool {
        let state = lock(&self.state);
        !state.waiting && state.asked.is_some_and(|asked| asked.elapsed() >= STUCK)
    }

    /// Exactly the `length` bytes from `offset`, fewer only at the resource's end. Waits for them, until `stopped`.
    fn read(&self, offset: u64, length: u64, stopped: &AtomicBool) -> Read {
        let mut state = lock(&self.state);
        let read = loop {
            if state.cancelled || stopped.load(Ordering::Acquire) {
                break Read::Stopped;
            }
            if self.source.failed() {
                break Read::Failed;
            }
            match self.source.info() {
                None => self.source.want(0, CHUNK),
                Some((_, total)) if offset >= total => break Read::End,
                Some((_, total)) => {
                    let end = offset.saturating_add(length).min(total);
                    let mut bytes = Vec::with_capacity((end - offset) as usize);
                    let mut at = offset;
                    while let Some(held) = (at < end).then(|| self.source.read(at, end - at)).flatten() {
                        bytes.extend_from_slice(&held);
                        at += held.len() as u64;
                    }
                    if at >= end {
                        break Read::Bytes(bytes);
                    }
                    self.source.want(at, total);
                }
            }
            state.waiting = true;
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        };
        state.waiting = false;
        state.asked = Some(Instant::now());
        read
    }
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct FeedSrc {
        pub(super) feed: OnceLock<Arc<Feed>>,
        stopped: AtomicBool,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for FeedSrc {
        const NAME: &'static str = "RustKitFeedSrc";
        type Type = super::FeedSrc;
        type ParentType = gstreamer_base::BaseSrc;
    }

    impl ObjectImpl for FeedSrc {
        fn constructed(&self) {
            self.parent_constructed();
            self.obj().set_format(gst::Format::Bytes);
        }
    }

    impl GstObjectImpl for FeedSrc {}

    impl ElementImpl for FeedSrc {
        fn metadata() -> Option<&'static gst::subclass::ElementMetadata> {
            static METADATA: OnceLock<gst::subclass::ElementMetadata> = OnceLock::new();
            Some(METADATA.get_or_init(|| {
                gst::subclass::ElementMetadata::new("RustKit's feed", "Source", "The bytes the engine fetched", "HiWave Team")
            }))
        }

        fn pad_templates() -> &'static [gst::PadTemplate] {
            static TEMPLATES: OnceLock<Vec<gst::PadTemplate>> = OnceLock::new();
            TEMPLATES.get_or_init(|| {
                let any = gst::Caps::new_any();
                gst::PadTemplate::new("src", gst::PadDirection::Src, gst::PadPresence::Always, &any).into_iter().collect()
            })
        }
    }

    impl BaseSrcImpl for FeedSrc {
        fn start(&self) -> Result<(), gst::ErrorMessage> {
            Ok(())
        }

        fn stop(&self) -> Result<(), gst::ErrorMessage> {
            Ok(())
        }

        fn is_seekable(&self) -> bool {
            true
        }

        fn size(&self) -> Option<u64> {
            self.feed.get()?.source.total()
        }

        fn create(&self, offset: u64, _: Option<&mut gst::BufferRef>, length: u32) -> Result<CreateSuccess, gst::FlowError> {
            let feed = self.feed.get().ok_or(gst::FlowError::Error)?;
            match feed.read(offset, u64::from(length), &self.stopped) {
                Read::Bytes(bytes) => {
                    let end = offset + bytes.len() as u64;
                    let mut buffer = gst::Buffer::from_mut_slice(bytes);
                    if let Some(buffer) = buffer.get_mut() {
                        buffer.set_offset(offset);
                        buffer.set_offset_end(end);
                    }
                    Ok(CreateSuccess::NewBuffer(buffer))
                }
                Read::End => Err(gst::FlowError::Eos),
                Read::Stopped => Err(gst::FlowError::Flushing),
                Read::Failed => {
                    gst::element_imp_error!(self, gst::ResourceError::Read, ["the fetch failed"]);
                    Err(gst::FlowError::Error)
                }
            }
        }

        fn unlock(&self) -> Result<(), gst::ErrorMessage> {
            self.stopped.store(true, Ordering::Release);
            if let Some(feed) = self.feed.get() {
                feed.bytes_changed();
            }
            Ok(())
        }

        fn unlock_stop(&self) -> Result<(), gst::ErrorMessage> {
            self.stopped.store(false, Ordering::Release);
            Ok(())
        }
    }
}

glib::wrapper! {
    /// A source element over a [`Feed`], read from any offset.
    pub struct FeedSrc(ObjectSubclass<imp::FeedSrc>) @extends gstreamer_base::BaseSrc, gst::Element, gst::Object;
}

/// A decoded stream of the resource.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    Video,
    Audio,
}

/// A pipeline that decodes `feed`'s resource, its first video and its first audio stream into the elements `branch`
/// makes for them, linked in order. With `buffering` it says on its bus how full it is. `None` where GStreamer's own
/// base elements are missing.
pub(crate) fn pipeline(
    feed: &Arc<Feed>,
    buffering: bool,
    branch: impl Fn(Kind, &gst::Caps) -> Option<Vec<gst::Element>> + Send + Sync + 'static,
) -> Option<gst::Pipeline> {
    if !ready() {
        return None;
    }
    let source: FeedSrc = glib::Object::new();
    let _ = source.imp().feed.set(Arc::clone(feed));
    let decode = gst::ElementFactory::make("decodebin").build().ok()?;
    if decode.has_property("force-sw-decoders", None) {
        // Frames are read on the CPU: a hardware decoder's stay in its own memory.
        decode.set_property("force-sw-decoders", true);
    }
    decode.set_property("use-buffering", buffering);
    let pipeline = gst::Pipeline::new();
    pipeline.add_many([source.upcast_ref::<gst::Element>(), &decode]).ok()?;
    source.link(&decode).ok()?;
    let (within, made) = (pipeline.downgrade(), Mutex::new(Vec::new()));
    decode.connect_pad_added(move |_, pad| {
        let (Some(pipeline), Some(caps)) = (within.upgrade(), pad.current_caps()) else { return };
        let kind = match caps.structure(0).map(|s| s.name().as_str()) {
            Some(name) if name.starts_with("video/") => Kind::Video,
            Some(name) if name.starts_with("audio/") => Kind::Audio,
            _ => return,
        };
        let mut made = lock(&made);
        if made.contains(&kind) {
            return;
        }
        let Some(elements) = branch(kind, &caps) else { return };
        let linked = pipeline.add_many(&elements).is_ok()
            && gst::Element::link_many(&elements).is_ok()
            && elements.iter().all(|element| element.sync_state_with_parent().is_ok())
            && elements.first().and_then(|first| first.static_pad("sink")).is_some_and(|sink| pad.link(&sink).is_ok());
        if linked {
            made.push(kind);
        } else {
            tracing::warn!(?kind, "media: a stream could not be linked");
        }
    });
    Some(pipeline)
}

/// Take `pipeline` down, without the caller waiting for its threads.
pub(crate) fn stop(pipeline: gst::Pipeline, feed: &Feed) {
    feed.cancel();
    let down = move || {
        let _ = pipeline.set_state(gst::State::Null);
    };
    if let Err(error) = std::thread::Builder::new().name("media-stop".into()).spawn(down) {
        tracing::warn!(%error, "media: no thread to stop a player on");
    }
}

/// A video stream's display size: its pixels may not be square.
pub(crate) fn display_size(caps: &gst::CapsRef) -> Option<(f64, f64)> {
    let s = caps.structure(0)?;
    let (width, height) = (s.get::<i32>("width").ok()?, s.get::<i32>("height").ok()?);
    let pixel = s.get::<gst::Fraction>("pixel-aspect-ratio").map_or(1.0, |r| f64::from(r.numer()) / f64::from(r.denom().max(1)));
    Some((f64::from(width) * pixel, f64::from(height)))
}

/// Whether the stream's tags say that it is shown on its side.
pub(crate) fn on_its_side(tags: &gst::TagListRef) -> Option<bool> {
    let orientation = tags.get::<gst::tags::ImageOrientation>()?;
    Some(matches!(orientation.get(), "rotate-90" | "rotate-270" | "flip-rotate-90" | "flip-rotate-270"))
}

/// Say what stopped a pipeline: the missing decoder by its name, or the error.
pub(crate) fn log_error(error: &gst::message::Error) {
    tracing::info!(error = %error.error(), "media: not played (no decoder for it, or not media)");
}

/// What a [`Probe`] knows.
#[derive(Debug, Clone, PartialEq)]
pub enum ProbeState {
    /// The resource's metadata is still loading.
    Pending,
    /// The resource plays. `video` is its first video track's display size; `None` for audio only.
    Ready { duration: f64, video: Option<(f64, f64)>, audio: bool },
    /// Not media GStreamer can play here (or not media at all), or the fetch failed.
    Failed,
}

#[derive(Default)]
struct Found {
    video: Option<(f64, f64)>,
    audio: bool,
}

/// One resource's metadata, read by GStreamer from bytes the engine fetches for it.
pub struct Probe {
    feed: Arc<Feed>,
    pipeline: Option<gst::Pipeline>,
    found: Arc<Mutex<Found>>,
    sideways: bool,
    state: Option<ProbeState>,
}

impl Drop for Probe {
    /// The element went, or took another resource.
    fn drop(&mut self) {
        self.finish();
    }
}

impl Probe {
    /// Start loading the metadata of `source`'s resource. Nothing blocks: what GStreamer reads shows up as `source`'s
    /// wants, and [`Probe::poll`] reports.
    pub fn start(source: Arc<Source>) -> Probe {
        let feed = Feed::new(source);
        feed.ask();
        Probe { feed, pipeline: None, found: Arc::default(), sideways: false, state: None }
    }

    /// Bytes came, or the fetch failed.
    pub fn bytes_changed(&self) {
        self.feed.bytes_changed();
    }

    /// The probe's state now. Once out of `Pending` it does not change.
    pub fn poll(&mut self) -> ProbeState {
        if let Some(state) = &self.state {
            return state.clone();
        }
        let state = self.read();
        if state != ProbeState::Pending {
            self.state = Some(state.clone());
            self.finish();
        }
        state
    }

    fn finish(&mut self) {
        match self.pipeline.take() {
            Some(pipeline) => stop(pipeline, &self.feed),
            None => self.feed.cancel(),
        }
    }

    fn read(&mut self) -> ProbeState {
        if self.feed.source.failed() {
            return ProbeState::Failed;
        }
        // The first response says how long the resource is, which the source element has to know from the start.
        if !self.feed.known() {
            return ProbeState::Pending;
        }
        if self.pipeline.is_none() {
            let found = Arc::clone(&self.found);
            let pipeline = pipeline(&self.feed, false, move |kind, caps| {
                match kind {
                    Kind::Video => lock(&found).video = display_size(caps),
                    Kind::Audio => lock(&found).audio = true,
                }
                Some(vec![gst::ElementFactory::make("fakesink").property("sync", false).build().ok()?])
            });
            let Some(pipeline) = pipeline else { return ProbeState::Failed };
            let started = pipeline.set_state(gst::State::Paused).is_ok();
            self.pipeline = Some(pipeline);
            if !started {
                return ProbeState::Failed;
            }
        }
        let Some(pipeline) = &self.pipeline else { return ProbeState::Failed };
        let Some(bus) = pipeline.bus() else { return ProbeState::Failed };
        while let Some(message) = bus.pop() {
            match message.view() {
                gst::MessageView::Error(error) => {
                    log_error(error);
                    return ProbeState::Failed;
                }
                gst::MessageView::Tag(tag) => self.sideways = on_its_side(&tag.tags()).unwrap_or(self.sideways),
                gst::MessageView::AsyncDone(_) => {
                    let Some(duration) = pipeline.query_duration::<gst::ClockTime>() else { return ProbeState::Failed };
                    let found = lock(&self.found);
                    let video = found.video.map(|(w, h)| if self.sideways { (h, w) } else { (w, h) });
                    if video.is_none() && !found.audio {
                        return ProbeState::Failed;
                    }
                    return ProbeState::Ready { duration: duration.nseconds() as f64 / 1e9, video, audio: found.audio };
                }
                _ => {}
            }
        }
        if self.feed.stuck() {
            tracing::info!("media: not played (the file ends before its media does)");
            return ProbeState::Failed;
        }
        ProbeState::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!("{}/../../fixtures/media/{name}", env!("CARGO_MANIFEST_DIR"))).expect("fixture")
    }

    /// Play the engine: answer the probe's wants from `resource`, as a server with ranges would.
    fn settle(resource: &[u8]) -> ProbeState {
        let source = MediaSource::new();
        let mut probe = Probe::start(source.clone());
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(20) {
            let wants = source.take_wants(1 << 20);
            for (start, end) in &wants {
                let end = (*end).min(start + CHUNK).min(resource.len() as u64);
                source.set_info(Some("video/mp4".into()), resource.len() as u64);
                source.add(*start, Bytes::copy_from_slice(&resource[*start as usize..end as usize]));
            }
            if !wants.is_empty() {
                probe.bytes_changed();
            }
            let state = probe.poll();
            if state != ProbeState::Pending {
                return state;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("the probe never answered");
    }

    #[test]
    fn what_plays_follows_the_plugins_installed() {
        assert!(is_playable_extended_mime_type("video/mp4; codecs=\"avc1.42E01E, mp4a.40.2\""));
        assert!(is_playable_extended_mime_type("audio/mp4; codecs=\"mp4a.40.2\""));
        assert!(is_playable_extended_mime_type("video/mp4"));
        assert!(is_playable_extended_mime_type("audio/mpeg"));
        assert!(!is_playable_extended_mime_type("video/mp4; codecs=\"avc1.42E01E, what.1\""));
        assert!(!is_playable_extended_mime_type("video/x-unknown"));
    }

    #[test]
    fn a_resources_size_and_length_are_read() {
        let ProbeState::Ready { duration, video, audio } = settle(&fixture("size-32x24.mp4")) else { panic!("not read") };
        assert_eq!((video, audio), (Some((32.0, 24.0)), false));
        assert!(duration > 0.0 && duration < 60.0, "{duration}");
    }

    #[test]
    fn what_is_not_media_fails() {
        assert_eq!(settle(&[b'x'; 5000]), ProbeState::Failed);
        assert_eq!(settle(&fixture("size-32x24.mp4")[..200]), ProbeState::Failed);
    }

    #[test]
    fn a_failed_fetch_fails_the_probe() {
        let source = MediaSource::new();
        let mut probe = Probe::start(source.clone());
        assert_eq!(probe.poll(), ProbeState::Pending);
        source.fail();
        probe.bytes_changed();
        assert_eq!(probe.poll(), ProbeState::Failed);
    }

    /// A read waits for its bytes, and for nothing once it is stopped.
    #[test]
    fn a_waiting_read_ends_when_the_feed_is_cancelled() {
        let source = MediaSource::new();
        source.set_info(None, 100);
        let feed = Feed::new(source);
        let reader = std::thread::spawn({
            let feed = Arc::clone(&feed);
            move || matches!(feed.read(0, 10, &AtomicBool::new(false)), Read::Stopped)
        });
        while !feed.waiting() {
            std::thread::yield_now();
        }
        feed.cancel();
        assert!(reader.join().expect("ends"));
        assert!(!feed.waiting());
    }
}
