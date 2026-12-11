//! The engine: strips, what joins them, and the two tiers that render them.
//!
//! Every strip renders into a ring of its own, addressed by frame of the engine's clock, and
//! is rendered by whoever needs it next: [`render_until`] takes the strip's lock, renders what
//! feeds it first, and then the strip. A strip that nothing live feeds is kept a lead ahead of
//! the device by the ahead thread, its level of the graph side by side; the live strip and all
//! it feeds are rendered by the device's own callback, which finds everything else waiting.
//! Locks are always taken from a strip toward what feeds it, so no two threads wait on each
//! other.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use rayon::prelude::*;

use crate::audio::Sound;
use crate::processor::{
    Block, BlockTransport, Click, Event, EventKind, INPUT_PORTS, MAX_BLOCK, Processor, Saw, Stereo,
};
use crate::tempo::{Bar, TempoMap, TempoPoint};

pub type StripId = u32;

/// The master strip, which every engine has and which cannot be removed.
pub const MASTER: StripId = 0;

/// How far ahead of the device a strip with nothing live in it is kept, in seconds.
pub const LEAD_SECONDS: f64 = 0.085;

/// The block the ahead thread renders in.
const AHEAD_BLOCK: u64 = 256;

/// How long what was rendered ahead takes to give way to what is rendered in its place, where
/// the song stops or jumps, in seconds.
pub const FADE_SECONDS: f64 = 0.008;

/// An effect on the live path later than this is passed over while monitoring is kept quick.
pub const MONITOR_THRESHOLD_SECONDS: f64 = 0.012;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StripKind {
    Master,
    Track,
    Bus,
}

/// A note of a track, in beats from the start of what is played.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Note {
    pub start: f64,
    pub length: f64,
    pub pitch: f32,
    pub velocity: f32,
}

/// How a click of the metronome sounds: the first beat of a bar is higher, and a division of a
/// beat, where those are clicked, is quieter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClickKind {
    Division,
    Beat,
    Bar,
}

/// A click of the metronome: its beat, and which kind it is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClickAt {
    pub beat: f64,
    pub kind: ClickKind,
}

/// How an automation lane gets from one point to the next: the shape is the point's it leaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    /// The point's value until the next point.
    Hold,
    Linear,
    /// Slowly at first, then faster.
    SlowStart,
    /// Fast at first, then slowly.
    SlowEnd,
}

/// A point of an automation lane, in beats from the start of what is played.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub beat: f64,
    pub value: f64,
    pub shape: Shape,
}

/// What an automation lane moves: the strip's fader, as a gain; its pan, from -1 to 1; or a
/// parameter of its instrument or effect, by the number the processor knows it by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaneTarget {
    Gain,
    Pan,
    Instrument(u32),
    Effect(u32),
}

struct Lane {
    target: LaneTarget,
    points: Vec<Point>,
    /// What a processor was last told, so that it is told only when the value moves.
    sent: Option<f64>,
}

/// The value of a lane at a beat: the first point's before it, the last point's after it, and
/// between two, on the way from the one to the next by the first's shape.
pub fn value_at(points: &[Point], beat: f64) -> Option<f64> {
    let next = points.partition_point(|p| p.beat <= beat);
    let Some(from) = next.checked_sub(1).map(|i| points[i]) else {
        return points.first().map(|p| p.value);
    };
    let Some(to) = points.get(next) else {
        return Some(from.value);
    };
    let t = ((beat - from.beat) / (to.beat - from.beat)).clamp(0.0, 1.0);
    let along = match from.shape {
        Shape::Hold => 0.0,
        Shape::Linear => t,
        Shape::SlowStart => t * t,
        Shape::SlowEnd => 1.0 - (1.0 - t) * (1.0 - t),
    };
    Some(from.value + (to.value - from.value) * along)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum EngineError {
    NoSuchStrip,
    /// The join would have a strip hear itself.
    Cycle,
    /// The master strip cannot be removed, sent anywhere, or given an instrument.
    Master,
    BadPort,
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NoSuchStrip => "no such strip",
            Self::Cycle => "a strip cannot hear itself",
            Self::Master => "not on the master strip",
            Self::BadPort => "no such input",
        })
    }
}

#[derive(Clone, Copy)]
struct Seq {
    beat: f64,
    on: bool,
    id: u32,
    pitch: f32,
    velocity: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct SendSpec {
    to: StripId,
    port: usize,
    gain: f32,
}

#[derive(Clone, Copy)]
struct Edge {
    source: usize,
    port: usize,
    gain: f32,
    delay: u32,
}

struct Ring {
    left: Vec<f32>,
    right: Vec<f32>,
    mask: u64,
}

impl Ring {
    fn new(frames: usize) -> Self {
        let size = frames.next_power_of_two().max(1024);
        Self { left: vec![0.0; size], right: vec![0.0; size], mask: size as u64 - 1 }
    }

    fn capacity(&self) -> u64 {
        self.mask + 1
    }

    fn write(&mut self, at: u64, left: &[f32], right: &[f32]) {
        for (i, (l, r)) in left.iter().zip(right).enumerate() {
            let index = ((at + i as u64) & self.mask) as usize;
            self.left[index] = *l;
            self.right[index] = *r;
        }
    }

    /// Adds frames `from..from + frames` to `out`, times `gain`. `end` is the frame after the
    /// last one written; a frame the ring no longer or does not yet hold is silence.
    fn add_to(&self, end: u64, from: i64, frames: usize, gain: f32, out: &mut Stereo) {
        for i in 0..frames {
            let frame = from + i as i64;
            if frame < 0 || frame as u64 >= end || frame as u64 + self.capacity() < end {
                continue;
            }
            let index = (frame as u64 & self.mask) as usize;
            out.left[i] += self.left[index] * gain;
            out.right[i] += self.right[index] * gain;
        }
    }
}

/// A fixed delay, in place.
struct DelayLine {
    left: Vec<f32>,
    right: Vec<f32>,
    at: usize,
}

impl DelayLine {
    fn new(frames: u32) -> Self {
        Self { left: vec![0.0; frames as usize], right: vec![0.0; frames as usize], at: 0 }
    }

    fn len(&self) -> u32 {
        self.left.len() as u32
    }

