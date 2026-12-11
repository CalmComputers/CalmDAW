//! CalmDAW as a library with a C interface, for a program in another language.
//!
//! Every function but [`calmdaw_read`], [`calmdaw_seek`] and [`calmdaw_bounce`] is for one
//! thread, the caller's main thread: it is the thread CLAP plugins are made, saved and ended
//! on. `calmdaw_read` is what the sound device calls. A function that can fail gives 0 when it
//! did not and -1 when it did, and [`calmdaw_last_error`] then says why.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

use calmdaw_engine::{
    Bar, ClickAt, ClickKind, Engine, LaneTarget, MASTER, Note, Op, Play, Point, Shape, Slot, Sound, Statement, StripId, outline, probe,
    StripKind, TempoPoint, compile,
    wav::{WavWriter, read_wav, write_wav},
};
use calmdaw_host::Hosted;
use midir::{MidiInput, MidiInputConnection};

/// A note as a caller gives it: where it starts and how long it lasts, in beats, its pitch in
/// semitones as MIDI counts keys, and its velocity from 0 to 1.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CNote {
    pub start: f64,
    pub length: f64,
    pub pitch: f32,
    pub velocity: f32,
}

/// A tempo from a beat onward, or a bar's start and length: two numbers either way.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CPair {
    pub first: f64,
    pub second: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CClick {
    pub beat: f64,
    /// 0 a division of a beat, 1 a beat, 2 the first beat of a bar.
    pub kind: i32,
}

/// A point of an automation lane: its beat, its value, and how the lane gets from it to the
/// next: 0 holding, 1 in a straight line, 2 slowly at first, 3 slowly at the end.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CPoint {
    pub beat: f64,
    pub value: f64,
    pub shape: i32,
}

/// A statement of a track's sound: when it is, in seconds from where the sound starts as it is
/// heard; its value; what it does, 0 a volume, whose value is a gain, 1 a rate, 2 a reverse, 3 a
/// play, whose value is how many times, 4 an end, 5 a resync, 6 the file; and for a volume or a
/// rate how the curve gets from it to the next, as a [`CPoint`]'s shape. A play is of the
/// stretch `from` to `to`, in seconds as `at` is, `to` being no number where it has no end; the
/// file is the sound itself `from` a place in it `to` another, or with no number to its end.
/// The `flags` are 1 for a play backwards, 2 for a play of the sound itself and not what is
/// heard of it, and 4 for a statement that cuts, with nothing giving way.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CStatement {
    pub at: f64,
    pub value: f64,
    pub from: f64,
    pub to: f64,
    pub kind: i32,
    pub shape: i32,
    pub flags: i32,
}

fn shape_of(shape: i32) -> Shape {
    match shape {
        0 => Shape::Hold,
        2 => Shape::SlowStart,
        3 => Shape::SlowEnd,
        _ => Shape::Linear,
    }
}

/// A key of the MIDI keyboard going down or up: the beat that was being heard, the key, its
/// velocity from 0 to 1 (nothing for a key coming up), and whether the song was playing.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CKey {
    pub beat: f64,
    pub key: i32,
    pub velocity: f32,
    pub playing: i32,
}

/// What the keyboard's thread shares with the main thread.
struct Keys {
    /// The strip the keyboard plays, or -1 for none.
    through: AtomicI32,
    heard: Mutex<Vec<CKey>>,
    connected: AtomicBool,
}

struct Main {
    plugins: HashMap<(StripId, u8), Hosted>,
    /// Plugins made and not yet started ([`calmdaw_plugin_prepare`]), each with its strip, its
    /// slot and its state.
    waiting: Vec<(StripId, u8, Hosted, Option<Vec<u8>>)>,
    keyboard: Option<MidiInputConnection<()>>,
    /// The sounds read from files, each by the number it was given.
    sounds: HashMap<i32, Arc<Sound>>,
    next_sound: i32,
    /// The threads reading sounds through their statements.
    compiling: Vec<std::thread::JoinHandle<()>>,
    error: CString,
}

/// Which asking each sound of each track was last made by: a thread that has read a sound
/// through its statements puts it on its track only if nothing has asked again since.
type Asked = Arc<Mutex<HashMap<(StripId, u32), u64>>>;

pub struct Daw {
    engine: Arc<Engine>,
    keys: Arc<Keys>,
    asked: Asked,
    main: RefCell<Main>,
}

impl Daw {
    fn fail(&self, why: impl ToString) -> i32 {
        self.main.borrow_mut().error = CString::new(why.to_string().replace('\0', " ")).unwrap_or_default();
        -1
    }

    /// Puts a started plugin's sounding half on its strip, and ends the plugin that was there.
    fn install(
        &self,
        strip: StripId,
        slot: u8,
        hosted: Hosted,
        half: Box<dyn calmdaw_engine::Processor>,
    ) -> Result<(), String> {
        match self.engine.set_processor(strip, slot_of(i32::from(slot)), Some(half)) {
            Ok(before) => {
                match self.main.borrow_mut().plugins.insert((strip, slot), hosted) {
                    Some(old) => old.close(before),
                    None => drop(before),
                }
                Ok(())
            }
            Err(why) => {
                // The half given is gone with the refusal; the plugin is ended without it.
                hosted.close(None);
                Err(why.to_string())
            }
        }
    }

    fn done<T>(&self, result: Result<T, impl ToString>) -> i32 {
        match result {
            Ok(_) => 0,
            Err(why) => self.fail(why),
        }
    }
}

fn slot_of(slot: i32) -> Slot {
    if slot == 0 { Slot::Instrument } else { Slot::Effect }
}

/// # Safety
/// `text` is null or a C string.
unsafe fn text_of<'a>(text: *const c_char) -> &'a str {
    if text.is_null() {
        return "";
    }
    // SAFETY: the caller's promise.
    unsafe { CStr::from_ptr(text) }.to_str().unwrap_or("")
}

