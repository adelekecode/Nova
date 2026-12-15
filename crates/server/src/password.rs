//! The password of a server, and when it has to have one.

use std::{env::VarError, fmt, fmt::Write as _, net::SocketAddr, path::Path};

use anyhow::{Context, bail, ensure};

/// The environment variable that can hold the password itself.
pub const PASSWORD_VARIABLE: &str = "NOVA_PASSWORD";
const MIN_BYTES: usize = 16;
const MAX_BYTES: usize = 128;
/// The longest password with a line break of any kind after it.
const MAX_FILE_BYTES: u64 = MAX_BYTES as u64 + 2;

/// The password that clients need. It is never shown.
#[derive(Clone)]
pub struct Password(String);

impl fmt::Debug for Password {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Password([hidden])")
    }
}

impl Password {
    /// Accepts a password that is hard enough to guess and that can be sent in every protocol.
    ///
    /// # Errors
    ///
    /// Returns an error that says what is wrong with it, without repeating it.
    pub fn new(password: String) -> anyhow::Result<Self> {
        let length = password.len();
        ensure!(
            (MIN_BYTES..=MAX_BYTES).contains(&length),
            "a password needs {MIN_BYTES} to {MAX_BYTES} bytes, but this one has {length}"
        );
        ensure!(
            !password.contains(|letter: char| letter.is_whitespace() || letter.is_control()),
            "a password can't contain spaces, line breaks, or control characters"
        );
        Ok(Self(password))
    }

    /// Makes a password from 256 random bits.
    ///
    /// # Errors
    ///
    /// Returns an error if the system has no random numbers.
    pub fn generate() -> anyhow::Result<Self> {
        let bytes = random_bytes()?;
        let password = bytes.iter().fold(String::new(), |mut text, byte| {
            write!(text, "{byte:02x}").expect("writing to a string never fails");
            text
        });
        Self::new(password)
    }

    /// Returns the password itself. Take care where it goes.
    #[must_use]
    pub fn reveal(&self) -> &str {
        &self.0
    }
}

/// Returns bytes that nobody can predict.
pub fn random_bytes() -> anyhow::Result<[u8; 32]> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).context("the system has no random numbers")?;
    Ok(bytes)
}

/// Reads the password from a file, or takes it from [`PASSWORD_VARIABLE`]. Returns `None` if there is neither.
///
/// # Errors
///
/// Returns an error if both are given, or if what is given can't be used. A server must not start without a
/// password then.
pub fn read_password(
    file: Option<&Path>,
    variable: Result<String, VarError>,
) -> anyhow::Result<Option<Password>> {
    let variable = match variable {
        Ok(password) => Some(password),
        Err(VarError::NotPresent) => None,
        Err(VarError::NotUnicode(_)) => bail!("{PASSWORD_VARIABLE} is not valid UTF-8"),
    };
    match (file, variable) {
        (None, None) => Ok(None),
        (Some(_), Some(_)) => bail!(
            "there are two passwords. Give either a file with the password or {PASSWORD_VARIABLE}, but not \
             both"
        ),
        (None, Some(password)) => Password::new(password)
            .context(format!("{PASSWORD_VARIABLE} is invalid"))
            .map(Some),
        (Some(path), None) => read_file(path)
            .with_context(|| format!("failed to read {}", name_of(path)))
            .map(Some),
    }
}

/// Names a password file without showing a password that was given in place of its path.
///
/// This only shows what exists on the disk. It is enough to find a mistake in a path, and a password isn't
/// there.
fn name_of(path: &Path) -> String {
    let exists = |path: &&Path| path.symlink_metadata().is_ok();
    if exists(&path) {
        return format!("the password file {}", path.display());
    }
    // The last one of a relative path is empty.
    let parents = path.ancestors().filter(|part| !part.as_os_str().is_empty());
    let found = match parents.into_iter().find(exists) {
        Some(part) => format!("of its path, only {} can be found", part.display()),
        None => "its path can't be found in the current directory".to_owned(),
    };
    format!(
        "the password file: {found}. The rest isn't shown, because it could be the password itself, which belongs \
         in {PASSWORD_VARIABLE}"
    )
}

fn read_file(path: &Path) -> anyhow::Result<Password> {
    // Not more than necessary, in case it is a device or the wrong file.
    let mut contents = Vec::new();
    let file = std::fs::File::open(path)?;
    std::io::Read::read_to_end(
        &mut std::io::Read::take(file, MAX_FILE_BYTES + 1),
        &mut contents,
    )?;
    ensure!(
        contents.len() as u64 <= MAX_FILE_BYTES,
        "it has more than the {MAX_BYTES} bytes that a password can have"
    );
    // The bytes aren't part of the message, unlike in that of the standard library.
    let Ok(mut password) = String::from_utf8(contents) else {
        bail!("it is not valid UTF-8");
    };
    if password.ends_with('\n') {
        password.pop();
        if password.ends_with('\r') {
            password.pop();
        }
    }
    Password::new(password)
}

