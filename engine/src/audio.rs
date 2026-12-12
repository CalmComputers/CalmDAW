//! Audio on a track: a sound, and the statements that say how it is heard.
//!
//! A sound is edited by statements and never by changing its samples. [`compile`] reads a sound
//! through its statements into a new one, which is what a strip plays; the sound it was read
//! from is kept as it was. A statement is at a time, in seconds from where the sound starts,
//! as it is heard: a statement at second 2 is heard 2 seconds in, whatever came before it.
//!
//! The sound is read by a head, which starts at the sound's start and moves a second of the
//! sound for each second heard. The statements:
//!
//! - **Volume** is a point of a curve, as an automation lane's is: the gain from there on,
//!   getting to the next volume statement's by this one's shape. Before the first it is 1.
//! - **Rate** is a point of a curve in the same way: how fast whatever is being read is read, 1
//!   as recorded, 2 twice as fast and an octave up, 0 standing still. Before the first it is 1.
//! - **Play** (Rory, 11 December 2026) plays a stretch from somewhere else, so many times over:
//!   what is heard between two times, or what the sound itself has there, forwards or
//!   backwards. It is a reference and no copy: what is heard of a stretch is all of it, its
//!   volume, its rates and whatever it plays in its turn, so plays nest, and a change to the
//!   stretch is a change wherever it is played. The head stands still meanwhile, so what
//!   follows a play is later than it was by as long as the play lasted, until a resync. A
//!   volume or a rate where a play is heard is on top of what the play brings. A stretch that
//!   would play itself, by whatever way round, is silence. A play of the sound itself with no
//!   end is the head put there, to go on from.
//! - **Reverse** to **End**: what would be heard of that stretch is heard backwards, its
//!   volume, its rates and its plays with it, and what follows is where it was. A reverse
//!   inside a reverse is forwards again. Statements at one time are done in the order they are
//!   in, and that is what a rate or a volume at a reverse's own time goes by: before the
//!   reverse, as they are to begin with, the curve is part of what is reversed, and is heard
//!   backwards with it; after the reverse, the curve is on top of the reversed sound, heard
//!   the way round it is written from the reverse to its end (Rory, 12 December 2026). So a
//!   rate of 1 falling to 0, with a reverse before it, is the sound backwards slowing to a
//!   stop, and with the reverse after it, a tape stop heard backwards. A reverse with no end
//!   takes its curves with it whatever the order.
//! - **End** ends the reverse that was last begun and not ended; with none, it stops a play.
//! - **File** (Rory, 12 December 2026) says where the head is: the sound itself from a place in
//!   it, to another or to its end, and past that other is silence. It is what trims: a sound
//!   with its first second gone is the file from second 1, and a cut is the file said again
//!   further on. With no file statement the sound is as though one said it from its start at
//!   its start; with any, nothing is read before the first.
//! - **Resync** puts the head where it would be had nothing been done since the file was last
//!   said, as many seconds on from where that began as have been heard since, and stops a
//!   play. The rate is 1 from it, and does not make its way there: the rate before a resync
//!   stays what it was until the resync.
//!
//! Wherever what is read changes, what was being read gives way to what is read next over
//! [`JOIN_SECONDS`], so nothing clicks; a statement that is `sudden` has none of that, for
//! where the cut itself is wanted.

use crate::engine::Shape;

/// A sound: its frames, left and right, and how many of them are a second.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sound {
    pub rate: f64,
    pub left: Vec<f32>,
    pub right: Vec<f32>,
}

impl Sound {
    pub fn frames(&self) -> usize {
        self.left.len().min(self.right.len())
    }

    pub fn seconds(&self) -> f64 {
        if self.rate > 0.0 { self.frames() as f64 / self.rate } else { 0.0 }
    }
}

/// A stretch played somewhere else. Its times are seconds from the start: of what is heard,
/// or with `original` of the sound itself.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Play {
    pub from: f64,
    /// Where the stretch ends. With none, a play of the sound itself is the head put at
    /// `from`, and a play of what is heard ends where the play begins.
    pub to: Option<f64>,
    pub times: f64,
    pub backwards: bool,
    /// The sound as it is in itself, and not as it is heard.
    pub original: bool,
}

/// What a statement does. See the module's own words.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Op {
    /// The gain from here on: 1 is the sound as it is.
    Volume(f64),
    /// How fast what is read is read from here on: 1 is as it is.
    Rate(f64),
    Reverse,
    Play(Play),
    End,
    Resync,
    /// The sound itself from a place in it, in seconds, to another or with none to its end.
    File { from: f64, to: Option<f64> },
}

/// A statement: when it is, in seconds from the start of the sound as heard, what it does, and
/// for a volume or a rate how the curve gets from it to the next.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Statement {
    pub at: f64,
    pub op: Op,
    pub shape: Shape,
    /// What was being read does not give way to what this has read: it is cut off, there.
    pub sudden: bool,
}

/// How long what was being read takes to give way to what is read next.
pub const JOIN_SECONDS: f64 = 0.004;

/// The longest a compiled sound is, whatever its statements say.
pub const LONGEST_SECONDS: f64 = 1800.0;

/// The fastest a rate statement can have the head move.
pub const FASTEST: f64 = 16.0;

/// How many plays deep a frame is followed before it is taken to be playing itself.
const DEEPEST: u32 = 64;

#[derive(Clone, Copy)]
struct CurvePoint {
    at: f64,
    value: f64,
    shape: Shape,
    /// The curve does not make its way to this point: it is a resync's.
    sudden: bool,
}

/// A curve of points, in the order of their times.
struct Curve {
    points: Vec<CurvePoint>,
}

impl Curve {
    fn new(first: f64) -> Self {
        let before = CurvePoint { at: f64::NEG_INFINITY, value: first, shape: Shape::Hold, sudden: false };
        Self { points: vec![before] }
    }

