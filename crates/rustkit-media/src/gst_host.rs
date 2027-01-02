//! The `MediaHost` on GStreamer: the players of every view, on one thread of their own. It runs the engine's
//! [`Command`]s and answers with [`Snapshot`]s; the contract is [`crate::host`]'s, and so is the rule that the engine
//! decides and the host only reads and obeys.

use crate::avf::{display_size, log_error, on_its_side, pipeline, stop, Feed, Kind};
use crate::host::{copy_bgra_tight, Command, FramePuller, ItemStatus, MediaBackend, PlayerId, RgbaFrame, Snapshot, VideoFrames};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app::{AppSink, AppSinkCallbacks};
use gstreamer_video::{VideoFrameRef, VideoInfo};
use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How often a player is read while it loads or seeks, and while it plays.
const POLL_FAST: Duration = Duration::from_millis(16);
const POLL_PLAYING: Duration = Duration::from_millis(50);
/// A pipeline that says it lacks data is believed for this long after the last byte it waited for came.
const BUFFERING_PATIENCE: Duration = Duration::from_millis(500);

type Outbox = Arc<Mutex<HashMap<PlayerId, Vec<Snapshot>>>>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The host. Its players stop with the last handle to it.
pub struct GstHost {
    commands: Mutex<Option<Sender<Command>>>,
    outbox: Outbox,
}

impl Default for GstHost {
    fn default() -> Self {
        let (tx, commands) = mpsc::channel();
        let outbox = Outbox::default();
        let players = Players { players: HashMap::new(), outbox: Arc::clone(&outbox) };
        let started = std::thread::Builder::new().name("media-host".into()).spawn(move || players.run(&commands));
        if let Err(error) = &started {
            tracing::warn!(%error, "media: the host has no thread, nothing plays");
        }
        GstHost { commands: Mutex::new(started.is_ok().then_some(tx)), outbox }
    }
}

impl GstHost {
    pub fn new() -> GstHost {
        GstHost::default()
    }
}

impl MediaBackend for GstHost {
    fn send(&self, command: Command) {
        if let Some(commands) = &*lock(&self.commands) {
            let _ = commands.send(command);
        }
    }

    fn drain(&self, player: PlayerId) -> Vec<Snapshot> {
        lock(&self.outbox).remove(&player).unwrap_or_default()
    }
}

/// What a player's streaming threads leave for the host and the engine.
#[derive(Default)]
struct Shown {
    /// The newest picture, until the engine takes it.
    picture: Mutex<Option<gst::Sample>>,
    size: Mutex<Option<(f64, f64)>>,
    volume: Mutex<Option<gst::Element>>,
}

struct Puller(Arc<Shown>);

impl FramePuller for Puller {
    fn pull(&self) -> Option<RgbaFrame> {
        let sample = lock(&self.0.picture).take()?;
        let info = VideoInfo::from_caps(sample.caps()?).ok()?;
        let frame = VideoFrameRef::from_buffer_ref_readable(sample.buffer()?, &info).ok()?;
        let (width, height) = (info.width() as usize, info.height() as usize);
        let stride = usize::try_from(*frame.plane_stride().first()?).ok()?;
        let bytes = frame.plane_data(0).ok()?;
        // The last row may end without its padding.
        if width == 0 || height == 0 || stride < width * 4 || bytes.len() < stride * (height - 1) + width * 4 {
            return None;
        }
        Some(RgbaFrame { width: info.width(), height: info.height(), rgba: copy_bgra_tight(bytes, width, height, stride), bgra: true })
    }
}

/// An item: a pipeline over its feed.
struct Item {
    pipeline: gst::Pipeline,
    feed: Arc<Feed>,
    status: ItemStatus,
    /// Its first picture or sound is there.
    prerolled: bool,
    /// The state the pipeline was last asked for.
    asked: gst::State,
    /// The rate its segment has.
    rate: f64,
    sideways: bool,
    /// Played to its end, and not sought since.
    ended: bool,
    /// Data ran out, and since when its feed has waited for none.
    buffering: bool,
    idle_since: Option<Instant>,
}

