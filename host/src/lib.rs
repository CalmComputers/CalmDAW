//! CLAP plugins as the engine's instruments and effects, by way of clack.
//!
//! A plugin has two halves. [`Hosted`] is the half CLAP keeps to the main thread: it makes the
//! plugin, saves and loads its state, and restarts it when it asks. [`ClapProcessor`] is the
//! half that makes sound, which the engine holds on a strip and runs on whichever thread
//! renders that strip. The plugin tells the host what it wants by raising flags, which
//! [`Hosted::tick`] reads from the main thread.

use std::any::Any;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::CString;
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use calmdaw_engine::{Block, BlockTransport, EventKind, MAX_BLOCK, Processor, Stereo};
use clack_extensions::audio_ports::{
    AudioPortInfoBuffer, AudioPortRescanFlags, HostAudioPorts, HostAudioPortsImpl, PluginAudioPorts,
};
use clack_extensions::latency::{HostLatency, HostLatencyImpl, PluginLatency};
use clack_extensions::log::{HostLog, HostLogImpl, LogSeverity};
use clack_extensions::note_ports::{HostNotePorts, HostNotePortsImpl, NoteDialects, NotePortRescanFlags};
use clack_extensions::params::{
    HostParams, HostParamsImplMainThread, HostParamsImplShared, ParamClearFlags, ParamInfoBuffer, ParamInfoFlags,
    ParamRescanFlags, PluginParams,
};
use clack_extensions::state::{HostState, HostStateImpl, PluginState};
use clack_extensions::track_info::{HostTrackInfo, HostTrackInfoImpl, PluginTrackInfo, TrackInfo, TrackInfoWriter};
use clack_host::events::EventFlags;
use clack_host::events::event_types::{
    NoteExpressionEvent, NoteExpressionType, NoteOffEvent, NoteOnEvent, ParamValueEvent, TransportEvent, TransportFlags,
};
use clack_host::prelude::*;
use clack_host::utils::Cookie;
use clack_host::utils::{BeatTime, SecondsTime};

/// What a plugin has asked of its host, from any thread, for the main thread to act on.
#[derive(Default)]
struct Asked {
    restart: AtomicBool,
    callback: AtomicBool,
    dirty: AtomicBool,
    latency: AtomicU32,
    /// Kept for the life of the process: clack's writer wants the name to outlive it, and a
    /// track is renamed a handful of times.
    track_name: Mutex<&'static [u8]>,
}

struct Shared {
    asked: Arc<Asked>,
    extensions: OnceLock<Extensions>,
}

#[derive(Clone, Copy)]
struct Extensions {
    audio_ports: Option<PluginAudioPorts>,
    latency: Option<PluginLatency>,
    state: Option<PluginState>,
    track_info: Option<PluginTrackInfo>,
    params: Option<PluginParams>,
}

/// One of a plugin's parameters, as the plugin describes it: the number it is known by, its
/// name, the least and most it goes to, and whether the plugin shows it at present.
#[derive(Clone, Debug, PartialEq)]
pub struct Param {
    pub id: u32,
    pub name: String,
    pub min: f64,
    pub max: f64,
    pub hidden: bool,
}

impl<'a> SharedHandler<'a> for Shared {
    fn initializing(&self, instance: InitializingPluginHandle<'a>) {
        let _ = self.extensions.set(Extensions {
            audio_ports: instance.get_extension(),
            latency: instance.get_extension(),
            state: instance.get_extension(),
            track_info: instance.get_extension(),
            params: instance.get_extension(),
        });
    }

    fn request_restart(&self) {
        self.asked.restart.store(true, Ordering::Release);
    }

    fn request_process(&self) {
        // Every plugin is processed for as long as its strip is there.
    }

    fn request_callback(&self) {
        self.asked.callback.store(true, Ordering::Release);
    }
}

struct MainThread<'a> {
    shared: &'a Shared,
}

impl<'a> MainThreadHandler<'a> for MainThread<'a> {
    fn initialized(&mut self, _instance: InitializedPluginHandle<'a>) {}
}

impl HostLogImpl for Shared {
    fn log(&self, _severity: LogSeverity, _message: &str) {}
}

impl HostAudioPortsImpl for MainThread<'_> {
    fn is_rescan_flag_supported(&self, _flag: AudioPortRescanFlags) -> bool {
        false
    }

    fn rescan(&mut self, _flag: AudioPortRescanFlags) {}
}