/// # Safety
/// `items` points at `count` items, or `count` is 0.
unsafe fn slice_of<'a, T>(items: *const T, count: usize) -> &'a [T] {
    if items.is_null() || count == 0 {
        return &[];
    }
    // SAFETY: the caller's promise.
    unsafe { std::slice::from_raw_parts(items, count) }
}

/// An engine at `sample_rate`, with a master strip. Null if the rate is not one.
#[unsafe(no_mangle)]
pub extern "C" fn calmdaw_new(sample_rate: f64) -> *mut Daw {
    if !(sample_rate.is_finite() && sample_rate >= 8000.0) {
        return std::ptr::null_mut();
    }
    Box::into_raw(Box::new(Daw {
        engine: Arc::new(Engine::new(sample_rate, 0)),
        keys: Arc::new(Keys {
            through: AtomicI32::new(-1),
            heard: Mutex::new(Vec::new()),
            connected: AtomicBool::new(false),
        }),
        asked: Asked::default(),
        main: RefCell::new(Main {
            plugins: HashMap::new(),
            waiting: Vec::new(),
            keyboard: None,
            sounds: HashMap::new(),
            next_sound: 1,
            compiling: Vec::new(),
            error: CString::default(),
        }),
    }))
}

/// Ends the engine and every plugin on it. The device must have stopped asking first.
///
/// # Safety
/// `daw` came from [`calmdaw_new`] and is not used again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_free(daw: *mut Daw) {
    if daw.is_null() {
        return;
    }
    // SAFETY: the caller's promise.
    let daw = unsafe { Box::from_raw(daw) };
    let mut main = daw.main.borrow_mut();
    main.keyboard = None;
    for thread in main.compiling.drain(..) {
        let _ = thread.join();
    }
    let plugins: Vec<((StripId, u8), Hosted)> = main.plugins.drain().collect();
    for ((strip, slot), hosted) in plugins {
        let half = daw.engine.set_processor(strip, slot_of(i32::from(slot)), None).ok().flatten();
        hosted.close(half);
    }
}

/// # Safety
/// `daw` came from [`calmdaw_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_last_error(daw: *const Daw) -> *const c_char {
    // SAFETY: the caller's promise. The text is good until the next call that fails.
    unsafe { &*daw }.main.borrow().error.as_ptr()
}

/// What the device calls: fills `frames` with `count` frames, left and right in turn, and
/// says how many it filled, which is all of them.
///
/// # Safety
/// `user` came from [`calmdaw_new`] and `frames` has room for `count` frames of two channels.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_read(user: *mut c_void, frames: *mut f32, count: u64) -> u64 {
    if user.is_null() || frames.is_null() {
        return 0;
    }
    // SAFETY: the caller's promise.
    let (daw, out) = unsafe { (&*(user as *const Daw), std::slice::from_raw_parts_mut(frames, count as usize * 2)) };
    daw.engine.read(out);
    count
}

/// The sound is live and cannot be sought: only the seek to where it is succeeds.
///
/// # Safety
/// None; the arguments are not used.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_seek(_user: *mut c_void, _frame: u64) -> u32 {
    1
}

// -- Strips ---------------------------------------------------------------------------------

/// A new strip: 1 a track, 2 a bus. Its number, or -1.
///
/// # Safety
/// `daw` came from [`calmdaw_new`]; so for every function below.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_strip_add(daw: *const Daw, kind: i32) -> i32 {
    let daw = unsafe { &*daw };
    let kind = if kind == 2 { StripKind::Bus } else { StripKind::Track };
    match daw.engine.add_strip(kind) {
        Ok(id) => id as i32,
        Err(why) => daw.fail(why),
    }
}

/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_strip_remove(daw: *const Daw, strip: i32) -> i32 {
    let daw = unsafe { &*daw };
    daw.asked.lock().unwrap_or_else(|p| p.into_inner()).retain(|(of, _), _| *of != strip as StripId);
    match daw.engine.remove_strip(strip as StripId) {
        Ok((instrument, effect)) => {
            let mut main = daw.main.borrow_mut();
            for (slot, half) in [(0u8, instrument), (1u8, effect)] {
                match main.plugins.remove(&(strip as StripId, slot)) {
                    Some(hosted) => hosted.close(half),
                    None => drop(half),
                }
            }
            0
        }
        Err(why) => daw.fail(why),
    }
}

/// Where a strip's output goes: a strip's number, or -1 for nowhere but its sends.
///
/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_strip_output(daw: *const Daw, strip: i32, to: i32) -> i32 {
    let daw = unsafe { &*daw };
    daw.done(daw.engine.set_output(strip as StripId, (to >= 0).then_some(to as StripId)))
}

/// Sends a strip to an input of another, 0 the main input and 1 to 3 the sidechains; a gain of
/// nothing takes the send away.
///
/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_strip_send(daw: *const Daw, strip: i32, to: i32, port: i32, gain: f32) -> i32 {
    let daw = unsafe { &*daw };
    daw.done(daw.engine.set_send(strip as StripId, to as StripId, port.max(0) as usize, gain))
}

/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_strip_gain(daw: *const Daw, strip: i32, gain: f32) -> i32 {
    let daw = unsafe { &*daw };
    daw.done(daw.engine.set_gain(strip as StripId, gain))
}

/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_strip_pan(daw: *const Daw, strip: i32, pan: f32) -> i32 {
    let daw = unsafe { &*daw };
    daw.done(daw.engine.set_pan(strip as StripId, pan))
}

/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_strip_mute(daw: *const Daw, strip: i32, mute: i32) -> i32 {
    let daw = unsafe { &*daw };
    daw.done(daw.engine.set_mute(strip as StripId, mute != 0))
}

/// Whether a strip's effect is passed over.
///
/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_strip_bypass(daw: *const Daw, strip: i32, bypass: i32) -> i32 {
    let daw = unsafe { &*daw };
    daw.done(daw.engine.set_bypass(strip as StripId, bypass != 0))
}

/// Which strip is played by hand, or -1 for none. The MIDI keyboard plays it too.
///
/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_set_live(daw: *const Daw, strip: i32) -> i32 {
    let daw = unsafe { &*daw };
    let done = daw.engine.set_live((strip >= 0).then_some(strip as StripId));
    if done.is_ok() {
        daw.keys.through.store(strip, Ordering::Release);
    }
    daw.done(done)
}

