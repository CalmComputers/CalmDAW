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

#[test]
fn a_lane_gets_from_each_point_to_the_next_by_the_shape_of_the_one_it_leaves() {
    let points = [
        Point { beat: 0.0, value: 0.0, shape: Shape::Linear },
        Point { beat: 4.0, value: 1.0, shape: Shape::Hold },
        Point { beat: 6.0, value: 0.0, shape: Shape::SlowStart },
        Point { beat: 8.0, value: 1.0, shape: Shape::SlowEnd },
        Point { beat: 10.0, value: 0.0, shape: Shape::Linear },
    ];
    let at = |beat| value_at(&points, beat).unwrap();
    assert_eq!((at(-1.0), at(0.0), at(1.0), at(3.0)), (0.0, 0.0, 0.25, 0.75));
    // Held until the next point, then there at once.
    assert_eq!((at(4.0), at(5.99), at(6.0)), (1.0, 1.0, 0.0));
    // Slowly at first: a quarter of the way at the half.
    assert_eq!(at(7.0), 0.25);
    // Fast at first: three quarters of the way down at the half.
    assert_eq!(at(9.0), 0.25);
    assert_eq!((at(10.0), at(99.0)), (0.0, 0.0));
    assert_eq!(value_at(&[], 1.0), None);
}

#[test]
fn a_lane_moves_the_fader_and_tells_a_processor_its_parameter() {
    // The fader, down to nothing over the first beat: the note fades with it.
    let engine = Engine::new(RATE, 0);
    let track = engine.add_strip(StripKind::Track).unwrap();
    engine.set_notes(track, &[Note { start: 0.0, length: 2.0, pitch: 60.0, velocity: 1.0 }]).unwrap();
    let plain = rendered(&engine, 2.0, 0.0);
    let faded = Engine::new(RATE, 0);
    let track = faded.add_strip(StripKind::Track).unwrap();
    faded.set_notes(track, &[Note { start: 0.0, length: 2.0, pitch: 60.0, velocity: 1.0 }]).unwrap();
    faded
        .set_lane(
            track,
            LaneTarget::Gain,
            &[
                Point { beat: 0.0, value: 1.0, shape: Shape::Linear },
                Point { beat: 1.0, value: 0.0, shape: Shape::Linear },
            ],
        )
        .unwrap();
    let out = rendered(&faded, 2.0, 0.0);
    let frame = |f: usize, of: &[f32]| loudest(&of[f * 2..(f + 1200) * 2]);
    assert!(frame(1200, &out) > 0.5 * frame(1200, &plain));
    assert!(frame(18_000, &out) < 0.4 * frame(18_000, &plain));
    assert_eq!(loudest(&out[26_000 * 2..]), 0.0, "silent past the lane's end at nothing");

    // A processor is told its parameter's value, block by block, and only as it moves.
    struct Told(std::sync::Arc<std::sync::Mutex<Vec<(u32, f64)>>>);
    impl Processor for Told {
        fn process(&mut self, block: &mut Block<'_>) {
            block.out.clear(block.frames);
        }
        fn set_param(&mut self, id: u32, value: f64) {
            self.0.lock().unwrap().push((id, value));
        }
        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }
    let told = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let engine = Engine::new(RATE, 0);
    let track = engine.add_strip(StripKind::Track).unwrap();
    engine.set_processor(track, Slot::Effect, Some(Box::new(Told(told.clone())))).unwrap();
    engine
        .set_lane(
            track,
            LaneTarget::Effect(7),
            &[
                Point { beat: 0.0, value: 0.0, shape: Shape::Linear },
                Point { beat: 1.0, value: 1.0, shape: Shape::Hold },
            ],
        )
        .unwrap();
    rendered(&engine, 2.0, 0.0);
    let told = told.lock().unwrap();
    assert!(told.iter().all(|(id, _)| *id == 7));
    assert_eq!(told.first().unwrap().1, 0.0);
    assert_eq!(told.last().unwrap().1, 1.0);
    // A beat is 24,000 frames, in blocks of 512: some 47 values on the way up, then none while it holds.
    assert!((45..=50).contains(&told.len()), "told {} times", told.len());
    assert!(told.windows(2).all(|w| w[0].1 < w[1].1));
}