    fn at(&self, time: f64) -> f64 {
        let next = self.points.partition_point(|p| p.at <= time).max(1);
        let from = self.points[next - 1];
        let Some(to) = self.points.get(next).filter(|to| !to.sudden && from.at.is_finite()) else {
            return from.value;
        };
        let t = ((time - from.at) / (to.at - from.at)).clamp(0.0, 1.0);
        let along = match from.shape {
            Shape::Hold => 0.0,
            Shape::Linear => t,
            Shape::SlowStart => t * t,
            Shape::SlowEnd => 1.0 - (1.0 - t) * (1.0 - t),
        };
        from.value + (to.value - from.value) * along
    }

    /// When the last point is, or before everything where there is none.
    fn last(&self) -> f64 {
        self.points.last().map_or(f64::NEG_INFINITY, |p| p.at)
    }
}

/// What changes what is read, in the order it happens.
#[derive(Clone, Copy)]
enum Turn {
    Play(Play),
    Stop,
    Resync,
    File(f64, Option<f64>),
}

/// What is being read and how it moves: a place in the sound itself or in what is heard, in
/// seconds, and how far it goes each frame at a rate of 1.
#[derive(Clone, Copy)]
struct Motion {
    heard: bool,
    at: f64,
    way: f64,
}

/// A play under way: where its stretch starts, how long it is, how far into this time through
/// it is, and how much of it all is left.
struct Playing {
    play: Play,
    length: f64,
    into: f64,
    left: f64,
    /// Each time it comes round, and where it is over, nothing gives way.
    sudden: bool,
}

/// What a frame reads, as one number: a place in the sound itself, in seconds, is itself; a
/// place in what is heard is less than nothing, by one more than it; nothing is no number.
fn reads(motion: Motion) -> f64 {
    if motion.at < 0.0 {
        f64::NAN
    } else if motion.heard {
        -(motion.at + 1.0)
    } else {
        motion.at
    }
}

/// What was being read where something else began to be, for as long as it gives way.
struct Join {
    at: usize,
    was: Vec<f64>,
}

/// A place that is a frame but for the rounding of the sums that led to it is that frame.
fn snap(at: f64) -> f64 {
    if (at - at.round()).abs() < 1e-6 { at.round() } else { at }
}

/// One frame of a sound at a place between its frames, in frames: a cubic through the two
/// frames either side. Outside the sound is silence.
fn read(sound: &Sound, at: f64) -> (f32, f32) {
    let frames = sound.frames() as i64;
    let at = snap(at);
    if !(at > -1.0 && at < frames as f64) {
        return (0.0, 0.0);
    }
    let whole = at.floor();
    let t = (at - whole) as f32;
    let i = whole as i64;
    let tap = |channel: &[f32], k: i64| if k >= 0 && k < frames { channel[k as usize] } else { 0.0 };
    let cubic = |channel: &[f32]| {
        let (a, b, c, d) = (tap(channel, i - 1), tap(channel, i), tap(channel, i + 1), tap(channel, i + 2));
        if t == 0.0 {
            return b;
        }
        // Catmull-Rom.
        b + 0.5 * t * (c - a + t * (2.0 * a - 5.0 * b + 4.0 * c - d + t * (3.0 * (b - c) + d - a)))
    };
    (cubic(&sound.left), cubic(&sound.right))
}

/// The frame a frame is heard as the reverse of, the reverses it is in taken from the
/// outermost in. `blocks` are the reverses, longest first.
fn mirrored(blocks: &[(i64, i64)], frame: i64) -> i64 {
    blocks.iter().fold(frame, |at, (from, to)| if at >= *from && at < *to { from + to - 1 - at } else { at })
}

/// What every frame of the sound being made reads, before any frame is worked out.
struct Plan {
    rate: f64,
    /// What each frame reads, before any reverse: see [`reads`].
    reading: Vec<f64>,
    volume: Vec<f32>,
    joins: Vec<Join>,
    blocks: Vec<(i64, i64)>,
    /// Where a reverse begins or ends, each with how what was heard before it carried on:
    /// the frame it was reading at the edge, and which way it was going.
    edges: Vec<(i64, i64, i64)>,
    join: usize,
    /// Where it is asked for, as for a probe: how fast each frame was read, and which time
    /// through a play of how many it was in, none being no play.
    speed: Vec<f32>,
    pass: Vec<(u32, u32)>,
}

/// The sound being made: each frame once it has been worked out.
struct Making<'a> {
    source: &'a Sound,
    plan: &'a Plan,
    /// 0 not yet, 1 being worked out, 2 done.
    state: Vec<u8>,
    left: Vec<f32>,
    right: Vec<f32>,
}

