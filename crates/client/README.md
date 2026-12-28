# nova-client

A Rust library for programs that use Nova. It needs [Tokio](https://tokio.rs) and is not on crates.io yet, so
add it from the repository:

```toml
[dependencies]
nova-client = { git = "https://github.com/adelekecode/Nova" }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

```rust
use nova_client::{Client, Operation, Point};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = Client::connect("127.0.0.1:7422").await?;
    let series = r#"cpu{host="web-01"}"#.parse()?;

    client.write(&series, Point::new(1_000, 0.5)).await?;
    let points = client.range(&series, 0..=2_000).await?;
    let newest = client.query(&"cpu".parse()?, 0..=2_000, Operation::Last(1)).await?;
    println!("{points:?} {newest:?}");
    Ok(())
}
```

It does these things by itself:

- It keeps connections open and shares them, up to a maximum.
- It divides many points into batches that the server accepts, and can collect points that arrive one by one.
- It has time limits for connecting, for waiting until a connection is free, and for answers.
- It connects again when the server was restarted, and repeats what is safe to repeat.
- It asks each server what it can do. If an older one lacks something, the error says so, such as "this needs a server with
  retention; this one has version 0.2.0". `Client::hello` tells before.

If the server has a password, use `Options::new(address).password(password).connect()`, and `.user(name)`
before `.connect()` if the server has several users. Do this only in a network that you trust, or encrypt the connections.

That needs the feature `tls`, a C compiler, and a server that
[accepts encrypted connections](https://github.com/adelekecode/Nova/blob/main/docs/OPERATIONS.md#encryption). Then say
which certificate to trust:

```rust,ignore
let encryption = Encryption::trusting("cert.pem")?;
let client = Options::new("nova.example:7425")
    .password(password)
    .encryption(encryption)
    .connect()
    .await?;
```

`Encryption::trusting_system()` trusts what other programs on the computer trust, such as certificates from well-known
issuers.

An error of the server is `Error::Refused`, with a `code` that stays the same in later versions, and a `message` for people.
Printed, it is both, with a colon in between. Without a password that the server needs, the code is `NOAUTH`.

If `main` returns an error, as above, Rust prints it in a form for developers, such as
`Connect { address: "127.0.0.1:7422", .. }`. For a text that is easier to read, use
[anyhow](https://docs.rs/anyhow), as the examples do.

**Know this before you write:** if the connection is lost before the server has answered, nobody knows whether a
write was stored. The client then reports an error, and doesn't write again. If every point has only one source,
as with most measurements, writing twice is harmless, and `Options::repeat_writes(true)` makes the client do it.
If another program writes a different value for the same series and time in between, the repeated write replaces
that newer value.

Nova's replication and automatic failover are still being worked on, so don't rely on them yet. A server that isn't
the primary refuses writes with `READ_ONLY` or `REPLACED`, and the client then writes again on a new connection, for up
to 10 seconds, which is about twice as long as choosing another primary takes. An address that always leads to the
primary, such as a load balancer that asks the servers' `/ready?role=primary`, then reaches the new one. A primary that
can't reach a majority of the voters answers `NO_MAJORITY`, and may have stored the write anyway. Then the client writes
again only with `repeat_writes(true)`, and `Error::is_uncertain` is true.

The documentation has [all rules about failures](src/lib.rs), every setting, and more examples:

```bash
cargo doc -p nova-client --no-deps --open
```

[`examples/temperatures.rs`](examples/temperatures.rs) is a complete program, and
[`examples/requests.rs`](examples/requests.rs) has many writers and the rates of counters.
