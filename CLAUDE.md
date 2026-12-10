# CalmDAW

A sound engine for sequenced music: strips, buses and sends, CLAP plugins as instruments and effects, a metronome, a MIDI keyboard, and rendering to a file. It is a Rust library with a C interface. Music Editor (`repos\musiceditor`) is its first user; it knows nothing of notation, and nothing of the sound device. It is GPL-3.0-only, as everything of ours that loads CalmSynth is.

## Layout

- `engine\` - calmdaw-engine: the strips, what joins them, the two tiers that render them, the saw and the click, the tempo map, and the WAV writer. No unsafe code, no plugin formats.
- `host\` - calmdaw-host: a CLAP plugin as the engine's `Processor`, by clack (github.com/prokopyl/clack, from git at the revision CalmSynth's plugin is built with, so both speak one CLAP).
- `ffi\` - calmdaw: the library a program loads, `calmdaw.dll`. Every function is in `ffi\src\lib.rs` with what it does; it also opens the MIDI keyboard, by the midir crate.

## The engine

**Time.** The engine's clock is frames, counted from when it was made, and never goes back. Music is in beats, a beat a quarter note, from the start of what is played; the tempo map (`tempo.rs`) turns one into the other and is constant between its points. A note's frame is worked out from its beat alone, so it falls on the same frame however the blocks are cut.

**Strips.** A track has an instrument (the saw until it is given a plugin) and an optional effect; a bus has inputs and an optional effect; the master is strip 0 and is always there. A strip's output goes to the master, to a bus, or nowhere. A send goes, after the fader, to any of another strip's four inputs: 0 the main one, 1 to 3 the sidechains, which is how CalmSynth's effect has them. A join that would have a strip hear itself is refused.

**Every strip renders into a ring of its own,** addressed by frame, after its fader and pan. `render_until` renders a strip up to a frame: it takes the strip's lock, renders what feeds it first, then the strip. Locks are always taken from a strip toward what feeds it, so threads never wait on each other in a circle.

**Two tiers.** A strip with nothing live in it is kept a lead (`LEAD_SECONDS`, 85 ms) ahead of the device by the ahead thread, the strips of one level of the graph side by side on a pool. The live strip (`set_live`: the one played by hand) and everything it feeds, which always includes the master, have a lead of nothing: the device's own callback (`Engine::read`) renders them, and finds the rest waiting in their rings. A strip that is not ready when the callback needs it is rendered there and then, so a late thread costs slack and never a hole or a shift. This is why a note played on the live strip is heard in the next block and one played elsewhere a lead late, and why a fader moved on a strip rendered ahead is heard a lead late.

**Delay compensation.** A processor says how late it is. Compiling the graph (`Graph::compile`, after every change to the strips or their joins) works out, level by level, how late each strip's output is, and holds every input of a strip back to the latest of them: an edge reads its source's ring that many frames back, and an instrument is held in a delay line. The whole mix is late by the master's figure, which the beat being heard (`heard_beat`) and the metronome allow for. Quick monitoring passes over an effect on the live path that is later than 12 ms, and `set_bypass` passes over a strip's effect for as long as the caller says; an effect passed over is late by nothing.

**Playing.** `play` drops what was rendered ahead, lets go every note of the song that is sounding, and starts the song from the device's frame; nothing is rendered beforehand, and the lead builds as it plays. A note the beat is part way through is struck there, as hard as it is written (Rory, 11 December 2026), though not after a count-in. `stop` lets go every note of the song that is sounding, each by its own id, and stops: the notes die away as their instruments have it, and a note played by hand is left to the hand. `jump` is for while it plays: the song goes on from another beat at once, a note that was sounding and that the new beat is part way through sounding on, any other that was sounding let go, and one the new beat is part way through that was not sounding struck (`Engine::chase`). A strip knows which notes of the song its instrument has down (`StripState::down`), which is what all three go by. Where the song stops or jumps, what a strip had rendered ahead is not cut off: the first 8 ms of it (`FADE_SECONDS`) are kept, and what is rendered in its place comes in over them, so the two meet without a click (`Engine::rewind`); until that day the 85 ms rendered ahead were dropped and the sound stepped to wherever the instrument had got to. Notes given while playing (`set_notes`) are taken up from where the strip has rendered to, and let go of nothing that is still among them (Rory, 10 December 2026): a note is the note it was where it is struck on the same beat, at the same pitch, as hard, and keeps the id it is struck and let go by, however long it now is; any other note has an id no note of the strip has had. So what is sounding of a note that is still there goes on, and is let go when its end, moved or not, comes; a sounding note that is gone, or struck otherwise, is let go at once, itself and no other; and a note that is new and already part way through is not struck late, and not being down, its letting go is passed over when it comes. Until then a strip given notes while playing let go everything it was sounding. CalmSynth knows a note by its id from the same day (its docs/engine/voices.md, section 1.1), so two notes on one key, one of the song's and one played by hand, or two of the song's overlapping, end apart; an instrument that knows only keys lets go the key. A count-in is beats before the beat playing starts from, in which only the metronome's clicks fall.

**Automation.** A strip has a lane for each thing of its that is automated (`set_lane`): its fader, its pan, or a parameter of its instrument or effect. A lane is points in beats, and gets from each to the next by the shape of the one it leaves: holding, in a straight line, slowly at first, or slowly at the end (`value_at`). It is worked out once a block, at the block's first frame: the fader and pan move to it in a straight line over the block, as they do when set by hand, and a processor is told its parameter's value where it has moved (`Processor::set_param`), which a CLAP plugin gets as a parameter event at the block's start and smooths as it will; CalmSynth glides a rest over 5 ms. Being sequenced, a lane is followed at each strip's own place, so it lines up with the notes whichever tier the strip is in. Stopped, a lane holds its value at the beat the song is stopped on, which a caller moves with `locate` as its cursor moves, so that a note played by hand there is heard as it will be. A plugin's parameters are listed, worded and read by `Hosted::params`, `param_text`, `param_parse` and `param_value`.

**The metronome** is not a strip: it is added to what the device is given, after the master, late by the mix's latency so it lines up with what is heard, and is left out of a rendering.

**Rendering to a file** (`Engine::render`) is the same rendering, unthrottled, level by level on the pool; the device hears silence meanwhile. The mix's latency is left off the front. Two engines given the same things render the same samples; one engine rendered twice may not, as an instrument still dying away colours what follows.

**The output never passes full scale:** what the device is given is clamped, and a sample that is not a number is silence.

## Plugins

A plugin has two halves. `Hosted` stays on the caller's main thread, which is CLAP's main thread: it makes the plugin, activates it, saves and loads its state, and restarts it when it asks (a change of latency, for CalmSynth). `ClapProcessor` is the half on a strip, run by whichever thread renders the strip. The plugin's requests are flags that `Hosted::tick` reads; nothing calls back into the caller.

- Notes go as CLAP notes; a pitch between two keys is the nearer key with a tuning expression. CalmSynth does not yet read the tuning.
- A plugin's ports are filled in order from the strip's inputs, so the effect's main input and sidechains are the strip's four; an instrument's inputs hear silence.
- The host offers no thread pool, so CalmSynth runs each instance on the one thread that renders its strip.
- Each plugin is given a block of silence when it is activated: CalmSynth does not sound a key pressed in the first block it is ever given.
- A plugin file stays loaded for the life of the process.
- A plugin that asks is told its track's name (`Hosted::set_track_name`, CLAP's track info), which CalmSynth takes for the instance's; and a plugin's saying its state is stale (`state.mark_dirty`) is what `calmdaw_tick` gives back, so the caller knows there is something to save.
- A state can be loaded into a plugin that is on a strip already and goes on sounding (`calmdaw_plugin_set_state`; Rory, 11 December 2026, for Music Editor's tracks that have the same instrument, each a plugin of its own given the other's state as that changes). CalmSynth replaces its patch at once, and a note it was sounding starts afresh in the new patch.

## Building and testing

- `cargo build --release -p calmdaw` writes `target\release\calmdaw.dll`, which Music Editor's build carries.
- `cargo test --workspace`, a second or so. The engine's tests (`engine\tests\engine.rs`) hold what matters: what the device is given is, sample for sample, what a rendering writes, with the threads falling as they may; strips late by different amounts line up; the live strip answers in a block.
- The hosting tests (`host\tests\calmsynth.rs`) use CalmSynth's plugin where it is built, `..\CalmSynth\build\CalmSynth.clap` or the file `CALMDAW_TEST_CLAP` names, and pass having done nothing without it. They assert what holds for any init patch.

## Not yet

- Audio on a track. A track's content is notes and automation.
- The engine runs for as long as it exists, silent or not; a plugin is never put to sleep.
- Undo of anything: the engine is told what is, not what changed.
