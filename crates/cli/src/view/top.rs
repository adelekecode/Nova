//! The `TOP` command, which shows what the server reports about itself.

use std::{collections::VecDeque, time::Instant};

use super::{chart, refused};
use crate::{
    connection::Client,
    data::Answer,
    output::{colorize, without_controls},
};

/// What was measured so far, as far as there is room for it.
#[derive(Debug, Default)]
pub struct History {
    /// The latest names and values.
    fields: Vec<(String, String)>,
    /// When the latest were read, and how many points there were.
    last: Option<(Instant, f64)>,
    /// How many points were added in each second, from the oldest to the latest.
    rates: VecDeque<f64>,
    memory: VecDeque<f64>,
}

impl History {
    /// Asks the server, and forgets what is older than so many answers.
    pub async fn read(&mut self, client: &mut Client, room: usize) -> anyhow::Result<()> {
        let answer = client.send("INFO").await?;
        self.add(&answer, Instant::now(), room)
    }

    fn add(&mut self, answer: &str, time: Instant, room: usize) -> anyhow::Result<()> {
        let shown = without_controls(answer);
        let Answer::Fields(fields) = Answer::parse(&shown) else {
            return Err(refused(answer));
        };
        self.fields = fields
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect();

        if let Some(points) = self.number("points") {
            if let Some((before, last)) = self.last {
                let seconds = time.duration_since(before).as_secs_f64().max(0.001);
                // The number falls when points are replaced or expire.
                self.rates.push_back(((points - last) / seconds).max(0.0));
            }
            self.last = Some((time, points));
        }
        if let Some(memory) = self.number("memory_bytes") {
            self.memory.push_back(memory / (1024.0 * 1024.0));
        }
        for values in [&mut self.rates, &mut self.memory] {
            values.drain(..values.len().saturating_sub(room));
        }
        Ok(())
    }

    fn number(&self, name: &str) -> Option<f64> {
        let (_, value) = self.fields.iter().find(|(field, _)| field == name)?;
        value.parse().ok()
    }

    /// Draws the numbers, and below them how they changed.
    pub fn frame(&self, (width, height): (usize, usize), color: bool) -> Vec<String> {
        let name_width = self.fields.iter().map(|(name, _)| name.len()).max();
        let name_width = name_width.unwrap_or(0) + 2;
        let mut lines: Vec<String> = self
            .fields
            .iter()
            .map(|(name, value)| format!("{name:<name_width$}{value}"))
            .collect();

        // Each chart has an empty line and a title.
        let room = height.saturating_sub(lines.len()) / 2;
        if room < 5 {
            return lines;
        }
        for (title, values) in [
            ("New points per second", &self.rates),
            ("Memory in MiB", &self.memory),
        ] {
            let last = values
                .back()
                .map_or(String::new(), |last| format!("  {last:.1}"));
            lines.push(String::new());
            lines.push(format!("{}{last}", colorize(color, "36", title)));
            // The latest value is always at the right.
            let columns = chart::columns(width);
            let empty = columns.saturating_sub(values.len());
            let columns: Vec<_> = (0..empty)
                .map(|_| None)
                .chain(values.iter().map(|value| Some((*value, *value))))
                .collect();
            lines.extend(chart::draw(&columns, room - 2));
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::History;

    #[test]
    fn shows_how_many_points_are_new() {
        let start = Instant::now();
        let mut history = History::default();
        for (second, points) in [(0, 100), (2, 300), (3, 250), (4, 1250)] {
            let info = format!("INFO version=1 memory_bytes=1048576 points={points}");
            let time = start + Duration::from_secs(second);
            history.add(&info, time, 3).unwrap();
        }
        assert_eq!(history.rates, [100.0, 0.0, 1000.0]);
        assert_eq!(history.memory, [1.0; 3]);

        let frame = history.frame((60, 23), false);
        assert_eq!(frame[2], "points        1250");
        assert!(
            frame
                .iter()
                .any(|line| line == "New points per second  1000.0")
        );
        assert!(frame.len() <= 23, "{}", frame.len());
        // There is no room for charts.
        assert_eq!(history.frame((60, 9), false).len(), 3);
        assert!(history.add("PONG", start, 3).is_err());
    }
}
