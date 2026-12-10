//! CalmSynth hosted, where this machine has it built: `CALMDAW_TEST_CLAP` names the file, and
//! otherwise it is looked for in the CalmSynth checkout beside this one. Without it the tests
//! pass having done nothing.

use calmdaw_engine::*;
use calmdaw_host::*;

const RATE: f64 = 48_000.0;
const INSTRUMENT: &str = "com.calmcomputers.calmsynth";
const EFFECT: &str = "com.calmcomputers.calmsynth.effect";

fn clap() -> Option<String> {
    let path = std::env::var("CALMDAW_TEST_CLAP")
        .unwrap_or_else(|_| concat!(env!("CARGO_MANIFEST_DIR"), "/../../CalmSynth/build/CalmSynth.clap").to_string());
    std::path::Path::new(&path).exists().then_some(path)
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

#[test]
fn the_file_holds_the_instrument_and_the_effect() {
    let Some(path) = clap() else { return };
    let ids: Vec<String> = plugins_in(&path).unwrap().into_iter().map(|(id, _)| id).collect();
    assert!(ids.iter().any(|id| id == INSTRUMENT));
    assert!(ids.iter().any(|id| id == EFFECT));
}

#[test]
fn the_instrument_plays_a_track_and_the_effect_passes_it_on() {
    let Some(path) = clap() else { return };
    let engine = Engine::new(RATE, 0);
    let track = engine.add_strip(StripKind::Track).unwrap();
    engine.set_notes(track, &[Note { start: 0.0, length: 1.0, pitch: 69.0, velocity: 0.8 }]).unwrap();

    let (mut synth, sounding) = Hosted::load(&path, INSTRUMENT, RATE).unwrap();
    engine.set_processor(track, Slot::Instrument, Some(sounding)).unwrap();
    let alone = rendered(&engine, 2.0, 1.0);
    // Whatever this machine's init patch is, it sounds while its key is held and has died away
    // a second after.
    let held = loudest(&alone[..48_000]);
    assert!(held > 0.01 && held <= 1.0, "loudest {held}");
    assert!(loudest(&alone[alone.len() - 4_800..]) < held * 0.5, "quieter once the key is up");

    // A new effect passes what it hears straight on.
    let (effect, passing) = Hosted::load(&path, EFFECT, RATE).unwrap();
    engine.set_processor(track, Slot::Effect, Some(passing)).unwrap();
    let through = rendered(&engine, 2.0, 1.0);
    assert!((loudest(&through[..48_000]) - held).abs() < 0.02, "loudest {}", loudest(&through[..48_000]));

    // The state is saved, and loads into another instance.
    let state = synth.save_state().unwrap();
    assert!(state.len() > 8);
    let (mut second, _) = Hosted::load(&path, INSTRUMENT, RATE).unwrap();
    second.load_state(&state).unwrap();

    // The instrument's parameters: every input of the patch that is not for sound is one, named
    // for its module and worded in its own units; the rest of the pool is hidden.
    let params = synth.params();
    let shown: Vec<&Param> = params.iter().filter(|p| !p.hidden).collect();
    assert!(params.len() > 1000 && !shown.is_empty() && shown.len() < params.len());
    let first = shown[0];
    let said = synth.param_text(first.id, 0.5).unwrap();
    assert!(!said.is_empty());
    assert!(synth.param_parse(first.id, &said).is_some(), "{} reads back {said}", first.name);
    assert!(synth.param_value(first.id).is_some());

    // The plugin is told its track's name, and what it asks of the main thread is done.
    synth.set_track_name("Piano");
    synth.tick(|| None, |_| {});
    synth.set_track_name("Grand Piano");
    synth.tick(|| None, |_| {});

    let effect_half = engine.set_processor(track, Slot::Effect, None).unwrap();
    effect.close(effect_half);
    let synth_half = engine.set_saw(track).unwrap();
    synth.close(synth_half);
    second.close(None);
}

#[test]
fn the_effect_passes_the_saw_through() {
    let Some(path) = clap() else { return };
    let engine = Engine::new(RATE, 0);
    let track = engine.add_strip(StripKind::Track).unwrap();
    engine.set_notes(track, &[Note { start: 0.0, length: 1.0, pitch: 69.0, velocity: 0.8 }]).unwrap();
    let dry = rendered(&engine, 2.0, 0.1);
    let (effect, passing) = Hosted::load(&path, EFFECT, RATE).unwrap();
    engine.set_processor(track, Slot::Effect, Some(passing)).unwrap();
    let wet = rendered(&engine, 2.0, 0.1);
    assert!(loudest(&dry) > 0.01);
    assert!((loudest(&wet) - loudest(&dry)).abs() < 1e-3, "wet {} dry {}", loudest(&wet), loudest(&dry));
    let half = engine.set_processor(track, Slot::Effect, None).unwrap();
    effect.close(half);
}

/// Several started at once, each on a thread of its own, are each as one started by itself: its
/// state loaded, and sounding on its strip.
#[test]
fn plugins_started_together_each_have_their_state_and_sound() {
    let Some(path) = clap() else { return };
    let (mut first, _) = Hosted::load(&path, INSTRUMENT, RATE).unwrap();
    let state = first.save_state().unwrap();
    let made: Vec<(Hosted, Option<Vec<u8>>)> =
        (0..6).map(|_| (Hosted::make(&path, INSTRUMENT, RATE).unwrap(), Some(state.clone()))).collect();
    let engine = Engine::new(RATE, 0);
    let mut kept = Vec::new();
    for (mut hosted, started) in start_all(made) {
        assert_eq!(hosted.save_state().unwrap(), state);
        let track = engine.add_strip(StripKind::Track).unwrap();
        engine.set_notes(track, &[Note { start: 0.0, length: 1.0, pitch: 69.0, velocity: 0.8 }]).unwrap();
        engine.set_processor(track, Slot::Instrument, Some(started.unwrap())).unwrap();
        kept.push(hosted);
    }
    assert!(loudest(&rendered(&engine, 2.0, 1.0)[..48_000]) > 0.01);
    // A state that cannot be read is said of the one it was given, and the others start.
    let made = vec![
        (Hosted::make(&path, INSTRUMENT, RATE).unwrap(), Some(vec![1, 2, 3])),
        (Hosted::make(&path, INSTRUMENT, RATE).unwrap(), None),
    ];
    let started = start_all(made);
    assert!(started[0].1.is_err());
    assert!(started[1].1.is_ok());
}
