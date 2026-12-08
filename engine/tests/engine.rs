//! The engine heard through its own sound: what is rendered to a file and what the device is
//! given are the same samples, however the threads fall.

use std::any::Any;

use calmdaw_engine::*;

const RATE: f64 = 48_000.0;

fn chord() -> Vec<Note> {
    vec![
        Note { start: 0.0, length: 1.0, pitch: 60.0, velocity: 0.8 },
        Note { start: 0.5, length: 1.0, pitch: 64.5, velocity: 0.6 },
        Note { start: 1.0, length: 0.5, pitch: 67.0, velocity: 1.0 },
    ]
}

fn rendered(engine: &Engine, to: f64, tail: f64) -> Vec<f32> {
    let mut out = Vec::new();
    engine.render(0.0, to, tail, &mut |left, right| {
        for (l, r) in left.iter().zip(right) {
            out.push(*l);
            out.push(*r);
        }
    });
    out
}

fn loudest(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0, |most, s| most.max(s.abs()))
}

/// Delays its input by a fixed number of frames and says so.
struct Late {
    line: Vec<(f32, f32)>,
    at: usize,
}

impl Late {
    fn new(frames: usize) -> Self {
        Self { line: vec![(0.0, 0.0); frames], at: 0 }
    }
}

impl Processor for Late {
    fn latency(&self) -> u32 {
        self.line.len() as u32
    }

