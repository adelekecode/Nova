//! Notes for a person about answers that look right, but probably aren't what they meant.
//!
//! Programs never get one: `main` only asks for notes if a person types the commands and sees the answers.

use nova_protocol::{Command, Feature, WriteCommand, parse, parse_list};
use nova_types::{MetricName, SeriesKey};

use crate::{
    connection::{Client, Unattended},
    times::{format_time, now},
};

/// 1980-01-01. Most times before it are a mistake, and above all seconds that were taken for milliseconds.
const FIRST_LIKELY_TIME: i64 = 315_532_800_000;
/// The years 2000 to 2100 in seconds.
const LIKELY_SECONDS: std::ops::RangeInclusive<i64> = 946_684_800..=4_102_444_800;
/// Newer points are taken for visible without asking the server.
const CERTAINLY_VISIBLE: i64 = 60 * 1000;

/// Returns what a person should know about an answer that isn't an error.
///
/// This asks the server once more at most, and only after points were written that are older than a minute, or
/// if nothing was found. `command` has no relative times anymore.
pub async fn find_note(client: &mut Client, command: &str, answer: &str) -> Option<String> {
    match parse(command).ok()? {
        Command::Write {
            series, timestamp, ..
        } => note_about_point(client, &series, timestamp).await,
        Command::Batch { writes } => {
            let oldest = writes.into_iter().min_by_key(|write| write.timestamp);
            let WriteCommand {
                series, timestamp, ..
            } = oldest?;
            note_about_point(client, &series, timestamp).await
        }
        Command::Range { series, .. } if answer.trim_end() == "POINTS 0" => {
            note_about_metric(client, &series.metric).await
        }
        Command::Query(query) if answer.trim_end() == "SERIES 0" => {
            note_about_metric(client, &query.selector.metric).await
        }
        _ => None,
    }
}

async fn note_about_point(
    client: &mut Client,
    series: &SeriesKey,
    timestamp: i64,
) -> Option<String> {
    if let Some(note) = note_about_time(timestamp) {
        return Some(note);
    }
    if now().saturating_sub(timestamp) < CERTAINLY_VISIBLE {
        return None;
    }
    // Which limit applies can also depend on what was given with `TS.CREATE`, which only the server knows.
    let command = format!("RANGE {series} {timestamp} {timestamp}");
    let answer = ask(client, &command).await?;
    (answer.trim_end() == "POINTS 0").then(|| {
        format!(
            "the point of {} is older than its retention allows, so no query returns it. RETENTION shows the \
             limits",
            format_time(timestamp)
        )
    })
}

fn note_about_time(timestamp: i64) -> Option<String> {
    if timestamp >= FIRST_LIKELY_TIME {
        return None;
    }
    let time = format_time(timestamp);
    let note = format!("times are in milliseconds, so {timestamp} is {time}");
    if !LIKELY_SECONDS.contains(&timestamp) {
        return Some(note);
    }
    let millis = timestamp * 1000;
    let meant = format_time(millis);
    Some(format!("{note}. For {meant}, write {millis}"))
}

async fn note_about_metric(client: &mut Client, metric: &MetricName) -> Option<String> {
    let answer = ask(client, &format!("LIST SERIES {metric} LIMIT 1")).await?;
    let is_missing = parse_list(&answer).ok()?.names.is_empty();
    is_missing.then(|| format!("there is no metric `{metric}`. LIST METRICS shows all"))
}

/// Without an answer there is just no note. What the person asked for has worked.
async fn ask(client: &mut Client, command: &str) -> Option<String> {
    Unattended::new(client).client.send(command).await.ok()
}

/// Returns what a person should know when a server of a replicated database refused a command because of its role.
pub fn note_about_refusal(answer: &str) -> Option<&'static str> {
    let code = answer.strip_prefix("ERR ")?.split(' ').next()?;
    Some(match code {
        "READ_ONLY" => {
            "writes go to the primary. The answer names it, or REPLICA shows it. Connect to it with \
             nova-cli --address <its address>"
        }
        "NO_MAJORITY" => {
            "the change may have been carried out. Once a primary accepts writes, writing a point again with its time \
             is safe. Before sending any other change again, look whether it was carried out"
        }
        "WITNESS" => {
            "a witness only votes for automatic failover. Connect to the primary or a replica for data"
        }
        "REPLACED" => {
            "another server is the primary now, so write there. REPLICA OF <its address> makes this server follow it"
        }
        _ => return None,
    })
}