impl HostNotePortsImpl for MainThread<'_> {
    fn supported_dialects(&self) -> NoteDialects {
        NoteDialects::CLAP
    }

    fn rescan(&mut self, _flags: NotePortRescanFlags) {}
}

impl HostParamsImplMainThread for MainThread<'_> {
    fn rescan(&mut self, _flags: ParamRescanFlags) {}

    fn clear(&mut self, _param_id: ClapId, _flags: ParamClearFlags) {}
}

impl HostParamsImplShared for Shared {
    fn request_flush(&self) {}
}

impl HostLatencyImpl for MainThread<'_> {
    fn changed(&mut self) {
        // Read again once the plugin is active, which is when it may say so.
    }
}

impl HostStateImpl for MainThread<'_> {
    fn mark_dirty(&mut self) {
        self.shared.asked.dirty.store(true, Ordering::Release);
    }
}

impl HostTrackInfoImpl for MainThread<'_> {
    fn get(&mut self, writer: &mut TrackInfoWriter) {
        let name: &'static [u8] = *self.shared.asked.track_name.lock().unwrap_or_else(|p| p.into_inner());
        let mut info = TrackInfo::new();
        info.set_name(Some(name));
        writer.set(&info);
    }
}

struct DawHost;

impl HostHandlers for DawHost {
    type Shared<'a> = Shared;
    type MainThread<'a> = MainThread<'a>;
    type AudioProcessor<'a> = ();

    fn declare_extensions(builder: &mut HostExtensions<Self>, _shared: &Self::Shared<'_>) {
        builder
            .register::<HostLog>()
            .register::<HostAudioPorts>()
            .register::<HostNotePorts>()
            .register::<HostParams>()
            .register::<HostLatency>()
            .register::<HostState>()
            .register::<HostTrackInfo>();
    }
}

thread_local! {
    /// The plugin files loaded, by path. A file stays loaded for the life of the process:
    /// a plugin may have threads of its own that outlive its last instance.
    static ENTRIES: RefCell<HashMap<String, PluginEntry>> = RefCell::new(HashMap::new());
}

fn entry(path: &str) -> Result<PluginEntry, String> {
    ENTRIES.with(|entries| {
        if let Some(entry) = entries.borrow().get(path) {
            return Ok(entry.clone());
        }
        // SAFETY: loading a plugin runs its code, which is what the caller asked for by naming it.
        let entry = unsafe { PluginEntry::load(path) }.map_err(|e| format!("{path} could not be loaded: {e}"))?;
        entries.borrow_mut().insert(path.to_string(), entry.clone());
        Ok(entry)
    })
}

/// The IDs and names of the plugins a file holds.
pub fn plugins_in(path: &str) -> Result<Vec<(String, String)>, String> {
    let entry = entry(path)?;
    let factory = entry.get_plugin_factory().ok_or("the file has no plugins")?;
    Ok(factory
        .plugin_descriptors()
        .filter_map(|d| {
            Some((d.id()?.to_str().ok()?.to_string(), d.name().and_then(|n| n.to_str().ok()).unwrap_or("").to_string()))
        })
        .collect())
}

/// How many channels each of a plugin's ports has.
#[derive(Clone, Default)]
struct Ports {
    inputs: Vec<usize>,
    outputs: Vec<usize>,
}

/// The half of a plugin that stays on the main thread.
pub struct Hosted {
    instance: PluginInstance<DawHost>,
    asked: Arc<Asked>,
    extensions: Extensions,
    sample_rate: f64,
    ports: Ports,
}

impl Hosted {
    /// Makes the plugin `id` of the file at `path`, running at `sample_rate`, and gives its two
    /// halves. The second goes on a strip.
    pub fn load(path: &str, id: &str, sample_rate: f64) -> Result<(Self, Box<dyn Processor>), String> {
        let mut hosted = Self::make(path, id, sample_rate)?;
        let processor = hosted.start(None)?;
        Ok((hosted, processor))
    }