/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_set_quick_monitoring(daw: *const Daw, on: i32) {
    unsafe { &*daw }.engine.set_quick_monitoring(on != 0);
}

// -- Plugins --------------------------------------------------------------------------------

/// Puts a CLAP plugin on a strip, as its instrument (`slot` 0) or its effect (1), in place of
/// what was there. `state`, where there is any, is loaded into it before it is heard.
///
/// # Safety
/// As [`calmdaw_strip_add`]; `path` and `id` are C strings and `state` points at `length`
/// bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_plugin_load(
    daw: *const Daw,
    strip: i32,
    slot: i32,
    path: *const c_char,
    id: *const c_char,
    state: *const u8,
    length: usize,
) -> i32 {
    let daw = unsafe { &*daw };
    let (path, id, state) = unsafe { (text_of(path), text_of(id), slice_of(state, length)) };
    let slot = u8::from(slot != 0);
    let mut hosted = match Hosted::make(path, id, daw.engine.sample_rate()) {
        Ok(made) => made,
        Err(why) => return daw.fail(why),
    };
    match hosted.start(Some(state)) {
        Ok(half) => daw.done(daw.install(strip as StripId, slot, hosted, half)),
        Err(why) => {
            hosted.close(None);
            daw.fail(why)
        }
    }
}

/// Makes a CLAP plugin for a strip, as [`calmdaw_plugin_load`] does, and does not start it:
/// it is on no strip, and builds nothing, until [`calmdaw_plugins_start`], which starts every
/// plugin so made at once. A caller with several plugins to load, as when a song is opened,
/// makes each this way and then starts them together. The plugin is made here and now, on the
/// main thread, so that what a plugin reads as it is made, as CalmSynth reads its instance's
/// name from the environment, is what the caller set just before.
///
/// # Safety
/// As [`calmdaw_plugin_load`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_plugin_prepare(
    daw: *const Daw,
    strip: i32,
    slot: i32,
    path: *const c_char,
    id: *const c_char,
    state: *const u8,
    length: usize,
) -> i32 {
    let daw = unsafe { &*daw };
    let (path, id, state) = unsafe { (text_of(path), text_of(id), slice_of(state, length)) };
    match Hosted::make(path, id, daw.engine.sample_rate()) {
        Ok(made) => {
            let state = (!state.is_empty()).then(|| state.to_vec());
            daw.main.borrow_mut().waiting.push((strip as StripId, u8::from(slot != 0), made, state));
            0
        }
        Err(why) => daw.fail(why),
    }
}

/// Starts every plugin [`calmdaw_plugin_prepare`] made, each on a thread of its own, as many at
/// once as the machine has processors, and puts each on its strip in place of what was there.
/// A plugin builds what it plays as it starts and as its state is loaded, which is most of the
/// time a song of many plugins takes to open; this returns when all are done. Where any could
/// not be started, -1, and [`calmdaw_last_error`] says why for each, a line apiece; the rest
/// are on their strips. The plugins are to be ones that keep nothing to the thread that made
/// them, as CalmSynth does not (`calmdaw_host::start_all`).
///
/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_plugins_start(daw: *const Daw) -> i32 {
    let daw = unsafe { &*daw };
    let waiting = std::mem::take(&mut daw.main.borrow_mut().waiting);
    let (places, made): (Vec<(StripId, u8)>, Vec<(Hosted, Option<Vec<u8>>)>) =
        waiting.into_iter().map(|(strip, slot, hosted, state)| ((strip, slot), (hosted, state))).unzip();
    let mut wrong: Vec<String> = Vec::new();
    for ((strip, slot), (hosted, started)) in places.into_iter().zip(calmdaw_host::start_all(made)) {
        let installed = match started {
            Ok(half) => daw.install(strip, slot, hosted, half),
            Err(why) => {
                hosted.close(None);
                Err(why)
            }
        };
        if let Err(why) = installed {
            if !wrong.contains(&why) {
                wrong.push(why);
            }
        }
    }
    if wrong.is_empty() { 0 } else { daw.fail(wrong.join("\n")) }
}

/// Takes the plugin off a strip: an instrument gives way to the saw, an effect to nothing.
///
/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_plugin_clear(daw: *const Daw, strip: i32, slot: i32) -> i32 {
    let daw = unsafe { &*daw };
    let slot = u8::from(slot != 0);
    let before = if slot == 0 {
        daw.engine.set_saw(strip as StripId)
    } else {
        daw.engine.set_processor(strip as StripId, Slot::Effect, None)
    };
    match before {
        Ok(before) => {
            match daw.main.borrow_mut().plugins.remove(&(strip as StripId, slot)) {
                Some(hosted) => hosted.close(before),
                None => drop(before),
            }
            0
        }
        Err(why) => daw.fail(why),
    }
}

/// A plugin's state, to keep with the song. `*bytes` is to be given back to
/// [`calmdaw_bytes_free`] with `*length`.
///
/// # Safety
/// As [`calmdaw_strip_add`]; `bytes` and `length` can be written.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_plugin_state(
    daw: *const Daw,
    strip: i32,
    slot: i32,
    bytes: *mut *mut u8,
    length: *mut usize,
) -> i32 {
    let daw = unsafe { &*daw };
    let saved = match daw.main.borrow_mut().plugins.get_mut(&(strip as StripId, u8::from(slot != 0))) {
        Some(hosted) => hosted.save_state(),
        None => Err("there is no plugin there".to_string()),
    };
    match saved {
        Ok(state) => {
            let mut state = state.into_boxed_slice();
            // SAFETY: the caller's promise.
            unsafe {
                *length = state.len();
                *bytes = state.as_mut_ptr();
            }
            std::mem::forget(state);
            0
        }
        Err(why) => daw.fail(why),
    }
}

