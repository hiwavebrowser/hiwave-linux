//! GStreamer decode of MediaSource's coded video frames: the counterpart of VideoToolbox's `vt.rs`. The elements have no
//! source and no thread: a frame is handed to the decoder on the caller's thread and its pictures are there when the
//! call returns.

use crate::avf::{lock, ready};
use crate::gst_host::picture;
use crate::host::RgbaFrame;
use crate::mse::CodedFrame;
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::AppSink;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// Why a decoder could not be made or a frame not decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VtError {
    /// The configuration record is cut short or has no parameter sets.
    BadConfig,
    /// This step failed in GStreamer (the number says nothing here).
    Os(&'static str, i32),
}

const H264: &str = "avdec_h264";
const HEVC: &str = "avdec_h265";

/// Whether the element `name` is installed.
fn installed(name: &'static str) -> bool {
    static KNOWN: OnceLock<Mutex<HashMap<&'static str, bool>>> = OnceLock::new();
    ready() && *lock(KNOWN.get_or_init(Mutex::default)).entry(name).or_insert_with(|| gst::ElementFactory::find(name).is_some())
}

/// Whether a MediaSource's H.264 decodes here.
pub fn decodes_h264() -> bool {
    installed(H264) && installed("videoconvert")
}

/// A video decoder (H.264 or HEVC) for one stream configuration.
pub struct VideoDecoder {
    pipeline: gst::Pipeline,
    input: gst::Pad,
    output: AppSink,
    caps: gst::Caps,
    /// What the times beside the frames count from.
    clock: gst::Caps,
    /// The frames decoded from the last sync frame on. Draining a decoder makes it forget them, and a later frame of
    /// theirs needs them again.
    group: Vec<CodedFrame>,
    drained: bool,
}

/// The parameter sets an AVCDecoderConfigurationRecord holds (ISO 14496-15 §5.3.3.1): at least an SPS and a PPS, whole.
fn avcc_is_whole(avcc: &[u8]) -> bool {
    let sets = || {
        let (mut at, mut sets) = (5, 0);
        for mask in [0x1f, 0xff] {
            let count = *avcc.get(at)? & mask;
            at += 1;
            for _ in 0..count {
                let length = u16::from_be_bytes([*avcc.get(at)?, *avcc.get(at + 1)?]);
                at += 2 + usize::from(length);
                avcc.get(..at)?;
                sets += 1;
            }
        }
        Some(sets)
    };
    sets().is_some_and(|sets| sets >= 2)
}

/// The same of an HEVCDecoderConfigurationRecord (§8.3.3.1.2): VPS, SPS and PPS.
fn hvcc_is_whole(hvcc: &[u8]) -> bool {
    let sets = || {
        let (mut at, mut sets) = (23, 0);
        for _ in 0..*hvcc.get(22)? {
            let count = u16::from_be_bytes([*hvcc.get(at + 1)?, *hvcc.get(at + 2)?]);
            at += 3;
            for _ in 0..count {
                let length = u16::from_be_bytes([*hvcc.get(at)?, *hvcc.get(at + 1)?]);
                at += 2 + usize::from(length);
                hvcc.get(..at)?;
                sets += 1;
            }
        }
        Some(sets)
    };
    sets().is_some_and(|sets| sets >= 3)
}

fn time(seconds: f64) -> gst::ClockTime {
    gst::ClockTime::from_useconds((seconds.max(0.0) * 1e6).round() as u64)
}

impl VideoDecoder {
    /// A decoder for the H.264 stream `avcc` (the `avcC` box's payload) configures.
    pub fn h264(avcc: &[u8]) -> Result<VideoDecoder, VtError> {
        if !avcc_is_whole(avcc) {
            return Err(VtError::BadConfig);
        }
        Self::new(H264, "video/x-h264", "avc", &crate::h264_config::whole(avcc))
    }

    /// A decoder for the HEVC stream `hvcc` (the `hvcC` box's payload) configures.
    pub fn hevc(hvcc: &[u8]) -> Result<VideoDecoder, VtError> {
        if !hvcc_is_whole(hvcc) {
            return Err(VtError::BadConfig);
        }
        Self::new(HEVC, "video/x-h265", "hvc1", hvcc)
    }

    fn new(element: &'static str, media: &str, format: &str, config: &[u8]) -> Result<VideoDecoder, VtError> {
        let failed = |step| move |_| VtError::Os(step, 0);
        if !installed(element) {
            return Err(VtError::Os("no decoder", 0));
        }
        let decoder = gst::ElementFactory::make(element).build().map_err(failed("decoder"))?;
        // A picture comes out as soon as its order is known, and the first frame that does not decode is an error.
        for (name, value) in [("max-threads", "1"), ("max-errors", "0")] {
            if decoder.has_property(name, None) {
                decoder.set_property_from_str(name, value);
            }
        }
        let convert = gst::ElementFactory::make("videoconvert").build().map_err(failed("videoconvert"))?;
        let bgra = gst::Caps::builder("video/x-raw").field("format", "BGRA").build();
        let output = AppSink::builder().caps(&bgra).sync(false).async_(false).build();
        // The end of the stream passes through: what came before it is taken after the call, on this same thread.
        output.set_property("wait-on-eos", false);
        let pipeline = gst::Pipeline::new();
        let elements = [&decoder, &convert, output.upcast_ref::<gst::Element>()];
        pipeline.add_many(elements).map_err(failed("add"))?;
        gst::Element::link_many(elements).map_err(failed("link"))?;
        pipeline.set_state(gst::State::Playing).map_err(|_| VtError::Os("start", 0))?;
        let input = decoder.static_pad("sink").ok_or(VtError::Os("sink", 0))?;
        let caps = gst::Caps::builder(media)
            .field("stream-format", format)
            .field("alignment", "au")
            .field("codec_data", gst::Buffer::from_slice(config.to_vec()))
            .build();
        let this = VideoDecoder { pipeline, input, output, caps, clock: gst::Caps::new_empty_simple("timestamp/x-rustkit-media"), group: Vec::new(), drained: false };
        if !this.input.send_event(gst::event::StreamStart::new("mse")) || !this.begin() {
            return Err(VtError::Os("caps", 0));
        }
        Ok(this)
    }

