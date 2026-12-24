use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use nova_protocol::{parse, timeseries};

use super::{
    Audit, AuditSettings, Client, Description, ENTRY_BYTES, MAX_TEXT_BYTES, Part, Text, describe,
};
use crate::{redis::Request, replication::parse_replica};

fn with_memory(memory_bytes: usize) -> Audit {
    Audit::new(&AuditSettings {
        memory_bytes,
        ..AuditSettings::default()
    })
}

fn client(user: &str) -> Client {
    Client {
        user: Some(user.into()),
        address: Some([10, 0, 0, 1].into()),
    }
}

fn commands(audit: &Audit) -> Vec<String> {
    let entries = audit.newest(usize::MAX);
    let lines = entries.iter().map(|entry| {
        let user = entry.client.user.as_deref().unwrap_or("-");
        format!("{user} {} {} {}", entry.command, entry.result, entry.count)
    });
    lines.collect()
}

/// Returns what the record has if a command is carried out.
fn described(command: &str) -> Option<String> {
    let words: Vec<_> = command.split(' ').collect();
    let request = match parse_replica(&words) {
        Some(command) => Request::Replica(command.unwrap()),
        None if command.starts_with("TS.") => {
            Request::TimeSeries(timeseries::parse(words[0], &words[1..]).unwrap())
        }
        None => Request::Nova(parse(command).unwrap()),
    };
    match describe(&request) {
        Description::Administrative { name, text } => {
            let text = text.finish();
            assert!(text.starts_with(name));
            Some(text.into())
        }
        Description::Other(name) => {
            assert!(command.starts_with(name), "{name}");
            None
        }
    }
}

#[test]
fn commands_are_written_as_they_can_be_sent_again() {
    for command in [
        "DELETE cpu 1 5",
        "DELETE cpu{host=\"a b\"} ALL",
        "DELETE MATCHING cpu{host=~\"a|b\"} -5 5",
        "RETENTION SET cpu{!env} 30d",
        "RETENTION SET cpu forever",
        "RETENTION REMOVE cpu",
        "ROLLUP SET cpu EVERY 1m OF MIN,MAX KEEP 30d AS slow",
        "ROLLUP REMOVE slow",
        "TS.CREATERULE cpu cpu_avg AGGREGATION avg 60000",
        "TS.DELETERULE cpu cpu_avg",
        "BACKUP START",
        "BACKUP START before-upgrade",
        "REPLICA PROMOTE",
        "REPLICA PROMOTE FORCE",
        "REPLICA PROMOTE ALONE",
        "REPLICA OF nova-2:7423",
    ] {
        assert_eq!(described(command).as_deref(), Some(command));
    }
    // Other programs have a password in their addresses.
    assert_eq!(
        described("REPLICA OF anna:secret@nova-2:7423").as_deref(),
        Some("REPLICA OF nova-2:7423")
    );
    for command in [
        "PING",
        "WRITE cpu 1 2",
        "RANGE cpu 1 2",
        "QUERY cpu 1 2",
        "EXPLAIN QUERY cpu 1 2",
        "RETENTION",
        "ROLLUP",
        "BACKUP STATUS",
        "TS.INFO cpu",
        "TS.GET cpu",
        "MEMORY",
        "INFO",
        "REPLICA",
    ] {
        assert_eq!(described(command), None, "{command}");
    }
}

#[test]
fn long_commands_are_cut_and_have_no_line_breaks() {
    let long = "ä".repeat(MAX_TEXT_BYTES);
    let text = Text::new(format_args!("DELETE {long}")).finish();
    let bytes = "DELETE ".len() + long.len();
    assert!(text.starts_with("DELETE ää"));
    assert!(text.ends_with(&format!("ä… ({bytes} bytes)")), "{text}");
    assert!(text.len() < MAX_TEXT_BYTES + 30);
    let exact = "a".repeat(MAX_TEXT_BYTES);
    assert_eq!(*Text::new(&exact).finish(), *exact);
    // A short character after one that didn't fit isn't added either.
    let mixed = format!("{}ä.", "a".repeat(MAX_TEXT_BYTES - 1));
    assert!(Text::new(mixed).finish().ends_with("a… (1026 bytes)"));

    let text = Text::new("a\nb\u{1b}[31m").finish();
    assert_eq!(&*text, "a\\nb\\u{1b}[31m");
}

