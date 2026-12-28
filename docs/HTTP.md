# HTTP

Any program that can send an HTTP request can write points and run queries, without a client library. The
[other protocols](COMMANDS.md) need less work for each request and have every command, so use those for programs that
send a lot.

HTTP is off until the server gets an address for it:

```bash
nova-server --http-listen 127.0.0.1:7424
```

Write two points, and read them again:

```bash
curl http://127.0.0.1:7424/v1/write --data-binary '
cpu.usage{host="web-01"} 1700000000000 42.5
cpu.usage{host="web-02"} 1700000000000 17'
```

```bash
curl http://127.0.0.1:7424/v1/query --data-binary 'cpu.usage 0 1800000000000 LAST 1'
```

| Path | Methods | Meaning |
| --- | --- | --- |
| `/v1/write` | `POST` | Write points |
| `/v1/query` | `GET`, `POST` | Run a query |
| `/prometheus/api/v1/write` | `POST` | Receive data from [Prometheus](PROMETHEUS.md) |
| `/prometheus/…` | `GET`, `POST` | What [Grafana and other programs for Prometheus](PROMQL.md#using-it) ask for, with queries in PromQL |
| `/health`, `/ready` | `GET`, `HEAD` | The same as on the [status address](OPERATIONS.md#monitoring), for load balancers |

The rest of this page is about the paths that start with `/v1/`. They keep their meaning. Objects in answers can get more fields later, so ignore those that you
don't know.

## Writing

The body has one point on each line: a series, a time in milliseconds since 1970, and a value, as after
[`WRITE`](COMMANDS.md). Empty lines are ignored. The headers don't matter, so `curl` works as it is.

```json
{"points": 2}
```

- **The answer comes once every point is stored,** under the same [rules](OPERATIONS.md#durability) as for other
  clients.
- If anything in the body is malformed, nothing is stored, and the error names the line.
- If a series has several values for the same time, the last one counts.
- Times such as `now` aren't allowed, because sending the same request again would then store other points.

**Send the same request again** after `503`, and if the connection ended before the answer. Points that are stored
already don't change by that. But a value that somebody else wrote for the same time meanwhile is replaced, and a point
that was deleted meanwhile is back, so let one program write each series. Nova stores a body in parts of up to 32 KiB,
so some of the points can be there already.

If a point would create more series than a [limit](OPERATIONS.md#configuration-file) allows, the points of all other
series are still stored, and the error says how many:

```json
{"error": {"code": "SERIES_LIMIT", "message": "..."}, "points": 1200}
```

While the machine is [short of memory](OPERATIONS.md#when-memory-gets-short), no series are created, and the points of
all others are stored in the same way. The code is then `MEMORY_SHORT` with the status 503, because the same request
works once there is memory again. Prometheus gets [another answer](PROMETHEUS.md#series-that-nova-refuses), so that it
goes on with its next samples.

### Points as JSON

If the body starts with `[`, it is a list of series:

```json
[{"metric": "cpu.usage", "labels": {"host": "web-01"}, "points": [[1700000000000, 42.5], [1700000001000, 43]]}]
```

`labels` can be left out. Other fields are refused, so that nobody writes to the wrong series because of a typing mistake.
JSON has no word for values that aren't finite, so these are `"NaN"`, `"inf"`, and `"-inf"`.

This is also what `series` holds in the answer to a [query](#queries), so data can be copied from one server to another:

```bash
curl --get http://127.0.0.1:7424/v1/query --data-urlencode 'q=cpu.usage -1h now' | jq .series |
  curl http://127.0.0.1:7425/v1/write --data-binary @-
```

## Queries

A query is the text that comes after [`QUERY`](COMMANDS.md#queries), as in `nova-cli`. It is the body of a `POST`, or the
parameter `q` of a `GET`:

```bash
curl --get http://127.0.0.1:7424/v1/query \
  --data-urlencode 'q=cpu.usage{host=~"web-.*"} 0 1800000000000 AVG EVERY 60000 BY host'
```

Times can be relative to now, as in `cpu.usage -1h now AVG EVERY 5m`. They count from the clock of the server.

```json
{"series": [{"metric": "cpu.usage", "labels": {"host": "web-01"}, "points": [[1699999980000, 42.5]]}]}
```

Each point has a time and a value. JSON has no word for values that aren't finite, so these are strings: `"NaN"`,
`"inf"`, and `"-inf"`.

**If points that the answer needs can't be read, it comes without them, and says so.** The field `incomplete` then lists,
for at most 100 series, the time in which points are missing, and how many at most, or `null` if that isn't known:

```json
{"series": [...], "incomplete": [{"metric": "cpu.usage", "labels": {"host": "web-01"}, "start": 1699999920000, "end": 1699999980000, "points": 120}]}
```

A sum or a count over that time can be too small, and an older value of a point can show instead of one that was lost.
Answers that the stored statistics of the lost points still give exactly don't get the field.
Empty `labels` can stand for [series that Nova doesn't know](COMMANDS.md#queries).
[Damaged segments](OPERATIONS.md#repairing-damaged-segments) says where this comes from, and the setting
`incomplete_answers` can refuse such queries with the error `INCOMPLETE` instead.

## Errors

An error has this body, with one of the [codes](COMMANDS.md) that all clients get and a text for people:

```json
{"error": {"code": "INVALID_NUMBER", "message": "...", "line": 3}}
```

Below `/prometheus/`, errors [look like those of Prometheus](PROMQL.md#errors).

| Status | Meaning |
| --- | --- |
| 400 | The request is malformed. Sending it again doesn't help |
| 401 | The password is missing or wrong |
| 403 | The user doesn't have the [right](OPERATIONS.md#users) `write` or `read`, or a [web page](#web-pages) sent the request |
| 404, 405 | The path or the method doesn't exist |
| 408 | The request took too long to arrive |
| 413 | The body or the text of the query is too long |
| 415 | The body is compressed, which isn't supported |
| 422 | A limit doesn't allow it. Sending it again doesn't help |
| 429 | Too many wrong passwords came from this address |
| 500 | The server has a problem, such as a damaged file. Its log says more. `INCOMPLETE` is one too: the answer would lack points, and `incomplete_answers` is `"refuse"` |
| 503 | **Try again later.** The server is busy, its disk is full, or it doesn't have room for more points at the moment. `Retry-After` says how many seconds to wait. **The codes `READ_ONLY` and `REPLACED` are different:** see below |

**With [replicas](COMMANDS.md#replication), a write can reach the wrong server.** These answers have the status 503 too:

| Code | Meaning, and what to do |
| --- | --- |
| `READ_ONLY` | This server is a replica, and the message names its primary. Trying again here doesn't help until this server becomes the primary. Write to the primary |
| `REPLACED` | This server was the primary, and another one took over. Write to that one |
| `NO_MAJORITY` | The primary can't reach a majority of the [voters](COMMANDS.md#automatic-failover). It passes once it can, or another server takes over. The write may have been stored all the same, so send it again |

A load balancer that sends writes only to the server whose `/ready?role=primary` answers with 200 avoids the first two.

If a request isn't HTTP at all or has headers that are too long, the answer has a status but no body.

## Passwords

If the server has a [password](OPERATIONS.md#passwords), every request needs it, except those for `/health` and
`/ready`. The user is `default` or empty, or one of those in [`users_file`](OPERATIONS.md#users): writing
needs the right `write`, and queries need `read`. Don't write the password into the command, where other users of the machine
can see it. Put it into a file that only you can read:

```text
machine 127.0.0.1 login default password <password>
```

```bash
curl --netrc-file nova-netrc http://127.0.0.1:7424/v1/query --data-binary 'cpu.usage -1h now'
```

**Requests aren't encrypted unless you turn that on.** Others on the network could read the password and the data. With a
[certificate](OPERATIONS.md#encryption) and `http_tls = true`, every request has to use `https://`. A proxy such as Caddy on
the same machine can do that too.

A connection can be used for many requests. One without a login is closed after 10 seconds, or after three wrong
passwords.

## Web pages

A web page could make the browser of its visitor send requests to a server on the same machine or network. Nova refuses
those with the code `FORBIDDEN_ORIGIN`:

- Requests with the header `Origin`, which browsers add.
- If there is no password, requests to a name other than `localhost`. An IP address always works. If everyone may read
  and change all data anyway (`allow_without_password`), any name works.

For a web application, let a server of your own ask Nova. Otherwise, the password would be in the page.

## Limits

| What | Limit | Setting |
| --- | --- | --- |
| Body with points | 4 MiB | [`http_max_body_bytes`](OPERATIONS.md#configuration-file) |
| Text of a query | 256 KiB, or about 16 KiB in an address | `max_request_bytes` |
| Headers | 16 KiB, and 100 of them | |
| Time for the headers | 10 seconds | |
| Time for a body | 10 seconds, and one more for each 16 KiB that arrived | |
| Memory for the requests of all clients together | [128 MiB](#memory-for-requests), or less on a machine with little memory. Others wait | |
| Connections | 10000, together with those of the other protocols, or fewer if the system allows too few open files | `max_connections` |

Queries have the same limits as those of other clients.

### Memory for requests

All requests over HTTP share 128 MiB. On Linux, it is a sixteenth of the memory that Nova can use if that is less, but at
least 16 MiB ([limits on a machine with little memory](OPERATIONS.md#queries-at-once)). It is divided like this:

| For | Share | Of 128 MiB | With 1 GiB of memory, of 64 MiB |
| --- | --- | ---: | ---: |
| Bodies that arrive | a third | 42 MiB | 21 MiB |
| Their points, until they are stored | the rest | 77 MiB | 38 MiB |
| Series that recent requests named | a sixteenth | 8 MiB | 4 MiB |

A request takes its place as the body arrives: 64 KiB at first, or less if `Content-Length` says so, and once more has
arrived, as much as `Content-Length` says, or the largest size that is allowed if it says nothing, until the body is
there. So clients that send many requests at once should send `Content-Length`. A body that holds its place for longer
than `client_idle_timeout_ms`, or less while memory is short, while other requests wait for room, gets the status 503
with the code `MEMORY_LIMIT`. The time in which a body itself waits for room doesn't count. Remote write takes its place at once, for the body and for what it expands to. Points can
take several times as much memory as their text. The text of a query in a body keeps its place while the query waits for
its turn.

If there is no room, the request waits for up to `query_timeout_ms`. Then it gets the status 503 with the code
`MEMORY_LIMIT`, and nothing of it was stored. [Metrics](OPERATIONS.md#clients-held-up-by-a-limit) tell how often either
happens.

While [memory is short on the machine](OPERATIONS.md#when-memory-gets-short), bodies and points have less: half at level 1,
and a quarter from level 2 on. More requests wait then, but none is refused for its size. One that needs more than there
is waits until it is the only one. Requests that have their place already keep it, and so do the series that recent
requests named.

If a program closes its side of the connection before it has the answer, as `nc -N` does, Nova takes that for leaving
and stops the query.

[RFC 0015](rfcs/0015-http.md) explains why HTTP works like this, and what is planned.