#[test]
fn stopped_the_lanes_hold_their_values_where_the_song_is_said_to_be() {
    // The fader, from full at the start down to nothing at the fourth beat.
    let engine = Engine::new(RATE, 0);
    let track = engine.add_strip(StripKind::Track).unwrap();
    engine.set_live(Some(track)).unwrap();
    engine
        .set_lane(
            track,
            LaneTarget::Gain,
            &[
                Point { beat: 0.0, value: 1.0, shape: Shape::Linear },
                Point { beat: 4.0, value: 0.0, shape: Shape::Linear },
            ],
        )
        .unwrap();
    // A note held by hand is as loud as the lane has the fader where the song is.
    let heard = |beat: f64| {
        engine.locate(beat);
        engine.note_on(track, 1, 60.0, 1.0).unwrap();
        let mut block = vec![0.0; 9600];
        engine.read(&mut block);
        engine.read(&mut block);
        engine.note_off(track, 1, 60.0).unwrap();
        let level = loudest(&block);
        let mut rest = vec![0.0; 48_000 * 2];
        engine.read(&mut rest);
        level
    };
    let (full, half, none) = (heard(0.0), heard(2.0), heard(4.0));
    assert!(full > 0.01);
    assert!((half / full - 0.5).abs() < 0.05, "half way down the lane is half as loud: {half} against {full}");
    assert_eq!(none, 0.0);
}

