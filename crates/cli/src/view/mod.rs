//! Charts, and live views of the server: `CHART`, `LIVE`, `TOP`, and `LATENCY`.

mod chart;
mod latency;
mod plot;
mod screen;
mod top;

use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use nova_types::Selector;
use tokio::time::sleep;

use self::{
    plot::{Source, frame, read_plots},
    screen::{Keys, Screen, size},
};
use crate::{
    connection::{Client, SendError, Unattended},
    output::{Format, OutputMode, without_controls},
    times::{now, parse_duration, parse_timestamp},
};

/// How long the server is left alone between two frames.
const REFRESH: Duration = Duration::from_secs(1);
/// What a view of one metric shows by default, in milliseconds.
const LIVE_MILLIS: i64 = 5 * 60 * 1000;
const LATENCY_MILLIS: i64 = 10 * 1000;
/// How wide and how high a chart is that doesn't have to fill the terminal.
const MAX_CHART_WIDTH: usize = 120;
const CHART_LINES: usize = 12;

/// A command that draws, or that measures until it is stopped.
#[derive(Clone, Debug, PartialEq)]
pub enum View {
    /// A chart of a range of time.
    Chart {
        source: Source,
        start: i64,
        end: i64,
    },
    /// A chart of the last so many milliseconds that is drawn again and again.
    Live { source: Source, millis: i64 },
    /// The server.
    Top,
    /// How long the server takes to answer.
    Latency(Duration),
}

impl View {
    /// Parses the words of a command. Returns `None` if it is another one.
    pub fn parse(words: &[&str], now: i64) -> Option<anyhow::Result<Self>> {
        let (name, arguments) = words.split_first()?;
        match name.to_ascii_uppercase().as_str() {
            "CHART" => Some(parse_chart(arguments, now)),
            "LIVE" => Some(parse_live(arguments)),
            // With anything after it, it is a question for the server.
            "TOP" if arguments.is_empty() => Some(Ok(Self::Top)),
            "LATENCY" => Some(parse_latency(arguments)),
            _ => None,
        }
    }

    /// Draws, until the view is complete or the user ends it.
    pub async fn run(self, client: &mut Client, output: OutputMode) -> anyhow::Result<()> {
        if let Self::Latency(duration) = self {
            client.log_in().await?;
            let unattended = Unattended::new(client);
            return latency::run(unattended.client, duration, output).await;
        }
        ensure!(
            matches!(output.format, Format::Table),
            "this is only drawn for people. Use QUERY or INFO for output that programs can read"
        );
        if let Self::Chart { source, start, end } = self {
            let (width, _) = size();
            let width = width.min(MAX_CHART_WIDTH);
            let plots = read_plots(client, &source, (start, end), chart::columns(width)).await?;
            let lines = plots.len().max(1) * CHART_LINES;
            for line in frame(&plots, (start, end), (width, lines), output.color) {
                println!("{line}");
            }
            return Ok(());
        }

        ensure!(
            output.terminal,
            "a live view needs a terminal. CHART and INFO work without one"
        );
        // If the password is missing, it has to be asked for before the view.
        client.log_in().await?;
        let unattended = Unattended::new(client);
        let keys = Keys::open()?;
        let screen = Screen::open()?;
        tokio::select! {
            () = keys.stopped() => Ok(()),
            result = show(self, unattended.client, &screen, output) => result,
        }
    }
}

/// Draws one frame after the other, until there is an error that doesn't go away by itself.
async fn show(
    view: View,
    client: &mut Client,
    screen: &Screen,
    output: OutputMode,
) -> anyhow::Result<()> {
    let mut history = top::History::default();
    loop {
        let start = Instant::now();
        let (width, height) = size();
        let frame = match &view {
            View::Live { source, millis } => {
                let end = now();
                let range = (end.saturating_sub(*millis), end);
                read_plots(client, source, range, chart::columns(width))
                    .await
                    .map(|plots| frame(&plots, range, (width, height - 1), output.color))
            }
            _ => history
                .read(client, chart::columns(width))
                .await
                .map(|()| history.frame((width, height - 1), output.color)),
        };
        let mut lines = match frame {
            Ok(lines) => lines,
            // The server can be started again in the meantime.
            Err(error) if error.downcast_ref().is_some_and(SendError::is_temporary) => {
                vec![format!("{error:#}"), String::new()]
            }
            // Also if it wants another password now.
            Err(error) => return Err(error),
        };
        lines.truncate(height - 1);
        lines.resize(height - 1, String::new());
        lines.push(crate::output::colorize(
            output.color,
            "90",
            &format!("{}   Q or Ctrl-C ends the view", client.address()),
        ));
        screen.draw(&lines)?;
        // A slow query isn't repeated so often that the server does little else.
        sleep(REFRESH.max(start.elapsed() * 4)).await;
    }
}

