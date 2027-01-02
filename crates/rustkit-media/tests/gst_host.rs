//! The `MediaHost` on GStreamer, driven as the engine drives it: commands, the bytes the players ask for, snapshots.
//! What a player shows and says is what `media_host.rs` pins for macOS, against the same file.
#![cfg(target_os = "linux")]

use bytes::Bytes;
use rustkit_media::avf::{Feed, MediaSource, CHUNK};
use rustkit_media::gst_host::GstHost;
use rustkit_media::host::{next_player_id, Command, ItemStatus, MediaBackend, PlayerId, RgbaFrame, Snapshot, VideoFrames};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Far past what a busy machine needs: it only ends a test whose event never comes.
const NEVER: Duration = Duration::from_secs(30);

struct Rig {
    host: GstHost,
    player: PlayerId,
    frames: Arc<VideoFrames>,
    source: Arc<MediaSource>,
    feed: Arc<Feed>,
    resource: Vec<u8>,
    last: Snapshot,
}

impl Rig {
    fn new() -> Rig {
        let source = MediaSource::new();
        let resource = std::fs::read(format!("{}/../../fixtures/media/color-steps.mp4", env!("CARGO_MANIFEST_DIR"))).expect("fixture");
        let rig = Rig {
            host: GstHost::new(),
            player: next_player_id(),
            frames: VideoFrames::new(),
            feed: Feed::new(source.clone()),
            source,
            resource,
            last: Snapshot::default(),
        };
        let player = rig.player;
        rig.host.send(Command::Create { player, frames: rig.frames.clone() });
        rig.host.send(Command::Volume { player, volume: 0.0 });
        rig.host.send(Command::Load { player, feed: rig.feed.clone() });
        rig
    }

    fn tick(&mut self) {
        let wants = self.source.take_wants(u64::MAX);
        let total = self.resource.len() as u64;
        for (start, end) in &wants {
            let end = (*end).min(start + CHUNK).min(total);
            self.source.set_info(Some("video/mp4".into()), total);
            if *start < end {
                self.source.add(*start, Bytes::copy_from_slice(&self.resource[*start as usize..end as usize]));
            }
        }
        if !wants.is_empty() {
            self.feed.bytes_changed();
        }
        if let Some(last) = self.host.drain(self.player).pop() {
            self.last = last;
        }
    }

    fn until(&mut self, what: &str, done: impl Fn(&Snapshot) -> bool) -> Snapshot {
        let started = Instant::now();
        while started.elapsed() < NEVER {
            self.tick();
            if done(&self.last) {
                return self.last.clone();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("{what}: never; the last snapshot {:?}", self.last);
    }

    fn frame(&mut self, what: &str) -> RgbaFrame {
        let started = Instant::now();
        while started.elapsed() < NEVER {
            self.tick();
            if let Some(frame) = self.frames.pull() {
                return frame;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("{what}: no picture");
    }

    fn seek(&mut self, time: f64) -> Snapshot {
        let seeks = self.last.seeks;
        self.host.send(Command::Seek { player: self.player, time });
        self.until("the seek", |s| s.seeks > seeks)
    }
}

/// A paused video that never played shows its first picture, red in this file.
#[test]
fn a_loaded_video_shows_its_first_picture_and_stays_paused() {
    let mut rig = Rig::new();
    let ready = rig.until("ready", |s| s.status == ItemStatus::Ready);
    assert!(ready.paused && !ready.ended && ready.current_time < 0.05, "{ready:?}");
    assert!(ready.duration.is_some_and(|d| d > 0.5), "{ready:?}");
    let frame = rig.frame("the first");
    assert_eq!(ready.natural_size, Some((f64::from(frame.width), f64::from(frame.height))));
    let [r, g, b] = frame.pixel_rgb(frame.width / 2, frame.height / 2);
    assert!(r > 200 && g < 40 && b < 40, "{r} {g} {b}");
    let later = rig.until("the loaded range", |s| !s.loaded.is_empty());
    assert!(later.loaded[0].0 == 0.0, "{later:?}");
}

#[test]
fn it_plays_to_its_end_and_again_after_a_seek() {
    let mut rig = Rig::new();
    let player = rig.player;
    let duration = rig.until("ready", |s| s.status == ItemStatus::Ready).duration.expect("a duration");
    rig.host.send(Command::Rate { player, rate: 4.0 });
    rig.host.send(Command::Play { player });
    rig.until("playing", |s| !s.paused && s.current_time > 0.1);
    let end = rig.until("the end", |s| s.ended);
    assert!(end.paused && (end.current_time - duration).abs() < 1e-3, "{end:?}");
    let back = rig.seek(0.0);
    assert!(!back.ended && back.current_time < 0.1, "{back:?}");
    rig.host.send(Command::Play { player });
    rig.until("playing again", |s| !s.ended && s.current_time > 0.1);
}

/// A paused video shows the picture of where it was sought to, and a seek past the end stops there.
#[test]
fn a_seek_shows_the_picture_there() {
    let mut rig = Rig::new();
    let duration = rig.until("ready", |s| s.status == ItemStatus::Ready).duration.expect("a duration");
    let first = rig.frame("the first");
    let to = duration * 0.9;
    let there = rig.seek(to);
    assert!((there.current_time - to).abs() < 0.1 && there.paused, "{there:?}");
    let then = rig.frame("the one there");
    let middle = |f: &RgbaFrame| f.pixel_rgb(f.width / 2, f.height / 2);
    assert_ne!(middle(&first), middle(&then));
    assert!(rig.seek(duration + 100.0).current_time <= duration + 1e-3);
}

/// Every command is answered, in number, and a player that is gone says nothing.
#[test]
fn commands_are_counted_and_a_destroyed_player_is_silent() {
    let mut rig = Rig::new();
    let player = rig.player;
    rig.host.send(Command::Pause { player });
    rig.until("four answers", |s| s.answered == 4);
    rig.host.send(Command::Destroy { player });
    rig.host.send(Command::Play { player });
    let other = next_player_id();
    rig.host.send(Command::Create { player: other, frames: VideoFrames::new() });
    let started = Instant::now();
    while rig.host.drain(other).is_empty() {
        assert!(started.elapsed() < NEVER);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(rig.host.drain(player).is_empty());
}

/// A file that is not media fails, and its seeks do not hang.
#[test]
fn what_is_not_media_fails() {
    let mut rig = Rig::new();
    rig.resource = vec![b'x'; 5000];
    rig.until("the failure", |s| s.status == ItemStatus::Failed);
    rig.seek(1.0);
}
