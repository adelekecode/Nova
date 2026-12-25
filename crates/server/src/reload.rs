//! Using new passwords and a new certificate without a restart.

use std::{
    env::VarError,
    fmt,
    fs::{self, File},
    io::Read as _,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, ensure};
use sha2::{Digest as _, Sha256};
use tokio::{task::spawn_blocking, time::sleep};
use tracing::{error, info, warn};

use crate::{Access, Certificate, Monitor, Users, admin, read_password, users::UserChanges};

/// How often the files are read. A change is used at the second look, when it is sure to be complete.
const INTERVAL: Duration = Duration::from_secs(10);
/// More than any of the files can have.
const MAX_BYTES: u64 = 1024 * 1024 + 1;

/// The files that say who may connect, and that have the certificate of the server.
#[derive(Clone, Debug, Default)]
pub struct Files {
    /// Those that aren't in any file, so they stay the same.
    fixed: Users,
    password: Option<PathBuf>,
    users: Option<PathBuf>,
    /// The certificate and its key.
    certificate: Option<(PathBuf, PathBuf)>,
    /// What was in the files when this was made.
    first: Look,
}

/// What is in each of the files, or nothing for those that can't be read. It says nothing about the passwords, since it
/// only has hashes.
type Look = Vec<Option<[u8; 32]>>;

impl Files {
    /// Names the files. Instead of one with a password, there can be the password itself.
    ///
    /// # Errors
    ///
    /// Returns an error if both are given, or if the password can't be used.
    pub fn new(
        password: Option<PathBuf>,
        variable: Result<String, VarError>,
        users: Option<PathBuf>,
        certificate: Option<(PathBuf, PathBuf)>,
    ) -> anyhow::Result<Self> {
        let read = read_password(password.as_deref(), variable)?;
        let fixed = if password.is_none() {
            Users::new(read.as_ref())
        } else {
            Users::default()
        };
        let mut files = Self {
            fixed,
            password,
            users,
            certificate,
            first: Look::new(),
        };
        // Before anybody reads them, so that no change is missed.
        files.first = files.look();
        Ok(files)
    }

    /// Reads who may connect.
    ///
    /// # Errors
    ///
    /// Returns an error if a file can't be used.
    pub fn users(&self) -> anyhow::Result<Users> {
        let mut users = self.fixed.clone();
        if let Some(file) = &self.password {
            let password = read_password(Some(file), Err(VarError::NotPresent))?;
            users = Users::new(password.as_ref());
        }
        match &self.users {
            Some(file) => users.with_file(file),
            None => Ok(users),
        }
    }

    /// Reads the certificate, if there is one.
    ///
    /// # Errors
    ///
    /// Returns an error if it or its key can't be used.
    pub fn certificate(&self) -> anyhow::Result<Option<Certificate>> {
        let Some((certificate, key)) = &self.certificate else {
            return Ok(None);
        };
        let read = Certificate::read(certificate, key)?;
        if let Some(problem) = read.problem() {
            warn!(tls_cert_file = %certificate.display(), "{problem}");
        }
        Ok(Some(read))
    }

    /// Looks at the files every now and then, and uses what is in them if that changed. If it can't be used, everything
    /// stays as it was. This goes on until the returned future is dropped.
    pub async fn watch(
        self,
        access: Access,
        certificate: Option<Certificate>,
        monitor: Arc<Monitor>,
    ) {
        let files = Arc::new(self);
        // The latest that was tried, whether it could be used or not.
        let mut tried = files.first.clone();
        let mut previous = tried.clone();
        loop {
            sleep(INTERVAL).await;
            let Some(current) = in_background(&files, Self::look).await else {
                continue;
            };
            let is_new = current != previous;
            previous.clone_from(&current);
            if is_new || current == tried {
                continue;
            }
            let read = in_background(&files, |files| (files.read_again(), files.look())).await;
            let Some((result, after)) = read else {
                continue;
            };
            if after != current {
                continue;
            }
            tried = current;
            let result = result.and_then(|(users, read)| {
                let changes = access.change(&users)?;
                if let (Some(certificate), Some(read)) = (&certificate, read) {
                    certificate.replace(&read);
                }
                if !changes.is_empty() {
                    let command = admin::Text::new(Changed(&changes));
                    monitor
                        .audit
                        .record(admin::Client::default(), command, "OK");
                }
                Ok(())
            });
            let failure = result.err().map(|error| format!("{error:#}"));
            match &failure {
                None => info!("changed passwords or certificates are in use now"),
                Some(error) => {
                    error!(
                        %error,
                        "changed passwords or certificates can't be used, so the old ones still are"
                    );
                }
            }
            monitor.report_reload(failure);
        }
    }

    fn read_again(&self) -> anyhow::Result<(Users, Option<Certificate>)> {
        for file in self.all() {
            let metadata = fs::metadata(file);
            let metadata = metadata.with_context(|| format!("{} can't be read", file.display()))?;
            // What came through a pipe at the start doesn't come again.
            ensure!(
                metadata.is_file(),
                "{} can't be read again, because it isn't an ordinary file",
                file.display()
            );
        }
        Ok((self.users()?, self.certificate()?))
    }

    fn all(&self) -> impl Iterator<Item = &Path> {
        let certificate = self.certificate.iter().flat_map(|(one, two)| [one, two]);
        let files = self.password.iter().chain(&self.users).chain(certificate);
        files.map(PathBuf::as_path)
    }

    fn look(&self) -> Look {
        let hash = |file: &Path| {
            // Reading a pipe would take what is in it.
            if !fs::metadata(file).ok()?.is_file() {
                return None;
            }
            let mut contents = Vec::new();
            let file = File::open(file).ok()?;
            file.take(MAX_BYTES).read_to_end(&mut contents).ok()?;
            Some(Sha256::digest(contents).into())
        };
        self.all().map(hash).collect()
    }
}

