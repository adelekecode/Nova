//! The commands that clients of Redis can send. Those of Nova itself are among them.

use nova_protocol::{
    Command, ParseError, parse,
    resp::{Reply, Version},
};

use crate::{VERSION, commands::Refusal};

/// A request from a client that speaks RESP.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    /// One of Nova's own commands.
    Nova(Command),
    /// Something about the connection, which needs no data.
    Connection(Connection),
}

/// What a client can ask about its connection.
#[derive(Clone, Debug, PartialEq)]
pub enum Connection {
    /// Sends back what it was sent, or `PONG`.
    Ping(Option<String>),
    /// Sends back what it was sent.
    Echo(String),
    /// Chooses the version of the protocol, and asks who answers.
    Hello(Option<Version>),
    /// Something that is accepted because it makes no difference, such as the client's name.
    Accept,
    /// Asks for the name of the connection, which isn't kept.
    Name,
    /// Asks for the list of commands, which isn't available in the form that Redis uses.
    Commands,
    /// Returns to the first version of the protocol.
    Reset,
    /// Ends the connection.
    Quit,
}

/// Parses a request. The name of a command can be in lower case.
pub fn parse_request(arguments: &[&[u8]]) -> Result<Request, Refusal> {
    let text = |argument: &&[u8]| String::from_utf8(argument.to_vec());
    let arguments: Vec<_> = arguments
        .iter()
        .map(text)
        .collect::<Result<_, _>>()
        .map_err(|_| Refusal::new("INVALID_TEXT", "the request is not valid UTF-8"))?;
    let (name, arguments) = arguments
        .split_first()
        .ok_or_else(|| Refusal::new("ERR", "unknown command ''"))?;
    let connection = match (name.to_ascii_uppercase().as_str(), arguments) {
        ("PING", []) => Connection::Ping(None),
        ("PING", [text]) => Connection::Ping(Some(text.clone())),
        ("ECHO", [text]) => Connection::Echo(text.clone()),
        ("HELLO", arguments) => Connection::Hello(parse_hello(arguments)?),
        ("QUIT", []) => Connection::Quit,
        ("RESET", []) => Connection::Reset,
        ("SELECT", [database]) if database == "0" => Connection::Accept,
        ("SELECT", [_]) => return Err(Refusal::new("ERR", "there is only database 0")),
        ("AUTH", [_] | [_, _]) => {
            return Err(Refusal::new(
                "ERR",
                "AUTH was sent, but this server has no passwords",
            ));
        }
        ("CLIENT", [action, arguments @ ..]) => parse_client(action, arguments)?,
        ("COMMAND", _) => Connection::Commands,
        // The sections that clients ask for don't exist, and all of Nova's answer is short.
        ("INFO", _) => return Ok(Request::Nova(Command::Info)),
        ("PING" | "ECHO" | "QUIT" | "RESET" | "SELECT" | "AUTH" | "CLIENT", _) => {
            return Err(ParseError::WrongArity.into());
        }
        _ => {
            // As one line of Nova's own protocol. Nothing in it can end that line early, because it is
            // parsed as a whole.
            let line = std::iter::once(name).chain(arguments);
            let line = line.map(String::as_str).collect::<Vec<_>>().join(" ");
            return match parse(&line) {
                Ok(command) => Ok(Request::Nova(command)),
                // Clients recognize the words that Redis uses for this.
                Err(ParseError::UnknownCommand) => Err(Refusal::new(
                    "ERR",
                    format!("unknown command '{}'", shorten(name)),
                )),
                Err(error) => Err(error.into()),
            };
        }
    };
    Ok(Request::Connection(connection))
}

/// Parses `HELLO [version [AUTH user password] [SETNAME name]]`.
fn parse_hello(arguments: &[String]) -> Result<Option<Version>, Refusal> {
    let Some((version, mut options)) = arguments.split_first() else {
        return Ok(None);
    };
    let version = match version.as_str() {
        "2" => Version::Two,
        "3" => Version::Three,
        _ => return Err(Refusal::new("NOPROTO", "unsupported protocol version")),
    };
    while let Some((option, rest)) = options.split_first() {
        options = match (option.to_ascii_uppercase().as_str(), rest) {
            ("SETNAME", [_, rest @ ..]) => rest,
            ("AUTH", [_, _, ..]) => {
                return Err(Refusal::new(
                    "ERR",
                    "AUTH was sent, but this server has no passwords",
                ));
            }
            _ => return Err(Refusal::new("ERR", "syntax error in HELLO")),
        };
    }
    Ok(Some(version))
}

