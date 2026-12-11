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
//! - **Rate** is a point of a curve in the same way: how fast the head moves, 1 as recorded, 2
//!   twice as fast and an octave up, 0 standing still. Before the first it is 1.
//! - **Reverse** to **End**: that stretch is heard backwards. The head starts where it would
//!   have been at the end and goes back; at the end it is put where it would have been, so what
//!   follows is where it was.
//! - **Repeat** of n to **End**: the stretch is filled with its start, n times over, each time
//!   a n-th of the stretch long. The head is not put back afterwards: what follows carries on
//!   from where the last time through left it, so the sound is from there on later than it was.
//! - **End** ends a reverse or a repeat. One with no end lasts until the next reverse, repeat
//!   or resync, or with none of those until the sound runs out.
//! - **Resync** puts the head where it would be had nothing been done: as many seconds into
//!   the sound as have been heard. It ends a reverse or a repeat, and the rate is 1 from it.
//!
//! Wherever the head is put somewhere else, what it was reading gives way to what it now reads
//! over [`JOIN_SECONDS`], so nothing clicks.

use crate::engine::{Point, Shape};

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

/// What a statement does. See the module's own words.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Op {
    /// The gain from here on: 1 is the sound as it is.
    Volume(f64),
    /// How fast the head moves from here on: 1 is the sound as it is.
    Rate(f64),
    Reverse,
    /// How many times over the start of the stretch is heard.
    Repeat(f64),
    End,
    Resync,
}

/// A statement: when it is, in seconds from the start of the sound as heard, what it does, and
/// for a volume or a rate how the curve gets from it to the next.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Statement {
    pub at: f64,
    pub op: Op,
    pub shape: Shape,
}

/// How long what the head was reading takes to give way to what it reads next, where it is put
/// somewhere else.
pub const JOIN_SECONDS: f64 = 0.004;

/// The longest a compiled sound is, whatever its statements say.
pub const LONGEST_SECONDS: f64 = 1800.0;

/// The fastest a rate statement can have the head move.
pub const FASTEST: f64 = 16.0;

/// A curve of points, read at times that never go back.
#[derive(Clone)]
struct Curve {
    points: Vec<Point>,
    next: usize,
}

impl Curve {
    fn new(first: f64) -> Self {
        Self { points: vec![Point { beat: f64::NEG_INFINITY, value: first, shape: Shape::Hold }], next: 1 }
    }