/// Returns what a person should know if the server doesn't know a command that this program knows, because it is older or
/// was built without a part of Nova. This asks the server what it can do.
pub async fn note_about_missing_feature(
    client: &mut Client,
    command: &str,
    answer: &str,
) -> Option<String> {
    const VERSION: &str = env!("CARGO_PKG_VERSION");
    if !answer.starts_with("ERR UNKNOWN_COMMAND ") {
        return None;
    }
    let mut words = command.split_ascii_whitespace();
    let is_about_role = words
        .next()
        .is_some_and(|word| word.eq_ignore_ascii_case("REPLICA"));
    let feature = if is_about_role {
        Feature::Replication
    } else {
        parse(command).ok()?.feature()?
    };
    match Unattended::new(client).client.hello().await.ok()? {
        Some(hello) if hello.has(feature) => None,
        Some(hello) => Some(format!(
            "this needs a server with {feature}; this one has version {}, and nova-cli has {VERSION}",
            hello.version
        )),
        None => Some(format!(
            "this needs a server with {feature}; this one is older than nova-cli, which has version {VERSION}"
        )),
    }
}

/// Returns what a person should know if the server refused a command from a command line because the shell removed
/// its quotes, as in `nova-cli WRITE cpu{host="a"} now 1`.
pub fn note_about_quotes(words: &[String], answer: &str) -> Option<&'static str> {
    let code = answer.strip_prefix("ERR ")?.split(' ').next()?;
    // Shells can also divide what is between braces at its commas.
    let is_about_words = matches!(
        code,
        "INVALID_LABELS" | "INVALID_MATCHER" | "INVALID_METRIC" | "INVALID_NUMBER" | "WRONG_ARITY"
    );
    let lacks_quotes = |word: &String| word.contains('=') && !word.contains('"');
    (is_about_words && words.iter().any(lacks_quotes)).then_some(
        "the shell removes double quotes. Put single quotes around a series with labels, such as \
         'cpu{host=\"web-01\"}'",
    )
}

#[cfg(test)]
mod tests {
    use super::{find_note, note_about_missing_feature, note_about_quotes, note_about_refusal};
    use crate::{
        connection::tests::{Answers, client_of, received},
        times::now,
    };

    /// Returns the note, and what the server was asked for it.
    async fn note(
        command: &str,
        answer: &str,
        connections: &'static [Answers],
    ) -> (Option<String>, Vec<String>) {
        let (mut client, commands) = client_of(connections).await;
        let note = find_note(&mut client, command, answer).await;
        (note, received(commands))
    }

    #[tokio::test]
    async fn what_an_older_server_lacks_is_named() {
        const UNKNOWN: &str = "ERR UNKNOWN_COMMAND unknown command\n";
        const OLDER: &str =
            "HELLO server=nova version=0.0.1 protocol=1 protocols=1-1 features=batch,query\n";
        const VERSION: &str = env!("CARGO_PKG_VERSION");
        let older = |feature: &str| {
            Some(format!(
                "this needs a server with {feature}; this one has version 0.0.1, and nova-cli has {VERSION}"
            ))
        };
        let oldest = format!(
            "this needs a server with rollups; this one is older than nova-cli, which has version {VERSION}"
        );
        for (command, answers, expected) in [
            ("ROLLUP", &[OLDER][..], older("rollups")),
            ("replica", &[OLDER], older("replication")),
            ("ROLLUP", &[UNKNOWN], Some(oldest)),
            // The server says that it can do this, so there is something else wrong.
            ("QUERY cpu 0 9", &[OLDER], None),
        ] {
            let answers: Answers = answers;
            let connections: &[Answers] = Box::leak(Box::new([answers]));
            let (mut client, commands) = client_of(connections).await;
            let note = note_about_missing_feature(&mut client, command, UNKNOWN).await;
            assert_eq!(note, expected, "{command}");
            assert_eq!(received(commands), ["HELLO"]);
        }
        // Other mistakes cost no question.
        for (command, answer) in [("NOPE", UNKNOWN), ("PING", UNKNOWN), ("ROLLUP", "ERR IO x")] {
            let (mut client, commands) = client_of(&[&[]]).await;
            let note = note_about_missing_feature(&mut client, command, answer).await;
            assert_eq!(note, None);
            assert_eq!(received(commands), [""; 0]);
        }
    }

    #[tokio::test]
    async fn times_long_ago_are_explained_without_asking() {
        for (command, expected) in [
            (
                "WRITE cpu 1700000000 1",
                "times are in milliseconds, so 1700000000 is 1970-01-20 16:13:20 UTC. For 2023-11-14 22:13:20 UTC, \
                 write 1700000000000",
            ),
            (
                "BATCH cpu 1700000000000 1 cpu 5 1",
                "times are in milliseconds, so 5 is 1970-01-01 00:00:00.005 UTC",
            ),
            (
                "WRITE cpu -1 1",
                "times are in milliseconds, so -1 is 1969-12-31 23:59:59.999 UTC",
            ),
        ] {
            let (note, asked) = note(command, "OK", &[&[]]).await;
            assert_eq!(note.as_deref(), Some(expected));
            assert_eq!(asked, [""; 0], "{command}");
        }
    }