/// Loads a state into the plugin that is on a strip, which goes on sounding: what
/// [`calmdaw_plugin_state`] gave of another plugin of its kind, as where two tracks are to
/// have the same patch. The plugin makes of it what it makes of any state loaded while it
/// plays; CalmSynth replaces its patch at once.
///
/// # Safety
/// As [`calmdaw_strip_add`]; `state` points at `length` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_plugin_set_state(
    daw: *const Daw,
    strip: i32,
    slot: i32,
    state: *const u8,
    length: usize,
) -> i32 {
    let daw = unsafe { &*daw };
    let state = unsafe { slice_of(state, length) };
    let loaded = match daw.main.borrow_mut().plugins.get_mut(&(strip as StripId, u8::from(slot != 0))) {
        Some(hosted) => hosted.load_state(state),
        None => Err("there is no plugin there".to_string()),
    };
    daw.done(loaded)
}

/// # Safety
/// `bytes` and `length` are what [`calmdaw_plugin_state`] gave.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_bytes_free(bytes: *mut u8, length: usize) {
    if !bytes.is_null() {
        // SAFETY: the caller's promise.
        drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(bytes, length)) });
    }
}

/// Tells the plugins of a strip the name of their track; its effect is told the name with
/// " effect" after it.
///
/// # Safety
/// As [`calmdaw_strip_add`]; `name` is a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_strip_name(daw: *const Daw, strip: i32, name: *const c_char) {
    let daw = unsafe { &*daw };
    let name = unsafe { text_of(name) };
    for ((at, slot), hosted) in daw.main.borrow_mut().plugins.iter_mut() {
        if *at == strip as StripId {
            // The effect is told it is the effect, so that a plugin that names itself after its
            // track, as CalmSynth does, is told apart from the track's instrument.
            if *slot == 0 { hosted.set_track_name(name) } else { hosted.set_track_name(&format!("{name} effect")) }
        }
    }
}

/// What the main thread owes the plugins, to be called every few milliseconds. Gives 1 if a
/// plugin's state has changed since the last call, as when its patch was edited, else 0.
///
/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_tick(daw: *const Daw) -> i32 {
    let daw = unsafe { &*daw };
    let mut main = daw.main.borrow_mut();
    let (mut later, mut dirty) = (false, false);
    for ((strip, slot), hosted) in main.plugins.iter_mut() {
        let slot = || slot_of(i32::from(*slot));
        later |= hosted.tick(
            || daw.engine.set_processor(*strip, slot(), None).ok().flatten(),
            |half| {
                let _ = daw.engine.set_processor(*strip, slot(), Some(half));
            },
        );
        dirty |= hosted.take_dirty();
    }
    if later {
        daw.engine.latency_changed();
    }
    i32::from(dirty)
}

// -- Parameters and automation ----------------------------------------------------------------

impl Daw {
    fn with_plugin<T>(&self, strip: i32, slot: i32, ask: impl FnOnce(&mut Hosted) -> Option<T>) -> Option<T> {
        ask(self.main.borrow_mut().plugins.get_mut(&(strip as StripId, u8::from(slot != 0)))?)
    }
}

/// # Safety
/// `text` has `room` bytes, or `room` is 0.
unsafe fn write_text(text: &str, to: *mut c_char, room: usize) {
    if to.is_null() || room == 0 {
        return;
    }
    let bytes = &text.as_bytes()[..text.len().min(room - 1)];
    // SAFETY: the caller's promise.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), to as *mut u8, bytes.len());
        *to.add(bytes.len()) = 0;
    }
}

/// How many parameters a strip's plugin has, hidden ones among them; 0 where it has no plugin.
///
/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_param_count(daw: *const Daw, strip: i32, slot: i32) -> i32 {
    unsafe { &*daw }.with_plugin(strip, slot, |hosted| Some(hosted.params().len() as i32)).unwrap_or(0)
}

/// The parameter at a place in the plugin's list: the number it is known by, the least and most
/// it goes to, whether it is hidden, and its name. Gives 0, or -1 where there is none.
///
/// # Safety
/// As [`calmdaw_strip_add`]; the pointers can be written, and `name` has `room` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_param_info(
    daw: *const Daw,
    strip: i32,
    slot: i32,
    index: i32,
    id: *mut u32,
    min: *mut f64,
    max: *mut f64,
    hidden: *mut i32,
    name: *mut c_char,
    room: usize,
) -> i32 {
    let Some(param) =
        unsafe { &*daw }.with_plugin(strip, slot, |hosted| hosted.params().into_iter().nth(index.max(0) as usize))
    else {
        return -1;
    };
    // SAFETY: the caller's promise.
    unsafe {
        *id = param.id;
        *min = param.min;
        *max = param.max;
        *hidden = i32::from(param.hidden);
        write_text(&param.name, name, room);
    }
    0
}

/// The parameter of that name among those the plugin shows: the number it is known by and the
/// least and most it goes to. Gives 0, or -1 where it shows none of that name.
///
/// # Safety
/// As [`calmdaw_strip_add`]; `name` is a C string and the pointers can be written.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_param_named(
    daw: *const Daw,
    strip: i32,
    slot: i32,
    name: *const c_char,
    id: *mut u32,
    min: *mut f64,
    max: *mut f64,
) -> i32 {
    let name = unsafe { text_of(name) };
    let Some(param) = unsafe { &*daw }
        .with_plugin(strip, slot, |hosted| hosted.params().into_iter().find(|p| !p.hidden && p.name == name))
    else {
        return -1;
    };
    // SAFETY: the caller's promise.
    unsafe {
        *id = param.id;
        *min = param.min;
        *max = param.max;
    }
    0
}

/// A parameter's value as the plugin words it. Gives 0, or -1 where it will not say.
///
/// # Safety
/// As [`calmdaw_strip_add`]; `text` has `room` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_param_text(
    daw: *const Daw,
    strip: i32,
    slot: i32,
    id: u32,
    value: f64,
    text: *mut c_char,
    room: usize,
) -> i32 {
    match unsafe { &*daw }.with_plugin(strip, slot, |hosted| hosted.param_text(id, value)) {
        Some(said) => {
            unsafe { write_text(&said, text, room) };
            0
        }
        None => -1,
    }
}