    /// Makes the plugin and does not start it: it makes no sound, and has no patch built, until
    /// [`Hosted::start`]. Making is quick and is the main thread's; starting is where a plugin
    /// builds what it plays, which for CalmSynth can be most of a tenth of a second, and a
    /// caller with several to start gives each a thread ([`start_all`]).
    pub fn make(path: &str, id: &str, sample_rate: f64) -> Result<Self, String> {
        let entry = entry(path)?;
        let id = CString::new(id).map_err(|_| "the plugin's ID has a zero in it")?;
        let info = HostInfo::new("CalmDAW", "CalmComputers", "https://rmichie.com", env!("CARGO_PKG_VERSION"))
            .map_err(|e| e.to_string())?;
        let asked = Arc::new(Asked::default());
        let theirs = asked.clone();
        let instance = PluginInstance::<DawHost>::new(
            move |_| Shared { asked: theirs, extensions: OnceLock::new() },
            |shared| MainThread { shared },
            &entry,
            &id,
            &info,
        )
        .map_err(|e| format!("the plugin could not be made: {e}"))?;
        let extensions = instance
            .access_shared_handler(|shared| shared.extensions.get().copied())
            .ok_or("the plugin did not start")?;
        let mut hosted = Self { instance, asked, extensions, sample_rate, ports: Ports::default() };
        hosted.ports = hosted.read_ports();
        Ok(hosted)
    }

    /// Starts a plugin made by [`Hosted::make`], loading `state` into it where there is any,
    /// and gives the half that goes on a strip. The state is loaded once the plugin is active,
    /// as it always was, so that a state the plugin cannot read is an error said here and not a
    /// patch quietly replaced by the plugin's own.
    pub fn start(&mut self, state: Option<&[u8]>) -> Result<Box<dyn Processor>, String> {
        let processor = self.activate()?;
        if let Some(state) = state.filter(|state| !state.is_empty()) {
            if let Err(why) = self.load_state(state) {
                let _ = self.instance.try_deactivate();
                return Err(format!("the plugin's state could not be loaded: {why}"));
            }
        }
        Ok(Box::new(processor))
    }

    fn read_ports(&mut self) -> Ports {
        let Some(ext) = self.extensions.audio_ports else {
            return Ports { inputs: Vec::new(), outputs: vec![2] };
        };
        let mut handle = self.instance.plugin_handle();
        let mut buffer = AudioPortInfoBuffer::new();
        let mut read = |is_input: bool| -> Vec<usize> {
            (0..ext.count(&mut handle, is_input))
                .map(|i| ext.get(&mut handle, i, is_input, &mut buffer).map_or(0, |info| info.channel_count as usize))
                .collect()
        };
        Ports { inputs: read(true), outputs: read(false) }
    }

    fn activate(&mut self) -> Result<ClapProcessor, String> {
        let configuration = PluginAudioConfiguration {
            sample_rate: self.sample_rate,
            min_frames_count: 1,
            max_frames_count: MAX_BLOCK as u32,
        };
        let stopped = self
            .instance
            .activate(|_, _| (), configuration)
            .map_err(|e| format!("the plugin could not be activated: {e}"))?;
        let latency = self.extensions.latency.map_or(0, |ext| ext.get(&mut self.instance.plugin_handle()));
        self.asked.latency.store(latency, Ordering::Release);
        let started = stopped.start_processing().map_err(|e| format!("the plugin would not start: {e}"))?;
        let mut processor = ClapProcessor::new(started, self.ports.clone(), self.asked.clone());
        // A block of silence before anything is played: CalmSynth does not sound a key pressed
        // in the first block it is ever given.
        let inputs: Vec<Stereo> = Vec::new();
        let mut out = Stereo::new(MAX_BLOCK);
        processor.process(&mut Block {
            frames: 64,
            events: &[],
            inputs: &inputs,
            out: &mut out,
            transport: BlockTransport::STOPPED,
        });
        Ok(processor)
    }

    /// What the main thread owes the plugin, to be called often. Where the plugin has asked to
    /// be restarted, `take` hands over its sounding half, which is stopped and started again,
    /// and `give` takes it back. Says whether how late the plugin is has changed.
    pub fn tick(
        &mut self,
        take: impl FnOnce() -> Option<Box<dyn Processor>>,
        give: impl FnOnce(Box<dyn Processor>),
    ) -> bool {
        if self.asked.callback.swap(false, Ordering::AcqRel) {
            self.instance.call_on_main_thread_callback();
        }
        if !self.asked.restart.swap(false, Ordering::AcqRel) {
            return false;
        }
        let before = self.asked.latency.load(Ordering::Acquire);
        let Some(mut processor) = take() else {
            return false;
        };
        if let Some(clap) = processor.as_any_mut().downcast_mut::<ClapProcessor>() {
            if let Some(started) = clap.audio.take() {
                self.instance.deactivate(started.stop_processing());
            }
            if let Ok(fresh) = self.activate() {
                clap.audio = fresh.audio;
                clap.held.clear();
            }
        }
        give(processor);
        self.asked.latency.load(Ordering::Acquire) != before
    }

