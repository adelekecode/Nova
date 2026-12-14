//! The `LATENCY` command, which measures how long the server takes to answer.

use std::{
    io::{self, IsTerminal, Write},
    time::{Duration, Instant},
};

use anyhow::bail;
use tokio::time::sleep;

use super::screen::Keys;
use crate::{
    connection::Client,
    data::Answer,
    output::{Format, OutputMode, without_controls},
};

/// How long to wait between two commands.
const PAUSE: Duration = Duration::from_millis(10);
const SHOW_INTERVAL: Duration = Duration::from_millis(200);

/// Sends `PING` again and again, until the time is over or the user stops it.
pub async fn run(
    client: &mut Client,
    duration: Duration,
    output: OutputMode,
) -> anyhow::Result<()> {
    let mut samples = Samples::default();
    let result = {
        let keys = Keys::open()?;
        tokio::select! {
            () = keys.stopped() => Ok(()),
            () = sleep(duration) => Ok(()),
            result = measure(client, &mut samples, output) => result,
        }
    };
    if output.terminal && io::stderr().is_terminal() {
        eprint!("\r\x1b[K");
    }
    result?;
    samples.print(output);
    Ok(())
}

/// Measures until there is an error.
async fn measure(
    client: &mut Client,
    samples: &mut Samples,
    output: OutputMode,
) -> anyhow::Result<()> {
    let is_watched = output.terminal && io::stderr().is_terminal();
    let mut shown = Instant::now();
    loop {
        let start = Instant::now();
        let answer = client.send("PING").await?;
        samples.add(start.elapsed());
        if answer != "PONG" {
            bail!("the server answered {}", without_controls(&answer));
        }
        if is_watched && shown.elapsed() >= SHOW_INTERVAL {
            shown = Instant::now();
            eprint!("\r{}\x1b[K", samples.progress());
            io::stderr().flush()?;
        }
        sleep(PAUSE).await;
    }
}

/// Times in microseconds.
#[derive(Debug, Default)]
struct Samples {
    all: Vec<u32>,
    sum: u64,
    longest: u32,
}

impl Samples {
    fn add(&mut self, time: Duration) {
        let micros = u32::try_from(time.as_micros()).unwrap_or(u32::MAX);
        self.all.push(micros);
        self.sum += u64::from(micros);
        self.longest = self.longest.max(micros);
    }

    fn average(&self) -> u64 {
        self.sum / (self.all.len() as u64).max(1)
    }

    fn progress(&self) -> String {
        format!(
            "{} answers, average {}, longest {}",
            self.all.len(),
            millis(self.average()),
            millis(self.longest.into())
        )
    }

    /// Returns names and times. Each percentile is the time that so many answers took at most.
    fn summary(&mut self) -> Vec<(&'static str, u64)> {
        self.all.sort_unstable();
        let mut summary = vec![("average", self.average())];
        for (name, percent) in [
            ("shortest", 0),
            ("50%", 50),
            ("90%", 90),
            ("99%", 99),
            ("longest", 100),
        ] {
            let rank = (self.all.len() * percent).div_ceil(100).max(1) - 1;
            summary.push((name, self.all.get(rank).copied().unwrap_or(0).into()));
        }
        summary
    }

    fn print(&mut self, output: OutputMode) {
        let summary = self.summary();
        let count = self.all.len();
        if matches!(output.format, Format::Table | Format::Raw) {
            println!("answers   {count}");
            for (name, micros) in summary {
                println!("{name:<8}  {}", millis(micros));
            }
            return;
        }
        let names = [
            "average_us",
            "min_us",
            "p50_us",
            "p90_us",
            "p99_us",
            "max_us",
        ];
        let numbers: Vec<String> = [count as u64]
            .into_iter()
            .chain(summary.iter().map(|(_, micros)| *micros))
            .map(|number| number.to_string())
            .collect();
        let fields = ["answers"].into_iter().chain(names);
        let answer = Answer::Fields(fields.zip(numbers.iter().map(String::as_str)).collect());
        let text = if output.format == Format::Json {
            Some(answer.to_json())
        } else {
            answer.to_csv()
        };
        println!("{}", text.unwrap_or_default());
    }
}

fn millis(micros: u64) -> String {
    format!("{}.{:03} ms", micros / 1000, micros % 1000)
}

#[cfg(test)]
mod tests {
    use super::{Duration, Samples};

    #[test]
    fn summarizes_times() {
        let mut samples = Samples::default();
        for micros in (1..=200).rev() {
            samples.add(Duration::from_micros(micros));
        }
        assert_eq!(
            samples.progress(),
            "200 answers, average 0.100 ms, longest 0.200 ms"
        );
        let expected = [
            ("average", 100),
            ("shortest", 1),
            ("50%", 100),
            ("90%", 180),
            ("99%", 198),
            ("longest", 200),
        ];
        assert_eq!(samples.summary(), expected);
    }

    #[test]
    fn no_answers_are_no_problem() {
        assert!(
            Samples::default()
                .summary()
                .iter()
                .all(|(_, micros)| *micros == 0)
        );
    }
}