    /// Tell the decoder its stream, at the start and after a flush.
    fn begin(&self) -> bool {
        self.input.send_event(gst::event::Caps::new(&self.caps))
            && self.input.send_event(gst::event::Segment::new(&gst::FormattedSegment::<gst::ClockTime>::new()))
    }

    /// Decodes `frame` (length-prefixed NAL units, as MP4 stores them) and returns the pictures it produced, with their
    /// presentation times in seconds. Data that does not decode is an error.
    pub fn decode(&mut self, frame: &CodedFrame) -> Result<Vec<(f64, RgbaFrame)>, VtError> {
        self.decode_since(frame, None)
    }

    /// Like [`Self::decode`], without the pictures before `min_pts`.
    pub fn decode_since(&mut self, frame: &CodedFrame, min_pts: Option<f64>) -> Result<Vec<(f64, RgbaFrame)>, VtError> {
        self.decode_batch_since(&[frame], min_pts)
    }

    /// Decodes several frames, in decode order.
    pub fn decode_batch_since(&mut self, frames: &[&CodedFrame], min_pts: Option<f64>) -> Result<Vec<(f64, RgbaFrame)>, VtError> {
        let mut pictures = Vec::new();
        for frame in frames {
            if frame.sync {
                self.group.clear();
            } else if self.drained {
                for before in std::mem::take(&mut self.group) {
                    self.feed(&before)?;
                    self.group.push(before);
                }
                // Their pictures are out already.
                self.take(Some(f64::INFINITY))?;
            }
            let again: Vec<f64> = if self.drained { self.group.iter().map(|f| f.pts).collect() } else { Vec::new() };
            self.drained = false;
            self.feed(frame)?;
            self.group.push((*frame).clone());
            pictures.extend(self.take(min_pts)?.into_iter().filter(|(pts, _)| !again.iter().any(|p| (p - pts).abs() < 1e-5)));
        }
        Ok(pictures)
    }

    /// Gives the pictures held back for their order (at a group's end, or before a seek), without those before `min_pts`.
    pub fn finish_delayed_frames(&mut self, min_pts: Option<f64>) -> Result<Vec<(f64, RgbaFrame)>, VtError> {
        if self.group.is_empty() || self.drained {
            return Ok(Vec::new());
        }
        self.input.send_event(gst::event::Eos::new());
        let pictures = self.take(min_pts);
        self.input.send_event(gst::event::FlushStart::new());
        self.input.send_event(gst::event::FlushStop::new(true));
        self.drained = true;
        if !self.begin() {
            return Err(VtError::Os("flush", 0));
        }
        pictures
    }

    fn feed(&self, frame: &CodedFrame) -> Result<(), VtError> {
        let mut buffer = gst::Buffer::from_slice(std::sync::Arc::clone(&frame.data));
        if let Some(buffer) = buffer.get_mut() {
            // The time goes beside the frame, not as its timestamp: the decoder would put timestamps in order, and the
            // engine wants each picture under the time its frame had.
            gst::ReferenceTimestampMeta::add(buffer, &self.clock, time(frame.pts), gst::ClockTime::NONE);
            if !frame.sync {
                buffer.set_flags(gst::BufferFlags::DELTA_UNIT);
            }
        }
        self.input.chain(buffer).map(|_| ()).map_err(|_| VtError::Os("decode", 0))
    }

    /// The pictures that came out, and whether anything went wrong.
    fn take(&self, min_pts: Option<f64>) -> Result<Vec<(f64, RgbaFrame)>, VtError> {
        let bus = self.pipeline.bus().ok_or(VtError::Os("bus", 0))?;
        let mut pictures = Vec::new();
        while let Some(sample) = self.output.try_pull_sample(gst::ClockTime::ZERO) {
            let time = sample.buffer().and_then(|buffer| buffer.iter_meta::<gst::ReferenceTimestampMeta>().next().map(|meta| meta.timestamp()));
            let Some(pts) = time else { return Err(VtError::Os("time", 0)) };
            let pts = pts.nseconds() as f64 / 1e9;
            if min_pts.is_some_and(|least| pts < least) {
                continue;
            }
            pictures.push((pts, picture(&sample).ok_or(VtError::Os("picture", 0))?));
        }
        match bus.pop_filtered(&[gst::MessageType::Error]) {
            Some(_) => Err(VtError::Os("decode", 0)),
            None => Ok(pictures),
        }
    }
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}