fn parse_chart(arguments: &[&str], now: i64) -> anyhow::Result<View> {
    let [selector, start, end, operation @ ..] = arguments else {
        bail!("usage: CHART <selector> <start> <end> [<operation>]");
    };
    let time = |word: &str| {
        parse_timestamp(word, now).with_context(|| {
            format!("{word} is neither milliseconds nor a time such as now or -1h")
        })
    };
    let (start, end) = (time(start)?, time(end)?);
    ensure!(start < end, "the start must be before the end");
    Ok(View::Chart {
        source: parse_source(selector, operation)?,
        start,
        end,
    })
}

fn parse_live(arguments: &[&str]) -> anyhow::Result<View> {
    let [selector, options @ ..] = arguments else {
        bail!("usage: LIVE <selector> [<period>] [<operation>]");
    };
    let period = options.first().and_then(|word| parse_duration(word));
    let (millis, operation) = match period {
        Some(millis) => (millis, &options[1..]),
        None => (LIVE_MILLIS, options),
    };
    ensure!(millis > 0, "the period must be longer than 0");
    Ok(View::Live {
        source: parse_source(selector, operation)?,
        millis,
    })
}

fn parse_source(selector: &str, operation: &[&str]) -> anyhow::Result<Source> {
    Selector::from_client(selector)?;
    Ok(Source {
        selector: selector.to_owned(),
        operation: operation.iter().map(|&word| word.to_owned()).collect(),
    })
}

fn parse_latency(arguments: &[&str]) -> anyhow::Result<View> {
    let millis = match arguments {
        [] => Some(LATENCY_MILLIS),
        [period] => parse_duration(period),
        _ => None,
    };
    let millis = millis.and_then(|millis| u64::try_from(millis).ok());
    let millis = millis.filter(|millis| *millis > 0);
    let millis = millis.context("usage: LATENCY [<period>], such as LATENCY 1m")?;
    Ok(View::Latency(Duration::from_millis(millis)))
}

/// An answer that can't be shown, which may come from anything that listens there.
fn refused(answer: &str) -> anyhow::Error {
    anyhow::anyhow!("the server answered {}", without_controls(answer))
}

#[cfg(test)]
mod tests {
    use super::{Duration, LIVE_MILLIS, Source, View};

    fn parse(command: &str) -> Option<Result<View, String>> {
        let words: Vec<_> = command.split(' ').collect();
        View::parse(&words, 100_000).map(|view| view.map_err(|error| error.to_string()))
    }

    fn source(operation: &[&str]) -> Source {
        Source {
            selector: "cpu".to_owned(),
            operation: operation.iter().map(|&word| word.to_owned()).collect(),
        }
    }

    #[test]
    fn parses_views() {
        for (command, expected) in [
            (
                "chart cpu -10s now",
                View::Chart {
                    source: source(&[]),
                    start: 90_000,
                    end: 100_000,
                },
            ),
            (
                "CHART cpu -5 7 AVG BY host",
                View::Chart {
                    source: source(&["AVG", "BY", "host"]),
                    start: -5,
                    end: 7,
                },
            ),
            (
                "LIVE cpu",
                View::Live {
                    source: source(&[]),
                    millis: LIVE_MILLIS,
                },
            ),
            (
                "LIVE cpu 1h MAX",
                View::Live {
                    source: source(&["MAX"]),
                    millis: 3_600_000,
                },
            ),
            (
                "LIVE cpu RATE",
                View::Live {
                    source: source(&["RATE"]),
                    millis: LIVE_MILLIS,
                },
            ),
            ("top", View::Top),
            ("LATENCY", View::Latency(Duration::from_secs(10))),
            ("LATENCY 2m", View::Latency(Duration::from_secs(120))),
        ] {
            assert_eq!(parse(command), Some(Ok(expected)), "{command}");
        }
        assert_eq!(parse("QUERY cpu 1 2"), None);
        assert_eq!(parse("TOP METRICS"), None);
    }

    #[test]
    fn says_what_is_wrong() {
        for (command, expected) in [
            ("CHART cpu 1", "usage: CHART"),
            ("CHART cpu 1 1", "before the end"),
            ("CHART cpu yesterday now", "yesterday is neither"),
            ("CHART cpu{ 1 2", ""),
            ("LIVE", "usage: LIVE"),
            ("LIVE cpu 0s", "longer than 0"),
            ("LATENCY 0s", "usage: LATENCY"),
            ("LATENCY 5", "usage: LATENCY"),
        ] {
            let error = parse(command).unwrap().unwrap_err();
            assert!(error.contains(expected), "{command}: {error}");
        }
    }
}
