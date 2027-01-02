//! A media resource's bytes between the engine, which fetches them, and the system's player, which asks for them:
//! AVFoundation ([`crate::avf`]) on macOS, GStreamer (`crate::gst`) on Linux. Where the text says AVFoundation, either.

use bytes::Bytes;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// The most one ranged fetch asks for. AVFoundation may ask for the rest of a resource;
/// it gets it a chunk at a time, as it reads.
pub const CHUNK: u64 = 1 << 20;

/// A media resource's bytes as the engine has fetched them so far, shared by the engine
/// (which fetches) and the probe's delegate (which answers AVFoundation from them).
/// Chunks are kept as rustkit-net returned them (`Bytes`): stored without a copy.
#[derive(Default)]
pub struct MediaSource {
    state: Mutex<SourceState>,
    on_want: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

#[derive(Default)]
struct SourceState {
    content_type: Option<String>,
    total: Option<u64>,
    /// Fetched spans by start offset.
    chunks: BTreeMap<u64, Bytes>,
    /// Spans AVFoundation asked for and that are not held: [start, end).
    wants: Vec<(u64, u64)>,
    /// Spans taken for fetching that have not landed, by start: their end, at most a
    /// [`CHUNK`] past the start (what the engine asks for).
    in_flight: BTreeMap<u64, u64>,
    failed: bool,
    /// When each chunk (by start) was last added or read, as a count of those: what
    /// [`MediaSource::evict_to`] keeps.
    touched: std::collections::HashMap<u64, u64>,
    clock: u64,
}

impl SourceState {
    fn touch(&mut self, start: u64) {
        self.clock += 1;
        self.touched.insert(start, self.clock);
    }
}

impl MediaSource {
    pub fn new() -> Arc<MediaSource> {
        Arc::new(MediaSource::default())
    }

    /// Register a wake callback invoked whenever AVFoundation requests a new byte range
    /// that is not yet cached or in flight, so the content loop starts the Range fetch
    /// immediately instead of waiting for the next timer tick.
    pub fn set_on_want(&self, wake: Arc<dyn Fn() + Send + Sync>) {
        *self.on_want.lock().unwrap() = Some(wake);
    }

    /// The response's `Content-Type` and the resource's length, from the first response
    /// (`Content-Range`'s total, or a whole 200's length).
    pub fn set_info(&self, content_type: Option<String>, total: u64) {
        let mut s = self.state.lock().unwrap();
        if s.content_type.is_none() {
            s.content_type = content_type;
        }
        s.total.get_or_insert(total);
    }

    /// Keep `bytes`, fetched from `start`. A span whose end would overflow is not kept
    /// (the engine refuses such a response before this; this is the store's own guard).
    pub fn add(&self, start: u64, bytes: Bytes) {
        let mut s = self.state.lock().unwrap();
        // What landed is no longer in flight, kept or not (R2 6416793997 on #2058: an empty 206,
        // or a response at a start already held, left its span counting against the budget):
        // the span asked for at `start`, and any other the response covers (a server that
        // ignores `Range` answers with the whole body from 0).
        s.in_flight.remove(&start);
        if let Some(end) = start.checked_add(bytes.len() as u64) {
            let landed: Vec<u64> = s.in_flight.range(start..end).map(|(a, _)| *a).collect();
            for a in landed {
                s.in_flight.remove(&a);
            }
        }
        if bytes.is_empty()
            || s.chunks.contains_key(&start)
            || start.checked_add(bytes.len() as u64).is_none()
        {
            return;
        }
        s.chunks.insert(start, bytes);
        s.touch(start);
    }

    /// Playback (step 4): drop the chunks read longest ago until at most `limit` bytes
    /// are held. The first chunk (the file's header) stays. A dropped span AVFoundation
    /// reads again is fetched again, so a resource of any length plays within `limit`.
    pub fn evict_to(&self, limit: u64) {
        let mut s = self.state.lock().unwrap();
        let mut held: u64 = s.chunks.values().map(|b| b.len() as u64).sum();
        while held > limit {
            let oldest = s
                .chunks
                .keys()
                .filter(|start| **start != 0)
                .min_by_key(|start| s.touched.get(start).copied().unwrap_or(0))
                .copied();
            let Some(start) = oldest else { break };
            if let Some(bytes) = s.chunks.remove(&start) {
                held -= bytes.len() as u64;
            }
            s.touched.remove(&start);
        }
    }

    /// The fetch failed (refused, blocked, not found): every waiting request fails.
    pub fn fail(&self) {
        let mut s = self.state.lock().unwrap();
        s.failed = true;
        s.in_flight.clear();
    }

    pub fn failed(&self) -> bool {
        self.state.lock().unwrap().failed
    }