/// The value a parameter has for words typed. Gives 0, or -1 where the plugin does not
/// understand them.
///
/// # Safety
/// As [`calmdaw_strip_add`]; `text` is a C string and `value` can be written.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_param_parse(
    daw: *const Daw,
    strip: i32,
    slot: i32,
    id: u32,
    text: *const c_char,
    value: *mut f64,
) -> i32 {
    let text = unsafe { text_of(text) };
    match unsafe { &*daw }.with_plugin(strip, slot, |hosted| hosted.param_parse(id, text)) {
        Some(parsed) => {
            unsafe { *value = parsed };
            0
        }
        None => -1,
    }
}

/// A parameter's value now. Gives 0, or -1 where there is no such parameter.
///
/// # Safety
/// As [`calmdaw_strip_add`]; `value` can be written.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_param_value(daw: *const Daw, strip: i32, slot: i32, id: u32, value: *mut f64) -> i32 {
    match unsafe { &*daw }.with_plugin(strip, slot, |hosted| hosted.param_value(id)) {
        Some(now) => {
            unsafe { *value = now };
            0
        }
        None => -1,
    }
}

/// An automation lane of a strip, in place of the one it had for that target; no points takes
/// it away. `target` is 0 for the fader, as a gain; 1 for the pan; 2 for the parameter `param`
/// of the strip's instrument; 3 for one of its effect's.
///
/// # Safety
/// As [`calmdaw_strip_add`]; `points` points at `count` points.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_strip_lane(
    daw: *const Daw,
    strip: i32,
    target: i32,
    param: u32,
    points: *const CPoint,
    count: usize,
) -> i32 {
    let daw = unsafe { &*daw };
    let target = match target {
        0 => LaneTarget::Gain,
        1 => LaneTarget::Pan,
        2 => LaneTarget::Instrument(param),
        _ => LaneTarget::Effect(param),
    };
    let points: Vec<Point> = unsafe { slice_of(points, count) }
        .iter()
        .map(|p| Point { beat: p.beat, value: p.value, shape: shape_of(p.shape) })
        .collect();
    daw.done(daw.engine.set_lane(strip as StripId, target, &points))
}

// -- Audio on a track -------------------------------------------------------------------------

/// Reads a WAV file as a sound to put on tracks. Its number, with how many seconds it lasts
/// written to `seconds`, or -1.
///
/// # Safety
/// As [`calmdaw_strip_add`]; `path` is a C string and `seconds` can be written.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_sound_load(daw: *const Daw, path: *const c_char, seconds: *mut f64) -> i32 {
    let daw = unsafe { &*daw };
    let path = unsafe { text_of(path) };
    let sound = match std::fs::read(path).map_err(|why| why.to_string()).and_then(|bytes| read_wav(&bytes)) {
        Ok(sound) => sound,
        Err(why) => return daw.fail(why),
    };
    if !seconds.is_null() {
        // SAFETY: the caller's promise.
        unsafe { *seconds = sound.seconds() };
    }
    let mut main = daw.main.borrow_mut();
    let id = main.next_sound;
    main.next_sound += 1;
    main.sounds.insert(id, Arc::new(sound));
    id
}

/// A sound from frames already read, as by a caller that can read files this library cannot:
/// `frames` frames of `channels` channels in turn, at `rate` frames a second. One channel is
/// heard on both sides; of more than two, the first two are kept. Its number, or -1.
///
/// # Safety
/// As [`calmdaw_strip_add`]; `samples` points at `frames` times `channels` samples.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_sound_new(
    daw: *const Daw,
    rate: f64,
    channels: i32,
    samples: *const f32,
    frames: usize,
) -> i32 {
    let daw = unsafe { &*daw };
    if !(rate.is_finite() && rate >= 1.0) || channels < 1 {
        return daw.fail("it is not sound");
    }
    let channels = channels as usize;
    let samples = unsafe { slice_of(samples, frames * channels) };
    let tidy = |sample: f32| if sample.is_finite() { sample } else { 0.0 };
    let sound = Sound {
        rate,
        left: samples.chunks_exact(channels).map(|frame| tidy(frame[0])).collect(),
        right: samples.chunks_exact(channels).map(|frame| tidy(frame[channels.min(2) - 1])).collect(),
    };
    let mut main = daw.main.borrow_mut();
    let id = main.next_sound;
    main.next_sound += 1;
    main.sounds.insert(id, Arc::new(sound));
    id
}

fn statements_of(given: &[CStatement]) -> Vec<Statement> {
    given
        .iter()
        .map(|s| Statement {
            at: s.at,
            op: match s.kind {
                0 => Op::Volume(s.value),
                1 => Op::Rate(s.value),
                2 => Op::Reverse,
                3 => Op::Play(Play {
                    from: s.from,
                    to: s.to.is_finite().then_some(s.to),
                    times: s.value,
                    backwards: s.flags & 1 != 0,
                    original: s.flags & 2 != 0,
                }),
                4 => Op::End,
                6 => Op::File { from: s.from, to: s.to.is_finite().then_some(s.to) },
                _ => Op::Resync,
            },
            shape: shape_of(s.shape),
            sudden: s.flags & 4 != 0,
        })
        .collect()
}

/// Reads a sound through statements into a new sound, at the rate the sound itself has, for
/// a caller that wants the frames and not a track that plays them, as for a sampler's sample:
/// [`calmdaw_sound_frames`] gives them. Done before it returns. The new sound's number, with
/// how many frames it has and at what rate written where asked, or -1.
///
/// # Safety
/// As [`calmdaw_strip_add`]; `statements` points at `count` statements, and `frames` and `rate`
/// can be written or are null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_sound_compile(
    daw: *const Daw,
    sound: i32,
    statements: *const CStatement,
    count: usize,
    frames: *mut usize,
    rate: *mut f64,
) -> i32 {
    let daw = unsafe { &*daw };
    let statements = statements_of(unsafe { slice_of(statements, count) });
    let Some(source) = daw.main.borrow().sounds.get(&sound).cloned() else {
        return daw.fail("there is no such sound");
    };
    let made = compile(&source, &statements, source.rate);
    // SAFETY: the caller's promise.
    unsafe {
        if !frames.is_null() {
            *frames = made.frames();
        }
        if !rate.is_null() {
            *rate = made.rate;
        }
    }
    let mut main = daw.main.borrow_mut();
    let id = main.next_sound;
    main.next_sound += 1;
    main.sounds.insert(id, Arc::new(made));
    id
}