    fn run(&mut self, buffer: &mut Stereo, frames: usize) {
        if self.left.is_empty() {
            return;
        }
        for i in 0..frames {
            std::mem::swap(&mut self.left[self.at], &mut buffer.left[i]);
            std::mem::swap(&mut self.right[self.at], &mut buffer.right[i]);
            self.at = (self.at + 1) % self.left.len();
        }
    }
}

/// A sound on a track: where it starts, in beats, and its frames, which are at the engine's
/// rate. It is heard from there at its own speed, whatever the tempo does after.
struct Clip {
    id: u32,
    beat: f64,
    sound: Arc<Sound>,
}

struct StripState {
    instrument: Option<Box<dyn Processor>>,
    effect: Option<Box<dyn Processor>>,
    /// The sounds of the track, heard with its instrument while the song plays.
    clips: Vec<Clip>,
    seq: Arc<Vec<Seq>>,
    cursor: usize,
    /// The notes the strip was last given, each with the id it is struck and let go by: a note
    /// that is in what it is given next keeps its id, so that what is sounding of it goes on.
    notes: Vec<(Note, u32)>,
    /// The id the last new note was given.
    next_note: u32,
    /// The notes of the song the instrument has been struck with and not yet let go of, each
    /// its id and pitch. The letting go of a note that is not among them is passed over: it
    /// was given while playing, part way through, and so never struck.
    down: Vec<(u32, f32)>,
    /// What was rendered ahead from the frame `fade_at`, `fade_len` frames of it, kept where
    /// the song stopped or jumped: what is rendered in its place comes in over it.
    fade: Stereo,
    fade_at: u64,
    fade_len: usize,
    /// What a caller played by hand, heard at the start of the next block.
    played: Vec<EventKind>,
    lanes: Vec<Lane>,
    /// The frame after the last one rendered.
    pos: u64,
    ring: Ring,
    instrument_delay: DelayLine,
    ports: Vec<Stereo>,
    out: Stereo,
    events: Vec<Event>,
    gains: (f32, f32),
}

struct Strip {
    id: StripId,
    kind: StripKind,
    output: Option<StripId>,
    sends: Vec<SendSpec>,
    live: bool,
    /// Whether the strip's effect is passed over, by the caller's asking.
    bypassed: bool,
    gain: AtomicU32,
    pan: AtomicU32,
    mute: AtomicBool,
    // What compiling works out.
    inputs: Vec<Edge>,
    lead: u64,
    bypass_effect: bool,
    out_latency: u32,
    state: Mutex<StripState>,
}

#[derive(Clone, Copy)]
struct Transport {
    playing: bool,
    origin_frame: u64,
    origin_beat: f64,
    /// The beat the song is heard from: after `origin_beat` by the count-in, in which the
    /// sounds of the tracks are silent as their notes are.
    heard_from: f64,
}

struct ClickState {
    click: Click,
    cursor: usize,
    delay: DelayLine,
    out: Stereo,
    events: Vec<Event>,
}

struct Graph {
    strips: Vec<Strip>,
    levels: Vec<Vec<usize>>,
    transport: Transport,
    tempo: TempoMap,
    bars: Vec<Bar>,
    clicks: Vec<ClickAt>,
    click: Mutex<ClickState>,
    total_latency: u32,
    next_id: StripId,
    quick_monitoring: bool,
}

struct Shared {
    sample_rate: f64,
    graph: RwLock<Graph>,
    /// The frame the device is given next.
    live_pos: AtomicU64,
    /// When the device last asked, in nanoseconds since `started`.
    asked_at: AtomicU64,
    started: Instant,
    /// Frames between a frame being handed to the device and its being heard.
    output_latency: AtomicU32,
    click_gain: AtomicU32,
    offline: AtomicBool,
    quit: AtomicBool,
    wake: Mutex<bool>,
    woken: Condvar,
    pool: rayon::ThreadPool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn f32_of(atom: &AtomicU32) -> f32 {
    f32::from_bits(atom.load(Ordering::Relaxed))
}

impl Transport {
    fn frame_of(&self, tempo: &TempoMap, sample_rate: f64, beat: f64) -> u64 {
        let seconds = tempo.seconds_at(beat) - tempo.seconds_at(self.origin_beat);
        self.origin_frame + (seconds * sample_rate).round().max(0.0) as u64
    }

    fn beat_of(&self, tempo: &TempoMap, sample_rate: f64, frame: u64) -> f64 {
        if !self.playing || frame <= self.origin_frame {
            return self.origin_beat;
        }
        tempo.beat_at(tempo.seconds_at(self.origin_beat) + (frame - self.origin_frame) as f64 / sample_rate)
    }
}

impl Graph {
    fn index_of(&self, id: StripId) -> Result<usize, EngineError> {
        self.strips.iter().position(|s| s.id == id).ok_or(EngineError::NoSuchStrip)
    }

    /// Whether `to` is fed, directly or not, by `from`.
    fn hears(&self, to: StripId, from: StripId) -> bool {
        if to == from {
            return true;
        }
        self.strips
            .iter()
            .any(|s| (s.output == Some(to) || s.sends.iter().any(|send| send.to == to)) && self.hears(s.id, from))
    }

    fn block_transport(&self, sample_rate: f64, frame: u64) -> BlockTransport {
        let beat = self.transport.beat_of(&self.tempo, sample_rate, frame);
        let bar = self
            .bars
            .get(self.bars.partition_point(|b| b.start <= beat).saturating_sub(1))
            .copied()
            .unwrap_or(Bar { start: 0.0, length: 4.0 });
        BlockTransport {
            playing: self.transport.playing,
            beat,
            bpm: self.tempo.bpm_at(beat),
            bar_start: bar.start,
            bar_length: bar.length,
        }
    }