    fn process(&mut self, block: &mut Block<'_>) {
        for i in 0..block.frames {
            let heard = (block.inputs[0].left[i], block.inputs[0].right[i]);
            let out = std::mem::replace(&mut self.line[self.at], heard);
            self.at = (self.at + 1) % self.line.len();
            block.out.left[i] = out.0;
            block.out.right[i] = out.1;
        }
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[test]
fn a_track_sounds_and_two_engines_render_the_same() {
    // Two engines, since an instrument still dying away from one rendering colours the next.
    let render = || {
        let engine = Engine::new(RATE, 0);
        let track = engine.add_strip(StripKind::Track).unwrap();
        engine.set_notes(track, &chord()).unwrap();
        rendered(&engine, 2.0, 0.5)
    };
    let (first, second) = (render(), render());
    assert_eq!(first.len(), (1.5 * RATE) as usize * 2);
    assert!(loudest(&first) > 0.01, "the saw is heard");
    assert!(loudest(&first) <= 1.0);
    assert!(first == second, "a second rendering is the same samples");
}

#[test]
fn two_tracks_alike_are_one_track_twice_as_loud() {
    let one = Engine::new(RATE, 0);
    let track = one.add_strip(StripKind::Track).unwrap();
    one.set_notes(track, &chord()).unwrap();
    let alone = rendered(&one, 2.0, 0.2);

    let two = Engine::new(RATE, 0);
    for _ in 0..2 {
        let track = two.add_strip(StripKind::Track).unwrap();
        two.set_notes(track, &chord()).unwrap();
    }
    let both = rendered(&two, 2.0, 0.2);
    assert_eq!(alone.len(), both.len());
    for (a, b) in alone.iter().zip(&both) {
        assert_eq!(a * 2.0, *b);
    }
}

#[test]
fn a_late_effect_is_lined_up_with_what_is_not_late() {
    let one = Engine::new(RATE, 0);
    let track = one.add_strip(StripKind::Track).unwrap();
    one.set_notes(track, &chord()).unwrap();
    let alone = rendered(&one, 2.0, 0.2);

    // One track straight to the master, one through an effect 3000 frames late, and a bus
    // late by 700 more that hears the first.
    let two = Engine::new(RATE, 0);
    let dry = two.add_strip(StripKind::Track).unwrap();
    let wet = two.add_strip(StripKind::Track).unwrap();
    two.set_notes(dry, &chord()).unwrap();
    two.set_notes(wet, &chord()).unwrap();
    two.set_processor(wet, Slot::Effect, Some(Box::new(Late::new(3000)))).unwrap();
    let bus = two.add_strip(StripKind::Bus).unwrap();
    two.set_processor(bus, Slot::Effect, Some(Box::new(Late::new(700)))).unwrap();
    two.set_send(dry, bus, 0, 1.0).unwrap();
    assert_eq!(two.latency(), 3000);
    let all = rendered(&two, 2.0, 0.2);
    assert_eq!(alone.len(), all.len());
    for (i, (a, b)) in alone.iter().zip(&all).enumerate() {
        assert!((a * 3.0 - b).abs() < 1e-6, "frame {} is {} and not {}", i / 2, b, a * 3.0);
    }
}

#[test]
fn the_device_hears_what_a_rendering_writes() {
    let build = || {
        let engine = Engine::new(RATE, 0);
        let live = engine.add_strip(StripKind::Track).unwrap();
        let ahead = engine.add_strip(StripKind::Track).unwrap();
        let bus = engine.add_strip(StripKind::Bus).unwrap();
        engine.set_notes(live, &chord()).unwrap();
        engine.set_notes(ahead, &chord()[..2]).unwrap();
        engine.set_send(ahead, bus, 0, 0.5).unwrap();
        engine.set_pan(ahead, -0.5).unwrap();
        engine.set_live(Some(live)).unwrap();
        engine
    };
    let file = rendered(&build(), 2.0, 0.25);
    let engine = build();

    // The device, asking in blocks of odd sizes, with pauses for the ahead thread to work in.
    engine.play(0.0, 0.0);
    let mut heard = Vec::new();
    let sizes = [128usize, 37, 512, 1000, 1, 256];
    let mut turn = 0;
    while heard.len() < file.len() {
        let mut block = vec![0.0; sizes[turn % sizes.len()] * 2];
        engine.read(&mut block);
        heard.extend_from_slice(&block);
        turn += 1;
        if turn % 7 == 0 {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
    engine.stop();
    assert!(loudest(&file) > 0.01);
    for (i, (a, b)) in file.iter().zip(&heard).enumerate() {
        assert_eq!(a, b, "frame {}", i / 2);
    }
}

#[test]
fn a_note_played_on_the_live_strip_is_heard_at_once_and_elsewhere_a_lead_late() {
    let engine = Engine::new(RATE, 0);
    let live = engine.add_strip(StripKind::Track).unwrap();
    let other = engine.add_strip(StripKind::Track).unwrap();
    engine.set_live(Some(live)).unwrap();
    let mut block = vec![0.0; 256];
    // The device has been running a while, and the ahead thread has its lead.
    for _ in 0..200 {
        engine.read(&mut block);
        std::thread::sleep(std::time::Duration::from_micros(300));
    }
    assert_eq!(loudest(&block), 0.0);

    engine.note_on(live, 1, 60.0, 1.0).unwrap();
    engine.read(&mut block);
    assert!(loudest(&block) > 0.0, "heard in the block after it was played");
    engine.note_off(live, 1, 60.0).unwrap();
    for _ in 0..400 {
        engine.read(&mut block);
    }
    assert!(loudest(&block) < 1e-3, "and gone once let go");

    for _ in 0..200 {
        engine.read(&mut block);
        std::thread::sleep(std::time::Duration::from_micros(300));
    }
    engine.note_on(other, 1, 60.0, 1.0).unwrap();
    engine.read(&mut block);
    assert_eq!(loudest(&block), 0.0, "a strip rendered ahead has not got to it yet");
    let mut frames = 128;
    while loudest(&block) == 0.0 && frames < 48_000 {
        engine.read(&mut block);
        frames += 128;
    }
    let lead = (LEAD_SECONDS * RATE) as usize;
    assert!(frames + 512 >= lead && frames <= lead + 512, "heard {frames} frames on, a lead being {lead}");
}

#[test]
fn the_metronome_counts_in_before_the_notes() {
    let engine = Engine::new(RATE, 0);
    let track = engine.add_strip(StripKind::Track).unwrap();
    engine.set_notes(track, &[Note { start: 0.0, length: 1.0, pitch: 60.0, velocity: 1.0 }]).unwrap();
    engine.set_clicks(&[
        ClickAt { beat: -2.0, kind: ClickKind::Bar },
        ClickAt { beat: -1.0, kind: ClickKind::Beat },
        ClickAt { beat: 0.0, kind: ClickKind::Bar },
    ]);
    engine.play(0.0, 2.0);
    let mut heard = vec![0.0; 2 * 48_000 * 2];
    for block in heard.chunks_mut(256) {
        engine.read(block);
    }
    let frame = |f: usize| &heard[f * 2..(f + 2400) * 2];
    // 120 a minute: a beat is 24,000 frames. A click, silence, a click, silence, then the note.
    assert!(loudest(frame(0)) > 0.2);
    assert!(loudest(frame(12_000)) < 1e-3);
    assert!(loudest(frame(24_000)) > 0.2);
    assert!(loudest(frame(36_000)) < 1e-3);
    assert!(loudest(frame(60_000)) > 0.01, "the note sounds after the count-in");
    assert!((engine.heard_beat() - 2.0).abs() < 0.2, "and the beat is counted from the count-in");
}

#[test]
fn a_strip_cannot_hear_itself() {
    let engine = Engine::new(RATE, 0);
    let a = engine.add_strip(StripKind::Bus).unwrap();
    let b = engine.add_strip(StripKind::Bus).unwrap();
    engine.set_send(a, b, 1, 1.0).unwrap();
    assert_eq!(engine.set_send(b, a, 0, 1.0), Err(EngineError::Cycle));
    assert_eq!(engine.set_output(b, Some(a)), Err(EngineError::Cycle));
    assert_eq!(engine.set_send(a, a, 0, 1.0), Err(EngineError::Cycle));
    assert_eq!(engine.remove_strip(MASTER).err(), Some(EngineError::Master));
    engine.remove_strip(b).unwrap();
    assert_eq!(engine.set_gain(b, 1.0), Err(EngineError::NoSuchStrip));
}

#[test]
fn quick_monitoring_passes_over_a_late_effect_on_the_live_path() {
    let engine = Engine::new(RATE, 0);
    let track = engine.add_strip(StripKind::Track).unwrap();
    engine.set_processor(MASTER, Slot::Effect, Some(Box::new(Late::new(9000)))).unwrap();
    engine.set_live(Some(track)).unwrap();
    assert_eq!(engine.latency(), 9000);
    engine.set_quick_monitoring(true);
    assert_eq!(engine.latency(), 0);
    let mut block = vec![0.0; 256];
    engine.note_on(track, 1, 60.0, 1.0).unwrap();
    engine.read(&mut block);
    assert!(loudest(&block) > 0.0);
}

#[test]
fn a_bypassed_effect_is_passed_over_and_its_lateness_with_it() {
    let engine = Engine::new(RATE, 0);
    let track = engine.add_strip(StripKind::Track).unwrap();
    engine.set_notes(track, &chord()).unwrap();
    let dry = rendered(&engine, 2.0, 1.0);
    // An effect that silences what it is given, and says it is late.
    struct Silence;
    impl Processor for Silence {
        fn latency(&self) -> u32 {
            2000
        }
        fn process(&mut self, block: &mut Block<'_>) {
            block.out.clear(block.frames);
        }
        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }
    let other = Engine::new(RATE, 0);
    let track = other.add_strip(StripKind::Track).unwrap();
    other.set_notes(track, &chord()).unwrap();
    other.set_processor(track, Slot::Effect, Some(Box::new(Silence))).unwrap();
    assert_eq!(other.latency(), 2000);
    other.set_bypass(track, true).unwrap();
    assert_eq!(other.latency(), 0);
    assert!(rendered(&other, 2.0, 1.0) == dry, "bypassed, it is as if the effect were not there");
    other.set_bypass(track, false).unwrap();
    assert_eq!(loudest(&rendered(&other, 2.0, 1.0)), 0.0);
}