    /// Whether the plugin's state has changed since this was last asked.
    pub fn take_dirty(&self) -> bool {
        self.asked.dirty.swap(false, Ordering::AcqRel)
    }

    pub fn latency(&self) -> u32 {
        self.asked.latency.load(Ordering::Acquire)
    }

    /// The name of the track the plugin is on, which a plugin that asks is told.
    pub fn set_track_name(&mut self, name: &str) {
        let mut kept = self.asked.track_name.lock().unwrap_or_else(|p| p.into_inner());
        if *kept == name.as_bytes() {
            return;
        }
        *kept = Box::leak(name.as_bytes().to_vec().into_boxed_slice());
        drop(kept);
        if let Some(ext) = self.extensions.track_info {
            ext.changed(&mut self.instance.plugin_handle());
        }
    }

    /// The plugin's parameters, as they are now: a plugin may name and hide them differently
    /// as its patch changes.
    pub fn params(&mut self) -> Vec<Param> {
        let Some(ext) = self.extensions.params else { return Vec::new() };
        let mut handle = self.instance.plugin_handle();
        let mut buffer = ParamInfoBuffer::new();
        (0..ext.count(&mut handle))
            .filter_map(|index| {
                let info = ext.get_info(&mut handle, index, &mut buffer)?;
                Some(Param {
                    id: info.id.get(),
                    name: String::from_utf8_lossy(info.name).trim_end_matches('\0').to_string(),
                    min: info.min_value,
                    max: info.max_value,
                    hidden: info.flags.contains(ParamInfoFlags::IS_HIDDEN),
                })
            })
            .collect()
    }

    /// A parameter's value as the plugin words it, "1000 Hz".
    pub fn param_text(&mut self, id: u32, value: f64) -> Option<String> {
        let ext = self.extensions.params?;
        let mut buffer = [std::mem::MaybeUninit::<u8>::uninit(); 256];
        let text = ext.value_to_text(&mut self.instance.plugin_handle(), ClapId::new(id), value, &mut buffer).ok()?;
        Some(String::from_utf8_lossy(text).into_owned())
    }

    /// The value a parameter has for words the plugin understands, as typed.
    pub fn param_parse(&mut self, id: u32, text: &str) -> Option<f64> {
        let ext = self.extensions.params?;
        let text = CString::new(text).ok()?;
        ext.text_to_value(&mut self.instance.plugin_handle(), ClapId::new(id), &text)
    }

    /// A parameter's value now.
    pub fn param_value(&mut self, id: u32) -> Option<f64> {
        let ext = self.extensions.params?;
        ext.get_value(&mut self.instance.plugin_handle(), ClapId::new(id))
    }

    pub fn save_state(&mut self) -> Result<Vec<u8>, String> {
        let ext = self.extensions.state.ok_or("the plugin keeps no state")?;
        let mut bytes = Vec::new();
        ext.save(&mut self.instance.plugin_handle(), &mut bytes).map_err(|e| e.to_string())?;
        Ok(bytes)
    }

    pub fn load_state(&mut self, bytes: &[u8]) -> Result<(), String> {
        let ext = self.extensions.state.ok_or("the plugin keeps no state")?;
        ext.load(&mut self.instance.plugin_handle(), &mut Cursor::new(bytes)).map_err(|e| e.to_string())
    }

    /// Ends the plugin. `processor` is its sounding half, taken off its strip first.
    pub fn close(mut self, processor: Option<Box<dyn Processor>>) {
        if let Some(mut processor) = processor {
            if let Some(clap) = processor.as_any_mut().downcast_mut::<ClapProcessor>() {
                if let Some(started) = clap.audio.take() {
                    self.instance.deactivate(started.stop_processing());
                }
            }
        }
        let _ = self.instance.try_deactivate();
    }
}

/// The half of a plugin that makes sound.
pub struct ClapProcessor {
    audio: Option<StartedPluginAudioProcessor<DawHost>>,
    asked: Arc<Asked>,
    inputs: Vec<Vec<Vec<f32>>>,
    outputs: Vec<Vec<Vec<f32>>>,
    input_ports: AudioPorts,
    output_ports: AudioPorts,
    events: EventBuffer,
    /// The keys held, each with its note's ID, so that all can be let go.
    held: Vec<(u16, u32)>,
    /// Parameters set since the last block, each for the start of the next.
    set: Vec<(u32, f64)>,
    steady: u64,
}