    /// Works out the order the strips render in, what each is late by, and what each must be
    /// held back by so that everything meeting at a strip arrives together.
    fn compile(&mut self, sample_rate: f64) {
        let count = self.strips.len();
        let ids: Vec<StripId> = self.strips.iter().map(|s| s.id).collect();
        let index = |id: StripId| ids.iter().position(|i| *i == id);
        let mut inputs: Vec<Vec<Edge>> = vec![Vec::new(); count];
        for (source, strip) in self.strips.iter().enumerate() {
            if let Some(to) = strip.output.and_then(index) {
                inputs[to].push(Edge { source, port: 0, gain: 1.0, delay: 0 });
            }
            for send in &strip.sends {
                if let Some(to) = index(send.to) {
                    inputs[to].push(Edge { source, port: send.port, gain: send.gain, delay: 0 });
                }
            }
        }
        // Levels: a strip is one past the deepest strip that feeds it.
        let mut level = vec![usize::MAX; count];
        fn depth(at: usize, inputs: &[Vec<Edge>], level: &mut [usize]) -> usize {
            if level[at] == usize::MAX {
                level[at] = 0;
                level[at] = inputs[at].iter().map(|e| depth(e.source, inputs, level) + 1).max().unwrap_or(0);
            }
            level[at]
        }
        for at in 0..count {
            depth(at, &inputs, &mut level);
        }
        let deepest = level.iter().copied().max().unwrap_or(0);
        self.levels = (0..=deepest).map(|l| (0..count).filter(|i| level[*i] == l).collect()).collect();

        let lead = (LEAD_SECONDS * sample_rate) as u64;
        let threshold = (MONITOR_THRESHOLD_SECONDS * sample_rate) as u32;
        let mut leads = vec![lead; count];
        let mut out_latency = vec![0u32; count];
        let mut longest_delay = vec![0u32; count];
        for at in self.levels.clone().into_iter().flatten() {
            leads[at] =
                if self.strips[at].live { 0 } else { inputs[at].iter().map(|e| leads[e.source]).min().unwrap_or(lead) };
            let strip = &mut self.strips[at];
            let state = strip.state.get_mut().unwrap_or_else(|p| p.into_inner());
            let instrument = state.instrument.as_ref().map(|i| i.latency());
            let effect = state.effect.as_ref().map_or(0, |e| e.latency());
            strip.bypass_effect = strip.bypassed || (self.quick_monitoring && leads[at] == 0 && effect > threshold);
            let effect = if strip.bypass_effect { 0 } else { effect };
            let arriving = inputs[at].iter().map(|e| out_latency[e.source]).chain(instrument).max().unwrap_or(0);
            for edge in &mut inputs[at] {
                edge.delay = arriving - out_latency[edge.source];
                longest_delay[edge.source] = longest_delay[edge.source].max(edge.delay);
            }
            let held = instrument.map_or(0, |i| arriving - i);
            if state.instrument_delay.len() != held {
                state.instrument_delay = DelayLine::new(held);
            }
            out_latency[at] = arriving + effect;
        }
        for (at, strip) in self.strips.iter_mut().enumerate() {
            strip.inputs = std::mem::take(&mut inputs[at]);
            strip.lead = leads[at];
            strip.out_latency = out_latency[at];
            let state = strip.state.get_mut().unwrap_or_else(|p| p.into_inner());
            let wanted = lead as usize + longest_delay[at] as usize + 4 * MAX_BLOCK;
            if (state.ring.capacity() as usize) < wanted {
                state.ring = Ring::new(wanted);
            }
        }
        self.total_latency = self.index_of(MASTER).map_or(0, |m| out_latency[m]);
        let click = self.click.get_mut().unwrap_or_else(|p| p.into_inner());
        if click.delay.len() != self.total_latency {
            click.delay = DelayLine::new(self.total_latency);
        }
    }
}

fn new_strip(id: StripId, kind: StripKind, pos: u64, sample_rate: f64) -> Strip {
    Strip {
        id,
        kind,
        output: (kind != StripKind::Master).then_some(MASTER),
        sends: Vec::new(),
        live: false,
        bypassed: false,
        gain: AtomicU32::new(1.0f32.to_bits()),
        pan: AtomicU32::new(0.0f32.to_bits()),
        mute: AtomicBool::new(false),
        inputs: Vec::new(),
        lead: 0,
        bypass_effect: false,
        out_latency: 0,
        state: Mutex::new(StripState {
            instrument: (kind == StripKind::Track).then(|| Box::new(Saw::new(sample_rate)) as Box<dyn Processor>),
            effect: None,
            clips: Vec::new(),
            seq: Arc::new(Vec::new()),
            cursor: 0,
            notes: Vec::new(),
            next_note: 0,
            down: Vec::with_capacity(64),
            fade: Stereo::new((FADE_SECONDS * sample_rate) as usize),
            fade_at: 0,
            fade_len: 0,
            played: Vec::new(),
            lanes: Vec::new(),
            pos,
            ring: Ring::new(1024),
            instrument_delay: DelayLine::new(0),
            ports: (0..INPUT_PORTS).map(|_| Stereo::new(MAX_BLOCK)).collect(),
            out: Stereo::new(MAX_BLOCK),
            events: Vec::with_capacity(256),
            gains: (f32::NAN, f32::NAN),
        }),
    }
}

/// The left and right gains of a fader and a pan, the pan keeping the power the same across.
fn gains_of(gain: f32, pan: f32, mute: bool) -> (f32, f32) {
    if mute {
        return (0.0, 0.0);
    }
    let angle = (pan.clamp(-1.0, 1.0) + 1.0) * std::f32::consts::FRAC_PI_4;
    (gain * angle.cos() * std::f32::consts::SQRT_2, gain * angle.sin() * std::f32::consts::SQRT_2)
}

/// Renders a strip, and first whatever feeds it, up to the frame `until`.
fn render_until(shared: &Shared, graph: &Graph, at: usize, until: u64) {
    let strip = &graph.strips[at];
    let mut state = lock(&strip.state);
    // A strip left far behind, as one nothing heard for a while, starts again from here.
    let far = strip.lead + 8 * MAX_BLOCK as u64;
    if state.pos + far < until {
        state.pos = until - (until - state.pos) % MAX_BLOCK as u64 - MAX_BLOCK as u64;
        state.pos = state.pos.min(until);
    }
    while state.pos < until {
        let frames = ((until - state.pos) as usize).min(MAX_BLOCK);
        for edge in &strip.inputs {
            render_until(shared, graph, edge.source, state.pos + frames as u64);
        }
        render_block(shared, graph, strip, &mut state, frames);
    }
}

fn render_block(shared: &Shared, graph: &Graph, strip: &Strip, state: &mut StripState, frames: usize) {
    let StripState {
        instrument,
        effect,
        clips,
        seq,
        cursor,
        notes: _,
        next_note: _,
        down,
        fade,
        fade_at,
        fade_len,
        played,
        lanes,
        pos,
        ring,
        instrument_delay,
        ports,
        out,
        events,
        gains,
    } = state;
    let from = *pos;
    let transport = graph.block_transport(shared.sample_rate, from);
    // The lanes, once a block: a processor is told a parameter's value where it has moved, and
    // the fader and pan are the lane's where there is one.
    let (mut lane_gain, mut lane_pan) = (None, None);
    for lane in lanes.iter_mut() {
        let Some(value) = value_at(&lane.points, transport.beat) else { continue };
        match lane.target {
            LaneTarget::Gain => lane_gain = Some(value as f32),
            LaneTarget::Pan => lane_pan = Some(value as f32),
            LaneTarget::Instrument(id) | LaneTarget::Effect(id) if lane.sent != Some(value) => {
                let processor = if matches!(lane.target, LaneTarget::Instrument(_)) {
                    instrument.as_mut()
                } else {
                    effect.as_mut()
                };
                if let Some(processor) = processor {
                    processor.set_param(id, value);
                    lane.sent = Some(value);
                }
            }
            _ => {}
        }
    }
    for port in ports.iter_mut() {
        port.clear(frames);
    }
    if let Some(instrument) = instrument {
        events.clear();
        events.extend(played.drain(..).map(|kind| Event { at: 0, kind }));
        if graph.transport.playing {
            while let Some(next) = seq.get(*cursor) {
                let frame = graph.transport.frame_of(&graph.tempo, shared.sample_rate, next.beat);
                if frame >= from + frames as u64 {
                    break;
                }
                *cursor += 1;
                let kind = if next.on {
                    down.push((next.id, next.pitch));
                    EventKind::NoteOn { id: next.id, pitch: next.pitch, velocity: next.velocity }
                } else if let Some(at) = down.iter().position(|(id, _)| *id == next.id) {
                    down.swap_remove(at);
                    EventKind::NoteOff { id: next.id, pitch: next.pitch }
                } else {
                    // It was never struck: there is nothing of it to let go.
                    continue;
                };
                events.push(Event { at: frame.saturating_sub(from) as u32, kind });
            }
        }
        let silence = &ports[1..];
        instrument.process(&mut Block { frames, events, inputs: silence, out, transport });
        // The track's sounds, with its instrument: each from the frame its beat falls on, at
        // its own speed. Where the song is, is where each sound is, so playing from part way
        // through one, or jumping into one, is heard from there.
        if graph.transport.playing && !clips.is_empty() {
            let now = graph.tempo.seconds_at(graph.transport.origin_beat);
            let since = from as i64 - graph.transport.origin_frame as i64;
            let heard = graph.transport.frame_of(&graph.tempo, shared.sample_rate, graph.transport.heard_from);
            let first = heard.saturating_sub(from).min(frames as u64) as usize;
            for clip in clips.iter() {
                let before = ((now - graph.tempo.seconds_at(clip.beat)) * shared.sample_rate).round() as i64;
                for i in first..frames {
                    let at = before + since + i as i64;
                    if at < 0 {
                        continue;
                    }
                    let (Some(l), Some(r)) = (clip.sound.left.get(at as usize), clip.sound.right.get(at as usize))
                    else {
                        break;
                    };
                    out.left[i] += l;
                    out.right[i] += r;
                }
            }
        }
        instrument_delay.run(out, frames);
        let (main, _) = ports.split_at_mut(1);
        for i in 0..frames {
            main[0].left[i] = out.left[i];
            main[0].right[i] = out.right[i];
        }
    } else {
        played.clear();
    }
    for edge in &strip.inputs {
        let source = &graph.strips[edge.source];
        let heard = lock(&source.state);
        heard.ring.add_to(heard.pos, from as i64 - i64::from(edge.delay), frames, edge.gain, &mut ports[edge.port]);
    }
    match effect {
        Some(effect) if !strip.bypass_effect => {
            effect.process(&mut Block { frames, events: &[], inputs: ports, out, transport });
        }
        _ => {
            out.left[..frames].copy_from_slice(&ports[0].left[..frames]);
            out.right[..frames].copy_from_slice(&ports[0].right[..frames]);
        }
    }
    // The fader and pan, moved in a straight line over the block so a change does not click.
    let target = gains_of(
        lane_gain.unwrap_or_else(|| f32_of(&strip.gain)).max(0.0),
        lane_pan.unwrap_or_else(|| f32_of(&strip.pan)),
        strip.mute.load(Ordering::Relaxed),
    );
    if gains.0.is_nan() {
        // The strip's first block: there is nothing to move from.
        *gains = target;
    }
    let step = ((target.0 - gains.0) / frames as f32, (target.1 - gains.1) / frames as f32);
    for i in 0..frames {
        gains.0 += step.0;
        gains.1 += step.1;
        let (l, r) = (out.left[i] * gains.0, out.right[i] * gains.1);
        out.left[i] = if l.is_finite() { l } else { 0.0 };
        out.right[i] = if r.is_finite() { r } else { 0.0 };
    }
    *gains = target;
    // Where the song stopped or jumped, what had been rendered ahead gives way to this.
    if *fade_len > 0 {
        let end = *fade_at + *fade_len as u64;
        for i in 0..frames {
            let frame = from + i as u64;
            if frame >= *fade_at && frame < end {
                let at = (frame - *fade_at) as usize;
                let t = (at + 1) as f32 / (*fade_len + 1) as f32;
                out.left[i] = fade.left[at] * (1.0 - t) + out.left[i] * t;
                out.right[i] = fade.right[at] * (1.0 - t) + out.right[i] * t;
            }
        }
        if from + frames as u64 >= end {
            *fade_len = 0;
        }
    }
    ring.write(from, &out.left[..frames], &out.right[..frames]);
    *pos = from + frames as u64;
}

/// One round of the ahead thread: every strip with a lead that has room for a block renders
/// one, the strips of a level side by side. Says whether anything was rendered.
fn ahead_pass(shared: &Shared) -> bool {
    let graph = read(&shared.graph);
    let live = shared.live_pos.load(Ordering::Acquire);
    let worked = AtomicBool::new(false);
    for level in &graph.levels {
        shared.pool.install(|| {
            level.par_iter().for_each(|at| {
                let strip = &graph.strips[*at];
                if strip.lead == 0 {
                    return;
                }
                let pos = lock(&strip.state).pos;
                let until = (pos.max(live) + AHEAD_BLOCK).min(live + strip.lead);
                if until >= pos + AHEAD_BLOCK || pos < live {
                    render_until(shared, &graph, *at, until);
                    worked.store(true, Ordering::Relaxed);
                }
            });
        });
    }
    worked.load(Ordering::Relaxed)
}

fn read<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|p| p.into_inner())
}