impl Making<'_> {
    /// A frame as it is heard.
    fn heard(&mut self, frame: i64, depth: u32) -> (f32, f32) {
        let plan = self.plan;
        if frame < 0 || frame >= plan.reading.len() as i64 {
            return (0.0, 0.0);
        }
        let at = frame as usize;
        match self.state[at] {
            2 => return (self.left[at], self.right[at]),
            // It is being worked out: this is a stretch playing itself.
            1 => return (0.0, 0.0),
            _ => {}
        }
        if depth > DEEPEST {
            return (0.0, 0.0);
        }
        self.state[at] = 1;
        let mut made = self.before(mirrored(&plan.blocks, frame), depth);
        // Just past the edge of a reverse, what was heard before it gives way.
        let edge = plan.edges.iter().copied().find(|(edge, _, _)| frame >= *edge && frame < edge + plan.join as i64);
        if let Some((edge, was, way)) = edge {
            let t = (frame - edge + 1) as f32 / (plan.join + 1) as f32;
            let old = self.before(was + (frame - edge + 1) * way, depth);
            made = (old.0 * (1.0 - t) + made.0 * t, old.1 * (1.0 - t) + made.1 * t);
        }
        (self.left[at], self.right[at]) = made;
        self.state[at] = 2;
        made
    }

    /// A frame as it would be heard were there no reverse: what it reads, what that gives way
    /// from, and its volume.
    fn before(&mut self, frame: i64, depth: u32) -> (f32, f32) {
        let plan = self.plan;
        if frame < 0 || frame >= plan.reading.len() as i64 {
            return (0.0, 0.0);
        }
        let at = frame as usize;
        let mut made = self.read(plan.reading[at], depth);
        let join = plan.joins.partition_point(|j| j.at <= at).checked_sub(1).map(|i| &plan.joins[i]);
        if let Some((from, was)) = join.and_then(|j| j.was.get(at - j.at).map(|was| (j.at, *was))) {
            let t = (at - from + 1) as f32 / (plan.join + 1) as f32;
            let old = self.read(was, depth);
            made = (old.0 * (1.0 - t) + made.0 * t, old.1 * (1.0 - t) + made.1 * t);
        }
        (made.0 * plan.volume[at], made.1 * plan.volume[at])
    }

    fn read(&mut self, reading: f64, depth: u32) -> (f32, f32) {
        if reading.is_nan() {
            return (0.0, 0.0);
        }
        if reading >= 0.0 {
            return read(self.source, reading * self.source.rate);
        }
        // A place in what is heard, between two of its frames.
        let place = snap((-reading - 1.0) * self.plan.rate);
        let whole = place.floor();
        let t = (place - whole) as f32;
        let first = self.heard(whole as i64, depth + 1);
        if t == 0.0 {
            return first;
        }
        let second = self.heard(whole as i64 + 1, depth + 1);
        (first.0 * (1.0 - t) + second.0 * t, first.1 * (1.0 - t) + second.1 * t)
    }
}

/// Where the sound itself is read from while nothing is played: when that was said, where in
/// the sound it began, where it ends, and whether its end is sudden.
#[derive(Clone, Copy)]
struct Base {
    at: f64,
    from: f64,
    to: Option<f64>,
    sudden: bool,
}