impl ClapProcessor {
    fn new(audio: StartedPluginAudioProcessor<DawHost>, ports: Ports, asked: Arc<Asked>) -> Self {
        let buffers = |counts: &[usize]| -> Vec<Vec<Vec<f32>>> {
            counts.iter().map(|channels| vec![vec![0.0; MAX_BLOCK]; *channels]).collect()
        };
        Self {
            audio: Some(audio),
            inputs: buffers(&ports.inputs),
            outputs: buffers(&ports.outputs),
            input_ports: AudioPorts::with_capacity(ports.inputs.iter().sum(), ports.inputs.len()),
            output_ports: AudioPorts::with_capacity(ports.outputs.iter().sum(), ports.outputs.len()),
            asked,
            events: EventBuffer::with_capacity(256),
            held: Vec::with_capacity(64),
            set: Vec::with_capacity(64),
            steady: 0,
        }
    }

    fn key_of(pitch: f32) -> (u16, f64) {
        let key = pitch.round().clamp(0.0, 127.0);
        (key as u16, f64::from(pitch - key))
    }
}

/// A note's ID as CLAP has them, below 2^31.
fn note_id(id: u32) -> u32 {
    if id & 0x8000_0000 != 0 { 0x4000_0000 | (id & 0x3fff_ffff) } else { id & 0x3fff_ffff }
}

impl Processor for ClapProcessor {
    fn latency(&self) -> u32 {
        self.asked.latency.load(Ordering::Acquire)
    }

    fn process(&mut self, block: &mut Block<'_>) {
        let frames = block.frames;
        block.out.clear(frames);
        let Some(audio) = self.audio.as_mut() else {
            return;
        };
        self.events.clear();
        for (id, value) in self.set.drain(..) {
            self.events.push(&ParamValueEvent::new(0, ClapId::new(id), Pckn::match_all(), value, Cookie::empty()));
        }
        for event in block.events {
            let at = event.at.min(frames.saturating_sub(1) as u32);
            match event.kind {
                EventKind::NoteOn { id, pitch, velocity } => {
                    let (key, tuning) = Self::key_of(pitch);
                    let id = note_id(id);
                    let pckn = Pckn::new(0u16, 0u16, key, id);
                    self.events.push(&NoteOnEvent::new(at, pckn, f64::from(velocity)));
                    if tuning != 0.0 {
                        self.events.push(&NoteExpressionEvent::new(at, pckn, NoteExpressionType::Tuning, tuning));
                    }
                    self.held.push((key, id));
                }
                EventKind::NoteOff { id, pitch } => {
                    let (key, _) = Self::key_of(pitch);
                    let id = note_id(id);
                    self.events.push(&NoteOffEvent::new(at, Pckn::new(0u16, 0u16, key, id), 0.0));
                    if let Some(found) = self.held.iter().position(|h| *h == (key, id)) {
                        self.held.swap_remove(found);
                    }
                }
                EventKind::AllNotesOff => {
                    for (key, id) in self.held.drain(..) {
                        self.events.push(&NoteOffEvent::new(at, Pckn::new(0u16, 0u16, key, id), 0.0));
                    }
                }
            }
        }

        // What the strip hears goes to the plugin's ports in order; a port the strip has no
        // input for, as all of an instrument's, hears silence.
        for (port, channels) in self.inputs.iter_mut().enumerate() {
            for (channel, buffer) in channels.iter_mut().enumerate() {
                match (block.inputs.get(port), channel) {
                    (Some(heard), 0) => buffer[..frames].copy_from_slice(&heard.left[..frames]),
                    (Some(heard), 1) => buffer[..frames].copy_from_slice(&heard.right[..frames]),
                    _ => buffer[..frames].fill(0.0),
                }
            }
        }
        let inputs = self.input_ports.with_input_buffers(self.inputs.iter_mut().map(|channels| AudioPortBuffer {
            latency: 0,
            channels: AudioPortBufferType::f32_input_only(
                channels.iter_mut().map(|buffer| InputChannel { buffer: &mut buffer[..frames], is_constant: false }),
            ),
        }));
        let mut outputs =
            self.output_ports.with_output_buffers(self.outputs.iter_mut().map(|channels| AudioPortBuffer {
                latency: 0,
                channels: AudioPortBufferType::f32_output_only(channels.iter_mut().map(|buffer| &mut buffer[..frames])),
            }));

        let now = block.transport;
        let mut flags =
            TransportFlags::HAS_TEMPO | TransportFlags::HAS_BEATS_TIMELINE | TransportFlags::HAS_TIME_SIGNATURE;
        if now.playing {
            flags |= TransportFlags::IS_PLAYING;
        }
        let transport = TransportEvent {
            header: EventHeader::new_core(0, EventFlags::empty()),
            flags,
            song_pos_beats: BeatTime::from_float(now.beat),
            song_pos_seconds: SecondsTime::from_float(0.0),
            tempo: now.bpm,
            tempo_inc: 0.0,
            loop_start_beats: BeatTime::from_float(0.0),
            loop_end_beats: BeatTime::from_float(0.0),
            loop_start_seconds: SecondsTime::from_float(0.0),
            loop_end_seconds: SecondsTime::from_float(0.0),
            bar_start: BeatTime::from_float(now.bar_start),
            bar_number: 0,
            time_signature_numerator: now.bar_length.round().clamp(1.0, 64.0) as u16,
            time_signature_denominator: 4,
        };
        let done = audio.process(
            &inputs,
            &mut outputs,
            &self.events.as_input(),
            &mut OutputEvents::void(),
            Some(self.steady),
            Some(&transport),
        );
        self.steady += frames as u64;
        if done.is_err() {
            return;
        }
        // The first port is the plugin's sound; one channel is heard on both sides.
        if let Some(main) = self.outputs.first() {
            match main.as_slice() {
                [] => {}
                [mono] => {
                    block.out.left[..frames].copy_from_slice(&mono[..frames]);
                    block.out.right[..frames].copy_from_slice(&mono[..frames]);
                }
                [left, right, ..] => {
                    block.out.left[..frames].copy_from_slice(&left[..frames]);
                    block.out.right[..frames].copy_from_slice(&right[..frames]);
                }
            }
        }
    }

