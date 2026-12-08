# CalmDAW

A sound engine for sequenced music, as a library: tracks, buses and sends, CLAP plugins as instruments and effects, a metronome, a MIDI keyboard, and rendering to a WAV file. It renders ahead of the sound device on several threads, and whatever is being played by hand as the device asks.

It is the engine of Music Editor, a Lightspeed program, and is built to host CalmSynth. `CLAUDE.md` describes how it works; `ffi\src\lib.rs` is its C interface.

GPL-3.0-only.
