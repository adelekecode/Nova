# When a client can't connect

First find out whether the server, the network, or the client is the reason. Then look for the message below.

## 1. Try it next to the server

On the machine where Nova runs, ask it with `nova-cli`:

| How Nova runs | Command |
| --- | --- |
| As a [service](../OPERATIONS.md#as-a-service), or in a terminal | `nova-cli DOCTOR` |
| With Docker | `docker compose exec nova nova-cli DOCTOR` |
| On [Kubernetes](../../deploy/kubernetes/README.md) | `kubectl exec nova-0 -- nova-cli DOCTOR` |

With another address, add it as `--address <host:port>`. `DOCTOR` checks one step after the other:

```
$ nova-cli DOCTOR
Nova CLI doctor
address 127.0.0.1:7422
[ok] tcp connect  127.0.0.1:7422
...
```

- **It fails here too.** The [messages below](#2-find-the-message) say why. If nothing answers at all, see [when Nova
  doesn't start](not-starting.md).
- **It works here, but not from another machine.** Then it is one of these:
  - **Nova only listens for this machine.** That is the default, `127.0.0.1`. At the start, the log names every address:
    `Nova is ready` and `Nova accepts encrypted connections`. To let others in, give Nova [an encrypted
    address](../OPERATIONS.md#on-a-network-that-you-dont-control), and leave the other one as it is.
  - **A firewall is in between,** on the machine or at the cloud. It has to let the port of `tls_listen` through,
    usually 7425. A connection that gets no answer and ends after some seconds mostly means this.
  - **Docker doesn't publish the port.** `docker compose ps` shows which ones it does. `127.0.0.1:7422->7422` is only
    for this machine.
- **It works with `nova-cli`, but not with your program.** The program has another address, password, or certificate.
  Compare them one by one. In a container, `localhost` is the container itself, and not the machine.

## 2. Find the message

`nova-cli` and other clients say the same in different words. The codes in capital letters come from Nova, and are the
same everywhere.

### Nothing answers

| You see | Reason, and what to do |
| --- | --- |
| `Connection refused` | Nothing listens at this address and port. Is Nova running, and is this the port that its log names? Redis clients use 6379 unless you say otherwise, and Nova has 7422 |
| `failed to lookup address information` | The name of the server is wrong, or this machine doesn't know it |
| `timed out` | A firewall drops the connection, or the machine is off |
| `unexpected end of file`, or the connection ends at once | This port belongs to something else, such as Nova's [status address](../OPERATIONS.md#monitoring). Use that of `listen` or `tls_listen` |
| `HTTP/1.1 400 Bad Request`, or `Received HTTP/0.9 when not allowed` | One side speaks [HTTP](../HTTP.md) and the other one doesn't. HTTP has a port of its own, `http_listen` |

### Password and rights

| You see | Reason, and what to do |
| --- | --- |
| `the server needs a password`, `NOAUTH` | Give the client [the password](../COMMANDS.md#passwords). With Docker, it is `NOVA_PASSWORD` in the file `.env` |
| `WRONGPASS` | The password or the name of the user is wrong. Without a name, it is the user `default`. An empty line at the end of a file with a password doesn't matter, but a space does. Someone may have changed it: the server uses a new one after 20 seconds |
| `NOPERM` | The login worked, but the user may not do this. [Give it the right](../OPERATIONS.md#users), or use another user. `RETENTION SET` and `BACKUP START` need `admin` |
| `TOO_MANY_ATTEMPTS` | Many logins with a wrong password come from this address. Find the program that has the old one, and wait a few seconds |

### Encryption

| You see | Reason, and what to do |
| --- | --- |
| `TLS_NEEDED` | This is the encrypted port, and the client doesn't encrypt. Turn on TLS in the client: `--tls` for `nova-cli`, or `rediss://` with two `s` in the address of a Redis client |
| `the server doesn't encrypt connections to this address`, `WRONG_VERSION_NUMBER` | The client encrypts, and this is the port without encryption. Use that of `tls_listen` |
| `the certificate of the server isn't one that this client trusts`, `self-signed certificate`, `unknown ca` | You made the certificate yourself, so give the client the file `cert.pem`: `--tls-ca cert.pem` for `nova-cli`. If a well-known issuer made it, `tls_cert_file` has to be the whole chain, `fullchain.pem` |
| `the certificate of the server is for another name than …`, `IP address mismatch` | The client uses a name or an address that isn't in the certificate. Use one that is, or [make a certificate](../OPERATIONS.md#encryption) that has both |
| `certificate has expired` | [Replace the certificate](problems/certificate.md). If it hasn't expired, the clock of the client is wrong |

Never turn off the check of the certificate in the client to get past these. Then anyone in between could read the
password.

### It works, and then it stops

| You see | Reason, and what to do |
| --- | --- |
| `max number of clients reached`, `TOO_MANY_CONNECTIONS` | All `max_connections` are taken. Mostly a program opens a new connection for each request. Let it keep one, or a small number, and use them again. `nova_connections` in [`/metrics`](../METRICS.md) shows how many there are |
| `USER_CONNECTION_LIMIT` | The same, for the [limit of this user](../OPERATIONS.md#users) |
| `IDLE_TIMEOUT` | The client sent nothing for a while, and another one needed the connection. Connect again. Redis clients do that by themselves |
| A timeout while Nova works on a long query | The client gave up too early. Give it more time, such as `socket_timeout=70` in redis-py |
| `READ_ONLY`, `READONLY` | You are connected, but to a [replica](../COMMANDS.md#what-a-client-sees-on-a-replica), and the message names the primary. Write there |
| `NO_MAJORITY`, `REPLACED` | This server isn't the primary at the moment. [Automatic failover](../COMMANDS.md#automatic-failover) says what that means |

## 3. Ask the server

Nova notes what it refused. The log has a line for wrong passwords and for connections that couldn't be encrypted, with
the address that they came from and the reason. For each code, `nova_errors_total` in [`/metrics`](../METRICS.md) counts
how often it was sent:

```sh
journalctl -u nova-server --since "10 minutes ago" | grep -e "wrong password" -e "can't be encrypted"
```

If there is no line about your client at all, it never reached Nova, so look at the address and the network again.

[All codes](../COMMANDS.md#formats-and-limits) are in the reference.