#[test]
fn a_command_without_an_answer_is_recorded_too() {
    let audit = Arc::new(Audit::default());
    let begin = |command: &str| audit.begin(client("anna"), Text::new(command));
    let slow = begin("BACKUP START");
    begin("DELETE cpu ALL").finish(None);
    begin("DELETE mem ALL").finish(Some("DELETION_LIMIT"));
    assert_eq!(audit.newest(9).len(), 2);
    drop(slow);
    assert_eq!(
        commands(&audit),
        [
            "anna BACKUP START UNANSWERED 1",
            "anna DELETE mem ALL DELETION_LIMIT 1",
            "anna DELETE cpu ALL OK 1",
        ]
    );
    assert_eq!(audit.newest(1)[0].number, 3);
}

#[test]
fn equal_refusals_within_a_minute_are_one_entry() {
    let audit = Audit::default();
    let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    let refuse = |after: u64, user: &str, command| {
        let time = start + Duration::from_secs(after);
        audit.refuse_at(time, client(user), command, "NOPERM");
    };
    refuse(0, "anna", "DELETE");
    refuse(1, "ben", "DELETE");
    refuse(2, "anna", "DELETE");
    refuse(3, "anna", "WRITE");
    refuse(59, "anna", "DELETE");
    refuse(60, "anna", "DELETE");
    assert_eq!(
        commands(&audit),
        [
            "anna DELETE NOPERM 1",
            "anna WRITE NOPERM 1",
            "ben DELETE NOPERM 1",
            "anna DELETE NOPERM 3",
        ]
    );
    // A clock that was set back.
    audit.refuse_at(start, client("anna"), "DELETE", "NOPERM");
    assert_eq!(audit.newest(1)[0].number, 5);
}

#[test]
fn guessing_passwords_pushes_out_no_command() {
    let audit = with_memory(16 * 1024);
    audit.record(client("anna"), Text::new("DELETE cpu ALL"), "OK");
    for number in 0..10_000 {
        audit.refuse(client(&format!("user-{number}")), "LOGIN", "WRONGPASS");
    }
    let entries = commands(&audit);
    assert!(entries.len() < 100);
    assert_eq!(entries[0], "user-9999 LOGIN WRONGPASS 1");
    assert_eq!(entries.last().unwrap(), "anna DELETE cpu ALL OK 1");
}

/// What the entries of a part take, with the room that its list has.
fn memory(part: &Part) -> usize {
    let entries: usize = part.entries.iter().map(|entry| entry.bytes()).sum();
    assert_eq!(entries, part.bytes);
    // Each counts with four places, whether the list has them or not.
    let places = 4 * size_of::<Box<super::Entry>>();
    let list = part.entries.capacity() * size_of::<Box<super::Entry>>();
    entries - part.entries.len() * places + list
}

#[test]
fn memory_never_exceeds_the_limit() {
    // An empty list keeps room for a few.
    let empty = 4 * size_of::<Box<super::Entry>>();
    for max_bytes in [0, 300, 2_000, 16_000, 100_000] {
        let audit = with_memory(max_bytes);
        let mut random = 7_u32;
        for number in 0..3_000 {
            random = random.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let size = usize::try_from(random >> 16).unwrap() % (2 * MAX_TEXT_BYTES);
            // Many small ones first, so that the list is long before it is short.
            let size = if number < 1_000 { size % 8 } else { size };
            if random & 1 << 12 == 0 {
                audit.refuse(client(&number.to_string()), "DELETE", "NOPERM");
            } else {
                audit.record(client("anna"), Text::new("x".repeat(size)), "OK");
            }
            let state = audit.lock();
            let (commands, refusals) = (memory(&state.commands), memory(&state.refusals));
            assert!(refusals <= max_bytes / 4 + empty, "{refusals}");
            assert!(commands + refusals <= max_bytes + 2 * empty, "{commands}");
        }
        let has_room = max_bytes / 4 >= ENTRY_BYTES + "ben".len() + "DELETE".len();
        audit.refuse(client("ben"), "DELETE", "NOPERM");
        let newest = audit.newest(1);
        assert_eq!(
            newest
                .first()
                .is_some_and(|entry| entry.client == client("ben")),
            has_room
        );
    }
}