struct Player {
    shown: Arc<Shown>,
    /// A feed whose resource's length is not known yet: a pipeline has to know it from the start.
    coming: Option<Arc<Feed>>,
    item: Option<Item>,
    answered: u64,
    /// Whether script asked to play, at which rate and how loud.
    playing: bool,
    rate: f64,
    volume: f64,
    /// Seeks sent and completed; the seek under way (how many it settles) and where the newest waiting one goes.
    sent: u64,
    done: u64,
    seeking: Option<(u64, f64)>,
    wanted: Option<f64>,
    read_at: Instant,
}

struct Players {
    players: HashMap<PlayerId, Player>,
    outbox: Outbox,
}

impl Players {
    fn run(mut self, commands: &Receiver<Command>) {
        loop {
            let wait = self.players.values().filter_map(Player::next_read).min();
            let command = match wait {
                Some(wait) => commands.recv_timeout(wait),
                None => commands.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match command {
                Ok(command) => self.obey(command),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            let due: Vec<PlayerId> =
                self.players.iter().filter(|(_, p)| p.next_read().is_some_and(|wait| wait.is_zero())).map(|(id, _)| *id).collect();
            for id in due {
                self.report(id);
            }
        }
        for player in self.players.values_mut() {
            player.unload();
        }
    }

    fn obey(&mut self, command: Command) {
        let id = command.player();
        if let Command::Destroy { .. } = command {
            if let Some(mut player) = self.players.remove(&id) {
                player.unload();
            }
            lock(&self.outbox).remove(&id);
            return;
        }
        if let Command::Create { frames, .. } = &command {
            self.players.insert(id, Player::new(frames));
        }
        let Some(player) = self.players.get_mut(&id) else { return };
        match command {
            Command::Create { .. } | Command::Destroy { .. } => {}
            Command::Load { feed, .. } => player.load(feed),
            Command::Play { .. } => player.playing = true,
            Command::Pause { .. } => player.playing = false,
            Command::Rate { rate, .. } => player.rate = if rate.is_finite() { rate.max(0.0) } else { 1.0 },
            Command::Volume { volume, .. } => player.volume = volume.clamp(0.0, 1.0),
            Command::Seek { time, .. } => {
                player.sent += 1;
                player.wanted = Some(if time.is_finite() { time.max(0.0) } else { 0.0 });
            }
        }
        player.answered += 1;
        self.report(id);
    }

    fn report(&mut self, id: PlayerId) {
        let Some(player) = self.players.get_mut(&id) else { return };
        player.listen();
        player.settle();
        player.read_at = Instant::now();
        let snapshot = player.read(id);
        lock(&self.outbox).entry(id).or_default().push(snapshot);
    }
}

fn seconds(time: gst::ClockTime) -> f64 {
    time.nseconds() as f64 / 1e9
}

impl Player {
    fn new(frames: &VideoFrames) -> Player {
        let shown = Arc::<Shown>::default();
        frames.attach(Box::new(Puller(Arc::clone(&shown))));
        Player {
            shown,
            coming: None,
            item: None,
            answered: 0,
            playing: false,
            rate: 1.0,
            volume: 1.0,
            sent: 0,
            done: 0,
            seeking: None,
            wanted: None,
            read_at: Instant::now(),
        }
    }

    /// How long until it is read without being told anything; `None`: not at all.
    fn next_read(&self) -> Option<Duration> {
        let every = match &self.item {
            None if self.coming.is_some() => POLL_FAST,
            None => return None,
            Some(item) => match item.status {
                ItemStatus::Loading => POLL_FAST,
                ItemStatus::Ready if self.seeking.is_some() => POLL_FAST,
                ItemStatus::Ready if self.playing && !item.ended => POLL_PLAYING,
                _ => return None,
            },
        };
        Some(every.saturating_sub(self.read_at.elapsed()))
    }

    fn unload(&mut self) {
        self.coming = None;
        if let Some(item) = self.item.take() {
            stop(item.pipeline, &item.feed);
        }
        *lock(&self.shown.picture) = None;
        *lock(&self.shown.size) = None;
        *lock(&self.shown.volume) = None;
    }

    fn load(&mut self, feed: Arc<Feed>) {
        self.unload();
        // Seeks of the item that went are over.
        self.done = self.sent;
        (self.seeking, self.wanted) = (None, None);
        feed.ask();
        self.coming = Some(feed);
    }

    fn start(&mut self, feed: Arc<Feed>) {
        let shown = Arc::clone(&self.shown);
        let Some(pipeline) = pipeline(&feed, true, move |kind, caps| branch(kind, caps, &shown)) else {
            tracing::warn!("media: GStreamer's base plugins are missing, nothing plays");
            return;
        };
        let started = pipeline.set_state(gst::State::Paused).is_ok();
        self.item = Some(Item {
            pipeline,
            feed,
            status: if started { ItemStatus::Loading } else { ItemStatus::Failed },
            prerolled: false,
            asked: gst::State::Paused,
            rate: 1.0,
            sideways: false,
            ended: false,
            buffering: false,
            idle_since: None,
        });
    }

    /// What the pipeline said since the last time.
    fn listen(&mut self) {
        if let Some(feed) = self.coming.take_if(|feed| feed.known()) {
            self.start(feed);
        }
        let Some(item) = &mut self.item else { return };
        let Some(bus) = item.pipeline.bus() else { return };
        while let Some(message) = bus.pop() {
            match message.view() {
                gst::MessageView::Error(error) => {
                    log_error(error);
                    item.status = ItemStatus::Failed;
                }
                gst::MessageView::AsyncDone(_) => {
                    item.prerolled = true;
                    if let Some((settles, _)) = self.seeking.take() {
                        self.done += settles;
                    }
                }
                gst::MessageView::Eos(_) => item.ended = true,
                gst::MessageView::Buffering(level) => {
                    item.buffering = level.percent() < 100;
                    item.idle_since = None;
                }
                gst::MessageView::Tag(tag) => item.sideways = on_its_side(&tag.tags()).unwrap_or(item.sideways),
                gst::MessageView::Latency(_) => {
                    let _ = item.pipeline.recalculate_latency();
                }
                _ => {}
            }
        }
        if item.status == ItemStatus::Loading {
            // Ready with its duration known, which can come a moment after the first picture.
            if item.prerolled && item.pipeline.query_duration::<gst::ClockTime>().is_some() {
                item.status = ItemStatus::Ready;
            } else if item.feed.stuck() {
                item.status = if item.prerolled { ItemStatus::Ready } else { ItemStatus::Failed };
            }
        }
        // It may ask for more than a resource has left to give: with nothing to wait for it goes on.
        if item.buffering {
            if item.feed.waiting() {
                item.idle_since = None;
            } else if item.idle_since.get_or_insert_with(Instant::now).elapsed() >= BUFFERING_PATIENCE {
                item.buffering = false;
            }
        }
    }

    /// Bring the pipeline to what was asked of the player.
    fn settle(&mut self) {
        if let Some(volume) = &*lock(&self.shown.volume) {
            volume.set_property("volume", self.volume);
        }
        let Some(item) = &mut self.item else { return };
        if item.status == ItemStatus::Failed {
            // Nothing is under way any more.
            self.done = self.sent;
            (self.seeking, self.wanted) = (None, None);
            return;
        }
        if item.status != ItemStatus::Ready || self.seeking.is_some() {
            return;
        }
        let rate = if self.rate > 0.0 { self.rate } else { item.rate };
        let position = |pipeline: &gst::Pipeline| pipeline.query_position::<gst::ClockTime>().map_or(0.0, seconds);
        let (target, settles) = match self.wanted.take() {
            Some(time) => (Some(time), self.sent - self.done),
            // A rate is a segment's: the pipeline takes a new one from where it is.
            None if rate != item.rate && !item.ended => (Some(position(&item.pipeline)), 0),
            None => (None, 0),
        };
        if let Some(time) = target {
            let end = item.pipeline.query_duration::<gst::ClockTime>().map_or(f64::MAX, seconds);
            let time = time.min(end);
            let flags = gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE;
            let at = gst::ClockTime::from_nseconds((time * 1e9) as u64);
            let asked = item.pipeline.seek(rate, flags, gst::SeekType::Set, at, gst::SeekType::None, gst::ClockTime::NONE);
            item.rate = rate;
            match asked {
                Ok(()) => {
                    item.ended = false;
                    self.seeking = Some((settles, time));
                }
                Err(error) => {
                    tracing::info!(%error, "media: a seek was refused");
                    self.done += settles;
                }
            }
        }
        let state = if self.playing && self.rate > 0.0 && !item.ended && !item.buffering { gst::State::Playing } else { gst::State::Paused };
        if state != item.asked {
            item.asked = state;
            if item.pipeline.set_state(state).is_err() {
                item.status = ItemStatus::Failed;
            }
        }
    }

    fn read(&self, id: PlayerId) -> Snapshot {
        let mut snapshot = Snapshot {
            player: id,
            answered: self.answered,
            paused: !self.playing || self.rate <= 0.0,
            seeks: self.done,
            ..Snapshot::default()
        };
        if self.coming.is_some() {
            snapshot.status = ItemStatus::Loading;
        }
        let Some(item) = &self.item else { return snapshot };
        snapshot.status = item.status;
        if item.status != ItemStatus::Ready {
            return snapshot;
        }
        snapshot.duration = item.pipeline.query_duration::<gst::ClockTime>().map(seconds);
        snapshot.ended = item.ended && self.playing;
        snapshot.paused |= item.ended;
        snapshot.waiting = self.playing && item.buffering;
        snapshot.current_time = match (self.seeking, item.ended, snapshot.duration) {
            (Some((_, target)), _, _) => target,
            (None, true, Some(duration)) => duration,
            _ => item.pipeline.query_position::<gst::ClockTime>().map_or(0.0, seconds),
        };
        snapshot.natural_size = lock(&self.shown.size).map(|(w, h)| if item.sideways { (h, w) } else { (w, h) });
        // The held bytes as times, as if every second took as many.
        if let (Some(duration), Some(total)) = (snapshot.duration, item.feed.source.total().filter(|total| *total > 0)) {
            let time = |at: u64| at.min(total) as f64 / total as f64 * duration;
            snapshot.loaded = item.feed.source.spans().into_iter().map(|(from, to)| (time(from), time(to))).collect();
        }
        snapshot
    }
}

fn make(name: &str) -> Option<gst::Element> {
    gst::ElementFactory::make(name).build().ok()
}

/// The elements a decoded stream goes through: pictures to the engine, sound to the system's output.
fn branch(kind: Kind, caps: &gst::Caps, shown: &Arc<Shown>) -> Option<Vec<gst::Element>> {
    match kind {
        Kind::Video => {
            *lock(&shown.size) = display_size(caps);
            let bgra = gst::Caps::builder("video/x-raw").field("format", "BGRA").build();
            // One picture at most: the newest is the one to show.
            let sink = AppSink::builder().caps(&bgra).max_buffers(1).drop(true).build();
            let (first, next) = (Arc::clone(shown), Arc::clone(shown));
            sink.set_callbacks(
                AppSinkCallbacks::builder()
                    .new_preroll(move |sink| {
                        *lock(&first.picture) = sink.pull_preroll().ok();
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .new_sample(move |sink| {
                        *lock(&next.picture) = sink.pull_sample().ok();
                        Ok(gst::FlowSuccess::Ok)
                    })
                    .build(),
            );
            let mut elements = vec![make("queue")?, make("videoconvert")?];
            // Turned as its tags say, where the plugin is installed.
            if let Some(turn) = make("videoflip") {
                turn.set_property_from_str("video-direction", "auto");
                elements.push(turn);
            }
            elements.push(sink.upcast());
            Some(elements)
        }
        Kind::Audio => {
            let volume = make("volume")?;
            *lock(&shown.volume) = Some(volume.clone());
            let mut elements = vec![make("queue")?, make("audioconvert")?, make("audioresample")?];
            // Keeps the pitch at other rates, where the plugin is installed.
            if let Some(tempo) = make("scaletempo") {
                elements.push(tempo);
                elements.push(make("audioconvert")?);
                elements.push(make("audioresample")?);
            }
            elements.extend([volume, make("autoaudiosink")?]);
            Some(elements)
        }
    }
}
