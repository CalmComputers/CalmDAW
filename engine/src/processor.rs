//! What makes or changes sound on a strip: an instrument or an effect. The engine knows only
//! this trait; the built-in saw and click implement it here, and a CLAP plugin in calmdaw-host.

use std::any::Any;

/// The most frames a processor is asked for at once.
pub const MAX_BLOCK: usize = 512;

/// How many stereo inputs a strip has: the main one and three sidechains, as CalmSynth has them.
pub const INPUT_PORTS: usize = 4;

/// Something played, and the frame of the block it falls on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Event {
    pub at: u32,
    pub kind: EventKind,
}

/// Pitch is in semitones as MIDI counts keys, and may fall between them. Velocity runs 0 to 1.
/// A note's `id` ties its end to its start.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum EventKind {
    NoteOn {
        id: u32,
        pitch: f32,
        velocity: f32,
    },
    NoteOff {
        id: u32,
        pitch: f32,
    },
    /// Every note sounding is let go.
    AllNotesOff,
}

/// Where the song is at the start of a block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BlockTransport {
    pub playing: bool,
    pub beat: f64,
    pub bpm: f64,
    pub bar_start: f64,
    pub bar_length: f64,
}

impl BlockTransport {
    pub const STOPPED: Self = Self { playing: false, beat: 0.0, bpm: 120.0, bar_start: 0.0, bar_length: 4.0 };
}

/// One stereo buffer.
#[derive(Clone)]
pub struct Stereo {
    pub left: Vec<f32>,
    pub right: Vec<f32>,
}

impl Stereo {
    pub fn new(frames: usize) -> Self {
        Self { left: vec![0.0; frames], right: vec![0.0; frames] }
    }

    pub fn clear(&mut self, frames: usize) {
        self.left[..frames].fill(0.0);
        self.right[..frames].fill(0.0);
    }
}

/// One block of work. `inputs` has [`INPUT_PORTS`] buffers; an instrument is given silence.
/// The output is written over, not added to.
pub struct Block<'a> {
    pub frames: usize,
    pub events: &'a [Event],
    pub inputs: &'a [Stereo],
    pub out: &'a mut Stereo,
    pub transport: BlockTransport,
}

pub trait Processor: Send + Any {
    /// How many frames late the output is.
    fn latency(&self) -> u32 {
        0
    }

    fn process(&mut self, block: &mut Block<'_>);

    /// Sets one of the processor's own parameters, by the number it knows it by, from the start
    /// of the next block: how an automation lane moves it.
    fn set_param(&mut self, id: u32, value: f64) {
        let _ = (id, value);
    }

    fn as_any_mut(&mut self) -> &mut dyn Any;
}

// ---------------------------------------------------------------------------------------------

const VOICES: usize = 16;

#[derive(Clone, Copy)]
struct SawVoice {
    id: u32,
    active: bool,
    held: bool,
    phase: f32,
    step: f32,
    velocity: f32,
    /// The amplitude envelope, 0 to 1.
    level: f32,
    /// The filter's envelope, 1 at the start of a note and falling.
    bright: f32,
    low: f32,
    age: u64,
}

/// The instrument a strip has when it has no plugin: a sawtooth through a low pass that opens
/// with the note and closes as it is held, harder struck notes brighter.
pub struct Saw {
    sample_rate: f32,
    voices: [SawVoice; VOICES],
    age: u64,
}

impl Saw {
    pub fn new(sample_rate: f64) -> Self {
        let voice = SawVoice {
            id: 0,
            active: false,
            held: false,
            phase: 0.0,
            step: 0.0,
            velocity: 0.0,
            level: 0.0,
            bright: 0.0,
            low: 0.0,
            age: 0,
        };
        Self { sample_rate: sample_rate as f32, voices: [voice; VOICES], age: 0 }
    }

    fn hear(&mut self, kind: EventKind) {
        match kind {
            EventKind::NoteOn { id, pitch, velocity } => {
                self.age += 1;
                // A free voice, else the one let go longest ago, else the oldest.
                let index = self
                    .voices
                    .iter()
                    .position(|v| !v.active)
                    .or_else(|| {
                        self.voices
                            .iter()
                            .enumerate()
                            .filter(|(_, v)| !v.held)
                            .min_by_key(|(_, v)| v.age)
                            .map(|(i, _)| i)
                    })
                    .unwrap_or_else(|| self.voices.iter().enumerate().min_by_key(|(_, v)| v.age).map_or(0, |(i, _)| i));
                let hz = 440.0 * ((pitch - 69.0) / 12.0).exp2();
                let voice = &mut self.voices[index];
                voice.id = id;
                voice.active = true;
                voice.held = true;
                voice.step = (hz / self.sample_rate).min(0.45);
                voice.velocity = velocity.clamp(0.0, 1.0);
                voice.bright = 1.0;
                voice.age = self.age;
                if voice.level < 1e-4 {
                    voice.phase = 0.5;
                    voice.low = 0.0;
                }
            }
            EventKind::NoteOff { id, .. } => {
                for voice in self.voices.iter_mut().filter(|v| v.held && v.id == id) {
                    voice.held = false;
                }
            }
            EventKind::AllNotesOff => {
                for voice in &mut self.voices {
                    voice.held = false;
                }
            }
        }
    }

