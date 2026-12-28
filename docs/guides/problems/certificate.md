# The certificate expires soon, or isn't valid

```text
problem: the certificate expires in 9 days; see docs/guides/problems/certificate.md
problem: the certificate expired 2 days ago, so clients refuse it; see docs/guides/problems/certificate.md
problem: the certificate isn't valid yet, so clients refuse it. Check the clock of this machine; see docs/guides/problems/certificate.md
```

The certificate in `tls_cert_file` is for [encrypted connections](../../OPERATIONS.md#encryption). Clients refuse it
once it has expired, and before the time from which it is valid. The line also appears in the last 14 days before it
expires.

## Is data at risk?

No. Clients that refuse the certificate can't connect, so they can't write either. Points that they keep and send
later aren't lost, but others are.

## What to do

1. Get a new certificate. With Certbot, `certbot renew` does that, and the new file is again `fullchain.pem`. [Nova
   needs a copy](../../OPERATIONS.md#with-certbot) that it can read. For one that you made yourself, make it again as in
   [Encryption](../../OPERATIONS.md#encryption), and give the new `cert.pem` to the clients.
2. Nova uses the new files [within 20 seconds](../../OPERATIONS.md#changes-without-a-restart), for new connections.
   If it can't, `/status` says so [too](reload-failed.md).
3. If the certificate isn't valid yet, check the clock of the machine instead, for example with `date -u`.

## When it is over

The line is gone once the new certificate is used. The metric `nova_certificate_expiry_timestamp_seconds` shows until when the new one
is valid.
