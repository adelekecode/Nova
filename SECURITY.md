# Security policy

Nova is pre-alpha and does not yet publish supported release lines. Please do not use it for
production or sensitive data.

## What Nova doesn't protect against yet

- Only connections to `tls_listen`, and over HTTP with `http_tls`, are encrypted. Anyone between a client and another
  address can read the password and all data, so keep that on `127.0.0.1` or a network that you trust.
- A new certificate needs a restart.
- The rights of users are for the whole database. Whoever can read or write one series can do so with all. Users, rights,
  and passwords only change with a restart, so a user that you removed can still log in until then.
- The status address has no password. It shows no points and no names of series.
- Files are not encrypted. Protect the data directory with file permissions.

[Running Nova on a network that you don't control](docs/OPERATIONS.md#on-a-network-that-you-dont-control) says how to
set up the rest. These are known and planned. Everything else is worth a report, for example a request or a damaged file that
crashes the server, uses memory without a limit, or returns wrong data.

## Reporting a vulnerability

Do not open public issues for suspected vulnerabilities. Use GitHub's **Report a vulnerability**
feature to submit a private security advisory to the maintainers. Include reproduction steps,
affected versions or commits, impact, and any suggested mitigation.

We will acknowledge a complete report as soon as practical and coordinate disclosure after a fix
is available.

