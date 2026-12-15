//! Encrypted connections from the client to a real server.
#![cfg(feature = "tls")]

use std::{fs, io::ErrorKind, net::SocketAddr, path::PathBuf, sync::Arc};

use nova_client::{Encryption, Error, Options, Point, SeriesKey};
use nova_engine::Engine;
use nova_server::{Access, Addresses, Certificate, Monitor, Password, ServerLimits, Users, serve};
use rcgen::generate_simple_self_signed;
use tempfile::{TempDir, tempdir};
use tokio::net::TcpListener;

const PASSWORD: &str = "correct-horse-battery";

struct Server {
    plain: SocketAddr,
    encrypted: SocketAddr,
    certificate: PathBuf,
    directory: TempDir,
}

/// Starts a server whose certificate is for `localhost`, but not for `127.0.0.1`.
async fn start() -> Server {
    let directory = tempdir().unwrap();
    let made = generate_simple_self_signed(["localhost".to_owned()]).unwrap();
    let certificate = directory.path().join("cert.pem");
    let key = directory.path().join("key.pem");
    fs::write(&certificate, made.cert.pem()).unwrap();
    fs::write(&key, made.key_pair.serialize_pem()).unwrap();
    let plain = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let encrypted = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = Server {
        plain: plain.local_addr().unwrap(),
        encrypted: encrypted.local_addr().unwrap(),
        certificate,
        directory,
    };
    let read = Certificate::read(&server.certificate, &key).unwrap();
    let engine = Arc::new(Engine::open(server.directory.path().join("data")).unwrap());
    tokio::spawn(async move {
        let password = Password::new(PASSWORD.to_owned()).unwrap();
        let users = Users::new(Some(&password));
        let addresses = Addresses {
            plain: Some(plain),
            encrypted: Some((encrypted, read)),
            ..Addresses::default()
        };
        let monitor = Arc::new(Monitor::default());
        let (limits, forever) = (ServerLimits::default(), std::future::pending());
        serve(
            addresses,
            engine,
            limits,
            Access::new(&users).unwrap(),
            monitor,
            forever,
        )
        .await
        .unwrap();
    });
    server
}

#[tokio::test]
async fn writes_and_reads_through_encrypted_connections() {
    let server = start().await;
    let cpu: SeriesKey = "cpu".parse().unwrap();
    let client = Options::new(format!("localhost:{}", server.encrypted.port()))
        .password(PASSWORD)
        .encryption(Encryption::trusting(&server.certificate).unwrap())
        .connect()
        .await
        .unwrap();
    // One after the other, so that the same connection is used again.
    for time in 0..20 {
        client.write(&cpu, Point::new(time, 1.5)).await.unwrap();
    }
    // Longer than the buffers for encrypted data.
    let points = (0..50_000).map(|time| (&cpu, Point::new(time, 2.5)));
    client.write_many(points).await.unwrap();
    let read = client.range(&cpu, 0..=100_000).await.unwrap();
    assert_eq!(read.len(), 50_000);
    assert!(
        read.iter()
            .all(|point| point.value.to_bits() == 2.5_f64.to_bits())
    );
}

#[tokio::test]
async fn only_the_right_server_is_trusted() {
    let server = start().await;
    let trusted = Encryption::trusting(&server.certificate).unwrap();
    let other = server.directory.path().join("other.pem");
    let made = generate_simple_self_signed(["localhost".to_owned()]).unwrap();
    fs::write(&other, made.cert.pem()).unwrap();
    let untrusted = Encryption::trusting(&other).unwrap();
    for (address, encryption, expected) in [
        (
            format!("localhost:{}", server.encrypted.port()),
            untrusted,
            "isn't one that this client trusts",
        ),
        (
            server.encrypted.to_string(),
            trusted.clone(),
            "is for another name than 127.0.0.1",
        ),
        (
            format!("localhost:{}", server.plain.port()),
            trusted,
            "doesn't encrypt connections to this address",
        ),
    ] {
        let options = Options::new(address).password(PASSWORD);
        let error = options.encryption(encryption).connect().await.unwrap_err();
        let Error::Connect { source, .. } = error else {
            panic!("{error}")
        };
        assert!(source.to_string().contains(expected), "{source}");
        assert_eq!(source.kind(), ErrorKind::InvalidData);
    }

    // Without encryption, the server says what is missing.
    let options = Options::new(server.encrypted.to_string()).password(PASSWORD);
    let error = options.connect().await.unwrap_err();
    let source = std::error::Error::source(&error).map(ToString::to_string);
    assert!(
        source.is_some_and(|source| source.contains("TLS_NEEDED")),
        "{error:?}"
    );

    let empty = server.directory.path().join("empty.pem");
    fs::write(&empty, "nothing").unwrap();
    let error = Encryption::trusting(&empty).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
    let missing = server.directory.path().join("missing.pem");
    let error = Encryption::trusting(&missing).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::NotFound);
}
