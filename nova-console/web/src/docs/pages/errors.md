If something goes wrong, the status of the answer is 400 or higher, and its text says what happened.

## What an error looks like

```json name="Status 400"
{
  "error": {
    "code": "TIME_TOO_OLD",
    "message": "The time 1797238800 is more than 30 days ago, so the point would expire at once. Times are in milliseconds, not seconds."
  }
}
```

The `code` stays the same, so a program can decide by it. The `message` is for people, and its words can change.

## Try again, or not

| Status | What happened | Try again? |
| --- | --- | --- |
| No answer | The network failed, or the console restarts | **Yes.** Wait a little first |
| 400 | The request has a mistake | No. Read the message |
| 401, 403 | The key is wrong, or isn't allowed to do this | No. Check the key |
| 413 | The request is too large | No. Send it in parts |
| 415 | The header `Content-Type: application/json` is missing | No. Add it |
| 422 | It needs more than a [limit](limits) allows | No. Ask for less, or use fewer series |
| 429 | Too many requests at once | **Yes.** Wait as long as the message says |
| 500 | Something is broken on our side | **Yes.** Wait a little first |
| 503 | The database is starting, busy, or stopped | **Yes.** If it stays like this, look in the console |
| 507 | The database is full | No. Space comes back when old points expire |

Asking again is always safe. So is writing again, if every point has a [`time`](write#times).

## Codes

| Code | Status | Meaning |
| --- | --- | --- |
| `INVALID_KEY` | 401 | The key is missing, has a mistake, or was deleted |
| `NOT_ALLOWED` | 403 | The key can only read, or only write |
| `INVALID_REQUEST` | 400 | The request isn't valid JSON, or a field is missing, unknown, or not what it should be |
| `INVALID_REQUEST` | 413 | The request has more than {{limits.request_bytes}} of text |
| `INVALID_REQUEST` | 415 | The header `Content-Type: application/json` is missing |
| `INVALID_METRIC` | 400 | The name of a metric is empty, or has other characters than letters, digits, and `_` `-` `.` `:` |
| `INVALID_LABELS` | 400 | A label has a name or value that [isn't possible](write#what-a-point-has), there are too many labels, or the [names are too long](naming#how-long-names-can-be) |
| `TIME_TOO_OLD` | 400 | The point would expire at once. Is its time in seconds? |
| `TIME_IN_FUTURE` | 400 | The time is more than a day ahead |
| `INVALID_RANGE` | 400 | `from` is after `to` |
| `INVALID_REGEX` | 400 | A [pattern in a filter](filters#patterns) has a mistake |
| `TOO_MANY_POINTS` | 413 | The request has more than {{limits.points_per_request}} points |
| `SERIES_LIMIT` | 422 | The database has as many series as it can, or a question is about too many |
| `SERIES_MEMORY_LIMIT` | 422 | Series and their names fill the memory, so no new one can begin. Points for the others are still stored. [Use fewer series, or shorter names](naming#how-long-names-can-be) |
| `SCAN_LIMIT`, `RESULT_LIMIT` | 422 | A question needs to read too many points, or its answer would have too many or be [too long](limits#questions) |
| `DEADLINE_EXCEEDED` | 422 | A question took too long |
| `TOO_MANY_REQUESTS` | 429 | More [requests per second](limits#requests) than allowed |
| `INTERNAL` | 500 | Something is broken on our side, and our log says what. Send the same again a little later |
| `DATABASE_UNAVAILABLE` | 503 | The database isn't running or didn't answer. The text says which. If it isn't running, the request did nothing: send it again later |
| `MEMORY_LIMIT` | 422 | A question needs too much memory. Ask about a shorter time or fewer series, or for one value `every` hour instead of every minute |
| `MEMORY_SHORT` | 503 | Our server has little memory left at the moment, so no new series can begin. A request with new series is refused as a whole, so send it again later. Points for the others are still stored |
| `MEMORY_LIMIT` | 503 | There is no room in the memory at the moment, for points or for an answer. Send the same again a little later |
| `BUSY` | 503 | Too many large answers are on their way at the moment. Send the same again a little later, or ask for fewer points |
| `DISK_FULL` | 503 | The disk of our server is almost full. This goes away without you |
| `IO` | 503 | The database couldn't use its files on our server. Send the same again a little later |
| `DATABASE_FULL` | 507 | All [disk space](limits#space) is used |

A [command](run-commands) can also have the codes of Nova itself, such as `UNKNOWN_COMMAND`. [All commands](commands#formats-and-limits) lists them. New codes can be added, so treat one that you don't know by its status.

An address that doesn't exist has the status 404. One with another method than `POST` has the status 405, and no text.

## A request that tries again

This sends points, and tries up to five times if it makes sense:

```python tab="Python"
import os
import time

import requests


def write(points):
    for attempt in range(5):
        if attempt:
            time.sleep(2 ** attempt)
        try:
            answer = requests.post(
                "{{url}}/v1/write",
                headers={"Authorization": f"Bearer {os.environ['NOVA_KEY']}"},
                json={"points": points},
                timeout=10,
            )
        except requests.RequestException as error:
            problem = error
            continue
        if answer.ok:
            return
        problem = answer.text
        if answer.status_code not in (429, 500, 502, 503, 504):
            break
    raise RuntimeError(f"not stored: {problem}")


write([{"metric": "visitors", "value": 12, "time": int(time.time() * 1000)}])
```
```javascript tab="JavaScript"
async function write(points) {
  let problem;
  for (let attempt = 0; attempt < 5; attempt++) {
    if (attempt) await new Promise((resolve) => setTimeout(resolve, 1000 * 2 ** attempt));
    let answer;
    try {
      answer = await fetch("{{url}}/v1/write", {
        method: "POST",
        headers: {
          Authorization: `Bearer ${process.env.NOVA_KEY}`,
          "Content-Type": "application/json",
        },
        body: JSON.stringify({ points }),
        signal: AbortSignal.timeout(10_000),
      });
    } catch (error) {
      problem = error.message;
      continue;
    }
    if (answer.ok) return;
    problem = await answer.text();
    if (![429, 500, 502, 503, 504].includes(answer.status)) break;
  }
  throw new Error(`not stored: ${problem}`);
}

await write([{ metric: "visitors", value: 12, time: Date.now() }]);
```
```bash tab="curl"
# --retry tries again after 429, 500, 502, 503, and 504, and waits longer each time.
curl {{url}}/v1/write \
  --retry 5 --retry-connrefused --max-time 10 \
  -H "Authorization: Bearer $NOVA_KEY" \
  -H "Content-Type: application/json" \
  -d '{"metric": "visitors", "value": 12, "time": '$(date +%s)000'}'
```
