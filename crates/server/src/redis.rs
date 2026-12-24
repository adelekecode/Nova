//! The commands that clients of Redis can send. Those of Nova itself are among them.

use nova_protocol::{
    Command, Hello, Login, ParseError, parse_arguments,
    resp::{Reply, Version},
    shown,
    timeseries::{self, TimeSeriesCommand},
};

use crate::{
    commands::Refusal,
    monitor::RequestKind,
    replication::{ReplicaCommand, parse_replica},
    timeseries::Prepared,
};

/// A request from a client that speaks RESP.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    /// One of Nova's own commands.
    Nova(Command),
    /// One of the time-series commands of Redis.
    TimeSeries(TimeSeriesCommand),
    /// Facts about the server.
    Info,
    /// A user and a password.
    Login(Login),
    /// `HELLO` in Nova's own protocol. That of Redis is a question about the connection.
    Hello,
    /// Something about the connection, which needs no data.
    Connection(Connection),
    /// A replica asks to follow, in one of these versions of the protocol. Only in Nova's own protocol.
    Replicate(u32, u32),
    /// Another voter of automatic failover connects, in one of these versions, from its place in the list of voters.
    Vote(u32, u32, usize),
    /// `REPLICA`: shows where replication stands, or promotes a replica.
    Replica(ReplicaCommand),
}

impl Request {
    /// Returns what this counts as in metrics.
    pub fn kind(&self) -> RequestKind {
        match self {
            Self::Nova(command) => RequestKind::from(command),
            Self::TimeSeries(command) => Prepared::kind(command),
            Self::Info => RequestKind::Info,
            Self::Login(_) => RequestKind::Auth,
            Self::Hello | Self::Connection(_) | Self::Replicate(..) | Self::Vote(..) => {
                RequestKind::Connection
            }
            Self::Replica(_) => RequestKind::Replica,
        }
    }
}

/// What a client can ask about its connection.
#[derive(Clone, Debug, PartialEq)]
pub enum Connection {
    /// Sends back what it was sent, or `PONG`.
    Ping(Option<Vec<u8>>),
    /// Sends back what it was sent.
    Echo(Vec<u8>),
    /// Chooses the version of the protocol, and asks who answers. It can log in at the same time.
    Hello(Option<Version>, Option<Login>),
    /// Something that is accepted because it makes no difference, such as the client's name.
    Accept,
    /// Asks for the name of the connection, which isn't kept.
    Name,
    /// Asks for the number of the connection.
    Id,
    /// Asks for the list of commands, or what they do, which isn't available in the form that Redis uses.
    Commands {
        /// Whether the answer is a map, in which there can be nothing about a command.
        docs: bool,
    },
    /// Returns to the first version of the protocol.
    Reset,
    /// Ends the connection.
    Quit,
}

/// Most client libraries send this command around a pipeline unless they are told not to.
const NO_TRANSACTIONS: &str = "MULTI is not supported, and the commands after it are carried out one by \
     one. Use a pipeline without a transaction, such as pipeline(transaction=False) in Python";

/// Returns whether clients can send a command before they have logged in.
pub fn is_for_guests(name: &[u8]) -> bool {
    [&b"AUTH"[..], b"HELLO", b"RESET", b"QUIT"]
        .iter()
        .any(|allowed| name.eq_ignore_ascii_case(allowed))
}

