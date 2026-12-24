//! What a server answers when all its connections are taken.
//!
//! It doesn't know yet which protocol the client speaks, and neither waits for a request nor keeps memory to find out.
//! So all clients get the same line, in the words of Redis: libraries for Redis know this sentence, and take any other
//! for the answer to a command. Nova's own clients turn it into the code that the rest of Nova uses.

/// What the server sends before it closes a connection that it has no place for.
pub const NO_PLACE: &str = "-ERR max number of clients reached\r\n";

/// The same in Nova's text protocol.
const TOO_MANY_CONNECTIONS: &str = "ERR TOO_MANY_CONNECTIONS maximum connection limit reached";

/// Turns [`NO_PLACE`] into an answer with a code. `line` is the first one of a connection, without its end, since the
/// server says this before anything else. Every other line stays as it is.
pub fn read_first_line(line: &mut String) {
    if line == NO_PLACE.trim_ascii_end() {
        TOO_MANY_CONNECTIONS.clone_into(line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sentence is that of Redis, byte for byte. redis-py finds out by it that a server is full.
    #[test]
    fn a_full_server_says_what_redis_says() {
        assert_eq!(
            NO_PLACE.as_bytes(),
            b"-ERR max number of clients reached\r\n"
        );
        let mut line = "-ERR max number of clients reached".to_owned();
        read_first_line(&mut line);
        assert_eq!(
            line,
            "ERR TOO_MANY_CONNECTIONS maximum connection limit reached"
        );
    }

    #[test]
    fn other_first_lines_stay_as_they_are() {
        for other in [
            "",
            "PONG",
            "ERR max number of clients reached",
            "-ERR max number of clients",
            "-ERR max number of clients reached.",
            " -ERR max number of clients reached",
            "-ERR MAX number of clients reached",
            "ERR NOAUTH Authentication required",
        ] {
            let mut line = other.to_owned();
            read_first_line(&mut line);
            assert_eq!(line, other);
        }
    }
}
