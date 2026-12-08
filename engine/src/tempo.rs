//! Time in beats and in seconds. A beat is a quarter note. The tempo is constant between its
//! points, so both directions are exact sums of straight pieces.

/// A tempo from a beat onward, in quarter notes a minute.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TempoPoint {
    pub beat: f64,
    pub bpm: f64,
}

/// A bar as it is played: the beat it starts on and how many beats it lasts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bar {
    pub start: f64,
    pub length: f64,
}

/// The tempo over the whole piece. Before its first point the first tempo holds, so a count-in
/// ahead of beat 0 runs at the opening tempo.
#[derive(Clone, Debug)]
pub struct TempoMap {
    points: Vec<TempoPoint>,
    /// Seconds at each point, counted from the first point.
    seconds: Vec<f64>,
}

impl Default for TempoMap {
    fn default() -> Self {
        Self::new(&[])
    }
}

impl TempoMap {
    /// From points in any order. A tempo that is not above nothing is passed over, and with no
    /// points left the tempo is 120.
    pub fn new(points: &[TempoPoint]) -> Self {
        let mut points: Vec<TempoPoint> =
            points.iter().copied().filter(|p| p.bpm > 0.0 && p.bpm.is_finite() && p.beat.is_finite()).collect();
        points.sort_by(|a, b| a.beat.total_cmp(&b.beat));
        if points.is_empty() {
            points.push(TempoPoint { beat: 0.0, bpm: 120.0 });
        }
        let mut seconds = Vec::with_capacity(points.len());
        let mut at = 0.0;
        for (i, point) in points.iter().enumerate() {
            if i > 0 {
                let before = points[i - 1];
                at += (point.beat - before.beat) * 60.0 / before.bpm;
            }
            seconds.push(at);
        }
        Self { points, seconds }
    }

    fn piece_at_beat(&self, beat: f64) -> usize {
        self.points.partition_point(|p| p.beat <= beat).saturating_sub(1)
    }

    /// The tempo at a beat.
    pub fn bpm_at(&self, beat: f64) -> f64 {
        self.points[self.piece_at_beat(beat)].bpm
    }

    /// Seconds from the first point to a beat; negative before it.
    pub fn seconds_at(&self, beat: f64) -> f64 {
        let i = self.piece_at_beat(beat);
        self.seconds[i] + (beat - self.points[i].beat) * 60.0 / self.points[i].bpm
    }

    /// The beat at so many seconds from the first point.
    pub fn beat_at(&self, seconds: f64) -> f64 {
        let i = self.seconds.partition_point(|s| *s <= seconds).saturating_sub(1);
        self.points[i].beat + (seconds - self.seconds[i]) * self.points[i].bpm / 60.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tempo_change_is_followed_both_ways() {
        let map = TempoMap::new(&[TempoPoint { beat: 0.0, bpm: 120.0 }, TempoPoint { beat: 4.0, bpm: 60.0 }]);
        assert_eq!(map.seconds_at(4.0), 2.0);
        assert_eq!(map.seconds_at(6.0), 4.0);
        assert_eq!(map.beat_at(4.0), 6.0);
        assert_eq!(map.beat_at(1.0), 2.0);
        assert_eq!(map.bpm_at(3.9), 120.0);
        assert_eq!(map.bpm_at(4.0), 60.0);
    }

    #[test]
    fn before_the_first_point_the_first_tempo_holds() {
        let map = TempoMap::new(&[TempoPoint { beat: 0.0, bpm: 120.0 }]);
        assert_eq!(map.seconds_at(-4.0), -2.0);
        assert_eq!(map.beat_at(-2.0), -4.0);
    }

    #[test]
    fn no_points_is_120() {
        assert_eq!(TempoMap::new(&[]).seconds_at(2.0), 1.0);
    }
}