    #[tokio::test]
    async fn points_that_have_expired_are_explained() {
        let command = r#"WRITE cpu{a="1"} 1700000000000 1"#;
        let asked = vec![r#"RANGE cpu{a="1"} 1700000000000 1700000000000"#.to_owned()];
        let expected = "the point of 2023-11-14 22:13:20 UTC is older than its retention allows, so no query returns \
                        it. RETENTION shows the limits";
        let hidden = note(command, "OK", &[&["POINTS 0 \n"]]).await;
        assert_eq!(hidden, (Some(expected.to_owned()), asked.clone()));
        let visible = note(command, "OK", &[&["POINTS 1 1700000000000 1\n"]]).await;
        assert_eq!(visible, (None, asked));
        // Nothing is said if the server doesn't answer or wants a password.
        assert_eq!(note(command, "OK", &[&[""], &[""]]).await.0, None);
        let locked = note(command, "OK", &[&["ERR NOAUTH x\n"]]).await;
        assert_eq!(locked.0, None);
    }

    #[tokio::test]
    async fn new_points_are_not_asked_for() {
        let command = format!("WRITE cpu {} 1", now());
        assert_eq!(note(&command, "OK", &[&[]]).await, (None, Vec::new()));
    }

    #[tokio::test]
    async fn a_metric_that_does_not_exist_is_named() {
        for (command, answer) in [
            ("QUERY cpuu 0 9", "SERIES 0"),
            ("QUERY cpuu{a=\"1\"} 0 9 AVG", "SERIES 0"),
            ("RANGE cpuu 0 9", "POINTS 0 "),
        ] {
            let asked = vec!["LIST SERIES cpuu LIMIT 1".to_owned()];
            let expected = "there is no metric `cpuu`. LIST METRICS shows all".to_owned();
            let missing = note(command, answer, &[&["LIST 0 END\n"]]).await;
            assert_eq!(missing, (Some(expected), asked.clone()), "{command}");
            let empty = note(command, answer, &[&["LIST 1 MORE cpuu{b=\"2\"}\n"]]).await;
            assert_eq!(empty, (None, asked), "{command}");
        }
    }

    #[tokio::test]
    async fn an_answer_with_points_costs_nothing() {
        for (command, answer) in [
            ("QUERY cpu 0 9", "SERIES 1 cpu 1 1 1"),
            ("RANGE cpu 0 9", "POINTS 1 1 1"),
            ("EXPLAIN QUERY cpu 0 9", "EXPLAIN series_considered=0"),
            ("LIST METRICS", "LIST 0 END"),
            ("PING", "PONG"),
        ] {
            assert_eq!(note(command, answer, &[&[]]).await, (None, Vec::new()));
        }
    }

    #[test]
    fn refusals_of_replication_are_explained() {
        for answer in [
            "ERR READ_ONLY this server is a replica; write to 10.0.0.5:7422",
            "ERR READ_ONLY this server is handing over, and accepts no writes",
            "ERR NO_MAJORITY this server can't confirm with a majority of the voters ...",
            "ERR WITNESS this server is a witness: it only votes for automatic failover, and has no data",
            "ERR REPLACED another server took over: the replica 10.0.0.6:7422. This one accepts no writes",
        ] {
            assert!(note_about_refusal(answer).is_some(), "{answer}");
        }
        for answer in [
            "OK",
            "ERR NOPERM this needs the right `write`",
            "ERR READ_ONLYX x",
            "POINTS 0",
        ] {
            assert_eq!(note_about_refusal(answer), None, "{answer}");
        }
    }

    #[test]
    fn quotes_that_the_shell_removed_are_explained() {
        let note = |words: &str, answer| {
            let words: Vec<_> = words.split(' ').map(str::to_owned).collect();
            note_about_quotes(&words, answer).is_some()
        };
        let labels = "ERR INVALID_LABELS labels must be ...";
        assert!(note("WRITE cpu{host=a} now 1", labels));
        // This is what bash and zsh make of two labels.
        let arity = "ERR WRONG_ARITY wrong number of arguments";
        assert!(note("WRITE cpuhost=a cpurack=1 now 1", arity));
        assert!(!note("WRITE cpu{host=\"a\"} now", arity));
        assert!(!note("WRITE cpu 1", arity));
        assert!(!note("WRITE cpu{host=a} now 1", "OK"));
        assert!(!note("WRITE cpu{host=a} now 1", "ERR MEMORY_LIMIT full"));
    }
}