/// Parses a request. The name of a command can be in lower case.
pub fn parse_request(arguments: &[&[u8]]) -> Result<Request, Refusal> {
    // What is sent back doesn't have to be text.
    match arguments {
        [name, message] if name.eq_ignore_ascii_case(b"PING") => {
            let message = Some(message.to_vec());
            return Ok(Request::Connection(Connection::Ping(message)));
        }
        [name, message] if name.eq_ignore_ascii_case(b"ECHO") => {
            return Ok(Request::Connection(Connection::Echo(message.to_vec())));
        }
        _ => {}
    }
    let mut words = Vec::with_capacity(arguments.len());
    for argument in arguments {
        let word = std::str::from_utf8(argument)
            .map_err(|_| Refusal::new("INVALID_TEXT", "the request is not valid UTF-8"))?;
        words.push(word);
    }
    let (&name, arguments) = words
        .split_first()
        .ok_or_else(|| Refusal::new("ERR", "unknown command ''"))?;
    // Writes of time series are most requests. Their words aren't copied.
    if name
        .get(..3)
        .is_some_and(|start| start.eq_ignore_ascii_case("TS."))
    {
        return Ok(Request::TimeSeries(timeseries::parse(name, arguments)?));
    }
    if let Some(command) = parse_replica(&words) {
        return command.map(Request::Replica);
    }
    let upper = name.to_ascii_uppercase();
    let arguments: Vec<String> = arguments.iter().map(|word| (*word).to_owned()).collect();
    let arguments = arguments.as_slice();
    let connection = match (upper.as_str(), arguments) {
        ("PING", []) => Connection::Ping(None),
        ("HELLO", arguments) => {
            let (version, login) = parse_hello(arguments)?;
            Connection::Hello(version, login)
        }
        ("QUIT", []) => Connection::Quit,
        ("RESET", []) => Connection::Reset,
        ("SELECT", [database]) if database == "0" => Connection::Accept,
        ("SELECT", [_]) => return Err(Refusal::new("ERR", "there is only database 0")),
        ("AUTH", words @ ([_] | [_, _])) => {
            let login = Login::parse(words.iter().map(String::as_str))?;
            return Ok(Request::Login(login));
        }
        ("CLIENT", [action, arguments @ ..]) => parse_client(action, arguments)?,
        ("COMMAND", arguments) => {
            let action = arguments.first();
            let docs = action.is_some_and(|action| action.eq_ignore_ascii_case("DOCS"));
            Connection::Commands { docs }
        }
        // The sections that clients ask for don't exist, and all of Nova's answer is short.
        ("INFO", _) => return Ok(Request::Info),
        ("MULTI", []) => return Err(Refusal::new("ERR", NO_TRANSACTIONS)),
        // Clients that see this code show the answer to `MULTI`, which says what to do.
        ("EXEC", []) => return Err(Refusal::new("EXECABORT", NO_TRANSACTIONS)),
        ("DISCARD", []) => return Err(Refusal::new("ERR", "DISCARD without MULTI")),
        ("PING" | "ECHO" | "QUIT" | "RESET" | "SELECT" | "AUTH" | "CLIENT", _) => {
            let name = upper.to_ascii_lowercase();
            let message = format!("wrong number of arguments for '{name}' command");
            return Err(Refusal::new("ERR", message));
        }
        _ => {
            return match parse_arguments(&words) {
                Ok(command) => Ok(Request::Nova(command)),
                Err(ParseError::UnknownCommand(form)) => {
                    Err(Refusal::new("ERR", unknown_command(name, form)))
                }
                Err(error) => Err(error.into()),
            };
        }
    };
    Ok(Request::Connection(connection))
}

/// Parses `HELLO [version [AUTH user password] [SETNAME name]]`.
fn parse_hello(arguments: &[String]) -> Result<(Option<Version>, Option<Login>), Refusal> {
    let Some((version, mut options)) = arguments.split_first() else {
        return Ok((None, None));
    };
    let version = match version.as_str() {
        "2" => Version::Two,
        "3" => Version::Three,
        other if other.parse::<i64>().is_err() => {
            let message = "Protocol version is not an integer or out of range";
            return Err(Refusal::new("ERR", message));
        }
        _ => return Err(Refusal::new("NOPROTO", "unsupported protocol version")),
    };
    let mut login = None;
    while let Some((option, rest)) = options.split_first() {
        options = match (option.to_ascii_uppercase().as_str(), rest) {
            ("SETNAME", [_, rest @ ..]) => rest,
            ("AUTH", [user, password, rest @ ..]) => {
                login = Some(Login::parse([user.as_str(), password])?);
                rest
            }
            _ => return Err(Refusal::new("ERR", "syntax error in HELLO")),
        };
    }
    Ok((Some(version), login))
}

