An alert watches a metric for you. It tells you when a value is too high or too low, or when a sensor goes quiet, and once more when that is over. You can have {{limits.alerts}} alerts.

## Make an alert

Open your database, then the page **Alerts**.

1. **What to watch.** Choose a metric. Without a filter, every series is watched on its own, so one alert can cover all rooms.
2. **When to fire.** Choose **Goes above**, **Goes below**, or **Stops reporting**. The box **Right now** shows what each series would say at this moment.
3. **Who to tell.** Choose channels, or none. The alert then shows on this page only.

> [!TIP]
> A single high value is often nothing. Use the average over 5 minutes, or let the alert fire only when the condition holds for some time.

**Stops reporting** needs a series that sent something in the last day. Nova can't miss one that it doesn't know.

## When it fires

Nova checks about once a minute, while the database runs. Each series is in one of these states:

| State | Meaning |
| --- | --- |
| Quiet | The condition doesn't hold |
| Pending | It holds, but not yet for as long as you asked for |
| Firing | It holds. You were told once, and aren't told again while it lasts |

When the condition no longer holds, the alert is resolved, and you are told that too. The same happens if a series has no points left in the time that the alert looks at. Only **Stops reporting** goes on until the series sends something.

## Add a channel

Choose **Channels** on the page **Alerts**. A channel is a Discord channel, a Slack channel, or the address of your own program, which is called a webhook. All databases of your account can use it.

**Send a test** shows whether messages arrive. Try it before you rely on a channel. If a message can't be delivered for the moment, [Nova tries again for some minutes](limits#alerts), and **Recent activity** shows whether it arrived.

## What a webhook gets

Nova sends a `POST` with JSON to your address:

```json
{
  "type": "alert.fired",
  "id": "5d2f6c1e-93b7-4f0a-a1c8-27e4b06d9f53",
  "alert": {
    "id": "0b6f2a52-6d0e-4c55-9a57-3d1f0c9e8b21",
    "name": "Kitchen too hot",
    "condition": "the average of temperature{room=\"kitchen\"} over 5 minutes is above 30"
  },
  "database": {
    "id": "7c1e4d90-2f3b-4a68-8e15-b94d6a0c7f32",
    "name": "home"
  },
  "changes": [
    {
      "series": "temperature{room=\"kitchen\"}",
      "value": 31.4,
      "state": "firing"
    }
  ],
  "more": 0,
  "at": 1798459200000,
  "url": "https://console.example/app/7c1e4d90-2f3b-4a68-8e15-b94d6a0c7f32/alerts"
}
```

| Field | Meaning |
| --- | --- |
| `type` | `alert.fired` if at least one series started firing, `alert.resolved` if all of them stopped, and `test` for **Send a test** |
| `id` | The same whenever this message is sent again. If your program knows it already, it can ignore the message |
| `changes` | Every series that changed, with its newest state, `firing` or `resolved`. One message can have several |
| `value` | What the alert compared. For **Stops reporting**, the milliseconds since the last point. It is `null` if the series had no points left |
| `more` | How many changes weren't listed because the message would be too large. It is almost always `0` |
| `at` | When Nova found this, in milliseconds since 1970 |
| `url` | The page **Alerts** of this database |

Answer with a status from 200 to 299 within 10 seconds. If your program needs longer, answer first and work afterwards.

## Check that a message is from Nova

Anybody who knows the address of your program can send something there. That is why Nova signs each message with a secret that only you and Nova know. You find it under **Channels**, as the **Signing secret**. Keep it like a password.

The header `X-Nova-Signature` has the time in seconds as `t`, and the signature as `v1`. The signature is an HMAC with SHA-256 of the time, a dot, and the body, written in hexadecimal:

```python tab="Python"
import hashlib
import hmac
import re
import time


def is_from_nova(signature, body, secret):
    """`body` is the bytes of the request as they arrived."""
    found = re.fullmatch(r"t=([0-9]+),v1=([0-9a-f]{64})", signature or "")
    if not found or abs(time.time() - int(found[1])) > 300:
        return False
    signed = found[1].encode() + b"." + body
    expected = hmac.new(secret.encode(), signed, hashlib.sha256).hexdigest()
    return hmac.compare_digest(expected, found[2])
```
```javascript tab="JavaScript"
import { createHmac, timingSafeEqual } from "node:crypto";

// `body` is the text or the bytes of the request as they arrived.
export function isFromNova(signature, body, secret) {
  const found = /^t=([0-9]+),v1=([0-9a-f]{64})$/.exec(signature ?? "");
  if (!found || Math.abs(Date.now() / 1000 - found[1]) > 300) return false;
  const expected = createHmac("sha256", secret).update(`${found[1]}.`).update(body).digest();
  return timingSafeEqual(Buffer.from(found[2], "hex"), expected);
}
```

- **Check the body before you read it as JSON.** If your framework reads it and you write it again, it can look a little different, and the signature is wrong.
- **Refuse old messages.** Both examples refuse one that is more than 5 minutes old, so a message that somebody recorded is soon of no use.

To try your program, use this message. The secret is `only-for-trying-this-out`:

```text
X-Nova-Signature: t=1798459200,v1=d901d302eeb97a8227a46ae4ae2671f9be4092b082eb83a33d4475e4c8dc7903
```
```json
{"at":1798459200000,"type":"test","url":"https://console.example/app"}
```

It is old by now, so leave out the check of the time while you try it.