/// What is heard at one time of a sound read through statements: see the engine's `Probe`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CProbe {
    pub file: f64,
    pub rate: f64,
    pub moving: f64,
    pub gain: f64,
    pub length: f64,
    pub pass: i32,
    pub times: i32,
}

/// A stretch of what is heard that is one stretch of the sound itself: the engine's `Stretch`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CStretch {
    pub at: f64,
    pub until: f64,
    pub from: f64,
    pub to: f64,
}

/// What is heard `at` seconds into a sound read through statements, written to `found`: where
/// in the sound itself it is read from, how fast and which way, how loud, and which time
/// through a play. Nothing is made or played. 0, or -1 for no such sound.
///
/// # Safety
/// As [`calmdaw_strip_add`]; `statements` points at `count` statements and `found` can be written.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_sound_probe(
    daw: *const Daw,
    sound: i32,
    statements: *const CStatement,
    count: usize,
    at: f64,
    found: *mut CProbe,
) -> i32 {
    let daw = unsafe { &*daw };
    let statements = statements_of(unsafe { slice_of(statements, count) });
    let Some(source) = daw.main.borrow().sounds.get(&sound).cloned() else {
        return daw.fail("there is no such sound");
    };
    let p = probe(&source, &statements, at);
    if !found.is_null() {
        // SAFETY: the caller's promise.
        unsafe {
            *found = CProbe {
                file: p.file,
                rate: p.rate,
                moving: p.moving,
                gain: p.gain,
                length: p.length,
                pass: p.pass as i32,
                times: p.times as i32,
            };
        }
    }
    0
}

/// The whole of a sound read through statements as the stretches of the sound itself it is
/// made of, in the order they are heard, written to `stretches`, which has room for `room`.
/// How many there are, which may be more than were written, or -1 for no such sound.
///
/// # Safety
/// As [`calmdaw_strip_add`]; `statements` points at `count` statements and `stretches` has
/// room for `room` stretches.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_sound_outline(
    daw: *const Daw,
    sound: i32,
    statements: *const CStatement,
    count: usize,
    stretches: *mut CStretch,
    room: usize,
) -> i64 {
    let daw = unsafe { &*daw };
    let statements = statements_of(unsafe { slice_of(statements, count) });
    let Some(source) = daw.main.borrow().sounds.get(&sound).cloned() else {
        return i64::from(daw.fail("there is no such sound"));
    };
    let found = outline(&source, &statements);
    if !stretches.is_null() {
        // SAFETY: the caller's promise.
        let out = unsafe { std::slice::from_raw_parts_mut(stretches, found.len().min(room)) };
        for (to, s) in out.iter_mut().zip(&found) {
            *to = CStretch { at: s.at, until: s.until, from: s.from, to: s.to };
        }
    }
    found.len() as i64
}

/// A sound's frames, left and right in turn, written to `samples`, which has room for `room`
/// frames. How many were written, or -1 for no such sound.
///
/// # Safety
/// As [`calmdaw_strip_add`]; `samples` has room for `room` frames of two channels.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_sound_frames(daw: *const Daw, sound: i32, samples: *mut f32, room: usize) -> i64 {
    let daw = unsafe { &*daw };
    let Some(sound) = daw.main.borrow().sounds.get(&sound).cloned() else {
        return i64::from(daw.fail("there is no such sound"));
    };
    let count = sound.frames().min(room);
    if count > 0 && !samples.is_null() {
        // SAFETY: the caller's promise.
        let out = unsafe { std::slice::from_raw_parts_mut(samples, count * 2) };
        for (frame, pair) in out.chunks_exact_mut(2).enumerate() {
            pair[0] = sound.left[frame];
            pair[1] = sound.right[frame];
        }
    }
    count as i64
}

/// Forgets a sound. A track that has it goes on having it.
///
/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_sound_free(daw: *const Daw, sound: i32) {
    unsafe { &*daw }.main.borrow_mut().sounds.remove(&sound);
}

/// Puts a sound on a track, starting on a beat, read through its statements, in place of the
/// sound the track had by the number `clip`. The reading is done on a thread of its own, and
/// the track has the sound it had until it is done: a caller that needs it done, as before
/// rendering to a file, asks [`calmdaw_clips_settle`]. The sound read from is not changed.
///
/// # Safety
/// As [`calmdaw_strip_add`]; `statements` points at `count` statements.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_clip_set(
    daw: *const Daw,
    strip: i32,
    clip: u32,
    sound: i32,
    beat: f64,
    statements: *const CStatement,
    count: usize,
) -> i32 {
    let daw = unsafe { &*daw };
    let statements = statements_of(unsafe { slice_of(statements, count) });
    let mut main = daw.main.borrow_mut();
    let Some(source) = main.sounds.get(&sound).cloned() else {
        drop(main);
        return daw.fail("there is no such sound");
    };
    let key = (strip as StripId, clip);
    let mine = {
        let mut asked = daw.asked.lock().unwrap_or_else(|p| p.into_inner());
        let next = asked.get(&key).copied().unwrap_or(0) + 1;
        asked.insert(key, next);
        next
    };
    let (engine, asked) = (daw.engine.clone(), daw.asked.clone());
    main.compiling.retain(|thread| !thread.is_finished());
    let thread = std::thread::Builder::new().name("calmdaw sound".into()).spawn(move || {
        let made = Arc::new(compile(&source, &statements, engine.sample_rate()));
        let latest = asked.lock().unwrap_or_else(|p| p.into_inner());
        if latest.get(&key) == Some(&mine) {
            // What it was is dropped here, and never by a thread that renders.
            let _ = engine.set_clip(key.0, key.1, beat, made);
        }
    });
    match thread {
        Ok(thread) => {
            main.compiling.push(thread);
            0
        }
        Err(why) => {
            drop(main);
            daw.fail(why)
        }
    }
}