/// Given its notes again while it plays, a strip lets go of nothing that is still among them:
/// a note keeps its id, so what is sounding of it goes on, and only a note that is gone or
/// changed is let go, itself and no other (Rory, 10 December 2026: "we should send a note off
/// for that specific one ... a generational kind of thing"). Until then every sounding note
/// was let go whenever a strip was given notes.
#[test]
fn notes_given_again_while_playing_let_go_only_what_has_gone() {
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Heard {
        On(u32, f32),
        Off(u32),
        All,
    }
    struct Listens(std::sync::Arc<std::sync::Mutex<Vec<Heard>>>);
    impl Processor for Listens {
        fn process(&mut self, block: &mut Block<'_>) {
            let mut heard = self.0.lock().unwrap();
            for event in block.events.iter() {
                heard.push(match event.kind {
                    EventKind::NoteOn { id, pitch, .. } => Heard::On(id, pitch),
                    EventKind::NoteOff { id, .. } => Heard::Off(id),
                    _ => Heard::All,
                });
            }
            block.out.clear(block.frames);
        }
        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }
    let heard = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let engine = Engine::new(RATE, 0);
    let track = engine.add_strip(StripKind::Track).unwrap();
    engine.set_processor(track, Slot::Instrument, Some(Box::new(Listens(heard.clone())))).unwrap();
    // Live, so that it is rendered as the device asks and no further.
    engine.set_live(Some(track)).unwrap();
    let long = |pitch: f32| Note { start: 0.0, length: 4.0, pitch, velocity: 0.8 };
    let later = Note { start: 2.0, length: 1.0, pitch: 72.0, velocity: 0.8 };
    engine.set_notes(track, &[long(60.0), long(64.0), later]).unwrap();
    engine.play(0.0, 0.0);
    let mut device = vec![0.0f32; 2 * 4800];
    let mut take = |engine: &Engine| {
        engine.read(&mut device);
        std::mem::take(&mut *heard.lock().unwrap())
    };
    // Both long notes struck.
    let begun = take(&engine);
    let ids: Vec<u32> = begun.iter().filter_map(|h| if let Heard::On(id, _) = h { Some(*id) } else { None }).collect();
    assert_eq!(begun, vec![Heard::On(ids[0], 60.0), Heard::On(ids[1], 64.0)]);
    assert_ne!(ids[0], ids[1]);
    // The same notes again: nothing is told the instrument.
    engine.set_notes(track, &[long(60.0), long(64.0), later]).unwrap();
    assert_eq!(take(&engine), vec![]);
    // One made shorter, to end later on: it sounds on, and is let go when its new end comes.
    engine.set_notes(track, &[Note { length: 1.0, ..long(60.0) }, long(64.0), later]).unwrap();
    assert_eq!(take(&engine), vec![]);
    // One gone, and a note that is new and part way through: the one is let go, itself, and
    // the other is not struck late, nor let go when its end comes.
    let new = Note { start: 0.1, length: 2.0, pitch: 67.0, velocity: 0.8 };
    engine.set_notes(track, &[Note { length: 1.0, ..long(60.0) }, new, later]).unwrap();
    assert_eq!(take(&engine), vec![Heard::Off(ids[1])]);
    // A beat is 24,000 frames: the shortened note is let go there, by the id it was struck by.
    let mut rest = Vec::new();
    for _ in 0..4 {
        rest.extend(take(&engine));
    }
    assert_eq!(rest, vec![Heard::Off(ids[0])]);
    // A note not yet come to keeps its place: struck on its beat, at 48,000 frames.
    for _ in 0..6 {
        rest.extend(take(&engine));
    }
    assert!(matches!(rest.last(), Some(Heard::On(_, pitch)) if *pitch == 72.0), "{rest:?}");
    // Stopping lets go what is sounding, each note itself: here the one just struck.
    let Some(Heard::On(last, _)) = rest.last().copied() else { unreachable!() };
    engine.stop();
    assert_eq!(take(&engine), vec![Heard::Off(last)]);

    // Playing from part way through a note strikes it there (Rory, 11 December 2026: "notes
    // that are partway through should be played"), and one that begins there is struck once.
    engine.set_notes(track, &[long(60.0), later]).unwrap();
    engine.play(2.0, 0.0);
    let begun = take(&engine);
    let Heard::On(held, _) = begun[0] else { panic!("{begun:?}") };
    assert!(matches!(begun[..], [Heard::On(_, 60.0), Heard::On(_, 72.0)]), "{begun:?}");
    // A jump to somewhere else in the long note leaves it sounding, and lets the other go.
    engine.jump(1.0);
    let jumped = take(&engine);
    assert!(matches!(jumped[..], [Heard::Off(id)] if id != held), "{jumped:?}");
    // A jump to where it is not lets it go; and one back into it strikes it again.
    engine.jump(5.0);
    assert_eq!(take(&engine), vec![Heard::Off(held)]);
    engine.jump(3.5);
    assert_eq!(take(&engine), vec![Heard::On(held, 60.0)]);
    // It is let go where it ends, half a beat on: 12,000 frames.
    let mut rest = Vec::new();
    for _ in 0..3 {
        rest.extend(take(&engine));
    }
    assert_eq!(rest, vec![Heard::Off(held)]);
    engine.stop();
    assert_eq!(take(&engine), vec![]);
}

/// Stopping does not cut off what was rendered ahead: that gives way, over a few milliseconds,
/// to the notes dying away, so no frame is far from the one before it (Rory, 11 December 2026:
/// "we should fade out gracefully").
#[test]
fn stopping_and_jumping_leave_no_step_in_the_sound() {
    let engine = Engine::new(RATE, 0);
    let live = engine.add_strip(StripKind::Track).unwrap();
    let ahead = engine.add_strip(StripKind::Track).unwrap();
    engine.set_live(Some(live)).unwrap();
    // Low and soft, so that the saw's own edge is small beside a cut.
    engine.set_notes(ahead, &[Note { start: 0.0, length: 64.0, pitch: 36.0, velocity: 0.3 }]).unwrap();
    engine.play(0.0, 0.0);
    let mut heard: Vec<f32> = Vec::new();
    let mut block = vec![0.0f32; 256];
    let mut run = |engine: &Engine, blocks: usize, heard: &mut Vec<f32>| {
        for _ in 0..blocks {
            engine.read(&mut block);
            heard.extend(block.iter().step_by(2));
            std::thread::sleep(std::time::Duration::from_micros(300));
        }
    };
    run(&engine, 300, &mut heard);
    let step = |samples: &[f32]| samples.windows(2).fold(0.0f32, |most, pair| most.max((pair[1] - pair[0]).abs()));
    let playing = step(&heard[heard.len() / 2..]);
    assert!(loudest(&heard) > 0.01);
    let from = heard.len() - 1;
    engine.jump(32.0);
    run(&engine, 100, &mut heard);
    engine.stop();
    run(&engine, 300, &mut heard);
    assert!(step(&heard[from..]) <= playing * 1.5, "{} against {playing}", step(&heard[from..]));
    assert!(loudest(&heard[heard.len() - 1000..]) < 1e-3, "and it dies away");
}

