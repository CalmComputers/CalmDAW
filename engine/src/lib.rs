//! The CalmDAW engine: strips, buses and sends, rendered ahead of the device on several threads,
//! with whatever is played by hand rendered as the device asks. It knows nothing of notation, of
//! plugin formats, or of the device: a caller gives it notes in beats and asks it for frames.

#![forbid(unsafe_code)]

pub mod audio;
mod engine;
mod processor;
mod tempo;
pub mod wav;

pub use audio::{Op, Play, Probe, Sound, Statement, Stretch, compile, outline, probe};
pub use engine::{
    ClickAt, ClickKind, Engine, EngineError, FADE_SECONDS, LEAD_SECONDS, LaneTarget, MASTER, MONITOR_THRESHOLD_SECONDS,
    Note, Point, Shape, Slot, StripId, StripKind, value_at,
};
pub use processor::{
    Block, BlockTransport, CLICK_ACCENT_HZ, CLICK_HZ, Click, Event, EventKind, INPUT_PORTS, MAX_BLOCK, Processor, Saw,
    Stereo,
};
pub use tempo::{Bar, TempoMap, TempoPoint};
