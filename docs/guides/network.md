# Let other machines connect

A new server only listens on its own machine, and has no password. This guide gives it a password, encrypts connections,
and gives a program a user that can only do what it needs. The order matters: **first the password and the encryption,
then the address that others can reach.**

You need `openssl`. To practice, use a new directory. [Running a server](../OPERATIONS.md#passwords) has every detail.

## 1. Make a password

```bash
(umask 077; nova-server password > nova-password)
```

This is the password of the user `default`, who may do everything. Keep it for yourself. `umask` makes the file readable
only for you.

## 2. Make a certificate

A certificate shows clients that they talk to the right server. It names the addresses that they use. For a name on the
internet, [Certbot](../OPERATIONS.md#with-certbot) gets one for free that every client knows. In a network of your own,
make one. Put your server's name and address in place of these:

```bash
openssl req -x509 -newkey rsa:2048 -nodes -days 365 -keyout key.pem -out cert.pem -subj /CN=nova -addext "subjectAltName=DNS:nova.example,IP:127.0.0.1" -addext "basicConstraints=critical,CA:FALSE"
```

`key.pem` stays on the server. Clients get a copy of `cert.pem`, which isn't secret. Write down when it ends, a year
from now: Nova shows a [problem](problems/certificate.md) 14 days before.

## 3. Give a program a user of its own

If its password is stolen, only what this user may do is at risk, and you can replace it without touching the others:

```bash
(umask 077; nova-server password --user sensors --rights write > sensors.toml)
(umask 077; sed -n '2s/^# //p' sensors.toml > sensors-password)
(umask 077; grep -v '^#' sensors.toml > nova-users.toml)
rm sensors.toml
```

Now `sensors-password` has the password for the program, and `nova-users.toml` only a hash for the server. The rights
are `read`, `write`, and `admin`, and [none includes another](../OPERATIONS.md#users). [Share a server between
teams](teams.md) shows how to limit a user to some metrics.

## 4. Write the settings

```toml
# nova.toml
data_dir = "./practice"
listen = "127.0.0.1:7422"      # not encrypted, so only for this machine
tls_listen = "0.0.0.0:7425"    # encrypted, for all others
tls_cert_file = "cert.pem"
tls_key_file = "key.pem"
password_file = "nova-password"
users_file = "nova-users.toml"
```

On a server, use full paths. As a [service](../OPERATIONS.md#as-a-service), the files go in `/etc/nova`, belonging to
`root:nova` with mode `0640`. With Docker, [these lines](../OPERATIONS.md#on-a-network-that-you-dont-control) go in
`compose.yaml` instead. Check the settings, and start:

```bash
nova-server --config nova.toml check-config
nova-server --config nova.toml
```

## 5. Connect

From this machine first, over the encrypted port:

```text
$ nova-cli --address 127.0.0.1:7425 --tls-ca cert.pem --password-file nova-password PING
PONG
$ nova-cli --address 127.0.0.1:7425 --tls-ca cert.pem --user sensors --password-file sensors-password WRITE cpu 1700000000000 42
OK
$ nova-cli --address 127.0.0.1:7425 --tls-ca cert.pem --user sensors --password-file sensors-password RANGE cpu 0 now
ERR NOPERM this needs the right `read`, which your user doesn't have
```

Then do the same from another machine, with a copy of `cert.pem` and the server's address. With a certificate that every
client knows, write `--tls` in place of `--tls-ca cert.pem`. The guides for [Python, TypeScript, Go, and
Java](../../clients/README.md) say how a program trusts `cert.pem` and logs in.

If it works here but not from there, a firewall is in between. Open port 7425 only for the machines that need it.
[When a client can't connect](not-connecting.md) explains each message.

## What is still open

- **Port 7422 isn't encrypted.** It stays on `127.0.0.1`. `listen = "off"` closes it.
- [HTTP](../HTTP.md#passwords) and the [status address](../OPERATIONS.md#monitoring) are off unless you set them. For
  other machines, encrypt them with `http_tls = true` and `status_tls = true`.
- **The files on the disk and the backups aren't encrypted.** Use an encrypted disk if someone could take it away.

## Later

New passwords, users, and certificates count [within 20 seconds](../OPERATIONS.md#changes-without-a-restart) after you
replaced their files, without a restart.