    fn run(&mut self, left: &mut [f32], right: &mut [f32]) {
        let rate = self.sample_rate;
        let attack = 1.0 / (0.004 * rate);
        let release = (-1.0 / (0.09 * rate)).exp();
        let closing = (-1.0 / (0.35 * rate)).exp();
        for voice in self.voices.iter_mut().filter(|v| v.active) {
            for (l, r) in left.iter_mut().zip(right.iter_mut()) {
                // The saw, with the step at its wrap rounded off (polyBLEP).
                let t = voice.phase;
                let dt = voice.step;
                let mut saw = 2.0 * t - 1.0;
                if t < dt {
                    let x = t / dt;
                    saw -= x + x - x * x - 1.0;
                } else if t > 1.0 - dt {
                    let x = (t - 1.0) / dt;
                    saw -= x * x + x + x + 1.0;
                }
                voice.phase += dt;
                if voice.phase >= 1.0 {
                    voice.phase -= 1.0;
                }
                if voice.held {
                    voice.level = (voice.level + attack).min(1.0);
                } else {
                    voice.level *= release;
                }
                voice.bright *= closing;
                // One pole, its corner a few harmonics up and higher while the note is new.
                let harmonics = 2.0 + (4.0 + 10.0 * voice.velocity) * voice.bright;
                let corner = (voice.step * harmonics).min(0.45);
                let k = 1.0 - (-std::f32::consts::TAU * corner).exp();
                voice.low += k * (saw - voice.low);
                // Louder while new, settling to a little over half, as a struck or plucked note does.
                let out = voice.low * voice.level * (0.6 + 0.4 * voice.bright) * (0.35 + 0.65 * voice.velocity) * 0.18;
                *l += out;
                *r += out;
            }
            if !voice.held && voice.level < 1e-4 {
                voice.active = false;
                voice.level = 0.0;
            }
        }
    }
}

impl Processor for Saw {
    fn process(&mut self, block: &mut Block<'_>) {
        block.out.clear(block.frames);
        let mut from = 0;
        for event in block.events {
            let at = (event.at as usize).min(block.frames);
            if at > from {
                self.run(&mut block.out.left[from..at], &mut block.out.right[from..at]);
                from = at;
            }
            self.hear(event.kind);
        }
        self.run(&mut block.out.left[from..block.frames], &mut block.out.right[from..block.frames]);
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

// ---------------------------------------------------------------------------------------------

/// The pitch of the click on the first beat of a bar, C 6, and on the others, C 5.
pub const CLICK_ACCENT_HZ: f32 = 1046.50;
pub const CLICK_HZ: f32 = 523.25;

/// The metronome: a sine that starts an octave up for 10 ms and dies away in about 80. A note
/// with a velocity above 0.8 is the first beat of a bar, and one under a half a division of a
/// beat, at half the level.
pub struct Click {
    sample_rate: f32,
    hz: f32,
    phase: f32,
    level: f32,
    /// Frames since the click began; past its length it is silent.
    age: u32,
}

impl Click {
    pub fn new(sample_rate: f64) -> Self {
        Self { sample_rate: sample_rate as f32, hz: CLICK_HZ, phase: 0.0, level: 1.0, age: u32::MAX }
    }

    fn run(&mut self, left: &mut [f32], right: &mut [f32]) {
        let length = (0.08 * self.sample_rate) as u32;
        let high = (0.01 * self.sample_rate) as u32;
        // 60 dB down at the end.
        let decay = (-6.9 / (0.08 * self.sample_rate)).exp();
        for (l, r) in left.iter_mut().zip(right.iter_mut()) {
            if self.age >= length {
                *l = 0.0;
                *r = 0.0;
                continue;
            }
            let hz = if self.age < high { self.hz * 2.0 } else { self.hz };
            let out = (self.phase * std::f32::consts::TAU).sin() * decay.powi(self.age as i32) * 0.5 * self.level;
            self.phase += hz / self.sample_rate;
            if self.phase >= 1.0 {
                self.phase -= 1.0;
            }
            self.age += 1;
            *l = out;
            *r = out;
        }
    }
}

impl Processor for Click {
    fn process(&mut self, block: &mut Block<'_>) {
        let mut from = 0;
        for event in block.events {
            let at = (event.at as usize).min(block.frames);
            self.run(&mut block.out.left[from..at], &mut block.out.right[from..at]);
            from = at;
            if let EventKind::NoteOn { velocity, .. } = event.kind {
                self.hz = if velocity > 0.8 { CLICK_ACCENT_HZ } else { CLICK_HZ };
                self.level = if velocity < 0.5 { 0.5 } else { 1.0 };
                self.phase = 0.0;
                self.age = 0;
            }
        }
        self.run(&mut block.out.left[from..block.frames], &mut block.out.right[from..block.frames]);
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}
