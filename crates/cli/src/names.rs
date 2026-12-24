//! Names of metrics, labels, and values for the Tab key, which the server lists.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, PoisonError, mpsc},
    time::{Duration, Instant},
};

use nova_protocol::{NameList, parse_list};
use nova_types::{
    Selector, escape, is_plain_label_name, is_valid_label_name, label_name, quote, unquote,
};
use rustyline::completion::Pair;
use tokio::{runtime::Handle, time::timeout};

use crate::{
    connection::{Access, Client, SendError},
    syntax::{Beginning, following},
};

/// How long the Tab key waits. A later answer is there for the next time.
const PATIENCE: Duration = Duration::from_millis(300);
/// How long an answer can take before the connection is given up.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);
/// Most names that are asked for at once.
const LIMIT: usize = 50;
/// How long names are shown again without asking.
const MAX_AGE: Duration = Duration::from_secs(30);
/// Most lists that are kept.
const MAX_LISTS: usize = 16;
/// What is shown after the last name if there are more.
const MORE: &str = "...";

/// Asks the server for names while a command is typed.
///
/// It has its own connection. If it shared that of the session, giving up an answer would close it.
pub struct Names {
    runtime: Handle,
    /// `None` as long as the session isn't connected and logged in.
    access: Option<Access>,
    client: Arc<tokio::sync::Mutex<Option<Client>>>,
    known: Arc<Mutex<Known>>,
}

impl Names {
    /// Must be called from the runtime that the requests are to run on.
    pub fn new() -> Self {
        Self {
            runtime: Handle::current(),
            access: None,
            client: Arc::default(),
            known: Arc::default(),
        }
    }

    /// Starts a new command, after which names can be different. `access` is what the session is connected
    /// with, or `None` if it isn't, and nothing is asked then.
    pub fn start_command(&mut self, access: Option<Access>) {
        if access.is_none() {
            self.client = Arc::default();
        }
        self.access = access;
        // An answer that is still on its way goes to the old one, which nobody reads any more.
        self.known = Arc::default();
    }

    /// Returns where the name at the end of `beginning` starts, counted from the start of its last word, and
    /// what it can be. `after` is what follows the cursor. There is nothing if the server doesn't answer in time.
    pub fn complete(&self, beginning: &Beginning<'_>, after: &str) -> Option<(usize, Vec<Pair>)> {
        let wanted = Wanted::at(beginning)?;
        let list = self.list(&wanted.list, &wanted.prefix)?;
        let candidates = wanted.candidates(&list, after);
        (!candidates.is_empty()).then_some((wanted.start, candidates))
    }

    /// Returns names that start with `prefix`, or come after those.
    fn list(&self, list: &str, prefix: &str) -> Option<NameList> {
        if let Some(names) = lock(&self.known).find(list, prefix) {
            return Some(names);
        }
        let access = self.access.clone()?;
        if lock(&self.known).is_refused {
            return None;
        }

        let (list, prefix) = (list.to_owned(), prefix.to_owned());
        let (client, known) = (Arc::clone(&self.client), Arc::clone(&self.known));
        let (sender, answer) = mpsc::channel();
        self.runtime.spawn(async move {
            // If an earlier request still waits, there is no use in another one.
            let Ok(mut client) = client.try_lock() else {
                return;
            };
            // An earlier request may have brought the names after this one was started.
            if let Some(names) = lock(&known).find(&list, &prefix) {
                let _ = sender.send(names);
                return;
            }
            let command = command(&list, &prefix);
            let answer = timeout(ANSWER_TIMEOUT, ask(&mut client, access, &command));
            match answer.await {
                Ok(Ok(answer)) => {
                    if let Ok(names) = parse_list(&answer) {
                        lock(&known).add(list, prefix, names.clone());
                        let _ = sender.send(names);
                    }
                }
                Ok(Err(error)) => {
                    *client = None;
                    // Otherwise, every key would count as another attempt to guess the password.
                    lock(&known).is_refused = !error.is_temporary();
                }
                Err(_) => *client = None,
            }
        });
        answer.recv_timeout(PATIENCE).ok()
    }
}

async fn ask(
    client: &mut Option<Client>,
    access: Access,
    command: &str,
) -> Result<String, SendError> {
    let client = match client {
        Some(client) => client,
        // It never asks for a password, because that would get in the way of what is typed.
        None => client.insert(Client::connect(access, None).await?),
    };
    client.send(command).await
}