    fn set_param(&mut self, id: u32, value: f64) {
        // The last value set for a parameter in a block is the one that stands.
        if let Some(already) = self.set.iter_mut().find(|(set, _)| *set == id) {
            already.1 = value;
        } else if self.set.len() < self.set.capacity() {
            self.set.push((id, value));
        }
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

/// Something handed whole from one thread to another, which never has it while the other does.
struct Handed<T>(T);

// SAFETY: see `start_all`, the one place a `Handed` is made.
unsafe impl<T> Send for Handed<T> {}

/// Starts several plugins at once ([`Hosted::start`]), each with its state, on as many threads
/// as the machine has processors, and gives each back with its sounding half or why it has
/// none, in the order given (Rory, 11 December 2026: a project of many heavy patches opened as
/// slowly as their builds one after another, on one processor).
///
/// CLAP has a plugin's main-thread functions called from one thread, and clack holds a plugin
/// to the thread it was made on. Here a plugin is handed to another thread for its start and
/// handed back: no two threads ever have it at once, and this thread waits for all of them. That
/// is sound for a plugin that keeps nothing to the thread that made it, no thread-local and no
/// window, which is so of CalmSynth, and is what a caller promises of the plugins it gives.
pub fn start_all(plugins: Vec<(Hosted, Option<Vec<u8>>)>) -> Vec<(Hosted, Result<Box<dyn Processor>, String>)> {
    type Started = (Hosted, Result<Box<dyn Processor>, String>);
    let start = |(mut hosted, state): (Hosted, Option<Vec<u8>>)| -> Started {
        let started = hosted.start(state.as_deref());
        (hosted, started)
    };
    if plugins.len() < 2 {
        return plugins.into_iter().map(start).collect();
    }
    let count = plugins.len();
    let waiting: Mutex<Vec<Option<Handed<(Hosted, Option<Vec<u8>>)>>>> =
        Mutex::new(plugins.into_iter().map(|plugin| Some(Handed(plugin))).collect());
    let done: Mutex<Vec<Option<Handed<Started>>>> = Mutex::new((0..count).map(|_| None).collect());
    let next = std::sync::atomic::AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(count);
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let at = next.fetch_add(1, Ordering::Relaxed);
                    if at >= count {
                        break;
                    }
                    let Some(Handed(plugin)) = waiting.lock().unwrap_or_else(|p| p.into_inner())[at].take() else {
                        continue;
                    };
                    let started = Handed(start(plugin));
                    done.lock().unwrap_or_else(|p| p.into_inner())[at] = Some(started);
                }
            });
        }
    });
    done.into_inner()
        .unwrap_or_else(|p| p.into_inner())
        .into_iter()
        .map(|started| started.expect("every plugin given was started").0)
        .collect()
}
