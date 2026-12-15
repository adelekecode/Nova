//! `nova-cli` with an encrypted connection.
#![cfg(feature = "tls")]

mod support;

use std::{fs, future::pending, net::SocketAddr, process::Command, sync::Arc};

use nova_engine::Engine;
use nova_server::{Access, Addresses, Certificate, Monitor, Password, ServerLimits, Users, serve};
use rcgen::generate_simple_self_signed;
use support::nova_cli;
use tempfile::tempdir;
use tokio::{net::TcpListener, runtime::Runtime};

const PASSWORD: &str = "correct-horse-battery";

fn run(command: &mut Command) -> (bool, String, String) {
    let output = command.output().unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (
        output.status.success(),
        text(output.stdout),
        text(output.stderr),
    )
}

#[test]
fn sends_commands_over_an_encrypted_connection() {
    let directory = tempdir().unwrap();
    let file = |name: &str| directory.path().join(name);
    let made = generate_simple_self_signed(["127.0.0.1".to_owned()]).unwrap();
    fs::write(file("cert.pem"), made.cert.pem()).unwrap();
    fs::write(file("key.pem"), made.key_pair.serialize_pem()).unwrap();
    let other = generate_simple_self_signed(["127.0.0.1".to_owned()]).unwrap();
    fs::write(file("other.pem"), other.cert.pem()).unwrap();

    let runtime = Runtime::new().unwrap();
    let bind = || runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let (plain, encrypted) = (bind(), bind());
    let plain_address = plain.local_addr().unwrap();
    let address = encrypted.local_addr().unwrap();
    let certificate = Certificate::read(&file("cert.pem"), &file("key.pem")).unwrap();
    let engine = Arc::new(Engine::open(file("data")).unwrap());
    runtime.spawn(async move {
        let addresses = Addresses {
            plain: Some(plain),
            encrypted: Some((encrypted, certificate)),
            ..Addresses::default()
        };
        let users = Users::new(Some(&Password::new(PASSWORD.to_owned()).unwrap()));
        let (limits, monitor) = (ServerLimits::default(), Arc::new(Monitor::default()));
        serve(
            addresses,
            engine,
            limits,
            Access::new(&users).unwrap(),
            monitor,
            pending(),
        )
        .await
        .unwrap();
    });

    let client = |address: SocketAddr, trusted: Option<&str>| {
        let mut command = nova_cli(address);
        command.env("NOVA_PASSWORD", PASSWORD);
        if let Some(trusted) = trusted {
            command.arg("--tls-ca").arg(file(trusted));
        }
        command
    };
    let (worked, output, error) =
        run(client(address, Some("cert.pem")).args(["WRITE", "cpu", "1", "2.5"]));
    assert!(worked, "{output}{error}");
    let (worked, output, error) = run(client(address, Some("cert.pem")).arg("DOCTOR"));
    assert!(worked, "{output}{error}");
    assert!(output.contains("the connection is encrypted"), "{output}");

    for (address, trusted, expected) in [
        (
            address,
            Some("other.pem"),
            "isn't one that this client trusts",
        ),
        (address, None, "TLS_NEEDED"),
        (
            plain_address,
            Some("cert.pem"),
            "doesn't encrypt connections to this address",
        ),
        (address, Some("key.pem"), "there is no certificate in it"),
        (address, Some("missing.pem"), "--tls-ca can't be used"),
    ] {
        let (worked, output, error) = run(client(address, trusted).arg("PING"));
        assert!(!worked, "{output}{error}");
        assert!(error.contains(expected), "{output}{error}");
        assert!(!error.contains("cargo run"), "{error}");
    }
    // What the system trusts is what this variable says, if there is one.
    let system = |list: &str| {
        let mut command = client(address, None);
        command.arg("--tls").env("SSL_CERT_FILE", file(list));
        command
    };
    let (worked, output, error) = run(system("cert.pem").arg("PING"));
    assert!(worked, "{output}{error}");
    // A file that is given is the only one that counts.
    let mut both = system("other.pem");
    let (worked, output, error) = run(both.arg("--tls-ca").arg(file("cert.pem")).arg("PING"));
    assert!(worked, "{output}{error}");
    for (list, expected) in [
        ("other.pem", "isn't one that this client trusts"),
        ("key.pem", "--tls can't be used, but --tls-ca can"),
        ("missing.pem", "--tls can't be used, but --tls-ca can"),
    ] {
        let (worked, output, error) = run(system(list).arg("PING"));
        assert!(!worked, "{output}{error}");
        assert!(error.contains(expected), "{output}{error}");
    }

    let (worked, output, _) = run(client(address, Some("other.pem")).arg("DOCTOR"));
    assert!(!worked);
    assert!(
        output.contains("isn't one that this client trusts"),
        "{output}"
    );
    assert!(!output.contains("cargo run"), "{output}");
}