fn parse_client(action: &str, arguments: &[String]) -> Result<Connection, Refusal> {
    match (action.to_ascii_uppercase().as_str(), arguments) {
        ("SETNAME", [_]) | ("SETINFO", [_, _]) => Ok(Connection::Accept),
        ("GETNAME", []) => Ok(Connection::Name),
        ("ID", []) => Ok(Connection::Id),
        _ => Err(Refusal::new(
            "ERR",
            format!("unknown subcommand '{}' of CLIENT", shown(action)),
        )),
    }
}

/// Says that there is no such command. Clients recognize the first words, which are those of Redis.
fn unknown_command(name: &str, form: Option<&str>) -> String {
    // What follows in the same argument can be a password, as in `AUTH secret`.
    let name = shown(name.split_ascii_whitespace().next().unwrap_or_default());
    match form {
        Some(form) => format!("unknown command '{name}', expected {form}"),
        None => format!(
            "unknown command '{name}'. Nova only stores time series, and docs/REDIS.md lists its commands"
        ),
    }
}

impl Connection {
    /// Returns the answer, and changes the version if the client asked for that. `role` is what `HELLO` shows: `master`
    /// or `replica`, or nothing, as on a witness. `nova` is what it says about Nova.
    pub fn answer(
        self,
        version: &mut Version,
        id: i64,
        role: Option<&str>,
        nova: impl FnOnce() -> Hello,
    ) -> Reply {
        let text = |text: &str| Reply::Bulk(text.to_owned());
        match self {
            Self::Ping(None) => Reply::Simple("PONG".to_owned()),
            Self::Ping(Some(message)) | Self::Echo(message) => Reply::Bytes(message),
            Self::Hello(chosen, _) => {
                let nova = nova();
                *version = chosen.unwrap_or(*version);
                let number = match version {
                    Version::Two => 2,
                    Version::Three => 3,
                };
                let mut fields = vec![
                    (text("server"), text("nova")),
                    (text("version"), text(&nova.version)),
                    (text("proto"), Reply::Integer(number)),
                    (text("id"), Reply::Integer(id)),
                    (text("mode"), text("standalone")),
                ];
                fields.extend(role.map(|role| (text("role"), text(role))));
                fields.push((text("modules"), Reply::Array(Vec::new())));
                // The number after `HELLO` chooses the version of Redis's protocol, so these clients can't choose that
                // of Nova's commands.
                let protocol = Reply::Integer(nova.protocol.into());
                fields.push((text("nova_protocol"), protocol));
                fields.push((text("nova_features"), text(&nova.features.join(","))));
                Reply::Map(fields)
            }
            Self::Accept | Self::Quit => Reply::ok(),
            Self::Name => Reply::Null,
            Self::Id => Reply::Integer(id),
            Self::Commands { docs: true } => Reply::Map(Vec::new()),
            Self::Commands { docs: false } => Reply::Array(Vec::new()),
            Self::Reset => {
                *version = Version::default();
                Reply::Simple("RESET".to_owned())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use nova_protocol::{
        Command, Feature, Hello, Login,
        resp::{Reply, Version},
    };

    use super::{Connection, Request, parse_request};

    fn nova() -> Hello {
        Hello::new("0.2.0", &[Feature::Batch, Feature::Query])
    }

    fn parse(words: &[&str]) -> Result<Request, String> {
        let arguments: Vec<_> = words.iter().map(|word| word.as_bytes()).collect();
        parse_request(&arguments).map_err(|refusal| format!("{} {}", refusal.code, refusal.message))
    }

    #[test]
    fn nova_commands_are_parsed_as_in_its_own_protocol() {
        for line in [
            "write cpu 1 2.5",
            r#"BATCH cpu{host="a b"} 1 2 mem 3 4"#,
            "QUERY cpu 0 9 AVG EVERY 5",
            "RETENTION SET cpu 1d",
            "DELETE MATCHING cpu ALL",
        ] {
            let words: Vec<_> = line.split(' ').collect();
            let expected = nova_protocol::parse(line).unwrap();
            assert_eq!(parse(&words), Ok(Request::Nova(expected)), "{line}");
        }
        // Labels can be in one argument or in several, and a line break is only a space.
        let words = ["WRITE", "cpu{host=\"a b\"}", "1\n", "2"];
        assert!(matches!(
            parse(&words),
            Ok(Request::Nova(Command::Write { .. }))
        ));
    }

    #[test]
    fn an_argument_never_adds_words_to_a_command() {
        let refused = parse(&["BATCH", "cpu 1 5 mem", "1", "2"]);
        let message = "INVALID_ARGUMENT the argument `cpu 1 5 mem` has more than one word. Send each word as an \
                       argument of its own";
        assert_eq!(refused, Err(message.to_owned()));
        let unknown = parse(&["SET", "a", "b c"]);
        let message = "ERR unknown command 'SET'. Nova only stores time series, and docs/REDIS.md lists its \
                       commands";
        assert_eq!(unknown, Err(message.to_owned()));
    }

    /// A name from elsewhere, such as `MATCHING cpu`, must not turn the deletion of one series into that of many.
    #[test]
    fn an_argument_never_makes_a_deletion_larger() {
        for words in [
            &["DELETE", "MATCHING cpu", "1", "2"][..],
            &["DELETE", "MATCHING\ncpu", "ALL"],
            &["DELETE", "MATCHING", "cpu ALL"],
            &["DELETE", "cpu ALL"],
            &["DELETE", "cpu", "1 2"],
            &["DELETE cpu", "ALL"],
            &["DELETE cpu ALL"],
        ] {
            let refusal = parse(words).unwrap_err();
            assert!(
                refusal.starts_with("INVALID_ARGUMENT "),
                "{words:?}: {refusal}"
            );
        }
        // A keyword in the place of a name leaves too few words.
        for words in [
            &["DELETE", "MATCHING", "1", "2"],
            &["DELETE", "MATCHING", "ALL", ""],
        ] {
            assert!(
                parse(words).unwrap_err().starts_with("WRONG_ARITY "),
                "{words:?}"
            );
        }
    }

    #[test]
    fn what_clients_send_when_they_connect_is_accepted() {
        for (words, expected) in [
            (
                &["HELLO", "3"][..],
                Connection::Hello(Some(Version::Three), None),
            ),
            (
                &["hello", "2", "setname", "me"],
                Connection::Hello(Some(Version::Two), None),
            ),
            (&["HELLO"], Connection::Hello(None, None)),
            (&["CLIENT", "SETINFO", "LIB-NAME", "x"], Connection::Accept),
            (&["client", "setname", "x"], Connection::Accept),
            (
                &["HELLO", "3", "AUTH", "ann", "secret", "SETNAME", "me"],
                Connection::Hello(Some(Version::Three), Login::parse(["ann", "secret"]).ok()),
            ),
            (&["SELECT", "0"], Connection::Accept),
            (&["COMMAND"], Connection::Commands { docs: false }),
            (&["COMMAND", "DOCS"], Connection::Commands { docs: true }),
            (&["client", "id"], Connection::Id),
            (&["echo", "x"], Connection::Echo(b"x".to_vec())),
        ] {
            assert_eq!(parse(words), Ok(Request::Connection(expected)), "{words:?}");
        }
    }

    #[test]
    fn errors_start_with_a_code() {
        for (words, expected) in [
            (
                &["GET", "x"][..],
                "ERR unknown command 'GET'. Nova only stores time series, and docs/REDIS.md lists its commands",
            ),
            (
                &["TOP", "x"],
                "ERR unknown command 'TOP', expected TOP METRICS, TOP LABELS, or TOP VALUES <label>, with \
                 optional LIMIT <count>",
            ),
            (&["HELLO", "4"], "NOPROTO unsupported protocol version"),
            (&["SELECT", "1"], "ERR there is only database 0"),
            (
                &["WRITE", "cpu", "1", "1,5"],
                "INVALID_NUMBER the value `1,5` is not a number",
            ),
            (
                &["PING", "a", "b"],
                "ERR wrong number of arguments for 'ping' command",
            ),
            (&["DISCARD"], "ERR DISCARD without MULTI"),
            (
                &["HELLO", "x"],
                "ERR Protocol version is not an integer or out of range",
            ),
            (
                &["TS.GET"],
                "ERR wrong number of arguments for 'ts.get' command",
            ),
            (
                &["CLIENT", "LIST"],
                "ERR unknown subcommand 'LIST' of CLIENT",
            ),
        ] {
            assert_eq!(parse(words), Err(expected.to_owned()), "{words:?}");
        }
        let refusal = parse_request(&[b"\xff"]).unwrap_err();
        assert_eq!(refusal.code, "INVALID_TEXT");
    }

    /// Some programs send a whole line as one argument, and a password can be in it.
    #[test]
    fn nothing_of_a_login_is_repeated() {
        for words in [
            &["AUTH hunter2"][..],
            &["AUTH hunter2", "hunter2"],
            &["AUTH", "hunter2", "hunter2", "hunter2"],
            &["HELLO 3 AUTH default hunter2"],
            &["HELLO", "hunter2"],
            &["HELLO", "3", "AUTH", "hunter2"],
            &["HELLO", "3", "hunter2"],
            &["TS.AUTH hunter2"],
            &["AUHT", "hunter2"],
        ] {
            let error = parse(words).unwrap_err();
            assert!(!error.contains("hunter2"), "{error}");
        }
    }

    #[test]
    fn the_version_lasts_until_it_is_changed() {
        let mut version = Version::Two;
        let master = Some("master");
        let hello =
            Connection::Hello(Some(Version::Three), None).answer(&mut version, 1, master, nova);
        assert!(matches!(hello, Reply::Map(_)));
        Connection::Hello(None, None).answer(&mut version, 1, master, nova);
        assert_eq!(version, Version::Three);
        Connection::Reset.answer(&mut version, 1, master, nova);
        assert_eq!(version, Version::Two);
    }

    /// They come last, after everything that Redis has too.
    #[test]
    fn hello_says_what_nova_can_do() {
        let Reply::Map(fields) =
            Connection::Hello(None, None).answer(&mut Version::Two, 1, None, nova)
        else {
            unreachable!()
        };
        let text = |text: &str| Reply::Bulk(text.to_owned());
        assert_eq!(fields[1], (text("version"), text("0.2.0")));
        assert_eq!(fields[fields.len() - 3].0, text("modules"));
        let expected = [
            (text("nova_protocol"), Reply::Integer(1)),
            (text("nova_features"), text("batch,query")),
        ];
        assert_eq!(fields[fields.len() - 2..], expected);
    }

    /// Clients of Redis find the primary by the role. A witness shows none, as Redis's Sentinel doesn't.
    #[test]
    fn hello_shows_the_role() {
        let role_of = |role| {
            let Reply::Map(fields) =
                Connection::Hello(None, None).answer(&mut Version::Three, 1, role, nova)
            else {
                unreachable!()
            };
            let role = fields
                .iter()
                .find(|(name, _)| *name == Reply::Bulk("role".to_owned()));
            role.map(|(_, value)| value.clone())
        };
        assert_eq!(
            role_of(Some("replica")),
            Some(Reply::Bulk("replica".to_owned()))
        );
        assert_eq!(role_of(None), None);
    }
}
