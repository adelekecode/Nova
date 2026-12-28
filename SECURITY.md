# Security policy

Nova is pre-alpha and does not yet publish supported release lines. Please do not use it for
production or sensitive data.

## What Nova doesn't protect against yet

- Only connections to `tls_listen`, and with `http_tls` and `status_tls`, are encrypted. Anyone between a client and another
  address can read the password and all data, so keep that on `127.0.0.1` or a network that you trust.
- The rights of users are for every metric, unless `metrics` in the [file of users](docs/OPERATIONS.md#users) limits
  them to some. They can't be limited to series with certain labels, so whoever can read or write one series of a metric
  can do so with all of them. A user that you removed can still log in for up to 20 seconds.
- Deleted values can stay in the logs that are kept for replicas and for restores, longer than the 24 hours in which
  they leave the other files. See [Deleted points](docs/OPERATIONS.md#deleted-points).
- The status address needs no password on this machine, and elsewhere only for `/metrics` and `/status`. None of it
  shows points, but both show names of rollups, which metrics they are calculated from, and names of users with limits.
- Files are not encrypted. Protect the data directory with file permissions.

[Running Nova on a network that you don't control](docs/OPERATIONS.md#on-a-network-that-you-dont-control) says how to
set up the rest. These are known and planned. Everything else is worth a report, for example a request or a damaged file that
crashes the server, uses memory without a limit, or returns wrong data.

[Where a security review can start](docs/policies/security-review.md) lists what was looked at already, and what is meant to
be as it is.

## Reporting a vulnerability

Do not open public issues for suspected vulnerabilities. Use GitHub's **Report a vulnerability**
feature to submit a private security advisory to the maintainers. Include reproduction steps,
affected versions or commits, impact, and any suggested mitigation.

We will acknowledge a complete report as soon as practical and coordinate disclosure after a fix
is available.