/// Works out what every frame reads, at `rate` frames a second. With `noted`, how fast each
/// was read and which time through a play it was in are kept too.
fn plan(source: &Sound, statements: &[Statement], rate: f64, noted: bool) -> Plan {
    let length = source.seconds();
    let mut ordered: Vec<Statement> = statements
        .iter()
        .copied()
        .filter(|s| s.at.is_finite())
        .map(|s| Statement { at: s.at.clamp(0.0, LONGEST_SECONDS), ..s })
        .collect();
    // By time, those at one time in the order they were given.
    ordered.sort_by(|a, b| a.at.total_cmp(&b.at));
    // Where the file is said, nothing is read until it first is.
    let said = ordered.iter().any(|s| matches!(s.op, Op::File { .. }));

    let (mut volume, mut speed) = (Curve::new(1.0), Curve::new(1.0));
    // Whether a curve is on top of a reverse and not reversed with it: one of its points is
    // at the reverse's own time and after it in the order.
    let follows = |index: usize, wanted: fn(&Op) -> bool| {
        ordered[index + 1..].iter().take_while(|s| s.at == ordered[index].at).any(|s| wanted(&s.op))
    };
    let mut turns: Vec<(f64, Turn, bool)> = Vec::new();
    // The reverses, each from where it begins to where it ends, or with no end to the end.
    let mut reverses: Vec<(f64, Option<f64>)> = Vec::new();
    let mut open: Vec<(f64, bool, bool)> = Vec::new();
    // The stretches over which the rate, and the volume, are read the other way round, so
    // that reversed they are the way round they were written.
    let (mut fast, mut loud): (Vec<(f64, f64)>, Vec<(f64, f64)>) = (Vec::new(), Vec::new());
    for (index, statement) in ordered.iter().enumerate() {
        let at = statement.at;
        let point = |value: f64, sudden: bool| CurvePoint { at, value, shape: statement.shape, sudden };
        match statement.op {
            Op::Volume(gain) if gain.is_finite() => volume.points.push(point(gain.max(0.0), false)),
            Op::Rate(to) if to.is_finite() => speed.points.push(point(to.clamp(0.0, FASTEST), false)),
            Op::Volume(_) | Op::Rate(_) => {}
            Op::Reverse => open.push((
                at,
                follows(index, |op| matches!(op, Op::Rate(_))),
                follows(index, |op| matches!(op, Op::Volume(_))),
            )),
            Op::File { from, to } => {
                let from = if from.is_finite() { from.max(0.0) } else { 0.0 };
                turns.push((at, Turn::File(from, to.filter(|to| to.is_finite())), statement.sudden));
            }
            Op::Play(play) => {
                let times = if play.times.is_finite() { play.times.round().clamp(1.0, 4096.0) } else { 1.0 };
                let from = if play.from.is_finite() { play.from.max(0.0) } else { 0.0 };
                // What is heard has no end to play to until it is made: such a play is of
                // what came before it.
                let to = match play.to.filter(|to| to.is_finite()) {
                    None if !play.original && from < at => Some(at),
                    to => to,
                };
                if to.is_some_and(|to| to > from) {
                    turns.push((at, Turn::Play(Play { from, to, times, ..play }), statement.sudden));
                } else if to.is_none() && play.original {
                    // As it was first said: the file from there, with no end.
                    turns.push((at, Turn::File(from, None), statement.sudden));
                }
            }
            Op::End => match open.pop() {
                Some((from, rate, gain)) if at > from => {
                    reverses.push((from, Some(at)));
                    if rate {
                        fast.push((from, at));
                    }
                    if gain {
                        loud.push((from, at));
                    }
                }
                Some(_) => {}
                None => turns.push((at, Turn::Stop, statement.sudden)),
            },
            Op::Resync => {
                turns.push((at, Turn::Resync, statement.sudden));
                speed.points.push(CurvePoint { at, value: 1.0, shape: Shape::Hold, sudden: true });
            }
        }
    }
    reverses.extend(open.into_iter().map(|(from, _, _)| (from, None)));

    let step = 1.0 / rate;
    // The time a curve is read at for a time: the other way round through each stretch it is
    // on top of, the longest first, as the reverses themselves are taken.
    let longest_first = |stretches: &mut Vec<(f64, f64)>| stretches.sort_by(|a, b| (b.1 - b.0).total_cmp(&(a.1 - a.0)));
    longest_first(&mut fast);
    longest_first(&mut loud);
    let turned = |stretches: &[(f64, f64)], time: f64| {
        stretches.iter().fold(time, |at, (from, to)| {
            // By frames, as the reverse is: the frame a frame is heard as.
            let (first, end, frame) = ((from * rate).round(), (to * rate).round(), (at * rate).round());
            if frame >= first && frame < end { (first + end - 1.0 - frame) * step } else { at }
        })
    };
    let join = ((JOIN_SECONDS * rate) as usize).max(1);
    let most = (LONGEST_SECONDS * rate) as usize;
    let settled = volume.last().max(speed.last());
    let room = (length * rate) as usize + join;
    let mut made = Plan {
        rate,
        reading: Vec::with_capacity(room),
        volume: Vec::with_capacity(room),
        joins: Vec::new(),
        blocks: Vec::new(),
        edges: Vec::new(),
        join,
        speed: Vec::new(),
        pass: Vec::new(),
    };

    // What each frame reads. The head is where the sound itself is read while nothing is
    // played; a play reads its stretch, and the head waits.
    let mut base = if said { None } else { Some(Base { at: 0.0, from: 0.0, to: None, sudden: false }) };
    let mut head = 0.0f64;
    let mut playing: Option<Playing> = None;
    let mut turn = 0;
    // The frame after the last one that read anything, which is where the new sound ends.
    let mut heard = 0;
    // Where the file came to the end it was said to have, and gave way to silence.
    let mut ended = None;
    // Whether the frame before read the file itself.
    let mut filed = false;
    let within = |seconds: f64| (0.0..source.frames() as f64).contains(&snap(seconds * source.rate));
    for frame in 0..most {
        let time = frame as f64 * step;
        let moving = speed.at(turned(&fast, time));
        let motion = |head: f64, base: &Option<Base>, playing: &Option<Playing>| match playing {
            Some(Playing { play, length, into, .. }) => Motion {
                heard: !play.original,
                at: if play.backwards { play.from + length - into } else { play.from + into },
                way: if play.backwards { -step } else { step },
            },
            // Before the file is first said, and past where it was said to end, is silence.
            None => Motion {
                heard: false,
                at: if base.is_some_and(|b| b.to.is_none_or(|to| head < to - 1e-9)) { head } else { -1.0 },
                way: step,
            },
        };
        let mut was = motion(head, &base, &playing);
        let (mut changed, mut sudden) = (false, false);
        // A play comes round, or is over.
        if let Some(now) = &mut playing {
            if now.left <= 1e-9 {
                sudden |= now.sudden;
                playing = None;
                changed = true;
            } else if now.into >= now.length - 1e-9 {
                sudden |= now.sudden;
                now.into -= now.length;
                changed = true;
            }
        }
        while let Some((_, next, abrupt)) = turns.get(turn).filter(|(at, _, _)| *at <= time) {
            turn += 1;
            changed = true;
            sudden |= *abrupt;
            match *next {
                Turn::Resync => {
                    playing = None;
                    // Where the head would be had nothing been done since the file was last said.
                    if let Some(base) = base {
                        head = base.from + (time - base.at);
                    }
                }
                Turn::Stop => playing = None,
                Turn::File(from, to) => {
                    playing = None;
                    base = Some(Base { at: time, from, to, sudden: *abrupt });
                    head = from;
                }
                Turn::Play(play) => {
                    // Only a play with an end is a turn.
                    let length = play.to.unwrap_or(play.from) - play.from;
                    playing = Some(Playing { play, length, into: 0.0, left: length * play.times, sudden: *abrupt });
                }
            }
        }
        let now = motion(head, &base, &playing);
        // The file comes to where it was said to end.
        if !changed && filed && !now.heard && now.at < 0.0 {
            changed = true;
            sudden = base.is_some_and(|b| b.sudden);
            ended = Some(frame);
            // What gives way is the file, going on past where it was said to end.
            was = Motion { heard: false, at: head, way: step };
        }
        filed = !now.heard && now.at >= 0.0;
        if changed && !sudden && frame > 0 {
            let was = (0..join).map(|k| reads(Motion { at: was.at + was.way * moving * k as f64, ..was })).collect();
            made.joins.push(Join { at: frame, was });
        }
        made.reading.push(reads(now));
        made.volume.push(volume.at(turned(&loud, time)) as f32);
        if noted {
            made.speed.push(moving as f32);
            made.pass.push(playing.as_ref().map_or((0, 0), |p| {
                let times = p.play.times as u32;
                let through = ((p.length * p.play.times - p.left) / p.length).floor() as u32 + 1;
                (through.clamp(1, times.max(1)), times)
            }));
        }
        if now.heard || within(now.at) {
            heard = frame + 1;
        }
        match &mut playing {
            Some(now) => {
                now.into += moving * step;
                now.left -= moving * step;
            }
            None => head += moving * step,
        }
        // Nothing more will be heard: nothing is left to change what is read, and the head
        // is past the end, or everything is standing still for good.
        let still = moving <= 0.0 && time >= settled;
        let over = base.is_none_or(|b| head >= b.to.map_or(length, |to| to.min(length)));
        // A file that has just come to its end is heard out first.
        let fading = made.joins.last().is_some_and(|j| ended == Some(j.at) && frame + 1 < j.at + join);
        // And one about to come to it is let come to it.
        let closing = filed
            && playing.is_none()
            && base.is_some_and(|b| !b.sudden && b.to.is_some_and(|to| to < length && head >= to - 1e-9));
        if turn >= turns.len() && !fading && !closing && (still || (playing.is_none() && over)) {
            break;
        }
    }
    // What gave way at the very end is heard out: where something was still to be read, and
    // where the file was cut short of its own end.
    let tail = made.joins.last().map_or(0, |j| {
        if j.at > heard || (j.at == heard && ended != Some(j.at)) { 0 } else { (j.at + join).min(made.reading.len()) }
    });
    let frames = heard.max(tail).min(made.reading.len());
    made.reading.truncate(frames);
    made.volume.truncate(frames);
    made.speed.truncate(frames);
    made.pass.truncate(frames);

    let frame_of = |seconds: f64| ((seconds * rate).round() as i64).clamp(0, frames as i64);
    made.blocks = reverses
        .iter()
        .map(|(from, to)| (frame_of(*from), to.map_or(frames as i64, frame_of)))
        .filter(|(from, to)| to > from)
        .collect();
    made.blocks.sort_by_key(|(from, to)| std::cmp::Reverse(to - from));
    // How what was heard just before each edge of a reverse carried on.
    for (from, to) in made.blocks.clone() {
        for edge in [from, to] {
            if edge >= 2 && edge < frames as i64 {
                let (last, before) = (mirrored(&made.blocks, edge - 1), mirrored(&made.blocks, edge - 2));
                made.edges.push((edge, last, last - before));
            }
        }
    }
    made
}

