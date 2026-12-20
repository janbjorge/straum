# Asks and endpoints

An ask is JSON sent to `POST /ask`. The examples ask the `usage` view
of [Spec](spec.md#synopsis):

```sh
curl --json '{
  "query": "SELECT bucket, region, events, amount FROM usage WHERE kind = $1 AND region IN ($2, $3) AND bucket >= $4 AND bucket < $5 GROUP BY bucket, region",
  "parameters": ["purchase", "eu", "us", "2026-11-13T09:00:00Z", "2026-11-13T12:00:00Z"]
}' http://localhost:8080/ask
```

An ask without `Content-Type: application/json` is refused with 415,
so a page on another site can't make a browser run one ([Who can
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

The notation is the [spec's synopsis](spec.md#synopsis); `time` is the
name the view gives its [time](spec.md#time), `bucket` in `usage`.
Anything the synopsis does not show is an error that names the
construct and says what to write. The shortest ask reads every bucket
Straum holds:

```sql
SELECT events, amount FROM usage
```

A key or a measure, the time included, goes by the name the view gives
it with `AS`: `region`, `kind`, `account_id`, `amount`, `bucket`.
`a.region`, `a` (the join) and table names are not names an ask can
use. The time is a key like any other in `SELECT` and `GROUP BY`.

`SELECT` lists the keys first, then one measure or more, each name at
most once, since the names become the fields of each answer row.
`GROUP BY` names exactly the selected keys. `SELECT` and `GROUP BY`
each list at most 256 names.

`WHERE` takes `=` and `IN` on keys; `IN` lists two parameters or more,
each once, and for one, write `=`: `kind IN ($1, $1)` is refused,
naming `$1`. Only the time takes `>=` and `<`, each at most
once, to bound the range; the start must be before the end. Leave one
out and that end is open: the ask reads from the first bucket held, or
to the end of the last. With no `WHERE` it reads every bucket held;
`WHERE true` is refused. Bounds and conditions come in any order. No
condition is put in parentheses, and none, in `WHERE` or `HAVING`, is
written twice: `kind = $1 AND kind = $1` is refused, naming
`kind = $1`.

Names are lowercase, `buckets` too; keywords such as `SELECT` and
`GROUP BY` take any case. An ask holds no comment and no `;` before or
after it.

An ask holds at most 512 operators (`=`, `>`, `AND`, `OR`, `IS`, `IN`,
`+`, `::`, `OPERATOR`, `UNION` and the like), as does each statement of
a spec: each is a level of the tree Straum reads it into.

## Rows a day or a week apart

`GROUP BY bucket` answers a row per bucket of the view's narrowest
width, an hour in `usage`. `buckets(bucket, '1 day')`, the view's own
`buckets` at one of its wider widths, answers a row per day, read from
the day buckets the view keeps: a month of days reads 31 buckets, not
744 hours:

```sql
SELECT buckets(bucket, '1 day'), region, events FROM usage WHERE bucket >= $1 AND bucket < $2 GROUP BY buckets(bucket, '1 day'), region
```

The width is one the view's `buckets` item lists after its first,
written as the spec writes widths: `'1 day'`, never `'24 hours'`. Any
other width is refused, naming the widths the view keeps: a width
built from narrower buckets would cost as much as asking by those. At
the narrowest width, write `bucket`. The width is part of the query,
not a parameter, since it sets the answer's shape, as the view's own
width does.

`SELECT` and `GROUP BY` write the same `buckets`. The answer names the
column by the time, `bucket`, and each row's value is the start of its
day or week. Each bound written falls on an edge of that width, so no
row covers part of a day. An open end reaches the buckets held, so the
first or last row may cover part of its day: nothing lies beyond it.

PostgreSQL's `date_bin` and `date_trunc`, and TimescaleDB's
`time_bucket`, are refused, naming the `buckets` to write. Days
are UTC days and `7 days` runs Thursday to Thursday, since every width
is a grid from the epoch ([Time](spec.md#time)).

## Widths kept for a time

`usage` keeps every bucket. A view whose `buckets` item keeps a width
for a time ([Keeping a width for a
time](spec.md#keeping-a-width-for-a-time)) holds that width's buckets
only from its horizon on. An ask that would read them before it is
refused, naming the width and the time its buckets are kept from:

```text
1 hour buckets are kept only from 2024-03-01T00:00:00Z; bound the view's time from there, or read a wider width
```

An ask reads a width before its horizon when it groups by that width
over a range that starts before the horizon, or that is open at the
start, since an open start reads from the first bucket held. It also
does when a bound before the horizon falls on no edge of a wider width
still held there, since the ends of a range are read from the narrowest
buckets that fit them. The same range with its bounds on the edges of a
width still held answers, read from those wider buckets, as does an ask
with no time key and both ends open. Each width read too far back is
named once, the narrowest first. [`straum views`](cli.md#straum-views)
and `GET /views` show each width's horizon before an ask meets it.
`GET /views/NAME` and `\rows` start a view's rows at the horizon of
its width, so Straum does not refuse them.

## HAVING

```sql
SELECT bucket, region, events, amount FROM usage WHERE kind = $1 AND bucket >= $2 AND bucket < $3 GROUP BY bucket, region HAVING events > $4
```

A comparison names a measure the ask selects, so the answer shows every
value a group was kept for. A key goes in `WHERE`, a measure in
`HAVING`; each refuses the other and says where it goes. Comparisons
join by `AND`. Not equal is `<>`, SQL's standard spelling. PostgreSQL
reads `!=` as an alias of it, but Straum SQL keeps one spelling per
meaning, so `!=` is refused. PostgreSQL has no `==`, so `WHERE` and
`HAVING` refuse it.

An ask with `HAVING` keeps a partial result for each group before it
checks the group. These results take bytes of the same budget as an
answer ([Connections](deploy.md#connections)). Past the bytes of one
answer, the ask gets 400. Past the bytes that are free now, it gets
503 busy. A shorter range, fewer keys or a filter makes the ask
smaller.

A null measure meets no comparison, `<>` included, as in PostgreSQL,
so its group is left out. An ask without keys answers its one row
only if it meets every comparison; otherwise none.

`bool_and` and `bool_or` compare with a boolean, by `=` or `<>` only.
Every other measure, `DISTINCT` ones included, answers a number and
compares exactly with a number parameter: `avg_amount > 44.27` is true
of 44.273058, and `amount = 1875.7` of 1875.70. A variance or a
standard deviation compares before the answer rounds it:
`amount_sd < 0.707107` is true of 0.70710678..., which prints as 0.707107.

## Parameters

Every value is a parameter: a value written into the query, such as
`region = 'eu'`, is an error, so a value can never change what the
query says. Parameters are numbers, strings or booleans, `$1` first;
`null` is refused. A parameter is `$1`, never `$01`. Each must be
used, and one can be used more than once, as long as the text
parameters, counted at each use, come to at most 1 MiB, what one ask's
body holds.

A number with a fraction or exponent is read exactly as written, never
as a float: `44.27` is 4427 hundredths, and a whole one, `1.0`,
`10e-1` or `1e3`, is an integer. At most 38 digits may follow the
point, and the number's digits, read as one integer, must fit a signed
128-bit integer; a longer number is an error.

A parameter must have its column's type, with no conversion: an integer
for an integer column or a `numeric(p, 0)`, a string for text, a boolean
for a boolean or a null-ness key. `account_id = $1` with `"7"` is an
error, not an answer with no rows. A `date` or `uuid` key takes a
string spelled as PostgreSQL prints the value and as the answer shows
it: `"2024-01-15"`, `"0044-03-15 BC"` or `"infinity"` for a date,
lowercase hex in groups of 8-4-4-4-12 for a uuid. `"2024-1-15"` or an
uppercase uuid is an error that says how to write it. A `numeric` key
with a scale above 0 can't be filtered on: at scale 2, `1` could mean
1 or 0.01. A [HAVING](#having) comparison takes a number of any scale.

The time's bounds are RFC 3339 times, such as
`"2026-11-13T00:00:00-05:00"`, or Unix seconds. A time is written
`YYYY-MM-DDTHH:MM:SS`, then `Z` or an offset `+HH:MM`, with no fraction
and no leap second: `2026-11-13T09Z` and `2026-11-13T09:00:00.000Z` are
refused. A zero offset is `Z`, never `+00:00` or `-00:00`. If the
view's time is a `timestamp`, write each bound as the wall clock time
with `Z`, or in Unix seconds. PostgreSQL does not use the offset when
it reads text as a `timestamp`, so Straum refuses a bound with an
offset. Each bound must fall on an edge of the ask's rows: the view's
narrowest buckets, or the wider ones a
[`buckets` key](#rows-a-day-or-a-week-apart) names. Straum never
answers for part of a bucket, and the error names the edges on either
side.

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

`as_of` says every commit made before this time is in the answer. It
is Straum's wall time when it last knew it had applied all the
write-ahead log (WAL) PostgreSQL had written, so it keeps moving on a
quiet database. A transaction is applied whole, so an answer never
sees half of one. An answer can predate a client's commit ([Seeing
your own write](#seeing-your-own-write)).

`rows` holds one object per group, keyed by the names in `SELECT`,
sorted by key, nulls first. An ask without keys answers one row even
when nothing matches: counts are 0, the rest null.

`timestamptz` buckets are their start in UTC; `timestamp` buckets are
wall clock readings formatted with `Z`. PostgreSQL keeps times past
the year 9999, which RFC 3339 can't write. An ask whose answer has
such a time key gets 400 ([Errors](#errors)). Give the ask a range
that ends before the year 9999. A `date` or
`uuid` key is a string as PostgreSQL prints it: `"2024-01-15"`,
`"0044-03-15 BC"`, `"infinity"`,
`"a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"`. Under `LEFT OUTER JOIN`, a
row whose dim row does not exist has null dim columns until the dim
row arrives.

Measures print as the [measures table](spec.md#measures) says:
`1875.70` for a `numeric(12, 2)` sum, and `44.273058` for an
`avg_amount` of 18240.50 over 412 events. Each is a bare JSON number,
as exact as Straum keeps it; a client that reads numbers as doubles
rounds those past 2^53.

Two headers help debugging. `Straum-LSN` names the last commit the
answer reflects. `Server-Timing` says where the time went in Straum, in
milliseconds: `parse`, `answer`, `json` and `total`.

### As a table

An ask sent with `Accept: text/plain` is answered in plain text, as
[`straum ask`](cli.md#straum-ask) prints it: the rows as a table, then
the row count and `as_of`. Its errors are plain text too, a line each,
under the same statuses. Its `Server-Timing` has `text` where the
JSON's has `json`; [`straum shell`](cli.md#straum-shell) prints it
under the table. The layout may change; a program reads the JSON.

`Accept` may name a media range such as `text/*` or `*/*`, and a
weight (`q`), as RFC 9110 says. A request with no `Accept`, or with
one that names neither format, gets the format of its route.

### Seeing your own write

A client that needs its own write in the answer reads
`pg_current_wal_lsn()` on the same connection right after its commit.
Under `synchronous_commit = off` the commit may not be written yet, so
read `pg_current_wal_insert_lsn()` instead.

```sql
COMMIT;
SELECT pg_current_wal_lsn();  -- 0/1A2B3C8
```

Then the client reads `caught_up` from `GET /status`, with
`Accept: application/json`. When `caught_up` is at or past that log
sequence number (LSN), the client asks. Every commit up to `caught_up`
is applied, so the answer contains the write. WAL that holds nothing
for Straum counts too, so `caught_up` gets past that LSN on a quiet
database. A Straum that lags holds `caught_up` back, so give the wait
a time limit.

```sql
SELECT '0/1A2B3D0'::pg_lsn >= '0/1A2B3C8'::pg_lsn;  -- caught_up >= mine
```

This does not hold in the [reload mode](how-it-works.md#the-reload-mode).
There the position is a label of the store, and a commit below it can
be absent until the next round. Do not use it to read your own write.

`caught_up` and `Straum-LSN` are written as PostgreSQL writes a
`pg_lsn`, such as `0/1A2B3C8`. Compare them as `pg_lsn` or as two
hexadecimal numbers, never as strings. Do not wait for `Straum-LSN` to
reach that LSN. It moves only when Straum applies a commit, so on a
quiet database it can stay below that LSN.

Send the status read and the ask to the same Straum. Each Straum
follows its own replication slot, or in the reload mode runs its own
rounds, so one Straum can be behind another.

## Errors

| Status | When |
| --- | --- |
| 200 | The answer. |
| 400 | The ask is wrong; `errors` lists the problems, the first 50 and then how many more. An error quotes at most the first 60 characters of a name, a value or a key of the ask, then `...`. An answer of more rows than [`--max-answer-rows`](cli.md#straum-run) allows, 100,000 by default, is refused too, since it is written whole in memory: narrow the ask. So is an answer with a time key that RFC 3339 can't write, one past the year 9999 or before the year -9999: give a range inside those years. So is an answer larger than all the bytes that unread answers may hold, or of 4 GiB or more: `the answer has at least N bytes, past the M that one answer may hold` ([Connections](deploy.md#connections)). The first answer of a [subscription](#subscriptions) may hold only half of these bytes. So is an ask whose body and parse need more bytes than all the bytes that one ask may use: `this ask needs N bytes, more than the M bytes that one ask may use`. A retry never fits it: send fewer parameters. |
| 405 | Not a `POST`. |
| 408 | The ask's body did not come whole within 10 s of its head. |
| 413 | The ask is over 1 MiB. |
| 415 | `{"errors": ["an ask is JSON, sent with Content-Type: application/json"]}`: the request has no `Content-Type`, or another media type than `application/json`. Its parameters, such as `; charset=utf-8`, and its case don't matter. |
| 421 | The `Host` is none `--allow-hosts` lists, or Straum listens on loopback and the `Host` names another machine or port, on every endpoint ([Who can ask](deploy.md#who-can-ask)). |
| 503 | `{"errors": ["not ready"]}`: Straum is [loading](deploy.md#states). Retry after `/readyz` returns 200. |
| 503 | `{"errors": ["busy: every core is answering an ask; ask again shortly"]}`: Straum answers as many asks at once as it has cores. `GET /views/NAME` and each run of a [subscription](#subscriptions) count as asks. Subscriptions may run at most half as many asks at once, at least one. Retry. |
| 503 | `{"errors": ["busy: every turn to read the views is taken; read again shortly"]}`: `GET /views`, `GET /llms.txt` and the markdown of `GET /` take one of 2 view turns. Asks and subscriptions do not use them, so they never wait for each other. Retry. |
| 503 | `{"errors": ["busy: unread answers hold the memory that this answer of at least N bytes needs; ask again shortly, or narrow the ask"]}`: the answers that Straum builds or has not sent yet hold all the bytes that they may hold ([Connections](deploy.md#connections)). `GET /views/NAME` and the open [subscriptions](#subscriptions) count too. Retry. |
| 503 | `{"errors": ["busy: asks and unread answers hold the memory that this ask of at least N bytes needs; ask again shortly"]}`: an ask's body holds the bytes that have come of the same budget while Straum reads it ([Connections](deploy.md#connections)). Retry. |

No ask is answered 500. A panic while Straum reads or answers an ask
closes that connection, and the client sees it close. Straum goes on,
because an ask only reads the store. A panic on any other thread ends
the process, so that Straum never answers from a store that may be half
written.

```json
{"errors": ["unknown measure amout; did you mean amount?"]}
{"errors": ["zip is not a key of the view; the view's keys are bucket, kind, account_id, has_device, region"]}
{"errors": ["region is a key; add it to GROUP BY"]}
{"errors": ["line 1: bucket >= given twice"]}
{"errors": ["unknown field \"tz\""]}
{"errors": ["line 1: value, use a parameter such as $1, `'eu'` is not in Straum SQL, the PostgreSQL subset made only for Straum"]}
{"errors": ["bound 1794558600 is not on a 1 hour bucket edge; the nearest are 1794556800 and 1794560400"]}
{"errors": ["empty range [1794560400, 1794556800)"]}
{"errors": ["the view's time is a timestamp, so PostgreSQL does not use the offset of a bound; write the wall clock time of the bound with Z"]}
{"errors": ["bucket width '2 days' is not kept by the view; it keeps 1 hour, 1 day, 7 days"]}
{"errors": ["1 hour buckets are kept only from 2024-03-01T00:00:00Z; bound the view's time from there, or read a wider width"]}
{"errors": ["account_id is a uuid, so it can't be the text \"7\"; write a uuid as lowercase hex in groups of 8-4-4-4-12, such as a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"]}
{"errors": ["the answer has 105120 rows, past the 100000 an ask may get; narrow the ask: a shorter range, fewer keys or a filter"]}
```

## Subscriptions

A subscription is an ask that stays open. Send the body of an ask to
`POST /subscribe`, with the same headers. Straum answers the ask, then
sends each change of the answer as Server-Sent Events (SSE). The reply
ends only after an `error` or an `end` event.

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
metering](use-cases/usage-metering.md#the-bill-for-a-month). The `id`
values and the `patch` event show the shape only. This `patch` comes
after a commit that adds usage events of the account on 2026-11-11.

Each event is an `id` line, an `event` line, a `data` line and a
blank line. `id` is the applied LSN of the rows that the client has
after the event, written as [`Straum-LSN`](#seeing-your-own-write) is.
So an event never shows half of a transaction. An `as_of`, `error` or
`end` event has the `id` of the last `rows` or `patch` event. `data`
is one line of JSON.

| Event | `data` |
| --- | --- |
| `rows` | The answer that `POST /ask` gives for the ask, then `key`: the names of the row key, the keys that `GROUP BY` names. It replaces all rows. |
| `patch` | `upsert` holds each row that is new or changed, in the form of a row of `rows`. It can also hold a row that did not change ([What a run reads](#what-a-run-reads)). `delete` holds the row key of each row that is gone, as an object such as `{"bucket": "2026-11-11T00:00:00Z"}`. The order of the rows in a patch is not fixed. A patch with no rows, `{"upsert":[],"delete":[]}`, gives only the new `id`. |
| `as_of` | The `as_of` of [the answer](#the-answer), as a JSON string. Straum sends it every 15 s while the applied LSN stays at the `id` of the last event. The rows are then still the answer at that time. |
| `error` | A JSON string: the lines of `errors` that `POST /ask` gives for the error, joined with a newline. The reply ends after it. |
| `end` | `{}`. Straum stops, or the connection reaches its deadline, 5 minutes after it opened ([Connections](deploy.md#connections)). The reply ends after it. |

The rows of an answer are unique by row key. Put each row of `upsert`
in place of the row with the same row key, or add it. Then remove each
row that `delete` names. A `rows` event can come at any time, and it
replaces all rows. Skip each event and each field that you do not know,
because Straum can add more.

Straum looks for a new commit every 250 ms. When the applied LSN moved,
it answers the ask again, unless no commit touched what the ask reads.
When it can, it reads only the buckets that the commits touched ([What
a run reads](#what-a-run-reads)).

It sends a `patch` with the rows that changed, also when no row changed.
So the reply is not silent while Straum applies commits that change
other rows. While no commit comes, the `as_of` event comes every 15 s.
The reply is silent for longer only while no turn is free for the runs
of the subscription.

Subscriptions with an equal ask share one run. Straum answers the ask
once and sends the same `patch` to each of them. Two asks are equal
when Straum reads the same ask from their query and parameters.
`Accept` does not change the events, so it does not count.

A client that does not read receives fewer events: Straum sends it no
event while it has not read the last event. The next `patch` then
holds each change after the last `rows` or `patch` event that Straum
sent. Straum keeps the row key and a 128-bit hash of each row that it
sent, not the row ([Limits of the hash](#limits-of-the-hash)).

Straum ends the subscription of a client that reads no part of an
event for 30 s in a row while the next event waits. It sends an
`error` event with the text `the client did not read an event for
30 s`. A client that reads slowly, also a long event, is not ended.
Open a new subscription to go on.

Read the reply with `fetch`: `EventSource` cannot send a `POST`.
Straum does not read `Last-Event-ID`, because it keeps no log of
changes. After an `end` event or a lost connection, open a new
subscription. Its first event is `rows`. A proxy in front must not
buffer the reply ([A proxy in front](deploy.md#a-proxy-in-front)).

An error of the first ask gets the status and body that `POST /ask`
gives ([Errors](#errors)). While all turns of the subscriptions are in
use, an ask that the spec refuses gets 503 busy, and not 400. A later
error is an `error` event.

Each run counts as an ask, once for all subscriptions with an equal
ask. Subscriptions may run at most half as many asks at once as Straum
has cores, at least one. They may hold at most half of the bytes that
answers may hold ([Connections](deploy.md#connections)). A bench
measured the time to an event and the CPU time at the gap of 250 ms
([Subscriptions](performance.md#subscriptions)).

Past either limit, a new subscription gets 503 with the text of a
`busy` error above. A new subscription to an ask that is open already
takes no turn of the subscriptions. Straum skips a run while no turn is
free.

A run holds the row key and hash of the rows that each client has and
of the new rows at the same time. A run that has too few bytes for
these and its `patch` ends each subscription to that ask. Its `error`
event has the text of the `busy` error for memory above. Then open a
new subscription.

One event may hold at most half of these bytes, and less than 4 GiB. A
first answer gets 400 when its event and its row keys and hashes pass
that limit. It also gets 400 when twice its row keys and hashes pass
the limit, because a run holds the old and the new ones. The error is
`the answer has at least N bytes, past the M that one answer may hold`.
Here M is that limit. A later event past the limit ends only the
subscription of that event, with an `error` event with the same text.
The other subscriptions to the ask receive their patches.

### What a run reads

Straum records what each commit changes of each view: the `date_bin`
bucket of each fact row that comes or goes, or all of the view. A run
reads only what the commits after the oldest rows of its clients
touched:

- When no commit touched a bucket in the range of the ask, the run reads
  no cell. Its `patch` has no rows.
- An ask by the time, `bucket` or `buckets()`, with both ends of the
  range reads only the spans of the touched buckets. A span is the
  bucket of the rows of the ask around a touched bucket. More than 16
  spans read the whole ask.
- Each other ask reads its whole range: an ask with no time key, and an
  ask with an open end.

These rules and limits apply:

- A `patch` after a run of spans upserts each row of the spans, also a
  row that did not change. So put each row of `upsert` in place by row
  key. The `patch` is as large as the rows of the touched buckets.
- Straum records a touch for each `date_bin` bucket, not for each key
  value. So the `patch` holds each row of a touched bucket, not only the
  rows of the key values that changed.
- A dim change that the view joins, a truncate, a load, a horizon that
  moves, or a change that fails touches all of the view. Then the next
  run reads the whole ask.
- Straum keeps what the last 1024 commits touched. When the rows of a
  client are older, the run reads the whole ask.
- A run of the whole ask compares the hashes of the rows ([Limits of
  the hash](#limits-of-the-hash)).

### Limits of the hash

A run of the whole ask compares the hash of each new row with the hash
of the row that the client has. These rules and limits apply:

- Keep the rows in a map by row key. Apply the `rows` event and each
  `patch` to that map. The order of the rows in a patch is not fixed.
  For the order of `POST /ask`, sort the rows as [The
  answer](#the-answer) tells.
- The rows of an answer are unique by row key. A `patch` names a row
  only by its row key.
- The hash keys are random in each process. Thus a hash is valid only
  in that process. Straum does not send a hash, and does not write one
  to disk.
- Two rows can have the same hash. The odds are about 2.9e-39 for each
  changed row. Then the client receives the change only with a later
  `patch` that holds that row. The client cannot find this lost change.
- The hash is of the JSON that an event writes. A change of a value
  that keeps its JSON sends no row. A new form of the JSON, for example
  after an upgrade, comes only with a new process. Then the client opens
  a new subscription, and its `rows` event holds all rows.
- Straum does not compare the rows exactly. It sends no digest of the
  rows in the `as_of` event, so a client cannot check its rows. It does
  not hash the typed values. These are later changes and are not
  decided.

## Endpoints

| Endpoint | Answers |
| --- | --- |
| `POST /ask` | An ask sent with `Content-Type: application/json`, as JSON; as a table with `Accept: text/plain`. |
| `POST /subscribe` | An ask sent as to `POST /ask`, answered as SSE that push each change of the answer ([Subscriptions](#subscriptions)). |
| `GET /readyz` | 200 `ready`, or 503 `not ready: ` and why ([States](deploy.md#states)). |
| `GET /` | The text of `GET /llms.txt` with `Content-Type: text/markdown; charset=utf-8`, to a request whose `Accept` gives `text/markdown` a higher weight (`q`) than `text/html`. At the same weight, the media range listed first wins. A request that names only `*/*` or `text/*` gets no markdown. Each other `GET /` gets 404. Each reply carries `Vary: Accept`. Each reply that is not 404 carries `Link: </llms.txt>; rel="alternate"; type="text/markdown"` (ADR-0023). |
| `GET /livez` | 200 `live` while the process serves. Lag never fails it. |
| `GET /llms.txt` | How to ask this Straum, for an agent, as markdown in plain text. It gives the rules of an ask in short with links to this page, then each view as `GET /views` prints it, with an example ask. 503 `not ready: ` and why until every table is loaded. |
| `GET /openapi.json` | The OpenAPI 3.1 document of these endpoints. Its JSON schemas are the contract; plain text is for people and may change. |
| `GET /status` | What [`straum status`](cli.md#straum-status) prints, in plain text. With `Accept: application/json`, the same facts as one JSON object: `ready`, `why_not`, `applied`, `committed`, `as_of`, `lag_ms`, `max_lag_ms`, `caught_up`, `commits_per_second`, `changes_per_second`, `wal_written`, `wal_retained_bytes`, `max_retained_wal_bytes`, `resident_bytes`, `max_memory_bytes`, `last_save`, `save_error`, `save_error_at` and `version`. What is unknown until every table is loaded is null, `resident_bytes` is null where neither `/proc/self/status` nor `ps` gives a figure, and `max_memory_bytes` without `--max-memory`. The three save fields are null when saves are off. `last_save` is the time of the last good save. `save_error` and `save_error_at` say why and when the last save failed, and a good save clears them. A failed save does not change `ready`. In both forms, the `Straum-Ready` header is `true` or `false`, as `/readyz` says. |
| `GET /views` | What [`straum views`](cli.md#straum-views) prints, in plain text; 503 `not ready: ` and why until every table is loaded. With `Accept: application/json`, each view's names, the name of its time, range of buckets and each width kept for a time with its horizon as JSON, which `straum shell` completes from. |
| `GET /views/NAME/spec` | The view's `CREATE VIEW` statement as the spec wrote it, with the comments right above it, in plain text; what `\d NAME` in [`straum shell`](cli.md#straum-shell) prints. It answers while the tables load. 404 for a name no view has. |
| `GET /views/NAME` | The rows PostgreSQL would give for the view, as a table in plain text: `count` of them from row `start`, as in `?start=-20&count=10`. `start` counts from 0, a negative one back from the end, and is 0 when not given; `count` is 0 to 1000, 1000 when not given. A start past either end is held at it. The last line says how many rows there are and, past the first, from which. Its headers are those of [an answer as a table](#as-a-table). 400 for any other parameter or value, 404 for a name no view has, 503 while Straum is [loading](deploy.md#states). |

Every reply carries `Cache-Control: no-store`. Each `GET` endpoint
also answers `HEAD`, with the status and headers of `GET` and no body.
A path not listed here is 404, and a listed path asked with another
method is 405, its `Allow` header naming the methods to use, as in
`Allow: GET, HEAD`. The port of `--health-listen` serves `GET /livez`,
`GET /readyz` and `GET /status` alone, and gives 404 to every other
path ([Connections](deploy.md#connections)).