/// Fails if other machines could connect to an address without a password, unless that is allowed.
///
/// # Errors
///
/// Returns an error that says what can be done.
pub fn check_exposure(
    addresses: &[SocketAddr],
    has_password: bool,
    allow_without_password: bool,
) -> anyhow::Result<()> {
    if has_password || allow_without_password {
        return Ok(());
    }
    let Some(address) = addresses.iter().find(|address| is_reachable(address)) else {
        return Ok(());
    };
    bail!(
        "Nova would accept connections from other machines at {address}, but has no password.
Do one of these:
  - Set a password with NOVA_PASSWORD_FILE or {PASSWORD_VARIABLE}. `nova-server password` makes one.
    Several users can have their own with NOVA_USERS_FILE.
  - Listen on 127.0.0.1 only.
  - Set NOVA_ALLOW_WITHOUT_PASSWORD=true if everyone who can connect may read and change all data."
    )
}

/// Returns whether other machines may be able to reach an address.
#[must_use]
pub fn is_reachable(address: &SocketAddr) -> bool {
    !address.ip().to_canonical().is_loopback()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    const GOOD: &str = "correct-horse-battery";

    fn read(file: Option<&Path>, variable: Option<&str>) -> Result<Option<String>, String> {
        let variable = variable.map(str::to_owned).ok_or(VarError::NotPresent);
        read_password(file, variable)
            .map(|password| password.map(|password| password.reveal().to_owned()))
            .map_err(|error| format!("{error:#}"))
    }

    #[test]
    fn reads_a_password_from_one_place() {
        let directory = tempdir().unwrap();
        let file = directory.path().join("password");
        assert_eq!(read(None, None), Ok(None));
        assert_eq!(read(None, Some(GOOD)), Ok(Some(GOOD.to_owned())));
        let longest = "x".repeat(MAX_BYTES);
        for password in [GOOD, &longest] {
            for end in ["", "\n", "\r\n"] {
                fs::write(&file, format!("{password}{end}")).unwrap();
                assert_eq!(read(Some(&file), None), Ok(Some(password.to_owned())));
            }
        }
        let error = read(Some(&file), Some(GOOD)).unwrap_err();
        assert!(error.contains("two passwords"), "{error}");
    }

    #[test]
    fn refuses_what_is_no_password_without_showing_it() {
        let directory = tempdir().unwrap();
        let file = directory.path().join("password");
        assert!(read(Some(&file), None).is_err(), "there is no file");
        let long = "x".repeat(MAX_BYTES + 1);
        let huge = "x".repeat(10_000);
        for wrong in [
            "",
            "\n",
            "hunter2",
            "hunter2-hunter2 hunter2",
            "hunter2-hunter2\n\n",
            "hunter2-hunter2-\u{1b}[2J",
            &long,
            &huge,
        ] {
            fs::write(&file, wrong).unwrap();
            for error in [
                read(Some(&file), None).unwrap_err(),
                read(None, Some(wrong)).unwrap_err(),
            ] {
                assert!(!error.contains("hunter2"), "{error}");
                assert!(!error.contains("xx"), "{error}");
            }
        }
        fs::write(&file, b"hunter2-hunter2-\xff").unwrap();
        let error = read(Some(&file), None).unwrap_err();
        assert!(error.contains("UTF-8") && !error.contains("hunter2"));
    }

    /// The password can be where its file belongs. The message still has to help with a wrong path.
    #[test]
    fn a_wrong_path_is_only_shown_as_far_as_it_exists() {
        let directory = tempdir().unwrap();
        let known = directory.path().display().to_string();
        for secret in [
            GOOD,
            "/horse/battery+staple==",
            "horse/battery+staple==",
            "horse/",
        ] {
            let error = read(Some(Path::new(secret)), None).unwrap_err();
            assert!(!error.contains("horse"), "{error}");
            assert!(error.contains("belongs in NOVA_PASSWORD"), "{error}");
        }
        let error = read(Some(&directory.path().join("horse/battery")), None).unwrap_err();
        assert!(
            error.contains(&format!("of its path, only {known} can be found")),
            "{error}"
        );
        assert!(!error.contains("horse"), "{error}");

        // These exist, but can't be used.
        let file = directory.path().join("password");
        fs::write(&file, "short").unwrap();
        for existing in [&*file, directory.path()] {
            let error = read(Some(existing), None).unwrap_err();
            assert!(
                error.contains(&format!("the password file {}:", existing.display())),
                "{error}"
            );
        }
    }

    #[test]
    fn makes_passwords_that_differ() {
        let passwords = [(); 2].map(|()| Password::generate().unwrap());
        assert_eq!(passwords[0].reveal().len(), 64);
        assert_ne!(passwords[0].reveal(), passwords[1].reveal());
        assert!(!format!("{passwords:?}").contains(passwords[0].reveal()));
    }

    #[test]
    fn only_loopback_addresses_need_no_password() {
        let check = |addresses: &[&str], has_password, allowed| {
            let addresses: Vec<_> = addresses.iter().map(|it| it.parse().unwrap()).collect();
            check_exposure(&addresses, has_password, allowed).is_ok()
        };
        for local in [
            "127.0.0.1:1",
            "127.9.9.9:1",
            "[::1]:1",
            "[::ffff:127.0.0.1]:1",
        ] {
            assert!(check(&[local], false, false), "{local}");
        }
        for reachable in [
            "0.0.0.0:1",
            "[::]:1",
            "192.168.0.1:1",
            "[::ffff:10.0.0.1]:1",
            "[fe80::1]:1",
        ] {
            assert!(!check(&[reachable], false, false), "{reachable}");
            // A name can stand for several addresses.
            assert!(!check(&["127.0.0.1:1", reachable], false, false));
            assert!(check(&[reachable], true, false));
            assert!(check(&[reachable], false, true));
        }
    }
}