fn lock(known: &Mutex<Known>) -> std::sync::MutexGuard<'_, Known> {
    known.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Returns the command that lists the names from `prefix` on.
fn command(list: &str, prefix: &str) -> String {
    match just_before(prefix) {
        Some(before) => format!("{list} AFTER {} LIMIT {LIMIT}", quote(&before)),
        None => format!("{list} LIMIT {LIMIT}"),
    }
}

/// Returns a text that comes right before everything that starts with `prefix`. `prefix` itself would leave out
/// the name that is equal to it.
fn just_before(prefix: &str) -> Option<String> {
    let last = prefix.chars().next_back()?;
    let start = &prefix[..prefix.len() - last.len_utf8()];
    let before = ('\0'..last).next_back()?;
    Some(format!("{start}{before}{}", char::MAX))
}

/// Answers of the server for the present command.
#[derive(Default)]
struct Known {
    lists: VecDeque<KnownList>,
    /// Whether the server refused the password.
    is_refused: bool,
}

struct KnownList {
    list: String,
    prefix: String,
    names: NameList,
    asked: Instant,
}

impl Known {
    fn find(&self, list: &str, prefix: &str) -> Option<NameList> {
        let has_names = |known: &&KnownList| {
            known.list == list
                && known.asked.elapsed() < MAX_AGE
                && (known.prefix == prefix
                    || !known.names.has_more && prefix.starts_with(&known.prefix))
        };
        let known = self.lists.iter().find(has_names)?;
        Some(known.names.clone())
    }

    fn add(&mut self, list: String, prefix: String, names: NameList) {
        if self.lists.len() == MAX_LISTS {
            self.lists.pop_front();
        }
        self.lists.push_back(KnownList {
            list,
            prefix,
            names,
            asked: Instant::now(),
        });
    }
}

/// Which name is being typed.
#[derive(Debug, Eq, PartialEq)]
struct Wanted {
    kind: Kind,
    /// The command that lists such names.
    list: String,
    /// What was typed of it so far, without escapes.
    prefix: String,
    /// The same as it was typed.
    typed: String,
    /// Where it starts in the word.
    start: usize,
    /// Labels that have a condition already.
    used: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Metric,
    Label,
    /// A label after `!`, which has no value.
    MissingLabel,
    Value,
}

impl Wanted {
    fn at(beginning: &Beginning<'_>) -> Option<Self> {
        let (words, word) = (&beginning.words, beginning.current);
        let expected = following(words).arguments.first()?;
        let expected = expected.trim_start_matches('[');
        if !expected.starts_with("<series>") && !expected.starts_with("<selector>") {
            return None;
        }
        let Some((metric, inside)) = word.split_once('{') else {
            let can_start_metric = word.is_empty() || quote(word) == word;
            return can_start_metric.then(|| Self {
                kind: Kind::Metric,
                list: "LIST METRICS".to_owned(),
                prefix: word.to_owned(),
                typed: word.to_owned(),
                start: 0,
                used: Vec::new(),
            });
        };

        // Where the last condition starts, and its value if that is open.
        let (mut condition, mut value, mut escaped) = (0, None, false);
        for (position, byte) in inside.bytes().enumerate() {
            match (value, byte) {
                _ if escaped => escaped = false,
                (Some(_), b'\\') => escaped = true,
                (Some(_), b'"') => value = None,
                (None, b'"') => value = Some(position + 1),
                (None, b',') => condition = position + 1,
                (None, b'}') => return None,
                _ => {}
            }
        }
        let before = inside[..condition].trim_end_matches(',');
        let selector: Selector = format!("{metric}{{{before}}}").parse().ok()?;
        let used = selector.matchers.iter().map(|matcher| &matcher.name);
        let used = used.cloned().collect();
        // Series that are written don't have to exist, so the others can't say which labels are possible. The
        // braces are needed for metrics that are called like an option.
        let writes = ["WRITE", "BATCH", "IMPORT"];
        let is_written = writes
            .iter()
            .any(|name| words[0].eq_ignore_ascii_case(name));
        let conditions = if is_written { "" } else { before };
        let scope = format!("{metric}{{{conditions}}}");

        let inside_start = metric.len() + 1;
        if let Some(value) = value {
            let label = inside[condition..value - 1].trim_end();
            // `=~` and `!~` don't have this end.
            let label = label.strip_suffix('=')?;
            let label = label.strip_suffix('!').unwrap_or(label).trim();
            let typed = &inside[value..];
            // A name in quotes goes to LIST as it is.
            let is_quoted =
                label.starts_with('"') && unquote(label).is_some_and(|name| !name.is_empty());
            return (is_plain_label_name(label) || is_quoted).then_some(Self {
                kind: Kind::Value,
                list: format!("LIST VALUES {label} {scope}"),
                prefix: unquote(&format!("\"{typed}\""))?,
                typed: typed.to_owned(),
                start: inside_start + value,
                used,
            });
        }
        let condition = inside[condition..].trim_start();
        let (kind, typed) = match condition.strip_prefix('!') {
            Some(label) => (Kind::MissingLabel, label.trim_start()),
            None => (Kind::Label, condition),
        };
        // Names in quotes aren't completed while they are typed, but offered before.
        (typed.is_empty() || is_plain_label_name(typed)).then(|| Self {
            kind,
            list: format!("LIST LABELS {scope}"),
            prefix: typed.to_owned(),
            typed: typed.to_owned(),
            start: word.len() - typed.len(),
            used,
        })
    }

