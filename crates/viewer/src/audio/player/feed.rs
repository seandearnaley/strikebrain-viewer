use std::collections::VecDeque;

use super::sync::atomic::{AtomicBool, Ordering};
use super::sync::{Condvar, Mutex, MutexGuard, PoisonError};

const CHUNK_FRAMES: usize = 16_384;

pub(super) struct Ring {
    pub(super) samples: VecDeque<f32>,
    pub(super) start_frame: u64,
    channels: usize,
    max_frames: usize,
    ended: bool,
    failed: bool,
    abandoned: bool,
    sought: Option<u64>,
    generation: u64,
}

impl Ring {
    pub(super) fn buffered_frames(&self) -> usize {
        self.samples.len() / self.channels
    }

    fn buffered_to(&self) -> u64 {
        self.start_frame + self.buffered_frames() as u64
    }

    pub(super) fn end_frame(&self) -> Option<u64> {
        self.ended.then(|| self.buffered_to())
    }

    pub(super) fn failed(&self) -> bool {
        self.failed
    }

    pub(super) fn is_seeking(&self) -> bool {
        self.sought.is_some()
    }

    pub(super) fn runs_low(&self) -> bool {
        !self.ended && !self.failed && self.buffered_frames() < self.max_frames / 2
    }

    pub(super) fn consume_to(&mut self, frame: u64) {
        let frames = usize::try_from(frame.saturating_sub(self.start_frame))
            .unwrap_or(usize::MAX)
            .min(self.buffered_frames());
        self.samples.drain(..frames * self.channels);
        self.start_frame += frames as u64;
    }

    fn seek(&mut self, target: u64) {
        if self.abandoned {
            return;
        }
        let here = target >= self.start_frame && (self.ended || target < self.buffered_to());
        if here && !self.failed && self.sought.is_none() {
            self.consume_to(target);
            return;
        }
        self.samples.clear();
        self.start_frame = target;
        self.ended = false;
        self.failed = false;
        self.sought = Some(target);
        self.generation = self.generation.wrapping_add(1);
    }
}

pub(super) struct Work {
    pub(super) frame: u64,
    pub(super) frames: usize,
    pub(super) seek: bool,
    generation: u64,
}

pub(super) struct Chunk {
    pub(super) samples: VecDeque<f32>,
    pub(super) first_frame: u64,
    pub(super) ended: bool,
}

pub(super) struct Feed {
    ring: Mutex<Ring>,
    changed: Condvar,
    stop: AtomicBool,
}

impl Feed {
    pub(super) fn new(start_frame: u64, channels: usize, max_frames: usize) -> Self {
        let channels = channels.max(1);
        Self {
            ring: Mutex::new(Ring {
                samples: VecDeque::with_capacity(max_frames.min(65_536) * channels),
                start_frame,
                channels,
                max_frames,
                ended: false,
                failed: false,
                abandoned: false,
                sought: Some(start_frame),
                generation: 0,
            }),
            changed: Condvar::new(),
            stop: AtomicBool::new(false),
        }
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, Ring> {
        self.ring.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn to_play(&self) -> Option<MutexGuard<'_, Ring>> {
        let ring = self.lock();
        (!ring.is_seeking()).then_some(ring)
    }

    pub(super) fn wait<'a>(&self, ring: MutexGuard<'a, Ring>) -> MutexGuard<'a, Ring> {
        self.changed
            .wait(ring)
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn seek(&self, ring: &mut Ring, target: u64) {
        ring.seek(target);
        self.refill(ring);
    }

    pub(super) fn refill(&self, ring: &Ring) {
        if ring.is_seeking() || ring.runs_low() {
            self.changed.notify_all();
        }
    }

    pub(super) fn abandon(&self) {
        let mut ring = self.lock();
        ring.abandoned = true;
        ring.failed = true;
        ring.sought = None;
    }

    pub(super) fn stopped(&self) -> &AtomicBool {
        &self.stop
    }

    pub(super) fn close(&self) {
        let _ring = self.lock();
        self.stop.store(true, Ordering::Release);
        self.changed.notify_all();
    }

    pub(super) fn next_work(&self) -> Option<Work> {
        let mut ring = self.lock();
        loop {
            if self.stop.load(Ordering::Acquire) {
                return None;
            }
            let room = ring.max_frames.saturating_sub(ring.buffered_frames());
            if ring.is_seeking() || !ring.ended && !ring.failed && room > 0 {
                return Some(Work {
                    frame: ring.buffered_to(),
                    frames: room.min(CHUNK_FRAMES),
                    seek: ring.is_seeking(),
                    generation: ring.generation,
                });
            }
            ring = self.wait(ring);
        }
    }

    pub(super) fn deliver(&self, work: &Work, chunk: Option<Chunk>) {
        let mut ring = self.lock();
        if ring.generation != work.generation {
            return;
        }
        ring.sought = None;
        if let Some(mut chunk) = chunk {
            if work.seek {
                ring.start_frame = chunk.first_frame;
            }
            ring.samples.append(&mut chunk.samples);
            ring.ended = chunk.ended;
        } else {
            ring.failed = true;
        }
        self.changed.notify_all();
    }
}