    /// The spans AVFoundation waits for that the engine is to fetch now, taken (each is
    /// fetched once). A span that only continues what is held (AVFoundation reading on,
    /// sequentially) is left waiting once `sequential_budget` bytes are held: loading
    /// metadata, AVFoundation reads ahead far past what it needs, and only a seek (a span
    /// that starts where nothing is held, the `moov` atom at the end say) is still
    /// fetched past the budget. Playback (step 3) raises the budget.
    ///
    /// What is in flight counts as held (MEDIA-FETCH-CAP-FLAKE): a span that continues one
    /// still being fetched is sequential, and the bytes asked for and not landed count against
    /// the budget. So the read-ahead is bounded by bytes, never by how fast fetches return:
    /// on a slow machine AVFoundation asks for more before the last chunk lands.
    pub fn take_wants(&self, sequential_budget: u64) -> Vec<(u64, u64)> {
        let mut s = self.state.lock().unwrap();
        let mut ahead: u64 = s.chunks.values().map(|b| b.len() as u64).sum::<u64>()
            + s.in_flight.iter().map(|(a, b)| b - a).sum::<u64>();
        let continues = |start: u64, s: &SourceState| {
            start > 0
                && (s
                    .chunks
                    .range(..start)
                    .next_back()
                    .is_some_and(|(a, b)| a.saturating_add(b.len() as u64) == start)
                    || s.in_flight.range(..start).next_back().is_some_and(|(_, end)| *end == start))
        };
        let mut now = Vec::new();
        for (start, end) in std::mem::take(&mut s.wants) {
            // Skip spans currently in flight (prevents duplicate 1 MiB Range requests when
            // `Loader::service` re-evaluates pending requests before a fetch lands).
            if s.in_flight
                .range(..=start)
                .next_back()
                .is_some_and(|(_, inflight_end)| start < *inflight_end)
            {
                continue;
            }
            if ahead < sequential_budget || !continues(start, &s) {
                let to = end.min(start.saturating_add(CHUNK)).min(s.total.unwrap_or(u64::MAX));
                if start < to {
                    s.in_flight.insert(start, to);
                    ahead += to - start;
                }
                now.push((start, end));
                // During playback (`sequential_budget > 8 MiB`), pipeline up to 3 chunks
                // ahead so sequential reading saturates the link instead of stalling a
                // full HTTP RTT every 1 MiB.
                if sequential_budget > 8 * CHUNK {
                    if let Some(total) = s.total {
                        let mut cursor = to;
                        for _ in 0..3 {
                            if cursor >= total || ahead >= sequential_budget {
                                break;
                            }
                            if s.chunks.contains_key(&cursor) || s.in_flight.contains_key(&cursor) {
                                break;
                            }
                            let next_to = total.min(cursor.saturating_add(CHUNK));
                            if cursor >= next_to {
                                break;
                            }
                            s.in_flight.insert(cursor, next_to);
                            ahead += next_to - cursor;
                            now.push((cursor, total));
                            cursor = next_to;
                        }
                    }
                }
            } else {
                s.wants.push((start, end));
            }
        }
        now
    }

    /// Bytes held.
    pub fn held(&self) -> usize {
        self.state
            .lock()
            .unwrap()
            .chunks
            .values()
            .map(Bytes::len)
            .sum()
    }

    /// The resource's length, once a response gave it.
    pub fn total(&self) -> Option<u64> {
        self.state.lock().unwrap().total
    }

    /// Whether every byte of the resource is held.
    pub fn complete(&self) -> bool {
        let s = self.state.lock().unwrap();
        let Some(total) = s.total else { return false };
        let mut at = 0u64;
        for (start, bytes) in &s.chunks {
            if *start > at {
                return false;
            }
            at = at.max(start.saturating_add(bytes.len() as u64));
        }
        at >= total
    }

    /// The held bytes from `offset`, at most `max` (within one chunk).
    pub(crate) fn read(&self, offset: u64, max: u64) -> Option<Bytes> {
        let mut s = self.state.lock().unwrap();
        let (start, bytes) = s
            .chunks
            .range(..=offset)
            .rev()
            .find(|(start, b)| offset < start.saturating_add(b.len() as u64))
            .map(|(start, b)| (*start, b.clone()))?;
        s.touch(start);
        let from = (offset - start) as usize;
        let to = (from as u64 + max).min(bytes.len() as u64) as usize;
        Some(bytes.slice(from..to))
    }

    pub(crate) fn want(&self, start: u64, end: u64) {
        let added = {
            let mut s = self.state.lock().unwrap();
            let covered_in_flight = s
                .in_flight
                .range(..=start)
                .next_back()
                .is_some_and(|(_, inflight_end)| start < *inflight_end);
            if start < end
                && !covered_in_flight
                && !s.wants.iter().any(|w| w.0 == start)
            {
                s.wants.push((start, end));
                true
            } else {
                false
            }
        };
        if added {
            if let Some(wake) = self.on_want.lock().unwrap().clone() {
                wake();
            }
        }
    }

    pub(crate) fn info(&self) -> Option<(String, u64)> {
        let s = self.state.lock().unwrap();
        Some((s.content_type.clone().unwrap_or_default(), s.total?))
    }

    /// The held spans, merged, in order.
    #[cfg(target_os = "linux")]
    pub(crate) fn spans(&self) -> Vec<(u64, u64)> {
        let s = self.state.lock().unwrap();
        let mut spans: Vec<(u64, u64)> = Vec::new();
        for (start, bytes) in &s.chunks {
            let end = start.saturating_add(bytes.len() as u64);
            match spans.last_mut() {
                Some(last) if *start <= last.1 => last.1 = last.1.max(end),
                _ => spans.push((*start, end)),
            }
        }
        spans
    }
}