/// Takes a sound off a track.
///
/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_clip_remove(daw: *const Daw, strip: i32, clip: u32) -> i32 {
    let daw = unsafe { &*daw };
    let mut asked = daw.asked.lock().unwrap_or_else(|p| p.into_inner());
    asked.remove(&(strip as StripId, clip));
    daw.done(daw.engine.remove_clip(strip as StripId, clip))
}

/// Waits until every sound asked for by [`calmdaw_clip_set`] is on its track.
///
/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_clips_settle(daw: *const Daw) {
    let threads = std::mem::take(&mut unsafe { &*daw }.main.borrow_mut().compiling);
    for thread in threads {
        let _ = thread.join();
    }
}

/// How many seconds a track's sound lasts as it is heard, its statements taken; less than
/// nothing where the track has no such sound, or not yet.
///
/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_clip_seconds(daw: *const Daw, strip: i32, clip: u32) -> f64 {
    unsafe { &*daw }.engine.clip(strip as StripId, clip).map_or(-1.0, |sound| sound.seconds())
}

/// Writes a track's sound as it is heard, its statements taken, to a WAV file.
///
/// # Safety
/// As [`calmdaw_strip_add`]; `path` is a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_clip_write(daw: *const Daw, strip: i32, clip: u32, path: *const c_char) -> i32 {
    let daw = unsafe { &*daw };
    let path = unsafe { text_of(path) };
    let Some(sound) = daw.engine.clip(strip as StripId, clip) else {
        return daw.fail("there is no such sound on the track");
    };
    daw.done(write_wav(&sound).and_then(|bytes| std::fs::write(path, bytes)))
}

// -- What is played -------------------------------------------------------------------------

/// # Safety
/// As [`calmdaw_strip_add`]; `notes` points at `count` notes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_set_notes(daw: *const Daw, strip: i32, notes: *const CNote, count: usize) -> i32 {
    let daw = unsafe { &*daw };
    let notes: Vec<Note> = unsafe { slice_of(notes, count) }
        .iter()
        .map(|n| Note { start: n.start, length: n.length, pitch: n.pitch, velocity: n.velocity })
        .collect();
    daw.done(daw.engine.set_notes(strip as StripId, &notes))
}

/// The tempo: each pair a beat and the quarter notes a minute from it on.
///
/// # Safety
/// As [`calmdaw_strip_add`]; `points` points at `count` pairs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_set_tempo(daw: *const Daw, points: *const CPair, count: usize) {
    let daw = unsafe { &*daw };
    let points: Vec<TempoPoint> =
        unsafe { slice_of(points, count) }.iter().map(|p| TempoPoint { beat: p.first, bpm: p.second }).collect();
    daw.engine.set_tempo(&points);
}

/// The bars as played: each pair the beat a bar starts on and its length in beats.
///
/// # Safety
/// As [`calmdaw_strip_add`]; `bars` points at `count` pairs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_set_bars(daw: *const Daw, bars: *const CPair, count: usize) {
    let daw = unsafe { &*daw };
    let bars: Vec<Bar> =
        unsafe { slice_of(bars, count) }.iter().map(|p| Bar { start: p.first, length: p.second }).collect();
    daw.engine.set_bars(&bars);
}

/// The metronome's clicks; none is no metronome.
///
/// # Safety
/// As [`calmdaw_strip_add`]; `clicks` points at `count` clicks.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_set_clicks(daw: *const Daw, clicks: *const CClick, count: usize) {
    let daw = unsafe { &*daw };
    let clicks: Vec<ClickAt> = unsafe { slice_of(clicks, count) }
        .iter()
        .map(|c| ClickAt {
            beat: c.beat,
            kind: match c.kind {
                0 => ClickKind::Division,
                1 => ClickKind::Beat,
                _ => ClickKind::Bar,
            },
        })
        .collect();
    daw.engine.set_clicks(&clicks);
}

/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_click_gain(daw: *const Daw, gain: f32) {
    unsafe { &*daw }.engine.set_click_gain(gain);
}

/// Plays from `beat`, after `count_in` beats of the metronome alone.
///
/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_play(daw: *const Daw, beat: f64, count_in: f64) {
    unsafe { &*daw }.engine.play(beat, count_in);
}

/// While playing, goes on from `beat` instead, at once: a note sounding that `beat` is part way
/// through sounds on, any other sounding is let go, and one that `beat` is part way through
/// and was not sounding is struck. Stopped, it does nothing.
///
/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_jump(daw: *const Daw, beat: f64) {
    unsafe { &*daw }.engine.jump(beat);
}

/// Says where the song is while it is stopped, as the place a cursor is on, so that the
/// automation lanes hold their values there.
///
/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_locate(daw: *const Daw, beat: f64) {
    unsafe { &*daw }.engine.locate(beat);
}

/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_stop(daw: *const Daw) {
    unsafe { &*daw }.engine.stop();
}

/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_playing(daw: *const Daw) -> i32 {
    i32::from(unsafe { &*daw }.engine.playing())
}

/// The beat being heard.
///
/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_beat(daw: *const Daw) -> f64 {
    unsafe { &*daw }.engine.heard_beat()
}

/// A note played by hand on a strip. `id` ties [`calmdaw_note_off`] to it.
///
/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_note_on(daw: *const Daw, strip: i32, id: u32, pitch: f32, velocity: f32) -> i32 {
    let daw = unsafe { &*daw };
    daw.done(daw.engine.note_on(strip as StripId, id, pitch, velocity))
}

/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_note_off(daw: *const Daw, strip: i32, id: u32, pitch: f32) -> i32 {
    let daw = unsafe { &*daw };
    daw.done(daw.engine.note_off(strip as StripId, id, pitch))
}