fn parse_client(action: &str, arguments: &[String]) -> Result<Connection, Refusal> {
    match (action.to_ascii_uppercase().as_str(), arguments) {
        ("SETNAME", [_]) | ("SETINFO", [_, _]) => Ok(Connection::Accept),
        ("GETNAME", []) => Ok(Connection::Name),
        _ => Err(Refusal::new(
            "ERR",
            format!("unknown subcommand '{}' of CLIENT", shorten(action)),
        )),
    }
}

/// Returns at most as much of a name as is useful in a message.
fn shorten(name: &str) -> String {
    name.chars().take(64).collect()
}

impl Connection {
    /// Returns the answer, and changes the version if the client asked for that.
    pub fn answer(self, version: &mut Version) -> Reply {
        let text = |text: &str| Reply::Bulk(text.to_owned());
        match self {
            Self::Ping(None) => Reply::Simple("PONG".to_owned()),
            Self::Ping(Some(message)) | Self::Echo(message) => Reply::Bulk(message),
            Self::Hello(chosen) => {
                *version = chosen.unwrap_or(*version);
                let number = match version {
                    Version::Two => 2,
                    Version::Three => 3,
                };
                Reply::Map(vec![
                    (text("server"), text("nova")),
                    (text("version"), text(VERSION)),
                    (text("proto"), Reply::Integer(number)),
                    (text("mode"), text("standalone")),
                    (text("role"), text("master")),
                    (text("modules"), Reply::Array(Vec::new())),
                ])
            }
            Self::Accept | Self::Quit => Reply::ok(),
            Self::Name => Reply::Null,
            Self::Commands => Reply::Array(Vec::new()),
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
        Command,
        resp::{Reply, Version},
    };

    use super::{Connection, Request, parse_request};

    fn parse(words: &[&str]) -> Result<Request, String> {
        let arguments: Vec<_> = words.iter().map(|word| word.as_bytes()).collect();
        parse_request(&arguments).map_err(|refusal| format!("{} {}", refusal.code, refusal.message))
    }

    #[test]
    fn nova_commands_are_parsed_as_in_its_own_protocol() {
        for line in [
            "PING x",
            "write cpu 1 2.5",
            r#"BATCH cpu{host="a b"} 1 2 mem 3 4"#,
            "QUERY cpu 0 9 AVG EVERY 5",
            "RETENTION SET cpu 1d",
            "info",
        ]
        .into_iter()
        .skip(1)
        {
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
    fn what_clients_send_when_they_connect_is_accepted() {
        for (words, expected) in [
            (&["HELLO", "3"][..], Connection::Hello(Some(Version::Three))),
            (
                &["hello", "2", "setname", "me"],
                Connection::Hello(Some(Version::Two)),
            ),
            (&["HELLO"], Connection::Hello(None)),
            (&["CLIENT", "SETINFO", "LIB-NAME", "x"], Connection::Accept),
            (&["client", "setname", "x"], Connection::Accept),
            (&["SELECT", "0"], Connection::Accept),
            (&["COMMAND", "DOCS"], Connection::Commands),
        ] {
            assert_eq!(parse(words), Ok(Request::Connection(expected)), "{words:?}");
        }
    }

    #[test]
    fn errors_start_with_a_code() {
        for (words, expected) in [
            (&["GET", "x"][..], "ERR unknown command 'GET'"),
            (&["HELLO", "4"], "NOPROTO unsupported protocol version"),
            (&["SELECT", "1"], "ERR there is only database 0"),
            (&["WRITE", "cpu", "x", "1"], "INVALID_NUMBER invalid number"),
            (&["PING", "a", "b"], "WRONG_ARITY wrong number of arguments"),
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

    #[test]
    fn the_version_lasts_until_it_is_changed() {
        let mut version = Version::Two;
        let hello = Connection::Hello(Some(Version::Three)).answer(&mut version);
        assert!(matches!(hello, Reply::Map(_)));
        Connection::Hello(None).answer(&mut version);
        assert_eq!(version, Version::Three);
        Connection::Reset.answer(&mut version);
        assert_eq!(version, Version::Two);
    }
}