fn write<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|p| p.into_inner())
}

/// What an engine is asked to hand to a strip in place of what it has.
pub enum Slot {
    Instrument,
    Effect,
}

pub struct Engine {
    shared: Arc<Shared>,
    ahead: Option<std::thread::JoinHandle<()>>,
}

impl Engine {
    /// An engine with a master strip and nothing else, at `sample_rate`. `threads` is how many
    /// render strips side by side; 0 is one fewer than the machine has.
    pub fn new(sample_rate: f64, threads: usize) -> Self {
        let threads = if threads == 0 {
            std::thread::available_parallelism().map_or(2, |n| n.get().saturating_sub(1)).max(1)
        } else {
            threads
        };
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("calmdaw render {i}"))
            .build()
            .expect("the render threads start");
        let mut graph = Graph {
            strips: vec![new_strip(MASTER, StripKind::Master, 0, sample_rate)],
            levels: Vec::new(),
            transport: Transport { playing: false, origin_frame: 0, origin_beat: 0.0, heard_from: 0.0 },
            tempo: TempoMap::default(),
            bars: Vec::new(),
            clicks: Vec::new(),
            click: Mutex::new(ClickState {
                click: Click::new(sample_rate),
                cursor: 0,
                delay: DelayLine::new(0),
                out: Stereo::new(MAX_BLOCK),
                events: Vec::with_capacity(16),
            }),
            total_latency: 0,
            next_id: 1,
            quick_monitoring: false,
        };
        graph.compile(sample_rate);
        let shared = Arc::new(Shared {
            sample_rate,
            graph: RwLock::new(graph),
            live_pos: AtomicU64::new(0),
            asked_at: AtomicU64::new(0),
            started: Instant::now(),
            output_latency: AtomicU32::new(0),
            click_gain: AtomicU32::new(1.0f32.to_bits()),
            offline: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            wake: Mutex::new(false),
            woken: Condvar::new(),
            pool,
        });
        let theirs = shared.clone();
        let ahead = std::thread::Builder::new()
            .name("calmdaw ahead".into())
            .spawn(move || {
                while !theirs.quit.load(Ordering::Relaxed) {
                    let worked = !theirs.offline.load(Ordering::Relaxed) && ahead_pass(&theirs);
                    if !worked {
                        let mut woken = lock(&theirs.wake);
                        if !*woken {
                            woken = theirs
                                .woken
                                .wait_timeout(woken, Duration::from_millis(4))
                                .map_or_else(|p| p.into_inner().0, |w| w.0);
                        }
                        *woken = false;
                    }
                }
            })
            .expect("the ahead thread starts");
        Self { shared, ahead: Some(ahead) }
    }

    pub fn sample_rate(&self) -> f64 {
        self.shared.sample_rate
    }

    fn wake(&self) {
        *lock(&self.shared.wake) = true;
        self.shared.woken.notify_one();
    }

    fn edit<T>(&self, change: impl FnOnce(&mut Graph) -> Result<T, EngineError>) -> Result<T, EngineError> {
        let mut graph = write(&self.shared.graph);
        let done = change(&mut graph)?;
        graph.compile(self.shared.sample_rate);
        drop(graph);
        self.wake();
        Ok(done)
    }

    // -- Strips and what joins them ---------------------------------------------------------

    /// A new strip, heard by the master. A track has the saw until it is given an instrument.
    pub fn add_strip(&self, kind: StripKind) -> Result<StripId, EngineError> {
        if kind == StripKind::Master {
            return Err(EngineError::Master);
        }
        let live = self.shared.live_pos.load(Ordering::Acquire);
        self.edit(|graph| {
            let id = graph.next_id;
            graph.next_id += 1;
            graph.strips.push(new_strip(id, kind, live, self.shared.sample_rate));
            Ok(id)
        })
    }

    /// Takes a strip away, with every send to it; what it fed its output to is no longer fed.
    /// Gives back its instrument and effect, to be dropped where the caller chooses.
    pub fn remove_strip(
        &self,
        id: StripId,
    ) -> Result<(Option<Box<dyn Processor>>, Option<Box<dyn Processor>>), EngineError> {
        if id == MASTER {
            return Err(EngineError::Master);
        }
        self.edit(|graph| {
            let at = graph.index_of(id)?;
            let strip = graph.strips.remove(at);
            for other in &mut graph.strips {
                other.sends.retain(|s| s.to != id);
                if other.output == Some(id) {
                    other.output = Some(MASTER);
                }
            }
            let state = strip.state.into_inner().unwrap_or_else(|p| p.into_inner());
            Ok((state.instrument, state.effect))
        })
    }

    /// Which strip a strip's output goes to; `None` is nowhere but its sends.
    pub fn set_output(&self, id: StripId, to: Option<StripId>) -> Result<(), EngineError> {
        if id == MASTER {
            return Err(EngineError::Master);
        }
        self.edit(|graph| {
            let at = graph.index_of(id)?;
            if let Some(to) = to {
                graph.index_of(to)?;
                if graph.hears(id, to) {
                    return Err(EngineError::Cycle);
                }
            }
            graph.strips[at].output = to;
            Ok(())
        })
    }

    /// Sends a strip's sound, after its fader, to an input of another: 0 is the main input and
    /// 1 to 3 the sidechains. A gain of nothing or less takes the send away.
    pub fn set_send(&self, id: StripId, to: StripId, port: usize, gain: f32) -> Result<(), EngineError> {
        if id == MASTER {
            return Err(EngineError::Master);
        }
        if port >= INPUT_PORTS {
            return Err(EngineError::BadPort);
        }
        self.edit(|graph| {
            let at = graph.index_of(id)?;
            graph.index_of(to)?;
            if graph.hears(id, to) {
                return Err(EngineError::Cycle);
            }
            let sends = &mut graph.strips[at].sends;
            sends.retain(|s| !(s.to == to && s.port == port));
            if gain > 0.0 {
                sends.push(SendSpec { to, port, gain });
            }
            Ok(())
        })
    }

    pub fn set_gain(&self, id: StripId, gain: f32) -> Result<(), EngineError> {
        let graph = read(&self.shared.graph);
        graph.strips[graph.index_of(id)?].gain.store(gain.max(0.0).to_bits(), Ordering::Relaxed);
        Ok(())
    }

    /// -1 is left, 1 right.
    pub fn set_pan(&self, id: StripId, pan: f32) -> Result<(), EngineError> {
        let graph = read(&self.shared.graph);
        graph.strips[graph.index_of(id)?].pan.store(pan.clamp(-1.0, 1.0).to_bits(), Ordering::Relaxed);
        Ok(())
    }

    pub fn set_mute(&self, id: StripId, mute: bool) -> Result<(), EngineError> {
        let graph = read(&self.shared.graph);
        graph.strips[graph.index_of(id)?].mute.store(mute, Ordering::Relaxed);
        Ok(())
    }

    /// Whether a strip's effect is passed over: what comes in goes out as it came, and the
    /// effect's lateness is no longer allowed for.
    pub fn set_bypass(&self, id: StripId, bypass: bool) -> Result<(), EngineError> {
        self.edit(|graph| {
            let at = graph.index_of(id)?;
            graph.strips[at].bypassed = bypass;
            Ok(())
        })
    }

    /// Which strip is played by hand, so that what is played on it is heard at once and not a
    /// lead late: it and everything it feeds are rendered as the device asks. `None` is none.
    pub fn set_live(&self, id: Option<StripId>) -> Result<(), EngineError> {
        let live = self.shared.live_pos.load(Ordering::Acquire);
        self.edit(|graph| {
            if let Some(id) = id {
                graph.index_of(id)?;
            }
            for strip in &mut graph.strips {
                strip.live = Some(strip.id) == id;
            }
            // Stopped, what was rendered ahead is silence and tails, and is dropped so the
            // strip answers from now.
            if !graph.transport.playing {
                for strip in &mut graph.strips {
                    let state = strip.state.get_mut().unwrap_or_else(|p| p.into_inner());
                    state.pos = state.pos.min(live);
                }
            }
            Ok(())
        })
    }

    /// Whether effects on the live path that are late by more than
    /// [`MONITOR_THRESHOLD_SECONDS`] are passed over, so that playing by hand stays quick.
    pub fn set_quick_monitoring(&self, on: bool) {
        let _ = self.edit(|graph| {
            graph.quick_monitoring = on;
            Ok(())
        });
    }

    /// Puts an instrument or effect on a strip, or none, and gives back what was there.
    pub fn set_processor(
        &self,
        id: StripId,
        slot: Slot,
        processor: Option<Box<dyn Processor>>,
    ) -> Result<Option<Box<dyn Processor>>, EngineError> {
        self.edit(|graph| {
            let at = graph.index_of(id)?;
            if matches!(slot, Slot::Instrument) && graph.strips[at].kind != StripKind::Track {
                return Err(EngineError::Master);
            }
            let state = graph.strips[at].state.get_mut().unwrap_or_else(|p| p.into_inner());
            Ok(match slot {
                Slot::Instrument => std::mem::replace(&mut state.instrument, processor),
                Slot::Effect => std::mem::replace(&mut state.effect, processor),
            })
        })
    }

    /// Puts the saw back on a track.
    pub fn set_saw(&self, id: StripId) -> Result<Option<Box<dyn Processor>>, EngineError> {
        self.set_processor(id, Slot::Instrument, Some(Box::new(Saw::new(self.shared.sample_rate))))
    }

    /// Works the delays out again, after an instrument or effect has changed how late it is.
    pub fn latency_changed(&self) {
        let _ = self.edit(|_| Ok(()));
    }

    /// How late the whole mix is, in frames.
    pub fn latency(&self) -> u32 {
        read(&self.shared.graph).total_latency
    }

    /// How many frames pass between a frame being handed to the device and its being heard.
    pub fn set_output_latency(&self, frames: u32) {
        self.shared.output_latency.store(frames, Ordering::Relaxed);
    }

    // -- What is played ---------------------------------------------------------------------

    /// The notes of a track, replacing what it had. While playing, notes sounding are let go
    /// and the new notes are taken up from where the strip has rendered to; a note already
    /// begun is not begun again.
    pub fn set_notes(&self, id: StripId, notes: &[Note]) -> Result<(), EngineError> {
        let graph = read(&self.shared.graph);
        let strip = &graph.strips[graph.index_of(id)?];
        let mut state = lock(&strip.state);
        let state = &mut *state;
        // A note is the note it was where it is struck on the same beat, at the same pitch, as
        // hard: it keeps its id, however long it now is. Any other is new, with an id no note
        // of the strip has had.
        let same = |note: &Note| (note.start.to_bits(), note.pitch.to_bits(), note.velocity.to_bits());
        let mut had: std::collections::HashMap<_, Vec<u32>> = std::collections::HashMap::new();
        for (note, id) in &state.notes {
            had.entry(same(note)).or_default().push(*id);
        }
        let mut given = Vec::with_capacity(notes.len());
        for note in notes {
            let id = had.get_mut(&same(note)).and_then(Vec::pop).unwrap_or_else(|| {
                state.next_note = state.next_note.wrapping_add(1) & 0x7FFF_FFFF;
                0x8000_0000 | state.next_note
            });
            given.push((*note, id));
        }
        let mut seq = Vec::with_capacity(given.len() * 2);
        for (note, id) in &given {
            seq.push(Seq { beat: note.start, on: true, id: *id, pitch: note.pitch, velocity: note.velocity });
            seq.push(Seq {
                beat: note.start + note.length.max(0.0),
                on: false,
                id: *id,
                pitch: note.pitch,
                velocity: 0.0,
            });
        }
        // By time, a note's end ahead of another's start on the same beat.
        seq.sort_by(|a, b| a.beat.total_cmp(&b.beat).then(a.on.cmp(&b.on)));
        if graph.transport.playing {
            let pos = state.pos;
            let origin = graph.transport.origin_beat;
            let frame = |beat: f64| graph.transport.frame_of(&graph.tempo, self.shared.sample_rate, beat);
            // Whether a beat is behind where the strip has rendered to. A beat before the one
            // playing began or last jumped to is, whatever frame it would be given.
            let passed = |beat: f64| beat < origin || frame(beat) < pos;
            // What is sounding of the notes it had goes on where the note is still there and
            // still to be let go, and is let go now, itself and nothing else, where it is not:
            // what the instrument is doing with its other notes is its own affair. A note that
            // is new here and part way through is not struck late, and not being down, its
            // letting go is passed over when it comes.
            let StripState { down, played, .. } = &mut *state;
            down.retain(|(id, pitch)| {
                let kept = given.iter().any(|(note, same)| same == id && !passed(note.start + note.length.max(0.0)));
                if !kept {
                    played.push(EventKind::NoteOff { id: *id, pitch: *pitch });
                }
                kept
            });
            state.cursor = seq.partition_point(|s| passed(s.beat));
        }
        state.seq = Arc::new(seq);
        state.notes = given;
        Ok(())
    }

    /// An automation lane of a strip, replacing the one it had for that target; no points takes
    /// it away. It is followed from the strip's next block, playing or stopped: stopped, a lane
    /// holds its value at the beat the song is stopped on.
    pub fn set_lane(&self, id: StripId, target: LaneTarget, points: &[Point]) -> Result<(), EngineError> {
        let mut points: Vec<Point> =
            points.iter().copied().filter(|p| p.beat.is_finite() && p.value.is_finite()).collect();
        points.sort_by(|a, b| a.beat.total_cmp(&b.beat));
        let graph = read(&self.shared.graph);
        let strip = &graph.strips[graph.index_of(id)?];
        let mut state = lock(&strip.state);
        state.lanes.retain(|lane| lane.target != target);
        if !points.is_empty() {
            state.lanes.push(Lane { target, points, sent: None });
        }
        Ok(())
    }

    /// A sound of a track, starting on a beat, in place of the one the track had by that
    /// number. Its frames are to be at the engine's rate. It is heard from the strip's next
    /// block: what the strip has rendered ahead is the sound it had. Gives back the sound it
    /// was, to be dropped where the caller chooses and never by a thread that renders.
    pub fn set_clip(
        &self,
        id: StripId,
        clip: u32,
        beat: f64,
        sound: Arc<Sound>,
    ) -> Result<Option<Arc<Sound>>, EngineError> {
        let graph = read(&self.shared.graph);
        let strip = &graph.strips[graph.index_of(id)?];
        if strip.kind != StripKind::Track {
            return Err(EngineError::Master);
        }
        let mut state = lock(&strip.state);
        match state.clips.iter_mut().find(|c| c.id == clip) {
            Some(had) => {
                had.beat = beat;
                Ok(Some(std::mem::replace(&mut had.sound, sound)))
            }
            None => {
                state.clips.push(Clip { id: clip, beat, sound });
                Ok(None)
            }
        }
    }

    /// Takes a sound off a track, and gives it back.
    pub fn remove_clip(&self, id: StripId, clip: u32) -> Result<Option<Arc<Sound>>, EngineError> {
        let graph = read(&self.shared.graph);
        let strip = &graph.strips[graph.index_of(id)?];
        let mut state = lock(&strip.state);
        let at = state.clips.iter().position(|c| c.id == clip);
        Ok(at.map(|at| state.clips.swap_remove(at).sound))
    }

    /// A sound of a track, as the track has it.
    pub fn clip(&self, id: StripId, clip: u32) -> Option<Arc<Sound>> {
        let graph = read(&self.shared.graph);
        let strip = &graph.strips[graph.index_of(id).ok()?];
        let state = lock(&strip.state);
        state.clips.iter().find(|c| c.id == clip).map(|c| c.sound.clone())
    }

    pub fn set_tempo(&self, points: &[TempoPoint]) {
        write(&self.shared.graph).tempo = TempoMap::new(points);
    }

    /// The bars as they are played, for instruments and effects that follow the bar.
    pub fn set_bars(&self, bars: &[Bar]) {
        let mut bars = bars.to_vec();
        bars.sort_by(|a, b| a.start.total_cmp(&b.start));
        write(&self.shared.graph).bars = bars;
    }

    /// The metronome's clicks; none is no metronome. A click before the beat playing starts
    /// from is the count-in.
    pub fn set_clicks(&self, clicks: &[ClickAt]) {
        let mut clicks = clicks.to_vec();
        clicks.sort_by(|a, b| a.beat.total_cmp(&b.beat));
        let mut graph = write(&self.shared.graph);
        let transport = graph.transport;
        let now = self.shared.live_pos.load(Ordering::Acquire);
        let cursor =
            clicks.partition_point(|c| transport.frame_of(&graph.tempo, self.shared.sample_rate, c.beat) < now);
        graph.click.get_mut().unwrap_or_else(|p| p.into_inner()).cursor = cursor;
        graph.clicks = clicks;
    }

    pub fn set_click_gain(&self, gain: f32) {
        self.shared.click_gain.store(gain.max(0.0).to_bits(), Ordering::Relaxed);
    }

    /// Plays from `beat`, after `count_in` beats in which only the metronome sounds. A note
    /// that `beat` is part way through is struck there, as hard as it is written; not after a
    /// count-in.
    pub fn play(&self, beat: f64, count_in: f64) {
        let mut graph = write(&self.shared.graph);
        let live = self.shared.live_pos.load(Ordering::Acquire);
        graph.transport =
            Transport { playing: true, origin_frame: live, origin_beat: beat - count_in.max(0.0), heard_from: beat };
        for strip in &mut graph.strips {
            let state = strip.state.get_mut().unwrap_or_else(|p| p.into_inner());
            Self::rewind(state, live, false);
            Self::let_go(state);
            // The fader and pan are where they are set from the first frame played, and do not
            // make their way there from wherever a block rendered while stopped last had them:
            // whether one had been rendered since they were set was the threads' doing, and two
            // engines given the same things then played a first block that was not the same.
            state.gains = (f32::NAN, f32::NAN);
            state.cursor = state.seq.partition_point(|s| s.beat < beat);
            if count_in <= 0.0 {
                Self::chase(state, beat);
            }
        }
        let from = beat - count_in.max(0.0);
        let cursor = graph.clicks.partition_point(|c| c.beat < from);
        graph.click.get_mut().unwrap_or_else(|p| p.into_inner()).cursor = cursor;
        drop(graph);
        self.wake();
    }

    /// Says where the song is while it is stopped, as the place a cursor is on: the automation
    /// lanes hold their values there, so that what is played by hand is heard as it will be at
    /// that place. What was rendered ahead, which is silence and what is dying away, is dropped,
    /// so the lanes are there at once. Playing, it does nothing.
    pub fn locate(&self, beat: f64) {
        let mut graph = write(&self.shared.graph);
        if graph.transport.playing || !beat.is_finite() {
            return;
        }
        let live = self.shared.live_pos.load(Ordering::Acquire);
        graph.transport.origin_beat = beat;
        for strip in &mut graph.strips {
            let state = strip.state.get_mut().unwrap_or_else(|p| p.into_inner());
            state.pos = state.pos.min(live);
        }
        drop(graph);
        self.wake();
    }

    /// While playing, goes on from `beat` instead, at once. A note that was sounding and that
    /// `beat` is part way through sounds on; any other that was sounding is let go; and a note
    /// that `beat` is part way through and that was not sounding is struck. What was rendered
    /// ahead gives way over [`FADE_SECONDS`] to what is rendered in its place. Stopped, it does
    /// nothing.
    pub fn jump(&self, beat: f64) {
        let mut graph = write(&self.shared.graph);
        if !graph.transport.playing || !beat.is_finite() {
            return;
        }
        let live = self.shared.live_pos.load(Ordering::Acquire);
        graph.transport = Transport { playing: true, origin_frame: live, origin_beat: beat, heard_from: beat };
        for strip in &mut graph.strips {
            let state = strip.state.get_mut().unwrap_or_else(|p| p.into_inner());
            Self::rewind(state, live, true);
            state.cursor = state.seq.partition_point(|s| s.beat < beat);
            Self::chase(state, beat);
        }
        let cursor = graph.clicks.partition_point(|c| c.beat < beat);
        graph.click.get_mut().unwrap_or_else(|p| p.into_inner()).cursor = cursor;
        drop(graph);
        self.wake();
    }

    /// Stops. Every note of the song that is sounding is let go, to die away as the instrument
    /// has it, and what was rendered ahead gives way over [`FADE_SECONDS`] to that. A note
    /// played by hand is left to the hand.
    pub fn stop(&self) {
        let mut graph = write(&self.shared.graph);
        let live = self.shared.live_pos.load(Ordering::Acquire);
        let beat = self.heard_beat_in(&graph, live);
        let was = graph.transport.playing;
        graph.transport = Transport { playing: false, origin_frame: live, origin_beat: beat, heard_from: beat };
        for strip in &mut graph.strips {
            let state = strip.state.get_mut().unwrap_or_else(|p| p.into_inner());
            Self::rewind(state, live, was);
            Self::let_go(state);
        }
        drop(graph);
        self.wake();
    }

    /// Drops what a strip rendered past `live`, to be rendered again. With `fading`, the first
    /// of it is kept, and what is rendered in its place comes in over it, so that the two meet
    /// without a click.
    fn rewind(state: &mut StripState, live: u64, fading: bool) {
        if state.pos <= live {
            return;
        }
        state.fade_len = 0;
        if fading {
            let frames = ((state.pos - live) as usize).min(state.fade.left.len());
            for i in 0..frames {
                let index = ((live + i as u64) & state.ring.mask) as usize;
                state.fade.left[i] = state.ring.left[index];
                state.fade.right[i] = state.ring.right[index];
            }
            state.fade_at = live;
            state.fade_len = frames;
        }
        state.pos = live;
    }

    /// Lets go every note of the song the strip's instrument has down, each by its own id.
    fn let_go(state: &mut StripState) {
        let StripState { down, played, .. } = state;
        played.extend(down.drain(..).map(|(id, pitch)| EventKind::NoteOff { id, pitch }));
    }

    /// Has the strip's instrument sounding what `beat` is part way through and nothing else of
    /// the song: a note that is down and is such a note stays down, any other that is down is
    /// let go, and such a note that is not down is struck.
    fn chase(state: &mut StripState, beat: f64) {
        let StripState { down, played, notes, .. } = state;
        let through = |note: &Note| note.start < beat && note.start + note.length.max(0.0) > beat;
        down.retain(|(id, pitch)| {
            let kept = notes.iter().any(|(note, same)| same == id && through(note));
            if !kept {
                played.push(EventKind::NoteOff { id: *id, pitch: *pitch });
            }
            kept
        });
        for (note, id) in notes.iter().filter(|(note, _)| through(note)) {
            if !down.iter().any(|(held, _)| held == id) {
                played.push(EventKind::NoteOn { id: *id, pitch: note.pitch, velocity: note.velocity });
                down.push((*id, note.pitch));
            }
        }
    }

    pub fn playing(&self) -> bool {
        read(&self.shared.graph).transport.playing
    }

    fn heard_beat_in(&self, graph: &Graph, frame: u64) -> f64 {
        let late = u64::from(graph.total_latency) + u64::from(self.shared.output_latency.load(Ordering::Relaxed));
        graph.transport.beat_of(&graph.tempo, self.shared.sample_rate, frame.saturating_sub(late))
    }

    /// The beat being heard now: where the device is, less how late the mix and the device
    /// are, carried on by the clock since the device last asked.
    pub fn heard_beat(&self) -> f64 {
        let graph = read(&self.shared.graph);
        let live = self.shared.live_pos.load(Ordering::Acquire);
        let since = self.shared.started.elapsed().as_nanos() as u64 - self.shared.asked_at.load(Ordering::Relaxed);
        let carried = if self.shared.asked_at.load(Ordering::Relaxed) == 0 {
            0
        } else {
            ((since as f64 * 1e-9).min(0.05) * self.shared.sample_rate) as u64
        };
        self.heard_beat_in(&graph, live + carried)
    }

    /// Plays a note by hand on a strip, from its next block. `id` ties the end to the start
    /// and must be below 2^31.
    pub fn note_on(&self, strip: StripId, id: u32, pitch: f32, velocity: f32) -> Result<(), EngineError> {
        self.played(strip, EventKind::NoteOn { id: id & 0x7fff_ffff, pitch, velocity })
    }

    pub fn note_off(&self, strip: StripId, id: u32, pitch: f32) -> Result<(), EngineError> {
        self.played(strip, EventKind::NoteOff { id: id & 0x7fff_ffff, pitch })
    }

    fn played(&self, strip: StripId, kind: EventKind) -> Result<(), EngineError> {
        let graph = read(&self.shared.graph);
        lock(&graph.strips[graph.index_of(strip)?].state).played.push(kind);
        Ok(())
    }

    // -- Sound out --------------------------------------------------------------------------

    /// What the device asks for: fills `out`, left and right in turn, and moves the clock on.
    /// While a rendering to a file is under way the device is given silence.
    pub fn read(&self, out: &mut [f32]) {
        let shared = &*self.shared;
        if shared.offline.load(Ordering::Acquire) {
            out.fill(0.0);
            return;
        }
        let graph = read(&shared.graph);
        let master = graph.index_of(MASTER).unwrap_or(0);
        let click_gain = f32_of(&shared.click_gain);
        let mut done = 0;
        while done < out.len() / 2 {
            let frames = (out.len() / 2 - done).min(MAX_BLOCK);
            let live = shared.live_pos.load(Ordering::Acquire);
            render_until(shared, &graph, master, live + frames as u64);
            let chunk = &mut out[done * 2..(done + frames) * 2];
            {
                let state = lock(&graph.strips[master].state);
                let mut click = lock(&graph.click);
                let click = &mut *click;
                click.events.clear();
                if graph.transport.playing {
                    while let Some(next) = graph.clicks.get(click.cursor) {
                        let frame = graph.transport.frame_of(&graph.tempo, shared.sample_rate, next.beat);
                        if frame >= live + frames as u64 {
                            break;
                        }
                        let velocity = match next.kind {
                            ClickKind::Bar => 1.0,
                            ClickKind::Beat => 0.6,
                            ClickKind::Division => 0.3,
                        };
                        let kind = EventKind::NoteOn { id: 0, pitch: 0.0, velocity };
                        click.events.push(Event { at: frame.saturating_sub(live) as u32, kind });
                        click.cursor += 1;
                    }
                }
                click.click.process(&mut Block {
                    frames,
                    events: &click.events,
                    inputs: &[],
                    out: &mut click.out,
                    transport: BlockTransport::STOPPED,
                });
                click.delay.run(&mut click.out, frames);
                for i in 0..frames {
                    let frame = live + i as u64;
                    let index = (frame & state.ring.mask) as usize;
                    let l = state.ring.left[index] + click.out.left[i] * click_gain;
                    let r = state.ring.right[index] + click.out.right[i] * click_gain;
                    // Never past full scale, whatever a patch does.
                    chunk[i * 2] = l.clamp(-1.0, 1.0);
                    chunk[i * 2 + 1] = r.clamp(-1.0, 1.0);
                }
            }
            shared.live_pos.store(live + frames as u64, Ordering::Release);
            done += frames;
        }
        shared.asked_at.store(shared.started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        drop(graph);
        if let Ok(mut woken) = shared.wake.try_lock() {
            *woken = true;
            shared.woken.notify_one();
        }
    }

    /// Plays from `from` to `to`, in beats, and for `tail` seconds after, as fast as the
    /// machine allows, handing each block to `sink`, left and right. The device hears silence
    /// meanwhile, and the metronome is left out. Afterwards the engine is stopped.
    pub fn render(&self, from: f64, to: f64, tail: f64, sink: &mut dyn FnMut(&[f32], &[f32])) {
        let shared = &*self.shared;
        shared.offline.store(true, Ordering::Release);
        let start = {
            let mut graph = write(&shared.graph);
            let start = shared.live_pos.load(Ordering::Acquire);
            // Everything from one frame, a little after anything rendered ahead.
            let start = graph
                .strips
                .iter_mut()
                .map(|s| s.state.get_mut().unwrap_or_else(|p| p.into_inner()).pos)
                .fold(start, u64::max);
            graph.transport = Transport { playing: true, origin_frame: start, origin_beat: from, heard_from: from };
            for strip in &mut graph.strips {
                let state = strip.state.get_mut().unwrap_or_else(|p| p.into_inner());
                state.pos = start;
                state.gains = (f32::NAN, f32::NAN);
                state.cursor = state.seq.partition_point(|s| s.beat < from);
                state.fade_len = 0;
                state.down.clear();
                state.played.clear();
                state.played.push(EventKind::AllNotesOff);
            }
            start
        };
        let graph = read(&shared.graph);
        let seconds = graph.tempo.seconds_at(to) - graph.tempo.seconds_at(from) + tail.max(0.0);
        // The mix is late by its latency, which is left off the front.
        let skip = u64::from(graph.total_latency);
        let total = (seconds.max(0.0) * shared.sample_rate) as u64 + skip;
        let master = graph.index_of(MASTER).unwrap_or(0);
        let (mut left, mut right) = (vec![0.0; MAX_BLOCK], vec![0.0; MAX_BLOCK]);
        let mut done = 0;
        while done < total {
            let frames = ((total - done) as usize).min(MAX_BLOCK);
            let until = start + done + frames as u64;
            for level in &graph.levels {
                shared.pool.install(|| level.par_iter().for_each(|at| render_until(shared, &graph, *at, until)));
            }
            let state = lock(&graph.strips[master].state);
            for i in 0..frames {
                let index = ((start + done + i as u64) & state.ring.mask) as usize;
                left[i] = state.ring.left[index];
                right[i] = state.ring.right[index];
            }
            drop(state);
            let from_frame = (skip.saturating_sub(done) as usize).min(frames);
            if from_frame < frames {
                sink(&left[from_frame..frames], &right[from_frame..frames]);
            }
            done += frames as u64;
        }
        drop(graph);
        let end = start + total;
        let mut graph = write(&shared.graph);
        shared.live_pos.store(end, Ordering::Release);
        graph.transport = Transport { playing: false, origin_frame: end, origin_beat: to, heard_from: to };
        for strip in &mut graph.strips {
            let state = strip.state.get_mut().unwrap_or_else(|p| p.into_inner());
            Self::rewind(state, end, false);
            Self::let_go(state);
        }
        drop(graph);
        shared.offline.store(false, Ordering::Release);
        self.wake();
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shared.quit.store(true, Ordering::Relaxed);
        self.wake();
        if let Some(ahead) = self.ahead.take() {
            let _ = ahead.join();
        }
    }
}