/// Reads a sound through its statements into a new one at `rate` frames a second.
pub fn compile(source: &Sound, statements: &[Statement], rate: f64) -> Sound {
    let rate = if rate.is_finite() && rate >= 1.0 { rate } else { 48_000.0 };
    if source.seconds() <= 0.0 {
        return Sound { rate, left: Vec::new(), right: Vec::new() };
    }
    let plan = plan(source, statements, rate, false);
    let frames = plan.reading.len();
    let mut making = Making { source, plan: &plan, state: vec![0; frames], left: vec![0.0; frames], right: vec![0.0; frames] };
    for frame in 0..frames as i64 {
        making.heard(frame, 0);
    }
    Sound { rate, left: making.left, right: making.right }
}

/// What is heard at one time of a sound read through its statements.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Probe {
    /// Where in the sound itself what is heard there is read from, in seconds, whatever plays
    /// and reverses it comes by; no number for silence.
    pub file: f64,
    /// What the rate statements have the rate as there.
    pub rate: f64,
    /// How fast, and which way, the place in the sound itself is moving: less than nothing is
    /// backwards. No number where that cannot be said.
    pub moving: f64,
    pub gain: f64,
    /// Which time through a play it is, of how many; nothing and nothing outside a play.
    pub pass: u32,
    pub times: u32,
    /// How long the whole lasts as it is heard, in seconds.
    pub length: f64,
}

/// A stretch of what is heard that is one stretch of the sound itself, read straight through:
/// from `at` until `until`, in seconds heard, the sound itself `from` to `to`; no number for
/// both where it is silence. Read backwards, `to` is before `from`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stretch {
    pub at: f64,
    pub until: f64,
    pub from: f64,
    pub to: f64,
}

/// How finely a probe and an outline look: frames a second.
const TRACE: f64 = 1000.0;

/// Where in the sound itself a frame of the plan is read from, following plays and reverses.
fn place(plan: &Plan, length: f64, frame: i64, depth: u32) -> f64 {
    if frame < 0 || frame >= plan.reading.len() as i64 || depth > DEEPEST {
        return f64::NAN;
    }
    let reading = plan.reading[mirrored(&plan.blocks, frame) as usize];
    if reading.is_nan() || reading >= length {
        f64::NAN
    } else if reading >= 0.0 {
        reading
    } else {
        place(plan, length, ((-reading - 1.0) * plan.rate).round() as i64, depth + 1)
    }
}

/// What is heard `at` seconds into a sound read through its statements: for saying it, since
/// it cannot be seen.
pub fn probe(source: &Sound, statements: &[Statement], at: f64) -> Probe {
    let plan = plan(source, statements, TRACE, true);
    let (length, frames) = (source.seconds(), plan.reading.len());
    let frame = (at * TRACE).round() as i64;
    let heard = frames as f64 / TRACE;
    if frame < 0 || frame >= frames as i64 {
        return Probe { file: f64::NAN, rate: 1.0, moving: f64::NAN, gain: 1.0, pass: 0, times: 0, length: heard };
    }
    let file = place(&plan, length, frame, 0);
    let (pass, times) = plan.pass[frame as usize];
    Probe {
        file,
        rate: f64::from(plan.speed[frame as usize]),
        moving: (place(&plan, length, frame + 1, 0) - file) * TRACE,
        gain: f64::from(plan.volume[frame as usize]),
        pass,
        times,
        length: heard,
    }
}