/// Names the users that a change of the files changed.
struct Changed<'a>(&'a UserChanges);

impl fmt::Display for Changed<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let UserChanges {
            added,
            changed,
            removed,
        } = self.0;
        formatter.write_str("USERS")?;
        for (what, names) in [("added", added), ("changed", changed), ("removed", removed)] {
            if !names.is_empty() {
                write!(formatter, " {what}={}", names.join(","))?;
            }
        }
        Ok(())
    }
}

/// Does something with files, which can take a while.
async fn in_background<T: Send + 'static>(
    files: &Arc<Files>,
    work: impl FnOnce(&Files) -> T + Send + 'static,
) -> Option<T> {
    let files = Arc::clone(files);
    spawn_blocking(move || work(&files)).await.ok()
}

#[cfg(test)]
mod tests {
    use nova_protocol::Login;
    use tempfile::tempdir;
    use tokio::time::Instant;

    use super::*;
    use crate::{
        Password, describe_user,
        logins::{LoginError, Origin},
        users::{Right, Rights},
    };

    /// What can be tried with a password.
    struct Tester {
        access: Access,
        monitor: Arc<Monitor>,
    }

    impl Tester {
        async fn log_in(&self, user: &str, password: &str) -> Result<Rights, LoginError> {
            let logins = self.access.0.as_ref().unwrap();
            let origin = Origin::new("192.0.2.1".parse().unwrap());
            let login = Login::parse([user, password]).unwrap();
            logins.check(origin, &login).await.map(|entry| entry.rights)
        }

        fn has_problem(&self) -> bool {
            self.monitor.reload_failure().is_some()
        }
    }

    fn start(files: Files) -> Tester {
        let access = Access::new(&files.users().unwrap()).unwrap();
        let monitor = Arc::new(Monitor::default());
        tokio::spawn(files.watch(access.clone(), None, Arc::clone(&monitor)));
        Tester { access, monitor }
    }

    const OLD: &str = "the-old-password-1";
    const NEW: &str = "the-new-password-2";

    #[tokio::test(start_paused = true)]
    async fn uses_changed_files_after_the_second_look() {
        let directory = tempdir().unwrap();
        let (password, users) = (
            directory.path().join("password"),
            directory.path().join("users.toml"),
        );
        let entry = |name: &str| {
            describe_user(
                name,
                &[Right::Read],
                &Password::new(OLD.to_owned()).unwrap(),
            )
            .unwrap()
        };
        fs::write(&password, OLD).unwrap();
        fs::write(&users, entry("reader")).unwrap();
        let files = Files::new(
            Some(password.clone()),
            Err(VarError::NotPresent),
            Some(users.clone()),
            None,
        );
        let server = start(files.unwrap());
        assert_eq!(server.log_in("default", OLD).await, Ok(Rights::ALL));

        // This one is remembered as wrong, and still counts once it is right.
        assert_eq!(server.log_in("default", NEW).await, Err(LoginError::Wrong));
        fs::write(&password, NEW).unwrap();
        let changed = Instant::now();
        while server.log_in("default", NEW).await.is_err() {
            assert!(changed.elapsed() < INTERVAL * 3);
            sleep(Duration::from_secs(1)).await;
        }
        assert!(changed.elapsed() >= INTERVAL);
        assert_eq!(server.log_in("default", OLD).await, Err(LoginError::Wrong));
        assert!(server.log_in("reader", OLD).await.is_ok());

        // Nothing of this can be used, so everything stays.
        for mistake in ["", "[users.reader]\nrights = []", "not TOML"] {
            fs::write(&users, mistake).unwrap();
            fs::write(&password, OLD).unwrap();
            sleep(INTERVAL * 3).await;
            assert!(server.has_problem(), "{mistake}");
            assert_eq!(server.log_in("default", NEW).await, Ok(Rights::ALL));
            assert!(server.log_in("reader", OLD).await.is_ok());
        }
        fs::remove_file(&users).unwrap();
        sleep(INTERVAL * 3).await;
        assert!(server.has_problem());
        assert!(server.log_in("reader", OLD).await.is_ok());

        fs::write(&users, entry("other")).unwrap();
        sleep(INTERVAL * 3).await;
        assert!(!server.has_problem());
        assert_eq!(server.log_in("default", OLD).await, Ok(Rights::ALL));
        assert!(server.log_in("other", OLD).await.is_ok());
        assert_eq!(server.log_in("reader", OLD).await, Err(LoginError::Wrong));

        // The record names who changed, and nothing else about them.
        let entries = server.monitor.audit.newest(usize::MAX);
        let commands: Vec<_> = entries.iter().map(|entry| &*entry.command).collect();
        assert_eq!(
            commands,
            [
                "USERS added=other changed=default removed=reader",
                "USERS changed=default",
            ]
        );
    }

    /// Reading it would take the password out of it, and the server would wait for another one.
    #[cfg(unix)]
    #[test]
    fn does_not_read_a_pipe_twice() {
        let directory = tempdir().unwrap();
        let pipe = directory.path().join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        assert!(made.unwrap().success());
        let writer = std::thread::spawn({
            let pipe = pipe.clone();
            move || fs::write(pipe, OLD).unwrap()
        });
        let files = Files {
            password: Some(pipe),
            ..Files::default()
        };
        assert_eq!(files.look(), [None]);
        assert!(!files.users().unwrap().is_empty());
        writer.join().unwrap();
        let error = format!("{:#}", files.read_again().unwrap_err());
        assert!(error.contains("isn't an ordinary file"), "{error}");
    }
}
