# Asks and endpoints

An ask is JSON sent to `POST /ask`. The examples ask the `usage` view of
[Spec](spec.md#synopsis):

```sh
curl --json '{
  "query": "SELECT bucket, region, events, amount FROM usage WHERE kind = $1 AND region IN ($2, $3) AND bucket >= $4 AND bucket < $5 GROUP BY bucket, region",
  "parameters": ["purchase", "eu", "us", "2026-11-13T09:00:00Z", "2026-11-13T12:00:00Z"]
}' http://localhost:8080/ask
```

Straum refuses an ask without `Content-Type: application/json` with 415. So
a page on another site can't make a browser run one ([Who can
ask](deploy.md#who-can-ask)).

| Field | Required | Value |
| --- | --- | --- |
| `query` | yes | One `SELECT` over a view, in the subset below. |
| `parameters` | no | The values for `$1`, `$2` and on, in order. |

## The query

```text
SELECT [key, ...] measure, ...
FROM view
[WHERE condition [AND ...]]
[GROUP BY key, ...]
[HAVING comparison [AND ...]]

key         name
            buckets(time, 'width')
condition   key = $n
            key IN ($n, $n, ...)
            time >= $n
            time < $n
comparison  measure { = | <> | < | <= | > | >= } $n
```

The notation is the [spec's synopsis](spec.md#synopsis); `time` is the name
the view gives its [time](spec.md#time). Anything the synopsis does not show
is an error that names the construct and says what to write. The shortest ask
reads every bucket Straum holds:

```sql
SELECT events, amount FROM usage
```

| Part | Rule |
| --- | --- |
| Names | A key or a measure, the time included, goes by the name the view gives it with `AS`, such as `region` or `amount`. `a.region`, `a` (the join) and table names are not names an ask can use. Names are lowercase, `buckets` too; keywords take any case. |
| `SELECT` | The keys first, then one measure or more, each name at most once, since the names become the fields of each answer row. At most 256 names. |
| `GROUP BY` | Exactly the selected keys. At most 256 names. |
| `WHERE` | `=` and `IN` on keys. `IN` lists two parameters or more, each once; for one, write `=`. `kind IN ($1, $1)` is refused, naming `$1`. |
| Time bounds | Only the time takes `>=` and `<`, each at most once. The start must be before the end. A bound left out is open: the ask reads from the first bucket held, or to the end of the last. |
| Conditions | They come in any order. None is in parentheses, and none, in `WHERE` or `HAVING`, is written twice: `kind = $1 AND kind = $1` is refused, naming `kind = $1`. With no `WHERE`, an ask reads every bucket held; `WHERE true` is refused. |
| Text | No comment and no `;` before or after the ask. |
| Size | At most 512 operators (`=`, `AND`, `IN`, `+`, `::` and the like), as in each statement of a spec. |
## Rows a day or a week apart

`GROUP BY bucket` answers a row per bucket of the view's narrowest width, an
hour in `usage`. For a row per day, write `buckets(bucket, '1 day')`, the
view's own `buckets` at one of its wider widths. Straum reads the day buckets
the view keeps: a month of days reads 31 buckets, not 744 hours:

```sql
SELECT buckets(bucket, '1 day'), region, events FROM usage WHERE bucket >= $1 AND bucket < $2 GROUP BY buckets(bucket, '1 day'), region
```

The width is one that the view's `buckets` item lists after its first. Write
it as the spec writes widths: `'1 day'`, never `'24 hours'`. Straum refuses
any other width and names the widths the view keeps (ADR-0005). At the
narrowest width, write `bucket`. The width is part of the query, not a
parameter.

`SELECT` and `GROUP BY` write the same `buckets`. The answer names the column
by the time, `bucket`, and each row's value is the start of its day or week.
Each bound written must fall on an edge of that width. An open end reaches the
buckets held, so the first or last row may cover part of its day: nothing lies
beyond it.

Days are UTC days and `7 days` runs Thursday to Thursday
([Time](spec.md#time)). Straum refuses `date_bin`, `date_trunc` and
`time_bucket`, and names the `buckets` to write.

## Widths kept for a time

`usage` keeps every bucket. A view whose `buckets` item keeps a width for a
time ([Keeping a width for a time](spec.md#keeping-a-width-for-a-time)) holds
the buckets of that width only from its horizon on. Straum refuses an ask
that would read them before it. The error names the width and the time its
buckets are kept from:
`1 hour buckets are kept only from 2024-03-01T00:00:00Z; bound the view's time
from there, or read a wider width`.

An ask reads a width before its horizon in two cases. In the first, the ask
groups by that width over a range that starts before the horizon, or is open
at the start. In the second, a bound before the horizon falls on no edge of a
wider width still held there. The same range with its bounds on those edges
answers, read from the wider buckets. [`straum views`](cli.md#straum-views)
and `GET /views` show each width's horizon. `GET /views/NAME` and `\rows`
start at the horizon, so Straum does not refuse them.

## HAVING

```sql
SELECT bucket, region, events, amount FROM usage WHERE kind = $1 AND bucket >= $2 AND bucket < $3 GROUP BY bucket, region HAVING events > $4
```

A comparison names a measure that the ask selects, so the answer shows every
value a group was kept for. A key goes in `WHERE`, a measure in `HAVING`.
Each clause refuses the other and says where it goes. Comparisons join by
`AND`. Not equal is `<>`: Straum refuses `!=` and `==` (ADR-0005).

An ask with `HAVING` keeps a partial result for each group, and these results
take bytes of the same budget as an answer
([Connections](deploy.md#connections)). A shorter range, fewer keys or a
filter makes the ask smaller.

As in PostgreSQL, a null measure meets no comparison, `<>` included, so
Straum leaves its group out. An ask without keys answers its one row only if
the row meets every comparison. Otherwise it answers no row.

`bool_and` and `bool_or` compare with a boolean, by `=` or `<>` only. Every
other measure answers a number and compares exactly with a number parameter,
before the answer rounds it: `avg_amount > 44.27` is true of 44.273058, and
`amount_sd < 0.707107` is true of 0.70710678..., which prints as 0.707107.

## Parameters

Every value is a parameter. A value written into the query, such as `region =
'eu'`, is an error, so a value can never change what the query says.
Parameters are numbers, strings or booleans, with `$1` first. Straum refuses
`null`. A parameter is `$1`, never `$01`.

Use each parameter. Use one more than once if the text parameters, counted
at each use, come to at most 1 MiB.

Straum reads a number with a fraction or exponent exactly as written, never
as a float: `44.27` is 4427 hundredths, and a whole one, `1.0`, `10e-1` or
`1e3`, is an integer. At most 38 digits may follow the point. The digits of
the number, read as one integer, must fit a signed 128-bit integer.

A parameter must have its column's type, with no conversion: `account_id = $1`
with `"7"` is an error.

| Column | Parameter |
| --- | --- |
| Integer, or `numeric(p, 0)` | An integer. |
| Text | A string. |
| Boolean, or a null-ness key | A boolean. |
| `date` | A string as PostgreSQL prints it: `"2024-01-15"`, `"0044-03-15 BC"`, `"infinity"`. `"2024-1-15"` is an error that says how to write it. |
| `uuid` | Lowercase hex in groups of 8-4-4-4-12. An uppercase uuid is an error that says how to write it. |
| `numeric` with a scale above 0 | None: at scale 2, `1` could mean 1 or 0.01, so the key can't be filtered on. A [HAVING](#having) comparison takes a number of any scale. |

The time's bounds are RFC 3339 times, such as `"2026-11-13T00:00:00-05:00"`,
or Unix seconds. Write a time as `YYYY-MM-DDTHH:MM:SS`, then `Z` or an
offset `+HH:MM`, with no fraction and no leap second. Straum refuses
`2026-11-13T09Z` and `2026-11-13T09:00:00.000Z`. A zero offset is `Z`, never
`+00:00` or `-00:00`.

If the view's time is a `timestamp`, write each bound as the wall clock time
with `Z`, or in Unix seconds. PostgreSQL does not use the offset when it
reads text as a `timestamp`. Each bound must fall on an edge of the ask's
rows. These are the view's narrowest buckets, or the wider ones that a
[`buckets` key](#rows-a-day-or-a-week-apart) names. Straum never answers for
part of a bucket, and the error names the edges on either side.

## The answer

```json
{
  "as_of": "2026-11-14T09:15:02.530117842Z",
  "rows": [
    {"bucket": "2026-11-13T09:00:00Z", "region": "eu", "events": 38, "amount": 1875.70},
    {"bucket": "2026-11-13T09:00:00Z", "region": "us", "events": 61, "amount": 2980.00},
    {"bucket": "2026-11-13T10:00:00Z", "region": "eu", "events": 44, "amount": 1530.20},
    {"bucket": "2026-11-13T10:00:00Z", "region": "us", "events": 57, "amount": 2210.45},
    {"bucket": "2026-11-13T11:00:00Z", "region": "eu", "events": 29, "amount": 980.00},
    {"bucket": "2026-11-13T11:00:00Z", "region": "us", "events": 70, "amount": 3125.60}
  ]
}
```

`as_of` says every commit made before this time is in the answer. It is
Straum's wall time at the last moment when Straum knew it had applied all the
write-ahead log (WAL) that PostgreSQL had written. So it keeps moving on a
quiet database. Straum applies a transaction whole. An answer can predate a
client's commit ([Seeing your own write](#seeing-your-own-write)).

`rows` holds one object per group, keyed by the names in `SELECT`, sorted by
key, nulls first. An ask without keys answers one row even when nothing
matches: counts are 0, the rest null. Under `LEFT OUTER JOIN`, a row whose dim
row does not exist has null dim columns until the dim row arrives.

| Value | Printed as |
| --- | --- |
| `timestamptz` bucket | Its start in UTC. |
| `timestamp` bucket | The wall clock reading, formatted with `Z`. |
| `date` or `uuid` key | A string as PostgreSQL prints it: `"2024-01-15"`, `"a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"`. |
| Measure | A bare JSON number, as the [measures table](spec.md#measures) says: `1875.70` for a `numeric(12, 2)` sum. It is as exact as Straum keeps it; a client that reads numbers as doubles rounds those past 2^53. |

RFC 3339 can't write a time past the year 9999. An ask whose answer has such a
time key gets 400 ([Errors](#errors)): end the range before that year.

`Straum-LSN` names the last commit the answer reflects. `Server-Timing` says
where the time went in Straum, in milliseconds: `parse`, `answer`, `json` and
`total`.

### As a table

Straum answers an ask sent with `Accept: text/plain` in plain text. The text
is what [`straum ask`](cli.md#straum-ask) prints: the rows as a table, then
the row count and `as_of`. Its errors are plain text too, a line each, under
the same statuses.

Its `Server-Timing` has `text` where the JSON's has `json`. The layout may
change; a program reads the JSON. `Accept` may name a media
range or a weight (`q`), as RFC 9110 says. With no `Accept`, a request gets
the format of its route.

### Seeing your own write

A client that needs its own write in the answer reads `pg_current_wal_lsn()`
on the same connection right after its commit. Under `synchronous_commit =
off` PostgreSQL may not have written the commit yet, so read
`pg_current_wal_insert_lsn()` instead.

Then the client reads `caught_up` from `GET /status`, with `Accept:
application/json`. When `caught_up` is at or past that log sequence number
(LSN), the client asks. Straum has applied every commit up to `caught_up`,
so the answer contains the write. A Straum that lags holds `caught_up` back,
so give the wait a time limit.

Straum writes `caught_up` and `Straum-LSN` as PostgreSQL writes a `pg_lsn`,
such as `0/1A2B3C8`. Compare them as `pg_lsn` or as two hexadecimal numbers,
never as strings. Do not wait for `Straum-LSN` to reach that LSN: it moves
only when

Send the status read and the ask to the same Straum, since each follows its
own replication slot. In the [reload mode](how-it-works.md#the-reload-mode)
this does not hold: a commit below `caught_up` can be absent until the next
round.

## Errors

| Status | When |
| --- | --- |
| 200 | The answer. |
| 400 | The ask is wrong; `errors` lists the first 50 problems and then how many more. An error quotes at most the first 60 characters of a name, a value or a key, then `...`. A retry never fits these, so narrow the ask. An answer of more rows than [`--max-answer-rows`](cli.md#straum-run) allows. An answer with a time key past the year 9999 or before the year -9999. An answer larger than the bytes that unread answers may hold, or of 4 GiB or more ([Connections](deploy.md#connections)): `the answer has at least N bytes, past the M that one answer may hold`. An ask whose body and parse need more bytes than one ask may use: `this ask needs N bytes, more than the M bytes that one ask may use`. |
| 405 | Not a `POST`. |
| 408 | The ask's body did not come whole within 10 s of its head. |
| 413 | The ask is over 1 MiB. |
| 415 | `{"errors": ["an ask is JSON, sent with Content-Type: application/json"]}`: the request has no `Content-Type`, or another media type than `application/json`. |
| 421 | The `Host` is none `--allow-hosts` lists, or Straum listens on loopback and the `Host` names another machine or port ([Who can ask](deploy.md#who-can-ask)). |
| 503 | `{"errors": ["not ready"]}`: Straum is [loading](deploy.md#states). Retry after `/readyz` returns 200. |
| 503 | `{"errors": ["busy: every core is answering an ask; ask again shortly"]}`: Straum answers as many asks at once as it has cores. Retry. |
| 503 | `{"errors": ["busy: every turn to read the views is taken; read again shortly"]}`: `GET /views`, `GET /llms.txt` and the markdown of `GET /` share 2 view turns. Retry. |
| 503 | `{"errors": ["busy: unread answers hold the memory that this answer of at least N bytes needs; ask again shortly, or narrow the ask"]}`: the answers that Straum has not sent yet hold all the bytes that they may hold ([Connections](deploy.md#connections)). Retry. |
| 503 | `{"errors": ["busy: asks and unread answers hold the memory that this ask of at least N bytes needs; ask again shortly"]}`: the same budget has too few bytes for the body of this ask. Retry. |

`GET /views/NAME` and each run of a [subscription](#subscriptions) count as
asks for the busy errors. Straum never answers an ask with 500. A panic while
Straum reads
or answers an ask closes that connection, and Straum goes on, because an ask
only reads the store.

## Subscriptions

A subscription is an ask that stays open. Send the body of an ask to `POST
/subscribe`, with the same headers. Straum answers the ask, then sends each
change of the answer as Server-Sent Events (SSE). The reply ends only after an
`error` or an `end` event.

```sh
curl -N --json '{
  "query": "SELECT buckets(bucket, '\''1 day'\''), events, amount FROM usage WHERE account_id = $1 AND bucket >= $2 AND bucket < $3 GROUP BY buckets(bucket, '\''1 day'\'')",
  "parameters": ["49d849c7-58f4-ae2d-7ce7-b13ad4e65694", "2026-11-09T00:00:00Z", "2026-11-12T00:00:00Z"]
}' http://localhost:8080/subscribe
```

```text
id: <LSN>
event: rows
data: {"as_of":"2026-11-25T13:22:29.228656169Z","rows":[{"bucket":"2026-11-09T00:00:00Z","events":127853,"amount":188104630.14},{"bucket":"2026-11-10T00:00:00Z","events":118914,"amount":196868079.65},{"bucket":"2026-11-11T00:00:00Z","events":125241,"amount":198666787.54}],"key":["bucket"]}

id: <LSN>
event: patch
data: {"upsert":[{"bucket":"2026-11-11T00:00:00Z","events":<events>,"amount":<amount>}],"delete":[]}
```

The `rows` event holds the answer to the same ask on [Usage
metering](use-cases/usage-metering.md#the-bill-for-a-month). The `id` values
and the `patch` event show the shape only. This `patch` comes after a commit
that adds usage events of the account on 2026-11-11.

Each event is an `id` line, an `event` line, a `data` line of one JSON line,
and a blank line. `id` is the applied LSN of the rows that the client has
after the event, written as [`Straum-LSN`](#seeing-your-own-write) is. So an
event never shows half of a transaction.

| Event | `data` |
| --- | --- |
| `rows` | The answer that `POST /ask` gives, then `key`: the names of the row key, the keys that `GROUP BY` names. It replaces all rows. |
| `patch` | `upsert` holds each row that is new or changed, in the form of a row of `rows`, and can hold a row that did not change ([What a run reads](#what-a-run-reads)). `delete` holds the row key of each row that is gone, as in `{"bucket": "2026-11-11T00:00:00Z"}`. The order of the rows is not fixed. A patch with no rows gives only the new `id`. |
| `as_of` | The `as_of` of [the answer](#the-answer), as a JSON string, every 15 s while no new commit comes. It has the `id` of the last event. |
| `error` | A JSON string: the lines of `errors` that `POST /ask` gives, joined with a newline. The reply ends after it. |
| `end` | `{}`. Straum stops, or the connection reaches its deadline, 5 minutes after it opened ([Connections](deploy.md#connections)). The reply ends after it. |

Keep the rows in a map by row key. Put each row of `upsert` in place of the
row with the same key, or add it. Then remove each row that `delete` names. A
`rows` event can come at any time and replaces all rows. Skip each event and
each field that you do not know, because Straum can add more.

Straum looks for a new commit every 250 ms. When the applied LSN moves, it
answers the ask again. It skips the run when no commit touched what the ask
reads ([What a run reads](#what-a-run-reads)).
share one run. `Accept` does not change the events.

A client that does not read receives fewer events, and its next `patch` holds
each change since the last event that Straum sent. Straum ends the
subscription of a client that reads no part of an event for 30 s in a row. It
sends an `error` event with the text `the client did not read an event for 30
s`. A client that reads a long event slowly is not ended.

Read the reply with `fetch`: `EventSource` cannot send a `POST`. Straum does
not read `Last-Event-ID`, because it keeps no log of changes. After an `end`
event, an `error` event or a lost connection, open a new subscription. Its
first event is `rows`. A proxy in front must not buffer the reply ([A proxy in
front](deploy.md#a-proxy-in-front)).

An error of the first ask gets the status and body that `POST /ask` gives. A
later error is an `error` event. Subscriptions share the turns and bytes that
[Connections](deploy.md#connections) names. A new subscription past either
limit gets 503 with the text of a `busy` error above, also for an ask that the
spec refuses. When a run has too few bytes, Straum ends each subscription to
its ask with an `error` event of the `busy` text for memory. Open a new one.

A first answer gets 400 in two cases. In the first, its event, with the row
keys and hashes of its rows, passes half of the bytes that answers may hold.
In the second, twice the row keys and hashes pass that half. The text is
`the answer has at least N bytes, past
the M that one answer may hold`. A later event past that limit ends only its
own subscription, with an `error` event of the same text. ADR-0022 holds the
reasons for these limits, and [Subscriptions](performance.md#subscriptions)
the bench.

### What a run reads

Straum records what each commit changes of each view: the `date_bin` bucket of
each fact row that comes or goes, or all of the view. A run reads only what
the commits after the oldest rows of its clients touched.

| Ask | A run reads |
| --- | --- |
| No commit touched a bucket in its range | No cell. Its `patch` has no rows. |
| By the time, `bucket` or `buckets()`, with both ends | Only the spans of the touched buckets; more than 16 spans read the whole ask. |
| No time key, or an open end | Its whole range. |

A touch is for a `date_bin` bucket, not for a key value. So the `patch` of a
run of spans upserts each row of a touched bucket, including a row that did
not change. The next run reads the whole ask after a dim change that the view
joins, a truncate or a load. It does the same after a horizon that moves, a
change that fails, or rows older than the last 1024 commits.

The run compares a 128-bit hash of each new row with the hash of the row that
the client has. Two rows can have the same hash. The odds are about 2.9e-39
for each changed row. The client then misses that change until the row
changes again (ADR-0022, ADR-0024).

## Endpoints

| Endpoint | Answers |
| --- | --- |
| `POST /ask` | An ask sent with `Content-Type: application/json`, as JSON; as a table with `Accept: text/plain`. |
| `POST /subscribe` | An ask sent as to `POST /ask`, answered as SSE that push each change of the answer ([Subscriptions](#subscriptions)). |
| `GET /readyz` | 200 `ready`, or 503 `not ready: ` and why ([States](deploy.md#states)). |
| `GET /` | The markdown of `GET /llms.txt`, to a request whose `Accept` prefers `text/markdown` to `text/html`. Each other `GET /` gets 404 (ADR-0023). |
| `GET /livez` | 200 `live` while the process serves. Lag never fails it. |
| `GET /llms.txt` | How to ask this Straum, for an agent, as markdown: the rules of an ask with links to this page, then each view with an example ask. 503 `not ready: ` and why until every table is loaded. |
| `GET /openapi.json` | The OpenAPI 3.1 document of these endpoints. Its JSON schemas are the contract; plain text is for people and may change. |
| `GET /status` | What [`straum status`](cli.md#straum-status) prints, in plain text. With `Accept: application/json`, the same facts as one JSON object, whose fields `GET /openapi.json` lists. What is unknown until every table is loaded is null. A failed save does not change `ready`. In both forms, the `Straum-Ready` header is `true` or `false`, as `/readyz` says. |
| `GET /views` | What [`straum views`](cli.md#straum-views) prints, in plain text; 503 `not ready: ` and why until every table is loaded. With `Accept: application/json`, the same facts as JSON, which `straum shell` completes from. |
| `GET /views/NAME/spec` | The view's `CREATE VIEW` statement as the spec wrote it, in plain text; what `\d NAME` in [`straum shell`](cli.md#straum-shell) prints. It answers while the tables load. 404 for a name no view has. |
| `GET /views/NAME` | The rows PostgreSQL would give for the view, as a table in plain text: `count` of them from row `start`, as in `?start=-20&count=10`. `start` counts from 0, a negative one back from the end, and is 0 when not given; `count` is 0 to 1000, 1000 when not given. Its headers are those of [an answer as a table](#as-a-table). 400 for any other parameter or value, 404 for a name no view has, 503 while Straum is [loading](deploy.md#states). |

Every reply carries `Cache-Control: no-store`. Each `GET` endpoint also
answers `HEAD`, with no body. A path not listed here is 404, and a listed path
asked with another method is 405, its `Allow` header naming the methods to
use. The port of `--health-listen` serves `GET /livez`, `GET /readyz` and `GET
/status` alone ([Connections](deploy.md#connections)).