    fn at(&mut self, time: f64) -> f64 {
        while self.points.get(self.next).is_some_and(|p| p.beat <= time) {
            self.next += 1;
        }
        let from = self.points[self.next - 1];
        let Some(to) = self.points.get(self.next) else { return from.value };
        if !from.beat.is_finite() {
            return from.value;
        }
        let t = ((time - from.beat) / (to.beat - from.beat)).clamp(0.0, 1.0);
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
        self.points.last().map_or(f64::NEG_INFINITY, |p| p.beat)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Reverse,
    Repeat(f64),
}

/// What changes where the head is, in the order it happens.
#[derive(Clone, Copy)]
enum Mark {
    /// A reverse or a repeat from `from` to `to`; with no `to`, until the sound runs out.
    Stretch {
        from: f64,
        to: Option<f64>,
        kind: Kind,
    },
    Resync {
        at: f64,
    },
}

impl Mark {
    fn at(&self) -> f64 {
        match self {
            Mark::Stretch { from, .. } => *from,
            Mark::Resync { at } => *at,
        }
    }
}

/// The stretch the head is in.
enum Active {
    Reverse { to: f64, resume: f64 },
    Repeat { to: f64, start: f64, each: f64, next: f64 },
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

/// Reads a sound through its statements into a new one at `rate` frames a second.
pub fn compile(source: &Sound, statements: &[Statement], rate: f64) -> Sound {
    let rate = if rate.is_finite() && rate >= 1.0 { rate } else { 48_000.0 };
    let length = source.seconds();
    if length <= 0.0 {
        return Sound { rate, left: Vec::new(), right: Vec::new() };
    }
    let mut ordered: Vec<Statement> = statements
        .iter()
        .copied()
        .filter(|s| s.at.is_finite())
        .map(|s| Statement { at: s.at.clamp(0.0, LONGEST_SECONDS), ..s })
        .collect();
    // By time, those at one time in the order they were given.
    ordered.sort_by(|a, b| a.at.total_cmp(&b.at));

    let (mut volume, mut speed) = (Curve::new(1.0), Curve::new(1.0));
    let mut marks: Vec<Mark> = Vec::new();
    let mut open: Option<(f64, Kind)> = None;
    let close = |marks: &mut Vec<Mark>, open: &mut Option<(f64, Kind)>, at: Option<f64>| {
        if let Some((from, kind)) = open.take() {
            if at.is_none_or(|to| to > from) {
                marks.push(Mark::Stretch { from, to: at, kind });
            }
        }
    };
    for statement in &ordered {
        let at = statement.at;
        match statement.op {
            Op::Volume(gain) if gain.is_finite() => {
                volume.points.push(Point { beat: at, value: gain.max(0.0), shape: statement.shape });
            }
            Op::Rate(to) if to.is_finite() => {
                speed.points.push(Point { beat: at, value: to.clamp(0.0, FASTEST), shape: statement.shape });
            }
            Op::Volume(_) | Op::Rate(_) => {}
            Op::Reverse => {
                close(&mut marks, &mut open, Some(at));
                open = Some((at, Kind::Reverse));
            }
            Op::Repeat(times) => {
                close(&mut marks, &mut open, Some(at));
                let times = if times.is_finite() { times.round().clamp(1.0, 4096.0) } else { 1.0 };
                open = Some((at, Kind::Repeat(times)));
            }
            Op::End => close(&mut marks, &mut open, Some(at)),
            Op::Resync => {
                close(&mut marks, &mut open, Some(at));
                marks.push(Mark::Resync { at });
                speed.points.push(Point { beat: at, value: 1.0, shape: Shape::Hold });
            }
        }
    }
    close(&mut marks, &mut open, None);
    marks.sort_by(|a, b| a.at().total_cmp(&b.at()));

    let step = 1.0 / rate;
    let join = ((JOIN_SECONDS * rate) as usize).max(1);
    let most = (LONGEST_SECONDS * rate) as usize;
    let settled = volume.last().max(speed.last());
    let mut out = Sound { rate, left: Vec::new(), right: Vec::new() };
    out.left.reserve((length * rate) as usize + join);
    out.right.reserve((length * rate) as usize + join);

    // The head, in seconds of the source, and which way it is going.
    let (mut head, mut way) = (0.0f64, 1.0f64);
    // What the head was reading before it was last put somewhere else, and how much of the
    // giving way is left.
    let (mut was, mut was_way, mut fading) = (0.0f64, 1.0f64, 0usize);
    let mut active: Option<Active> = None;
    let mut mark = 0;
    // The frame after the last one that read the sound, which is where the new one ends.
    let mut heard = 0;

    for frame in 0..most {
        let time = frame as f64 * step;
        let mut put: Option<(f64, f64)> = None;
        // The stretch the head is in ends.
        match active {
            Some(Active::Reverse { to, resume }) if time >= to => {
                put = Some((resume, 1.0));
                active = None;
            }
            Some(Active::Repeat { to, .. }) if time >= to => active = None,
            _ => {}
        }
        while let Some(next) = marks.get(mark).filter(|m| m.at() <= time) {
            mark += 1;
            let at = put.map_or(head, |p| p.0);
            match *next {
                Mark::Resync { .. } => {
                    put = Some((time, 1.0));
                    active = None;
                }
                Mark::Stretch { from, to, kind } => {
                    // How far the head would go over the stretch, and with no end, when the
                    // sound would run out.
                    let mut ahead = speed.clone();
                    let (mut gone, mut when) = (0.0, from);
                    let last = ahead.last();
                    loop {
                        let moving = ahead.at(when);
                        match to {
                            Some(to) if when >= to => break,
                            None if at + gone >= length || when >= LONGEST_SECONDS => break,
                            // Standing still for good: the stretch ends here.
                            None if moving <= 0.0 && when >= last => break,
                            _ => {}
                        }
                        gone += moving * step;
                        when += step;
                    }
                    let to = to.unwrap_or(when);
                    if to <= time {
                        continue;
                    }
                    match kind {
                        Kind::Reverse => {
                            put = Some((at + gone, -1.0));
                            active = Some(Active::Reverse { to, resume: at + gone });
                        }
                        Kind::Repeat(times) => {
                            let each = ((to - from) / times).max(step);
                            active = Some(Active::Repeat { to, start: at, each, next: from + each });
                        }
                    }
                }
            }
        }
        // A repeat comes round.
        if let Some(Active::Repeat { start, each, next, to }) = &mut active {
            if time >= *next && time < *to {
                put = Some((*start, 1.0));
                while *next <= time {
                    *next += *each;
                }
            }
        }
        if let Some((to, going)) = put {
            (was, was_way, fading) = (head, way, join);
            (head, way) = (to, going);
        }
        let moving = speed.at(time);
        let gain = volume.at(time) as f32;
        let (mut left, mut right) = read(source, head * source.rate);
        if fading > 0 {
            let t = 1.0 - fading as f32 / (join + 1) as f32;
            let (old_left, old_right) = read(source, was * source.rate);
            left = old_left * (1.0 - t) + left * t;
            right = old_right * (1.0 - t) + right * t;
            was += was_way * moving * step;
            fading -= 1;
        }
        let within = |seconds: f64| (0.0..source.frames() as f64).contains(&snap(seconds * source.rate));
        let inside = within(head);
        out.left.push(left * gain);
        out.right.push(right * gain);
        if inside || (fading > 0 && within(was)) {
            heard = frame + 1;
        }
        head += way * moving * step;
        // Nothing more will be heard: nothing is left to put the head anywhere else, and it
        // is past the end, or standing still for good.
        if mark >= marks.len() && active.is_none() && fading == 0 {
            if (way > 0.0 && head >= length) || (moving <= 0.0 && time >= settled) {
                break;
            }
        }
    }
    out.left.truncate(heard);
    out.right.truncate(heard);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f64 = 1000.0;

    /// A sound whose every frame is the time it is at, in seconds, on the left, and that
    /// time taken from the sound's length on the right: reading it says where the head was.
    fn clock(seconds: f64) -> Sound {
        let frames = (seconds * RATE) as usize;
        Sound {
            rate: RATE,
            left: (0..frames).map(|i| 1.0 + i as f32 / RATE as f32).collect(),
            right: (0..frames).map(|i| (frames - i) as f32 / RATE as f32).collect(),
        }
    }

    fn at(time: f64, op: Op) -> Statement {
        Statement { at: time, op, shape: Shape::Linear }
    }

    /// Where the head was at a time of the compiled sound, in seconds of the source.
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
        let source = Sound { rate: RATE, left: vec![1.0; 3000], right: vec![1.0; 3000] };
        let made = compile(&source, &[at(1.0, Op::Volume(1.0)), at(2.0, Op::Volume(0.0))], RATE);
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
        // And the few milliseconds over which it gives way to the silence after it.
        assert!((made.seconds() - 3.0).abs() <= JOIN_SECONDS + 0.002, "{}", made.seconds());
    }