// -- Audio on a track -------------------------------------------------------------------------

/// The fader and pan at rest are 1 but for the last bit of a float.
fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < 1e-6
}

/// A second of a sound that is 0.25 on the left and -0.25 on the right throughout.
fn level() -> std::sync::Arc<Sound> {
    std::sync::Arc::new(Sound { rate: RATE, left: vec![0.25; RATE as usize], right: vec![-0.25; RATE as usize] })
}

#[test]
fn a_sound_on_a_track_is_heard_from_its_beat_for_as_long_as_it_lasts() {
    let engine = Engine::new(RATE, 2);
    let track = engine.add_strip(StripKind::Track).unwrap();
    // At 120 to the minute a beat is half a second: the sound is from 0.5 s to 1.5 s.
    engine.set_clip(track, 1, 1.0, level()).unwrap();
    let out = rendered(&engine, 4.0, 0.0);
    let frame = |seconds: f64| (seconds * RATE) as usize * 2;
    assert_eq!(loudest(&out[..frame(0.5)]), 0.0);
    assert!(close(out[frame(0.5)], 0.25) && close(out[frame(0.5) + 1], -0.25));
    assert!(close(out[frame(1.5) - 2], 0.25) && close(out[frame(1.5) - 1], -0.25));
    assert_eq!(loudest(&out[frame(1.5)..]), 0.0);
}

#[test]
fn played_from_part_way_through_a_sound_it_is_heard_from_there() {
    let engine = Engine::new(RATE, 2);
    let track = engine.add_strip(StripKind::Track).unwrap();
    let ramp: Vec<f32> = (0..RATE as usize).map(|i| i as f32 / RATE as f32).collect();
    engine.set_clip(track, 1, 0.0, std::sync::Arc::new(Sound { rate: RATE, left: ramp.clone(), right: ramp })).unwrap();
    let mut out = Vec::new();
    engine.render(1.0, 2.0, 0.0, &mut |left, _| out.extend_from_slice(left));
    // A beat in is half a second in.
    assert!(close(out[0], 0.5), "{}", out[0]);
    assert!(close(out[100], 0.5 + 100.0 / RATE as f32));
}

#[test]
fn a_sound_put_in_place_of_another_is_the_one_heard_and_one_taken_off_is_not() {
    let engine = Engine::new(RATE, 2);
    let track = engine.add_strip(StripKind::Track).unwrap();
    engine.set_clip(track, 1, 0.0, level()).unwrap();
    let quiet = std::sync::Arc::new(Sound { rate: RATE, left: vec![0.125; 100], right: vec![0.125; 100] });
    assert!(engine.set_clip(track, 1, 0.0, quiet).unwrap().is_some());
    assert_eq!(engine.clip(track, 1).unwrap().frames(), 100);
    assert!(close(loudest(&rendered(&engine, 1.0, 0.0)), 0.125));
    assert!(engine.remove_clip(track, 1).unwrap().is_some());
    assert_eq!(loudest(&rendered(&engine, 1.0, 0.0)), 0.0);
    // The master and a bus have no sounds of their own.
    assert!(engine.set_clip(MASTER, 1, 0.0, level()).is_err());
}