    fn candidates(&self, list: &NameList, after: &str) -> Vec<Pair> {
        let names = list.names.iter();
        let mut candidates: Vec<_> = names
            .filter(|name| name.starts_with(&self.prefix) && self.can_have(name))
            .map(|name| Pair {
                replacement: self.written(name, after),
                // Control characters would change the terminal.
                display: escape(name).into_owned(),
            })
            .collect();
        let has_more = list.has_more
            && list
                .names
                .last()
                .is_some_and(|last| last.starts_with(&self.prefix));
        if has_more {
            // The editor inserts what all candidates start with. Others that aren't in this part of the list
            // could go on in another way, and with this one, nothing is inserted.
            candidates.push(Pair {
                replacement: self.typed.clone(),
                display: MORE.to_owned(),
            });
        }
        candidates
    }

    /// Whether the name can be written here. Those that `TS.CREATE` gives can have any characters. Names of labels can
    /// too, and are written in quotes then.
    fn can_have(&self, name: &str) -> bool {
        match self.kind {
            Kind::Metric => quote(name) == name,
            Kind::Label | Kind::MissingLabel => {
                is_valid_label_name(name) && !self.used.iter().any(|used| used == name)
            }
            Kind::Value => true,
        }
    }

    fn written(&self, name: &str, after: &str) -> String {
        match self.kind {
            Kind::Label if after.is_empty() || after.starts_with(['}', ',']) => {
                format!("{}=\"", label_name(name))
            }
            Kind::Label | Kind::MissingLabel => label_name(name).into_owned(),
            Kind::Metric => name.to_owned(),
            Kind::Value => {
                let quote = if after.starts_with('"') { "" } else { "\"" };
                format!("{}{quote}", escape(name))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use nova_protocol::{NameList, parse};
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
        time::sleep,
    };

    use super::{ANSWER_TIMEOUT, Access, Duration, Instant, LIMIT, Names, Wanted, command};
    use crate::{
        connection::tests::{Answers, client_of, received},
        syntax::split,
    };

    /// What is asked for the cursor at the end of a line.
    fn asked(line: &str) -> Option<String> {
        let wanted = Wanted::at(&split(line))?;
        let command = command(&wanted.list, "");
        assert!(parse(&command).is_ok(), "{line}: {command}");
        Some(format!("{} | {}", wanted.list, wanted.prefix))
    }

    /// Presses Tab where the `|` is, and returns the resulting lines.
    fn press_tab(line: &str, names: &[&str], has_more: bool) -> Vec<String> {
        let (before, after) = line.split_once('|').expect("a cursor");
        let beginning = split(before);
        let wanted = Wanted::at(&beginning).expect("a name");
        let names = names.iter().map(|name| (*name).to_owned()).collect();
        let candidates = wanted.candidates(&NameList { names, has_more }, after);
        let start = before.len() - beginning.current.len() + wanted.start;
        let line = |candidate: &rustyline::completion::Pair| {
            format!("{}{}|{after}", &before[..start], candidate.replacement)
        };
        candidates.iter().map(line).collect()
    }

    #[test]
    fn asks_for_what_fits() {
        for (line, expected) in [
            ("WRITE ", "LIST METRICS | "),
            ("range cpu.", "LIST METRICS | cpu."),
            ("BATCH cpu 1 2 me", "LIST METRICS | me"),
            ("EXPLAIN QUERY c", "LIST METRICS | c"),
            ("RETENTION SET c", "LIST METRICS | c"),
            ("DELETE c", "LIST METRICS | c"),
            ("DELETE MATCHING cpu{ho", "LIST LABELS cpu{} | ho"),
            ("LIST LABELS c", "LIST METRICS | c"),
            ("LIST VALUES host c", "LIST METRICS | c"),
            ("EXPORT a.csv c", "LIST METRICS | c"),
            ("IMPORT a.csv INTO c", "LIST METRICS | c"),
            ("LIVE c", "LIST METRICS | c"),
            ("QUERY cpu{", "LIST LABELS cpu{} | "),
            ("QUERY cpu{ho", "LIST LABELS cpu{} | ho"),
            ("QUERY cpu{!ho", "LIST LABELS cpu{} | ho"),
            ("QUERY limit{", "LIST LABELS limit{} | "),
            (r#"QUERY cpu{host=""#, "LIST VALUES host cpu{} | "),
            (r#"QUERY cpu{host != "we"#, "LIST VALUES host cpu{} | we"),
            (r#"QUERY cpu{a="b", ho"#, r#"LIST LABELS cpu{a="b"} | ho"#),
            (
                r#"QUERY cpu{a=~"b,\"}",!c,host="x \" y"#,
                r#"LIST VALUES host cpu{a=~"b,\"}",!c} | x " y"#,
            ),
            // A new series can have labels that no other one has together.
            (r#"WRITE cpu{a="b",ho"#, "LIST LABELS cpu{} | ho"),
            (r#"batch cpu{a="b",c="d"#, "LIST VALUES c cpu{} | d"),
        ] {
            assert_eq!(asked(line).as_deref(), Some(expected), "{line}");
        }
    }

    #[test]
    fn asks_for_nothing_else() {
        for line in [
            "",
            "WRI",
            "PING ",
            "WRITE cpu ",
            "QUERY cpu 1 ",
            "QUERY cpu 1 2 A",
            "IMPORT ",
            "LIST ",
            "AUTH ann secr",
            "LIST METRICS ",
            "QUERY bad/name",
            "QUERY \"cpu",
            "QUERY bad/name{",
            "QUERY cpu{1",
            "QUERY cpu{host=",
            r#"QUERY cpu{host=~"a"#,
            r#"QUERY cpu{host!~"a"#,
            r#"QUERY cpu{="a"#,
            r#"QUERY cpu{host="a""#,
            r#"QUERY cpu{host="a\"#,
            r#"QUERY cpu{host="a"}"#,
            r#"QUERY cpu{nonsense=,host="a"#,
        ] {
            assert_eq!(asked(line), None, "{line}");
        }
    }

    #[test]
    fn inserts_names_as_they_have_to_be_written() {
        for (line, names, expected) in [
            (
                "RANGE c|",
                &["cpu", "cpu.usage", "mem"][..],
                &["RANGE cpu|", "RANGE cpu.usage|"][..],
            ),
            ("QUERY cpu{h|", &["host"], &[r#"QUERY cpu{host="|"#]),
            ("QUERY cpu{h|} 1", &["host"], &[r#"QUERY cpu{host="|} 1"#]),
            ("QUERY cpu{h|=", &["host"], &["QUERY cpu{host|="]),
            ("QUERY cpu{!h|", &["host"], &["QUERY cpu{!host|"]),
            // Once is enough, and names that aren't plain are in quotes.
            (
                r#"QUERY cpu{az="b",|"#,
                &["az", "sensor id", "host"],
                &[
                    r#"QUERY cpu{az="b","sensor id"="|"#,
                    r#"QUERY cpu{az="b",host="|"#,
                ],
            ),
            (
                r#"QUERY cpu{host="|"#,
                &["a b", r#"a"\"#, "\u{1b}[2J"],
                &[
                    r#"QUERY cpu{host="a b"|"#,
                    r#"QUERY cpu{host="a\"\\"|"#,
                    r#"QUERY cpu{host="\u{1b}[2J"|"#,
                ],
            ),
            (
                r#"QUERY cpu{host="w|"} 1"#,
                &["web-1"],
                &[r#"QUERY cpu{host="web-1|"} 1"#],
            ),
            ("RANGE c|", &["mem"], &[]),
        ] {
            assert_eq!(press_tab(line, names, false), expected, "{line}");
        }
    }

    /// The editor inserts what all candidates have in common.
    #[test]
    fn inserts_nothing_if_there_can_be_other_names() {
        let incomplete = press_tab("RANGE c|", &["cpu.a", "cpu.b"], true);
        assert_eq!(incomplete, ["RANGE cpu.a|", "RANGE cpu.b|", "RANGE c|"]);
        let complete = press_tab("RANGE c|", &["cpu.a", "cpu.b", "mem"], true);
        assert_eq!(complete, ["RANGE cpu.a|", "RANGE cpu.b|"]);
    }

    /// `AFTER` leaves out the name itself, which can be what was typed.
    #[test]
    fn lists_start_right_before_what_was_typed() {
        for prefix in ["c", "cpu", "-", "a ", "é", "\u{e000}"] {
            let command = command("LIST METRICS", prefix);
            let Ok(nova_protocol::Command::List(list)) = parse(&command) else {
                panic!("{command:?} is refused");
            };
            let after = list.after.unwrap();
            assert!(after.as_str() < prefix, "{command:?}");
            assert_eq!(list.limit.unwrap().get(), LIMIT);
            let mut shorter = prefix.to_owned();
            shorter.pop();
            assert!(after > shorter, "{command:?}");
        }
        assert_eq!(command("LIST METRICS", ""), "LIST METRICS LIMIT 50");
    }

    fn found(names: &Names, line: &str) -> Option<Vec<String>> {
        let (_, candidates) = names.complete(&split(line), "")?;
        Some(candidates.into_iter().map(|pair| pair.display).collect())
    }

    /// The blocking wait needs another thread for the connection, as in the program.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn asks_once_while_a_name_is_typed() {
        const CONNECTIONS: &[Answers] = &[
            &[],
            &[
                "LIST 3 END cpu cpu.usage disk\n",
                "LIST 1 END cpu.new\n",
                "ERR INVALID_METRIC no\n",
            ],
        ];
        let (client, commands) = client_of(CONNECTIONS).await;
        let mut names = Names::new();
        assert_eq!(found(&names, "RANGE c"), None, "before the login");
        names.start_command(Some(client.access().clone()));
        for _ in 0..2 {
            let expected = ["cpu", "cpu.usage"].map(str::to_owned).to_vec();
            assert_eq!(found(&names, "RANGE c"), Some(expected));
        }
        // All of them are known.
        let expected = vec!["cpu.usage".to_owned()];
        assert_eq!(found(&names, "RANGE cpu."), Some(expected));
        names.start_command(Some(client.access().clone()));
        let expected = vec!["cpu.new".to_owned()];
        assert_eq!(found(&names, "RANGE cpu."), Some(expected));
        // An error is only no name.
        assert_eq!(found(&names, "RANGE d"), None);
        names.start_command(None);
        assert_eq!(found(&names, "RANGE cpu."), None);
        let first = command("LIST METRICS", "c");
        let second = command("LIST METRICS", "cpu.");
        let third = command("LIST METRICS", "d");
        assert_eq!(received(commands), [first, second, third]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_slow_server_does_not_hold_up_typing() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            lines.next_line().await.unwrap();
            released.await.unwrap();
            writer.write_all(b"LIST 1 END cpu\n").await.unwrap();
            // Nothing more was sent in the meantime.
            lines.next_line().await.unwrap()
        });
        let mut names = Names::new();
        let login = None;
        names.start_command(Some(Access {
            address,
            user: None,
            login,
            encryption: None,
        }));
        let start = Instant::now();
        assert_eq!(found(&names, "RANGE c"), None);
        assert!(start.elapsed() < ANSWER_TIMEOUT / 2);
        // The first request still waits, so this doesn't.
        assert_eq!(found(&names, "RANGE d"), None);
        release.send(()).unwrap();
        // What arrived late is known now.
        let expected = Some(vec!["cpu".to_owned()]);
        while found(&names, "RANGE c") != expected {
            assert!(start.elapsed() < Duration::from_secs(20));
            sleep(Duration::from_millis(5)).await;
        }
        drop(names);
        assert_eq!(server.await.unwrap(), None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn a_wrong_password_is_tried_once() {
        const CONNECTIONS: &[Answers] = &[&[], &["ERR WRONGPASS no\n"], &["ERR WRONGPASS no\n"]];
        let (client, commands) = client_of(CONNECTIONS).await;
        let login = crate::login::Login::typed(None, "a-password-of-a-test").unwrap();
        let access = Access {
            login: Some(login),
            ..client.access().clone()
        };
        let mut names = Names::new();
        names.start_command(Some(access));
        for _ in 0..3 {
            assert_eq!(found(&names, "RANGE c"), None);
        }
        assert_eq!(received(commands), ["AUTH a-password-of-a-test"]);
    }
}