/// How late the whole mix is, in frames.
///
/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_latency(daw: *const Daw) -> u32 {
    unsafe { &*daw }.engine.latency()
}

/// How many frames the device holds between being given a frame and sounding it.
///
/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_set_output_latency(daw: *const Daw, frames: u32) {
    unsafe { &*daw }.engine.set_output_latency(frames);
}

/// Plays from `from` to `to`, in beats, and `tail` seconds more, into a WAV file, as fast as
/// the machine allows. The device hears silence meanwhile. May be called from any thread, and
/// does not return until the file is written; nothing else should be asked of the engine but
/// [`calmdaw_read`] and [`calmdaw_tick`] until it has. Gives 0, or -1 if the file could not
/// be written, which [`calmdaw_last_error`] does not say.
///
/// # Safety
/// As [`calmdaw_strip_add`]; `path` is a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_bounce(daw: *const Daw, path: *const c_char, from: f64, to: f64, tail: f64) -> i32 {
    let engine = unsafe { &*daw }.engine.clone();
    let path = unsafe { text_of(path) };
    let Ok(file) = std::fs::File::create(path) else { return -1 };
    let Ok(mut writer) = WavWriter::new(std::io::BufWriter::new(file), engine.sample_rate() as u32) else { return -1 };
    let mut failed = false;
    engine.render(from, to, tail, &mut |left, right| failed |= writer.write(left, right).is_err());
    if failed || writer.finish().is_err() { -1 } else { 0 }
}

// -- The MIDI keyboard ----------------------------------------------------------------------

/// The names of the MIDI inputs, one to a line, written into `names` as a C string cut to
/// `room` bytes. Gives how many there are.
///
/// # Safety
/// As [`calmdaw_strip_add`]; `names` has `room` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_midi_inputs(_daw: *const Daw, names: *mut c_char, room: usize) -> i32 {
    let Ok(input) = MidiInput::new("CalmDAW") else { return 0 };
    let ports = input.ports();
    let listed: Vec<String> = ports.iter().map(|p| input.port_name(p).unwrap_or_default().replace('\n', " ")).collect();
    let text = listed.join("\n");
    if !names.is_null() && room > 0 {
        let bytes = &text.as_bytes()[..text.len().min(room - 1)];
        // SAFETY: the caller's promise.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), names as *mut u8, bytes.len());
            *names.add(bytes.len()) = 0;
        }
    }
    listed.len() as i32
}

/// Opens the MIDI input of that name, or the first there is where the name is empty, in place
/// of any open. Its keys play the live strip, and wait for [`calmdaw_midi_keys`].
///
/// # Safety
/// As [`calmdaw_strip_add`]; `name` is a C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_midi_open(daw: *const Daw, name: *const c_char) -> i32 {
    let daw = unsafe { &*daw };
    let name = unsafe { text_of(name) };
    daw.main.borrow_mut().keyboard = None;
    daw.keys.connected.store(false, Ordering::Release);
    let mut input = match MidiInput::new("CalmDAW") {
        Ok(input) => input,
        Err(why) => return daw.fail(why),
    };
    input.ignore(midir::Ignore::All);
    let ports = input.ports();
    let Some(port) = ports.iter().find(|p| name.is_empty() || input.port_name(p).is_ok_and(|n| n == name)) else {
        return daw.fail(if name.is_empty() {
            "there is no MIDI input".to_string()
        } else {
            format!("there is no MIDI input named {name}")
        });
    };
    let (engine, keys) = (daw.engine.clone(), daw.keys.clone());
    let heard = move |_stamp: u64, message: &[u8], _: &mut ()| {
        let [status, key, velocity, ..] = *message else { return };
        let (down, up) = (status & 0xF0 == 0x90 && velocity > 0, status & 0xF0 == 0x80 || status & 0xF0 == 0x90);
        if !down && !up {
            return;
        }
        let velocity = if down { f32::from(velocity) / 127.0 } else { 0.0 };
        let through = keys.through.load(Ordering::Acquire);
        if through >= 0 {
            // The key is the note's own number, so a key struck twice is one note let go once.
            let id = 0x3f00_0000 | u32::from(key);
            let _ = if down {
                engine.note_on(through as StripId, id, f32::from(key), velocity)
            } else {
                engine.note_off(through as StripId, id, f32::from(key))
            };
        }
        let playing = i32::from(engine.playing());
        let mut waiting = keys.heard.lock().unwrap_or_else(|p| p.into_inner());
        if waiting.len() < 65_536 {
            waiting.push(CKey { beat: engine.heard_beat(), key: i32::from(key), velocity, playing });
        }
    };
    match input.connect(port, "CalmDAW keys", heard, ()) {
        Ok(connection) => {
            daw.main.borrow_mut().keyboard = Some(connection);
            daw.keys.connected.store(true, Ordering::Release);
            0
        }
        Err(why) => daw.fail(why),
    }
}

/// # Safety
/// As [`calmdaw_strip_add`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_midi_close(daw: *const Daw) {
    let daw = unsafe { &*daw };
    daw.main.borrow_mut().keyboard = None;
    daw.keys.connected.store(false, Ordering::Release);
}

/// The keys that went down and up since this was last asked, oldest first, up to `room` of
/// them. Gives how many were written.
///
/// # Safety
/// As [`calmdaw_strip_add`]; `keys` has room for `room` keys.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn calmdaw_midi_keys(daw: *const Daw, keys: *mut CKey, room: usize) -> i32 {
    let daw = unsafe { &*daw };
    let mut waiting = daw.keys.heard.lock().unwrap_or_else(|p| p.into_inner());
    let count = waiting.len().min(room);
    if count > 0 && !keys.is_null() {
        // SAFETY: the caller's promise.
        unsafe { std::ptr::copy_nonoverlapping(waiting.as_ptr(), keys, count) };
    }
    waiting.drain(..count);
    count as i32
}

/// The master strip's number, which is always 0.
#[unsafe(no_mangle)]
pub extern "C" fn calmdaw_master() -> i32 {
    MASTER as i32
}