    #[test]
    fn a_repeat_fills_its_stretch_with_its_start_and_what_follows_is_later() {
        let made = compile(&clock(3.0), &[at(1.0, Op::Repeat(4.0)), at(2.0, Op::End)], RATE);
        for pass in 0..4 {
            assert!(near(head(&made, 1.0 + 0.25 * f64::from(pass) + 0.1), 1.1), "pass {pass}");
        }
        // The last time through left the head a quarter of a second in.
        assert!(near(head(&made, 2.5), 1.75));
        assert!(near(made.seconds(), 3.75), "{}", made.seconds());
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
    fn a_resync_after_a_repeat_throws_away_what_the_repeat_put_off() {
        let statements = [at(0.0, Op::Repeat(2.0)), at(1.0, Op::End), at(1.5, Op::Resync)];
        let made = compile(&clock(3.0), &statements, RATE);
        assert!(near(head(&made, 1.25), 0.75));
        assert!(near(head(&made, 2.0), 2.0));
        assert!(near(made.seconds(), 3.0));
    }

    #[test]
    fn a_sound_stopped_for_good_ends_there() {
        let made = compile(&clock(3.0), &[at(1.0, Op::Rate(0.0))], RATE);
        assert!(near(made.seconds(), 1.0), "{}", made.seconds());
    }

    #[test]
    fn where_the_head_is_put_elsewhere_the_sound_does_not_step() {
        let source = Sound { rate: RATE, left: vec![1.0; 2000], right: vec![1.0; 2000] };
        let made = compile(&source, &[at(0.5, Op::Repeat(2.0)), at(1.0, Op::End)], RATE);
        assert!(made.left[100..1900].iter().all(|s| (*s - 1.0).abs() < 1e-6));
    }
}
