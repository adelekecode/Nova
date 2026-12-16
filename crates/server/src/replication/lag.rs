//! How far one side of a stream is behind the other, in time.
//!
//! The leading side notes its clock with each position that it reaches. The distance is then the clock of the last note,
//! minus the clock of the newest note whose position the other side has reached, plus the time since the last note. Only
//! one clock is ever compared with itself, so a wrong clock on the other side changes nothing.

use std::collections::VecDeque;

use nova_replication::Position;

/// How many notes are kept. One comes every second, so this covers ten minutes. Further behind, the distance is at least
/// what the oldest note says.
const MAX_NOTES: usize = 600;

/// Positions that the leading side reached, with its clock in Unix milliseconds.
#[derive(Clone, Debug, Default)]
pub struct Lag {
    notes: VecDeque<(i64, Position)>,
}

impl Lag {
    /// Notes that the leading side was at a position at a time.
    pub fn note(&mut self, clock_ms: i64, position: Position) {
        match self.notes.back_mut() {
            // Nothing new, but later. The newest time counts.
            Some(last) if last.1 >= position => *last = (clock_ms.max(last.0), last.1),
            _ => self.notes.push_back((clock_ms, position)),
        }
        if self.notes.len() > MAX_NOTES {
            self.notes.pop_front();
        }
    }

    /// Returns the position of the last note.
    pub fn last_position(&self) -> Option<Position> {
        self.notes.back().map(|note| note.1)
    }

    /// Returns the clock of the newest note whose position the other side reached, and the clock of the last note.
    /// Returns `None` if it reached none that is kept.
    pub fn reached_at(&mut self, reached: Position) -> Option<(i64, i64)> {
        self.forget_passed(reached);
        let (first, last) = (self.notes.front()?, self.notes.back()?);
        (first.1 <= reached).then_some((first.0, last.0))
    }

    fn forget_passed(&mut self, reached: Position) {
        while self.notes.get(1).is_some_and(|next| next.1 <= reached) {
            self.notes.pop_front();
        }
    }

    /// Returns how many milliseconds the side that reached `reached` is behind, given the milliseconds since the last
    /// note. Notes that it has passed are forgotten, except the newest of them.
    pub fn behind_ms(&mut self, reached: Position, since_last_ms: u64) -> u64 {
        self.forget_passed(reached);
        let (Some(first), Some(last)) = (self.notes.front(), self.notes.back()) else {
            return 0;
        };
        // If even the oldest note is ahead of `reached`, the distance is at least this.
        let between = last.0.saturating_sub(first.0).max(0).cast_unsigned();
        between + since_last_ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(value: u64) -> Position {
        Position::new(value)
    }

    #[test]
    fn the_distance_is_the_time_since_the_position_was_reached() {
        let mut lag = Lag::default();
        assert_eq!(lag.behind_ms(at(0), 500), 0);
        lag.note(1_000, at(10));
        lag.note(2_000, at(20));
        lag.note(3_000, at(30));
        assert_eq!(lag.last_position(), Some(at(30)));
        // Up to date: only the time since the last note.
        assert_eq!(lag.behind_ms(at(30), 400), 400);
        lag.note(4_000, at(40));
        lag.note(5_000, at(50));
        // At 40, it is where the primary was a second before the last note.
        assert_eq!(lag.behind_ms(at(45), 200), 1_200);
        assert_eq!(lag.reached_at(at(45)), Some((4_000, 5_000)));
        assert_eq!(lag.behind_ms(at(50), 0), 0);
        assert_eq!(lag.reached_at(at(50)), Some((5_000, 5_000)));
    }

    #[test]
    fn a_side_behind_every_note_has_reached_none() {
        let mut lag = Lag::default();
        assert_eq!(lag.reached_at(at(0)), None);
        lag.note(1_000, at(10));
        assert_eq!(lag.reached_at(at(9)), None);
    }

    #[test]
    fn nothing_written_keeps_the_distance_small() {
        let mut lag = Lag::default();
        for second in 0..100 {
            lag.note(second * 1_000, at(7));
        }
        assert_eq!(lag.behind_ms(at(7), 300), 300);
        assert_eq!(lag.notes.len(), 1);
    }

    #[test]
    fn a_side_further_behind_than_all_notes_gets_at_least_their_span() {
        let mut lag = Lag::default();
        for second in 0..2_000 {
            lag.note(second * 1_000, at(second.cast_unsigned() + 1));
        }
        assert_eq!(lag.notes.len(), MAX_NOTES);
        let span = (MAX_NOTES as u64 - 1) * 1_000;
        assert_eq!(lag.behind_ms(at(0), 0), span);
    }
}