/// The whole of a sound read through its statements, as the stretches of the sound itself it
/// is made of, in the order they are heard.
pub fn outline(source: &Sound, statements: &[Statement]) -> Vec<Stretch> {
    let plan = plan(source, statements, TRACE, false);
    let length = source.seconds();
    let places: Vec<f64> = (0..plan.reading.len() as i64).map(|frame| place(&plan, length, frame, 0)).collect();
    let mut stretches = Vec::new();
    let mut first = 0;
    for frame in 1..=places.len() {
        // A stretch ends where the sound does, where silence begins or ends, and where the
        // place read is not where the two frames before it were leading.
        let ends = frame == places.len() || places[frame].is_nan() != places[first].is_nan() || {
            let (a, b, c) = (places[frame.saturating_sub(2)], places[frame - 1], places[frame]);
            !c.is_nan() && if frame - first >= 2 { (c - b - (b - a)).abs() > 3e-4 } else { (c - b).abs() > 0.02 }
        };
        if ends {
            let (from, last) = (places[first], places[frame - 1]);
            // The last frame is read to its end, the way the stretch was going.
            let way = if frame - first >= 2 { last - places[frame - 2] } else { 1.0 / TRACE };
            stretches.push(Stretch { at: first as f64 / TRACE, until: frame as f64 / TRACE, from, to: last + way });
            first = frame;
        }
    }
    // What a file cut short gives way to at the very end is no stretch of its own.
    while stretches.last().is_some_and(|s: &Stretch| s.from.is_nan()) {
        stretches.pop();
    }
    stretches
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f64 = 1000.0;

    /// A sound whose every frame is the time it is at, in seconds, and one more, on the left:
    /// reading it says where the head was, and silence is not a place.
    fn clock(seconds: f64) -> Sound {
        let frames = (seconds * RATE) as usize;
        Sound {
            rate: RATE,
            left: (0..frames).map(|i| 1.0 + i as f32 / RATE as f32).collect(),
            right: (0..frames).map(|i| (frames - i) as f32 / RATE as f32).collect(),
        }
    }

    fn level(seconds: f64) -> Sound {
        let frames = (seconds * RATE) as usize;
        Sound { rate: RATE, left: vec![1.0; frames], right: vec![1.0; frames] }
    }

    fn at(time: f64, op: Op) -> Statement {
        Statement { at: time, op, shape: Shape::Linear, sudden: false }
    }

    fn held(time: f64, op: Op) -> Statement {
        Statement { at: time, op, shape: Shape::Hold, sudden: false }
    }

    /// A play of what is heard between two times, so many times.
    fn play(from: f64, to: f64, times: f64) -> Op {
        Op::Play(Play { from, to: Some(to), times, backwards: false, original: false })
    }

    /// Where in the source what is heard at a time of the compiled sound was read from, in
    /// seconds; less than nothing for silence.
    fn head(sound: &Sound, time: f64) -> f64 {
        f64::from(sound.left[(time * RATE).round() as usize]) - 1.0
    }

    fn near(a: f64, b: f64) -> bool {
        (a - b).abs() < 0.002
    }

    #[test]
    fn with_no_statements_a_sound_is_itself() {
        let source = clock(2.0);
        assert_eq!(compile(&source, &[], RATE), source);
    }

    #[test]
    fn a_sound_is_brought_to_the_rate_asked_for() {
        let made = compile(&clock(2.0), &[], 2.0 * RATE);
        assert_eq!(made.frames(), 4000);
        assert!((made.left[3001] - 2.5005).abs() < 1e-4);
    }

    #[test]
    fn a_rate_of_a_half_lasts_twice_as_long() {
        let made = compile(&clock(1.0), &[at(0.0, Op::Rate(0.5))], RATE);
        assert!(near(made.seconds(), 2.0), "{}", made.seconds());
        assert!(near(head(&made, 1.0), 0.5));
    }

    #[test]
    fn a_rate_before_its_first_statement_is_one() {
        let made = compile(&clock(2.0), &[at(1.0, Op::Rate(2.0))], RATE);
        assert!(near(head(&made, 0.5), 0.5));
        assert!(near(head(&made, 1.25), 1.5));
        assert!(near(made.seconds(), 1.5), "{}", made.seconds());
    }

    #[test]
    fn a_volume_is_a_curve_from_its_first_statement() {
        let made = compile(&level(3.0), &[at(1.0, Op::Volume(1.0)), at(2.0, Op::Volume(0.0))], RATE);
        assert_eq!(made.left[500], 1.0);
        assert!((made.left[1500] - 0.5).abs() < 0.01);
        assert_eq!(made.left[2500], 0.0);
        assert_eq!(made.frames(), 3000);
    }

    #[test]
    fn a_reverse_is_heard_backwards_and_what_follows_is_where_it_was() {
        let made = compile(&clock(3.0), &[at(1.0, Op::Reverse), at(2.0, Op::End)], RATE);
        assert!(near(head(&made, 0.5), 0.5));
        assert!(near(head(&made, 1.25), 1.75));
        assert!(near(head(&made, 1.75), 1.25));
        assert!(near(head(&made, 2.5), 2.5));
        assert!(near(made.seconds(), 3.0));
    }

    #[test]
    fn a_reverse_with_no_end_is_the_rest_of_the_sound() {
        let made = compile(&clock(3.0), &[at(1.0, Op::Reverse)], RATE);
        assert!(near(head(&made, 1.5), 2.5));
        assert!(near(head(&made, 2.5), 1.5));
        assert!(near(made.seconds(), 3.0), "{}", made.seconds());
    }

    #[test]
    fn a_reverse_inside_a_reverse_is_forwards_again() {
        let statements = [at(1.0, Op::Reverse), at(1.5, Op::Reverse), at(2.5, Op::End), at(3.0, Op::End)];
        let made = compile(&clock(4.0), &statements, RATE);
        assert!(near(head(&made, 1.2), 2.8));
        assert!(near(head(&made, 2.0), 2.0));
        assert!(near(head(&made, 3.5), 3.5));
    }

    #[test]
    fn a_reverse_takes_the_volume_of_its_stretch_with_it() {
        // Loud for the first half of the stretch: reversed, for the second.
        let statements =
            [at(1.0, Op::Reverse), held(1.5, Op::Volume(0.25)), at(2.0, Op::End), held(2.0, Op::Volume(1.0))];
        let made = compile(&level(3.0), &statements, RATE);
        assert_eq!((made.left[1250], made.left[1750], made.left[2500]), (0.25, 1.0, 1.0));
    }

    #[test]
    fn a_rate_after_a_reverse_at_its_time_is_on_top_of_it_and_one_before_is_reversed_with_it() {
        let ramp = |shape| Statement { at: 1.0, op: Op::Rate(1.0), shape, sudden: false };
        let stop = at(2.0, Op::Rate(0.0));
        // The rate first, as it is to begin with: a tape stop, heard backwards. It read half
        // a second of the sound from second 1, so it starts still at 1.5 and gets back to 1.
        let taken = [ramp(Shape::Linear), at(1.0, Op::Reverse), stop, at(2.0, Op::End)];
        let made = compile(&clock(3.0), &taken, RATE);
        assert!(near(head(&made, 1.01), 1.5), "{}", head(&made, 1.01));
        assert!(head(&made, 1.9) < 1.1 && head(&made, 1.9) > 1.0);
        // The reverse first: the sound backwards, slowing to a stop. It starts at 1.5 at full
        // speed, and is nearly at 1 half way.
        let on_top = [at(1.0, Op::Reverse), ramp(Shape::Linear), stop, at(2.0, Op::End)];
        let made = compile(&clock(3.0), &on_top, RATE);
        assert!(near(head(&made, 1.01), 1.49), "{}", head(&made, 1.01));
        assert!(near(head(&made, 1.5), 1.125), "{}", head(&made, 1.5));
        // A volume goes by its own place in the order.
        let quiet = Statement { at: 1.0, op: Op::Volume(1.0), shape: Shape::Linear, sudden: false };
        let on_top = [at(1.0, Op::Reverse), quiet, held(2.0, Op::Volume(0.0)), at(2.0, Op::End), held(2.0, Op::Volume(1.0))];
        let made = compile(&level(3.0), &on_top, RATE);
        assert!(made.left[(1.1 * RATE) as usize] > 0.85 && made.left[(1.9 * RATE) as usize] < 0.15);
    }

    #[test]
    fn a_play_is_a_stutter_and_a_resync_brings_the_sound_back() {
        // Rory's: a quarter of a second, three times more, and back in time at the next second.
        let statements = [at(1.25, play(1.0, 1.25, 3.0)), at(2.0, Op::Resync)];
        let made = compile(&clock(3.0), &statements, RATE);
        for pass in 0..3 {
            assert!(near(head(&made, 1.25 + 0.25 * f64::from(pass) + 0.1), 1.1), "pass {pass}");
        }
        assert!(near(head(&made, 2.5), 2.5));
        assert!(near(made.seconds(), 3.0), "{}", made.seconds());
    }

    #[test]
    fn what_follows_a_play_is_later_by_as_long_as_it_lasted() {
        let made = compile(&clock(3.0), &[at(1.25, play(1.0, 1.25, 3.0))], RATE);
        assert!(near(head(&made, 2.25), 1.5));
        assert!(near(made.seconds(), 3.75), "{}", made.seconds());
    }

    #[test]
    fn a_play_of_a_stretch_that_has_a_play_in_it_plays_that_too() {
        let statements = [at(1.25, play(1.0, 1.25, 3.0)), at(2.0, Op::Resync), at(3.0, play(1.0, 2.0, 1.0))];
        let made = compile(&clock(5.0), &statements, RATE);
        assert!(near(head(&made, 3.1), 1.1));
        assert!(near(head(&made, 3.6), 1.1));
        assert!(near(head(&made, 3.85), 1.1));
        // And then on from where the head waited.
        assert!(near(head(&made, 4.5), 3.5));
    }

    #[test]
    fn a_play_brings_the_volume_of_its_stretch_and_takes_the_volume_where_it_is() {
        let statements = [
            held(0.0, Op::Volume(0.5)),
            held(1.0, Op::Volume(1.0)),
            at(2.0, play(0.5, 1.5, 1.0)),
            held(2.75, Op::Volume(0.5)),
        ];
        let made = compile(&level(4.0), &statements, RATE);
        assert_eq!((made.left[2250], made.left[2600], made.left[2900]), (0.5, 1.0, 0.5));
    }

    #[test]
    fn a_play_can_be_backwards_or_of_the_sound_itself_or_of_what_is_to_come() {
        let backwards = Op::Play(Play { from: 1.0, to: Some(1.5), times: 1.0, backwards: true, original: false });
        let made = compile(&clock(3.0), &[at(2.0, backwards)], RATE);
        assert!(near(head(&made, 2.1), 1.4));
        // The sound itself, whatever has been done to what is heard there.
        let itself = Op::Play(Play { from: 0.0, to: Some(0.5), times: 1.0, backwards: false, original: true });
        let made = compile(&clock(3.0), &[at(0.0, Op::Rate(2.0)), at(1.0, itself)], RATE);
        assert!(near(head(&made, 1.1), 0.2));
        // What comes later, played first.
        let made = compile(&clock(3.0), &[at(0.0, play(2.0, 2.5, 1.0))], RATE);
        assert!(near(head(&made, 0.25), 1.75));
        assert!(near(head(&made, 2.25), 1.75));
    }

    #[test]
    fn a_play_of_the_sound_itself_with_no_end_puts_the_head_there() {
        let go = Op::Play(Play { from: 2.0, to: None, times: 1.0, backwards: false, original: true });
        let made = compile(&clock(3.0), &[at(1.0, go)], RATE);
        assert!(near(head(&made, 1.5), 2.5));
        assert!(near(made.seconds(), 2.0), "{}", made.seconds());
    }

    #[test]
    fn a_stretch_that_would_play_itself_is_silence() {
        let made = compile(&clock(3.0), &[at(1.0, play(1.0, 2.0, 1.0))], RATE);
        assert!(head(&made, 0.5) > 0.0);
        assert_eq!(made.left[1500], 0.0);
        // Two that play each other.
        let made = compile(&clock(4.0), &[at(1.0, play(2.0, 2.5, 1.0)), at(2.0, play(1.0, 1.5, 1.0))], RATE);
        assert_eq!((made.left[1250], made.left[2250]), (0.0, 0.0));
    }

    #[test]
    fn an_end_with_no_reverse_stops_a_play() {
        let made = compile(&clock(3.0), &[at(1.0, play(0.0, 1.0, 4.0)), at(1.5, Op::End)], RATE);
        assert!(near(head(&made, 1.25), 0.25));
        assert!(near(head(&made, 2.0), 1.5));
    }

    #[test]
    fn a_resync_puts_the_head_where_it_would_have_been() {
        // Rory's: the sound slows to a stop over a quarter of a second, and is then where it
        // would have been.
        let statements = [at(0.75, Op::Rate(1.0)), at(1.0, Op::Rate(0.0)), at(1.0, Op::Resync)];
        let made = compile(&clock(2.0), &statements, RATE);
        assert!(near(head(&made, 0.5), 0.5));
        // Half way down the slowing, it has gone three quarters of the way it will go.
        assert!(near(head(&made, 0.875), 0.75 + 0.125 * 0.75));
        assert!(near(head(&made, 1.5), 1.5));
        assert!(near(made.seconds(), 2.0), "{}", made.seconds());
    }

    #[test]
    fn the_rate_before_a_resync_does_not_make_its_way_to_it() {
        // Stopped by the first second, and still stopped until the resync half a second on:
        // until Rory found it, the rate climbed back towards the resync's.
        let statements = [at(0.5, Op::Rate(1.0)), at(1.0, Op::Rate(0.0)), at(1.5, Op::Resync)];
        let made = compile(&clock(3.0), &statements, RATE);
        assert!(near(head(&made, 1.1), 0.75));
        assert!(near(head(&made, 1.45), 0.75));
        assert!(near(head(&made, 1.75), 1.75));
    }

    #[test]
    fn a_sound_stopped_for_good_ends_there() {
        let made = compile(&clock(3.0), &[at(1.0, Op::Rate(0.0))], RATE);
        assert!(near(made.seconds(), 1.0), "{}", made.seconds());
    }

    #[test]
    fn where_what_is_read_changes_the_sound_does_not_step() {
        let statements = [at(0.5, play(0.25, 0.5, 2.0)), at(1.2, Op::Reverse), at(1.6, Op::End)];
        let made = compile(&level(2.0), &statements, RATE);
        assert!(made.left[100..1900].iter().all(|s| (*s - 1.0).abs() < 1e-6));
    }

    #[test]
    fn the_file_said_from_a_place_is_the_sound_trimmed_and_a_resync_comes_back_to_it() {
        // The first half second gone, and the last: what is left is from where it was said.
        let file = |from: f64, to: Option<f64>| Op::File { from, to };
        let made = compile(&clock(3.0), &[at(0.0, file(0.5, Some(2.5)))], RATE);
        assert!(near(head(&made, 0.25), 0.75));
        // What it ends on gives way to silence, and that is heard out.
        assert!(near(made.seconds(), 2.0 + JOIN_SECONDS), "{}", made.seconds());
        // Said later, nothing is read before it: the sound stays where it was, less its start.
        let made = compile(&clock(3.0), &[at(0.5, file(0.5, None))], RATE);
        assert_eq!(made.left[250], 0.0);
        assert!(near(head(&made, 1.0), 1.0));
        // A cut is the file said again, and a resync is back to the one last said.
        let statements =
            [at(0.0, file(0.0, None)), at(1.0, file(2.0, None)), at(1.5, play(1.0, 1.5, 1.0)), at(2.5, Op::Resync)];
        let made = compile(&clock(5.0), &statements, RATE);
        assert!(near(head(&made, 1.25), 2.25));
        assert!(near(head(&made, 1.75), 2.25));
        assert!(near(head(&made, 2.75), 3.75));
    }

    #[test]
    fn a_file_said_to_end_gives_way_to_silence_and_a_sudden_one_is_cut() {
        let ends = at(0.0, Op::File { from: 0.0, to: Some(1.0) });
        let made = compile(&level(2.0), &[ends], RATE);
        assert_eq!(made.left[999], 1.0);
        assert!(made.left[1001] > 0.0 && made.left[1001] < 1.0);
        assert_eq!(made.frames(), 1004);
        let made = compile(&level(2.0), &[Statement { sudden: true, ..ends }], RATE);
        assert_eq!(made.frames(), 1000);
        // And something said after it is still heard.
        let made = compile(&level(2.0), &[ends, at(1.5, Op::File { from: 0.0, to: Some(0.25) })], RATE);
        assert_eq!((made.left[1250], made.left[1600]), (0.0, 1.0));
    }

    #[test]
    fn a_sudden_statement_cuts_and_any_other_gives_way() {
        // A step from one level to another: the sound itself, from where it is louder.
        let mut source = level(2.0);
        source.left[1000..].fill(0.5);
        let jump = Statement { at: 0.5, op: Op::File { from: 1.5, to: None }, shape: Shape::Hold, sudden: false };
        let made = compile(&source, &[at(0.0, Op::File { from: 0.0, to: None }), jump], RATE);
        assert!(made.left[501] > 0.5 && made.left[501] < 1.0);
        let made = compile(&source, &[at(0.0, Op::File { from: 0.0, to: None }), Statement { sudden: true, ..jump }], RATE);
        assert_eq!((made.left[499], made.left[500]), (1.0, 0.5));
    }

    #[test]
    fn a_probe_says_where_in_the_sound_what_is_heard_is_read_from() {
        let statements = [
            held(0.0, Op::Volume(0.5)),
            at(1.25, play(1.0, 1.25, 3.0)),
            at(2.0, Op::Resync),
            at(3.0, Op::Reverse),
            at(4.0, Op::End),
        ];
        let source = clock(5.0);
        let inside = probe(&source, &statements, 1.6);
        assert!(near(inside.file, 1.1), "{}", inside.file);
        assert_eq!((inside.pass, inside.times, inside.gain), (2, 3, 0.5));
        let back = probe(&source, &statements, 3.25);
        assert!(near(back.file, 3.75) && near(back.moving, -1.0), "{} {}", back.file, back.moving);
        assert!(near(back.length, 5.0));
        assert!(probe(&source, &statements, 9.0).file.is_nan());
    }

    #[test]
    fn an_outline_is_the_stretches_of_the_sound_in_the_order_they_are_heard() {
        let statements = [at(0.0, Op::File { from: 0.5, to: None }), at(1.0, play(0.5, 1.0, 2.0)), at(2.0, Op::Resync)];
        let heard = outline(&clock(4.0), &statements);
        let said: Vec<_> = heard.iter().map(|s| [s.at, s.until, s.from, s.to].map(|n| (n * 100.0).round() / 100.0)).collect();
        assert_eq!(said, [[0.0, 1.0, 0.5, 1.5], [1.0, 1.5, 1.0, 1.5], [1.5, 2.0, 1.0, 1.5], [2.0, 3.5, 2.5, 4.0]]);
    }
}
