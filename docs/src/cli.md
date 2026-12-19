# Command line

`straum` is one binary with ten commands. The examples run against
the [quick start](quick-start.md)'s trips.

| Command | Does |
| --- | --- |
| [`run`](#straum-run) | Loads the spec's tables, follows their changes and answers asks over HTTP. |
| [`plan`](#straum-plan) | Prints the setup SQL for a spec, the tables of specs, or scripts that copy them. |
| [`check`](#straum-check) | Checks PostgreSQL against a spec as a start does, then exits. |
| [`status`](#straum-status) | Prints what a running Straum has done. |
| [`views`](#straum-views) | Prints the views a running Straum holds, and how much of each. |
| [`ask`](#straum-ask) | Asks a running Straum and prints the answer. |
| [`shell`](#straum-shell) | A prompt at a running Straum: its views, their rows, asks. |
| [`inspect`](#straum-inspect) | Prints each part of a save file and the first problem in it. |
| [`version`](#straum-version) | Prints Straum's version. |
| [`help`](#straum-help) | Prints the commands, or one command's flags. |

## Flags

`straum <command> --help` prints a command's flags with their defaults.
`-h` works too, anywhere before a `--`; for `ask`, before the query.

A flag takes its value as the next word or after `=`: `--url
http://straum:8080` or `--url=http://straum:8080`. A word that starts
with `-` is a flag, up to a `--`; after it, a spec or a query is taken
as written, as in `straum run --wal logical -- -spec.sql`. Each flag
goes on the line at most once.

A flag that takes seconds, rows or bytes takes a whole number above 0.
A byte count may end in `Ki`, `Mi`, `Gi` or `Ti`, powers of 1024.

`straum run` also reads each flag from a variable, for an orchestrator
that sets the environment. The name is `STRAUM_` and the flag in
capitals, with `_` for `-`: `--max-lag` reads `STRAUM_MAX_LAG`. These
rules apply:

- A flag on the line wins over its variable. Straum does not read the
  variable then.
- An empty variable is unset.
- A bad value is a command line error that names the variable, as
  `STRAUM_MAX_LAG takes whole seconds of 2 or more, not "30s"`.
- With `--wal logical` or `--reload-every`, Straum ignores
  `STRAUM_MAX_PAGE_MEMORY` and `STRAUM_SAVE_DIR`. Thus one set of
  variables can serve each mode.
- Straum ignores each other `STRAUM_` name, such as `STRAUM_PORT`, which
  a Kubernetes Service can add to a pod.
- Only `straum run` reads these variables. `straum plan` and `straum
  check` read only `STRAUM_DSN`.

## Reaching a running Straum

`status`, `views`, `ask` and `shell` take these flags.

| Flag | Default | Meaning |
| --- | --- | --- |
| `--url URL` | `STRAUM_URL`, else `http://127.0.0.1:8080` | Where Straum serves HTTP, as `http://HOST:PORT`. An empty `STRAUM_URL` counts as unset. |
| `--timeout SECONDS` | `10` | How long each request may take, from 1 to 86400. |

The URL reaches Straum directly: plain HTTP, no TLS, and no proxy that
rewrites the reply into chunks, which the client refuses. When nothing
answers, the error ends with `try: --url URL, or set STRAUM_URL`.

Connecting, sending and reading share one `--timeout` wait; a byte
that arrives does not restart it. The shell reads the views before
each prompt, so each prompt may wait that long on a Straum that has
stopped answering.

## Exit status

| Code | Meaning |
| --- | --- |
| 0 | Done. |
| 1 | Failed. |
| 2 | The command line is wrong; `straum` alone prints the help and exits with 2 too. |
| 3 | Straum is not ready yet, or busy. |
| 4 | `straum inspect` found damage in the save file. |
| 5 | `straum inspect` found a save file of a layout that this build does not read. |

`status` exits with 3 while `/status` says not ready, as `/readyz`
does with a 503: Straum is loading, or further behind PostgreSQL than
`--max-lag`. `views` and `ask` exit
with 3 only while it loads, or while it is busy: every core answers
another ask, or unread answers hold the memory that the ask needs
([Errors](asks.md#errors)). A Straum that lags still answers. A script
waits on 3 and tries again; the other failures need a change first.

On a pipe, `straum shell` goes on past a failed command, one that met
a Straum not ready included, and exits with 1 if any failed. `straum
run` exits with 1 on any failure to load, follow or serve, for whatever
runs it to start it again ([States](deploy.md#states)).

## straum run

```text
straum run FILE --wal logical|physical [flags]
straum run FILE --reload-every SECONDS [flags]
```

Loads every table the [spec](spec.md) in `FILE` names, follows their
changes and answers [asks](asks.md) over HTTP.

| Flag | Default | Meaning |
| --- | --- | --- |
| `--listen ADDRESS` | `127.0.0.1:8080` | Where to serve HTTP. The default reaches this host only ([Who can ask](deploy.md#who-can-ask)). |
| `--health-listen ADDRESS` | Off | Where to serve `/livez`, `/readyz` and `/status` alone, with connections of their own. `--listen` serves them too ([Connections](deploy.md#connections)). |
| `--allow-hosts NAME:PORT,...` | On loopback its names, else any | The only `Host` names a request may name, each with the port the client writes, `localhost:8080` say; a name without one means port 80. Any other gets 421 ([Who can ask](deploy.md#who-can-ask)). |
| `--wal logical\|physical` | Required without `--reload-every` | Logical decoding through the publication, or the [physical write-ahead log (WAL)](postgresql.md#physical-wal) that `wal_level = replica` writes. |
| `--reload-every SECONDS` | Off | Read every table again on this interval, in place of a stream: the [reload mode](how-it-works.md#the-reload-mode). Whole seconds from 1 to 86400. The role needs only `SELECT` ([Reload mode](postgresql.md#reload-mode)). `--max-retained-wal`, `--max-transaction-rows` and `--publication` have no effect in this mode. `--max-stream-memory` still bounds a batch of rows of the load, and the answers without `--max-memory`. |
| `--publication NAME` | `straum` | The publication `straum plan` made. |
| `--dsn-file FILE` | `STRAUM_DSN_FILE`, else `STRAUM_DSN`, else none: libpq's variables, service file and defaults, as for psql | A file holding the [data source name (DSN)](postgresql.md#2-connect), a libpq connection string. An empty file fails. |
| `--max-lag SECONDS` | `30` | How far behind PostgreSQL before `/readyz` turns off. The minimum is 2: Straum reads the WAL a second after the last reading ends. With `--reload-every`, it must be longer than the interval ([Reload mode](deploy.md#reload-mode)). |
| `--max-retained-wal BYTES` | `4Gi` | WAL retained for the slot before Straum stops. The [watchdog](postgresql.md#what-straum-costs-the-server) checks it every second, during loads too. |
| `--max-transaction-rows ROWS` | `100000` | Rows one transaction may change in the spec's tables before Straum [stops](how-it-works.md#following) instead of applying it. A row counts once, however many views and dims read its table ([Large transactions](deploy.md#large-transactions)). |
| `--max-answer-rows ROWS` | `100000` | Rows an ask may get. An answer is written whole in memory, so an ask whose answer has more is [refused with 400](asks.md#errors). |
| `--max-page-memory BYTES` | `1Gi` | Only with `--wal physical`, else a command line error: the rows Straum may hold from the WAL, pages and open transactions' changes, before it stops. It counts the rows' bytes, not the maps that track pages and transactions or the reader's buffer. That buffer holds a record that Straum reads, up to 1020 MiB, and a copy of it. Of a record that Straum passes by, it holds about one page. |
| `--max-stream-memory BYTES` | `1Gi` | Commits Straum may hold, read from the stream ahead of the writer. Past it while the tables load, Straum [stops](how-it-works.md#following). After the load, a full queue waits for the writer. A transaction whose rows hold more bytes than this stops Straum too, on both streams ([Large transactions](deploy.md#large-transactions)). The queue and the transaction the stream reads can each hold this much, so the memory ahead of the writer can be up to twice the limit. While the tables load, a batch of rows from a copy also ends at one quarter of the limit in bytes of values. It counts the rows' bytes, text by its length, not `Vec` slack. Without `--max-memory`, the ask bodies that Straum reads, the answers that it has not sent yet and the subscriptions may hold this much too ([Connections](deploy.md#connections)). Then the memory on top of the cells can be up to three times the limit. |
| `--max-memory BYTES` | Off | Resident memory Straum may hold before it [stops](deploy.md#states). Straum reads resident memory about once a second from the start on, loads included, set or not, for [`straum status`](#straum-status): `VmRSS` in `/proc/self/status` on Linux, `ps -o rss=` where that file is missing, as on macOS. Where neither can be read, a set limit fails the start. With a limit set, a figure that can no longer be read while Straum runs stops it. With no limit, Straum stops only the memory watch. Set it under the memory limit of the pod or host ([Kubernetes](deploy.md#kubernetes)). The ask bodies that Straum reads, the answers that it has not sent yet and the subscriptions may hold a quarter of it; an answer gets [503](asks.md#errors) when too few of these bytes are free, and 400 when it is larger than all of them, or of 4 GiB or more ([Connections](deploy.md#connections)). |
| `--save-dir DIRECTORY` | Off | Only with `--wal physical` or `--reload-every`, else a command line error: the directory of the [save file](save-file.md#the-file-of-straum-run), made if it is not there. A start resumes from the file, or serves its store in the reload mode, when each check passes, else it loads in full. On a stream, the writer saves to it each `--save-every`, and once at a clean stop. In the reload mode, it saves after each swap ([A start in the reload mode](save-file.md#a-start-in-the-reload-mode)). One Straum at a time holds the directory. |
| `--save-every SECONDS` | `300` | The time from the end of a save, or from the start, to the next save. Only with `--save-dir`. With `--reload-every`, a command line error. |

These command lines are errors, and exit with 2:

```text
straum run needs --wal logical, --wal physical or --reload-every
--reload-every and --wal don't go together
--reload-every takes whole seconds from 1 to 86400, not "0"
--max-lag must be longer than --reload-every
--save-dir takes --wal physical or --reload-every: the logical stream cannot resume
--save-every and --reload-every don't go together
```

It logs to stderr, each line starting `straum: `: the address it
listens on, the stream it opened with each table to load, its
estimated rows and size and the columns read, then each dim and each
fact table's views as they finish loading with how long it took, the
rows read and the rows per second, then that it streams:

```text
straum: opened a stream at 0/B81BDF18; loading 2 tables, estimated 20331249 rows and 1698.1 MiB: public.taxi_zones (dim taxi_zones) 265 rows, 0.0 MiB, columns location_id, borough; public.yellow_trips (views trips, dropoffs) 20330984 rows, 1698.1 MiB, columns pickup_at, payment_type, pu_location_id, fare_amount, do_location_id, tip_amount, trip_distance
straum: loaded dim taxi_zones in 0.0 s: 265 rows, 0.0 MiB on disk, 287471 rows/s
straum: loaded views trips, dropoffs in 22.4 s: 20332093 rows, 1698.1 MiB on disk, 908779 rows/s
```

The estimates come from PostgreSQL's catalog: rows as the last
`ANALYZE` or `VACUUM` counted them, `unknown rows` for a table neither
has read, and the size of the table's main file. A failure logs a line per
problem and exits with 1. A failed connection names the host and port
it tried, as does a connection that does not start within 10 s.

With `--save-dir`, a start says if it resumes, serves the save or
loads in full, and why. Each save says the LSN, the redo point of a
stream and how long it took
([A start from the save file](save-file.md#a-start-from-the-save-file)):

```text
straum: resumes from the save file at 0/17BE050; streams from the redo point 0/17BDC80
straum: resumed from the save file; streaming from 0/17BE3F8
straum: saved the store at 0/17BE3F8 with the redo point 0/17BDC80 in 0.0 s
straum: loads each table in full: the server no longer holds the WAL from the saved redo point
straum: served the save file; serving 0/17BE3F8, 12 s old
```

With `--reload-every`, each round logs `opened a snapshot` in place
of `opened a stream`, then each table as it loads, then one line:

```text
straum: loaded every table; serving 0/17BE3F8
```

A failed round logs `the reload failed, and Straum serves the store
at`, the position and the error, and keeps the served store. Until
one round succeeds, Straum skips a round that two stores would push
past `--max-memory`. It then logs `skipped a reload: two stores need
about` and the figures ([Reload mode](deploy.md#reload-mode)).

On SIGTERM, SIGINT or SIGHUP it stops accepting, finishes the asks in
flight for at most 10 seconds and exits; PostgreSQL drops the slot as the
connection closes. A second signal ends that wait at once. With
`--save-dir` on a stream, Straum then saves once, in 10 seconds at most
([Saves while Straum runs](save-file.md#saves-while-straum-runs)). A
signal during that save ends Straum at once with exit 0, and the save
file of the save before stays valid.

## straum plan

```text
straum plan FILE --wal logical|physical [flags]
straum plan FILE --reload-every SECONDS [flags]
straum plan FILE... --copy DIR
straum plan FILE... --tables
```

Prints the [setup SQL](postgresql.md#1-run-the-setup-sql) for the spec
in `FILE`, or what is wrong with it and exits with 1. `--copy` and
`--tables` take several specs; a table two of them read comes once,
with the columns both read.

| Flag | Default | Meaning |
| --- | --- | --- |
| `--wal logical\|physical` | Required for the SQL without `--reload-every` | The setup for that stream: the physical one needs no publication or `REPLICA IDENTITY FULL`. |
| `--reload-every SECONDS` | | The setup of the [reload mode](postgresql.md#reload-mode): the role and its grants only. |
| `--publication NAME` | `straum` | The publication to make; give `straum run` the same name. |
| `--role NAME` | The user that libpq signs in as, when a DSN is set or one of `PGHOST`, `PGHOSTADDR`, `PGPORT`, `PGDATABASE`, `PGUSER`, `PGPASSWORD`, `PGPASSFILE` and `PGSERVICE`; else `straum` | The role `straum run` connects as. |
| `--dsn-file FILE` | `STRAUM_DSN`, else libpq's variables and service file | Only the user that libpq signs in as gets libpq's password, from the DSN, `PGPASSWORD` or the password file, as a SCRAM-SHA-256 verifier. Another role gets a `\password` line. Straum reads the files and opens no connection. With a list of hosts, the password file gives the password of the first host. |
| `--copy DIR` | | Write `export.sql` and `load.sql` into `DIR` instead of the SQL. No DSN is read. |
| `--tables` | | Print the tables the specs name instead of the SQL: one per line, quoted, in the order the setup lists them, for `pg_dump -t`. No DSN is read. |
| `--out FILE` | stdout | Write the SQL, or the tables, to this file. Straum creates a new file with mode 0600, because the SQL can hold a password hash. |

`--copy` goes with neither `--tables` nor `--out`.

### Copying the tables

`--copy DIR` writes two psql scripts into `DIR`, made if missing, and
prints their paths and the commands that run them. Straum reads no
database; psql connects, with any sign-in libpq takes.

```sh
straum plan usage.sql --copy copy
psql "$SOURCE" -f copy/export.sql
psql "$DESTINATION" -f copy/load.sql
```

`export.sql` runs in one read-only repeatable-read transaction, writes
nothing on the source, and needs `SELECT` on the columns the specs
read, nothing on their sequences.

1. It checks every column and stops, naming each one it can't copy: a
   table or column the source lacks, one the role can't read, or a type
   that is neither built in nor an enum. A table a row security policy
   would filter stops it too, since its copy would miss rows.
2. It writes `schema.sql`: the schemas, the enums and the tables, with
   only those columns. A domain becomes its base type.
3. It writes one CSV per table, `schema.table.csv`, with a header. A
   table locked for more than 5 s stops it.

`load.sql` creates the tables and loads the CSVs in one transaction,
then runs `ANALYZE`. Indexes, keys and defaults are left behind.

`load.sql` runs `schema.sql` with `\i`. The text of `schema.sql` comes
from the source server. A `\!` line in it runs a shell command on the
loading host. Run `load.sql` only with a source that you trust.

Both print each table as they reach it. The first error stops either,
and psql exits with 3. `-v dir=PATH` points them at another directory.

## straum check

```text
straum check FILE --wal logical|physical [flags]
straum check FILE --reload-every SECONDS [flags]
```

Runs the checks of a `straum run` start, then exits. It makes no slot
and loads no rows. It reads the catalog as a start does
([What Straum checks at start](postgresql.md#what-straum-checks-at-start)).
With `--wal`, it then opens a replication connection, which fails for
a role without `REPLICATION`. It logs each problem and exits with 1,
or prints one line and exits with 0.

A start can still fail after a check passes: the server can have no
free slot, or a table can change in between.

| Flag | Default | Meaning |
| --- | --- | --- |
| `--wal logical\|physical` | Required without `--reload-every` | The stream to check for, as `straum run` takes it. |
| `--reload-every SECONDS` | | Check for the [reload mode](postgresql.md#reload-mode), as `straum run` takes it. |
| `--publication NAME` | `straum` | The publication `straum run` reads. |
| `--dsn-file FILE` | `STRAUM_DSN`, else none: libpq's variables, service file and defaults, as for psql | The DSN `straum run` connects with. An empty file fails. |

## straum status

```text
straum status [--url URL] [--timeout SECONDS] [--json]
```

Prints what the Straum at `--url` has done, from its `GET /status`.

```text
$ straum status
ready:        yes
applied:      0/B81BDEB0, commit time unknown
as of:        2026-11-24T19:04:42.083217042Z, every commit before it applied
lag:          0.8 s, at most 30 s; caught up to 0/B81BDF88
applying:     0 commits and 0 changes a second
WAL retained: 0.0 MiB, at most 4096.0 MiB; PostgreSQL is at 0/B81BDF88
memory:       145.0 MiB resident, no --max-memory set
version:      0.18.1-dirty
```

| Line | Shows |
| --- | --- |
| `ready` | `yes`, or `no` and why, as `/readyz` says. |
| `applied` | The last commit applied and when it committed. At the position where the stream started, and always in the [reload mode](how-it-works.md#the-reload-mode), the commit time is unknown. |
| `as of` | The `as_of` answers carry. It keeps moving while the database is quiet. |
| `lag`, `WAL retained` | Against `--max-lag` and `--max-retained-wal`. The lag counts to the position Straum has caught up to: every commit up to there is applied, WAL that holds nothing for Straum included. On a quiet server it runs ahead of `applied`, which only a commit to the spec's tables moves. |
| `applying` | Commits and changes applied each second between the last two readings of PostgreSQL's WAL, about a second apart. With `lag`, it tells a Straum catching up from one falling further behind. Unknown in the stream's first second. |
| `memory` | Resident memory at the last reading, about a second old, against `--max-memory` when it is set. Where neither `/proc/self/status` nor `ps` gives it, the line says it is unknown. |
| `version` | The version of the Straum serving, as [`straum version`](#straum-version) prints it; builds from `just build` and `just taxi` name their commit as `git describe` does, and any other build outside a release says `0.0.0`. |

A failure ends the process (architecture decision record ADR-0009), so
the status counts no starts or failures: whatever runs Straum counts
its restarts, and the log of the run that stopped says why.

It exits with 3 while `ready` is no, so a script can wait for Straum:

```sh
until straum status > /dev/null; do sleep 1; done
```

`--json` prints the same facts as one JSON object, null where unknown,
as `GET /status` sends with `Accept: application/json`
([endpoints](asks.md#endpoints)). The lines' layout may change, so a
script reads the JSON:

```sh
straum status --json | jq -e .ready
```

## straum views

```text
straum views [--url URL] [--timeout SECONDS] [--json]
```

Prints every view of the Straum at `--url` and how much of it Straum
holds, from its `GET /views`.

```text
$ straum views
view trips
  buckets:  1 hour (1157581 cells), 1 day (129115 cells), 7 days (25803 cells)
  holds:    1157581 cells, 2002-12-31T21:00:00Z to 2026-06-27T04:00:00Z
  keys:     bucket timestamptz, payment_type integer, pu_location_id integer, borough text
  measures: trips, fare, avg_fare, fare_variance, fare_deviation, median_fare, p99_fare, common_fare, distinct_fares, distinct_fare_sum, distinct_fare_avg

view dropoffs
  buckets:  1 hour (713457 cells), 1 day (45626 cells), 7 days (7004 cells)
  holds:    713457 cells, 2002-12-31T21:00:00Z to 2026-06-27T04:00:00Z
  keys:     bucket timestamptz, do_location_id integer, borough text
  measures: trips, tips, avg_distance, fare

dim public.taxi_zones
  holds:    265 rows
  asked as: trips.borough, dropoffs.borough
```

| Line | Shows |
| --- | --- |
| `buckets` | The bucket widths the view keeps, each with the [cells](how-it-works.md#cells) it holds, so the counts show which width holds the most. A width [kept for a time](spec.md#keeping-a-width-for-a-time) says for how long and where its buckets start, its horizon, as in `1 hour (N cells) kept for 14 days from 2026-11-10T00:00:00Z`; before Straum first reads PostgreSQL's time it has no `from`. |
| `holds` | The [cells](how-it-works.md#cells) at the narrowest width, and the bound cells of a view that keeps them; then the range of every bucket it holds at any width, which an ask without bounds reads. A few trips carry a wrong year, hence 2002. |
| `keys` | Every name an ask may group or filter by, with the type a parameter for it must have. |
| `measures` | The names an ask may select after the keys. |
| `asked as` | The keys of the views that read a dim's columns. An ask names a view, never a dim, so it reads the dim through these. |

Until every table is loaded it prints `not ready: ` and why, and exits
with 3.

`--json` prints each view's keys with their types, the name of its
time, its measures, the range of buckets it holds and each width kept
for a time, under `kept` with its `width`, `for` and `from`, as `GET
/views` sends with `Accept: application/json`. It leaves out the cells
and the dims.

## straum ask

```text
straum ask [--url URL] [--timeout SECONDS] [--json] QUERY [PARAMETER...]
```

Sends `QUERY` to the Straum at `--url` and prints the answer as a
table. Flags go before the query. Every word after it is a parameter,
the value of `$1`, `$2` and on, `-h` and negative numbers included. A
query that starts with `-` follows a `--`.

```text
$ straum ask 'SELECT borough, trips, fare, avg_fare
    FROM trips WHERE bucket >= $1 AND bucket < $2
    GROUP BY borough' 2024-01-17T05:00:00Z 2024-01-18T05:00:00Z
borough       | trips | fare       | avg_fare
--------------+-------+------------+----------
Bronx         |   220 |    7196.07 | 32.709409
Brooklyn      |   924 |   27585.30 | 29.854221
EWR           |    10 |    1001.50 |    100.15
Manhattan     | 99225 | 1502063.48 | 15.137954
N/A           |    68 |    6436.59 | 94.655735
Queens        |  9388 |  454949.34 | 48.460731
Staten Island |     3 |     107.40 |      35.8
Unknown       |   527 |    9738.86 |  18.47981
8 rows, as of 2026-11-13T07:52:57.7760555Z
```

The table holds what the [JSON answer](asks.md#the-answer) holds, text
without its quotes and a null as `null`. In text, a backslash and each
control character print as JSON writes them, `\\`, `\n` or `\u001b`, so
data can't break a table line or reach the terminal as an escape
sequence. The text `null` prints as `\null`.

At a terminal, `straum` also writes each other control character of a
server reply as `\xNN`, but not a newline or a tab. A pipe or a file
gets the bytes as they are.

`--json` prints the JSON answer itself. Errors go to stderr either
way, and stdout stays empty: a line naming the URL and the reply's
status, then the reply as Straum sent it, `{"errors": [...]}` with
`--json`.

A parameter's type is read from how it is written:

| Written | Sent as |
| --- | --- |
| `7`, `-7`, `+7`, `9223372036854775808` | A number, exactly as written but without a leading `+`, however many digits. |
| `20.5`, `-0.05` | A number, exactly as written: digits on both sides of the point. |
| `true`, `false` | A boolean. |
| `'7'`, `'20.5'`, `'true'` | The string inside the single quotes. |
| Anything else | A string, such as `Queens`, `2024-01-17T05:00:00Z`, `.5` or `007`. |

The string 7 is written `"'7'"`. An ask Straum can't answer prints the
reply's first line and each error, and exits with 1:

```text
$ straum ask 'SELECT trips FROM trips WHERE payment_type = $1
    AND bucket >= $2 AND bucket < $3' card 0 3600
straum: http://127.0.0.1:8080 answered "HTTP/1.1 400 Bad Request"
straum: payment_type is an integer, so it can't be the text "card"
```

## straum shell

```text
straum shell [--url URL] [--timeout SECONDS]
```

A prompt at the Straum at `--url`. It takes these commands:

| Command | Prints |
| --- | --- |
| `\d` | Every view, as `straum views` does. |
| `\d VIEW` | The view's `CREATE VIEW` statement as the spec wrote it, with the comments right above it. |
| `\rows VIEW [START [COUNT]]` | The rows PostgreSQL would give for the view: every measure by the bucket and every key, over the buckets held. `COUNT` rows, 1000 at most and by default, from row `START`, 0 by default. |
| `QUERY; PARAMETER...` | The answer to an ask, as `straum ask` does: the query, a semicolon, then the values of `$1`, `$2` and on. A value with spaces goes in single quotes: `'Staten Island'`. |
| `\?` | These commands. |
| `\q` | Nothing; it leaves, as the end of input does. |

```text
$ straum shell
Straum at http://127.0.0.1:8080. Tab completes; \? lists the commands, \q leaves.
straum> SELECT payment_type, trips FROM trips WHERE bucket >= $1 AND bucket < $2 GROUP BY payment_type; 2003-01-01T03:00:00Z 2024-02-01T06:00:00Z
payment_type | trips
-------------+--------
           0 |  140162
           1 | 2319047
           2 |  439191
           3 |   19597
           4 |   46628
5 rows, as of 2026-11-13T07:59:07.988040041Z
Time: 1.728 ms (in Straum: parse 0.370, answer 0.208, text 0.133, total 0.763)
```

### Entering a command

A command that starts with `\` is one line and runs at Enter. An ask
may take several lines, so a pasted query works. It ends at the line
holding its semicolon, so its parameters go on that line. Without
one, Enter starts another line, and a blank line sends the ask with no
parameters. The semicolon is the shell's: it never reaches Straum,
which refuses one at the end of an ask.

```text
straum> SELECT payment_type, trips
FROM trips
WHERE bucket >= $1 AND bucket < $2
GROUP BY payment_type; 2003-01-01T03:00:00Z 2024-02-01T06:00:00Z
```

Ctrl-C at the prompt drops the lines typed so far. While a command
runs, Ctrl-C ends the shell; the commands entered are still kept.

### Paging with \rows

Rows count from 0, and a negative `START` counts back from the end:
`\rows trips 1000 50` prints rows 1000 to 1049, `\rows trips -20` the
last 20. A `START` past either end is held at it. The last line says
how many rows the view has and, past the first, from which row they
print. `\rows` reads every cell of the view whichever rows it prints,
so on a large view it takes as long as an ask over all its buckets.

### Timing

At a terminal an ask and `\rows` end in a line of milliseconds. `Time`
is the whole request as the shell measured it, from connecting to the
reply's last byte. The parentheses hold the reply's
[`Server-Timing`](asks.md#the-answer) header, the time in Straum:
reading the ask, answering it, writing the table, and `total`. `\rows`
sends no ask to read, so its `parse` is 0. A failed command is not
timed.

### Completion and history

At a terminal, Tab completes by where the cursor is:

| After | Completes |
| --- | --- |
| `SELECT` | Keys and measures. |
| `FROM`, `\d`, `\rows` | Views. |
| `WHERE`, `AND` | A whole condition with the next free parameter. |
| `HAVING` | A selected measure, then a comparison. |
| The semicolon | The start or end of the buckets held. |

Tab and the dimmed hint read every line of the ask up to the cursor,
so `FROM` on one line still offers views on the next. Completion
offers what is likely next; Straum still checks the ask. A completed
word ends in a space. Where the candidates differ, the first Tab lists
them.

Each command is kept as it is entered, in
`$XDG_STATE_HOME/straum/history` when that variable holds an absolute
path, else in `~/.local/state/straum/history`. Without a home
directory, as in the image, none is kept. The last command that starts
as the one being typed shows dimmed past the cursor, and the right
arrow takes it; with none, a dimmed hint names the next parameter.
Ctrl-R searches the history. `NO_COLOR` turns off the dimming.

### On a pipe

With its input or output anywhere but a terminal, the shell prints no
prompt, completes nothing and times nothing, so a script gets the same
output each run:

```sh
printf '%s\n' '\d' '\rows trips' | straum shell
```

An ask takes lines as at a terminal, and the end of input ends one
too, so a file of asks with a blank line or a semicolon after each
reads as typed. Answers go to stdout. A failed command says why on
stderr and the next is read, as in psql. If any failed, the shell
exits with 1 after the last, saying how many.

## straum inspect

```text
straum inspect FILE
```

Reads the [save file](glossary.md#saved-state) `FILE` and prints each
part of it: the version, the file id, the HEADER fields, each section
and END (ADR-0026). It stops at the first problem and prints it with
its byte offset, section and save frame. It takes no flag.

The command only reads `FILE`. It does not lock or change the file, so
you can run it on a file that a running Straum holds. It reads no
variable and opens no connection. In a pod, run
`kubectl exec POD -- /straum inspect PATH`.

```text
$ straum inspect /data/straum.save
file:               /data/straum.save, 262 bytes
version:            1
file id:            11111111111111111111111111111111
LSN:                1/6B374800
redo point:         1/6B371000
timeline:           3
system identifier:  7312345678901234567
spec hash:          abababababababababababababababababababababababababababababababab
schema hash:        cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd
format fingerprint: 0123456789abcdef
section 0:          HEADER, critical, flags 0x1, 100 bytes at byte 28
  frames:           1 read, each CRC matches
section 1:          tag 7, unknown, optional, flags 0x0, 10 bytes at byte 156
  frames:           3 read, each CRC matches
END:                at byte 210, 2 sections, matches
problem:            none, the file is whole
```

| Line | Shows |
| --- | --- |
| `file` | The path and the length of the file in bytes. |
| `version`, `file id` | The layout version and the 16 random bytes of this save, in hex. |
| `LSN` to `format fingerprint` | The fields of HEADER. The spec hash, the schema hash and the fingerprint are in hex. |
| `section N` | The tag, `unknown` for a tag that this build does not know, critical or optional, the flags, the length and the byte where the section starts. This build knows HEADER, tag 2, the store, and tag 3, the snapshot time of a reload ([The file of straum run](save-file.md#the-file-of-straum-run)). |
| `frames` | The save frames read and the CRC result of each. `not whole` shows that the reader stopped in the section. |
| `END` | Where END starts, the sections that it counts, and whether it matches the sections. |
| `problem` | The first problem, or `none`. |

A damaged file shows the save frame that failed:

```text
section 1:          tag 7, unknown, optional, flags 0x0, 10 bytes at byte 156
  frames:           1 read, the CRC of frame 0 at byte 176 does not match
END:                not read
problem:            damaged file: the CRC of the frame does not match at byte 176, section 1, frame 0
```

The problem also goes to stderr, after the path. The exit code tells
the three types of problem apart:

| Code | Problem |
| --- | --- |
| 0 | None. The file is whole. |
| 1 | Straum cannot read the file: it does not exist, or the disk gave an error. |
| 4 | The file is damaged: a CRC, a length or END does not match. |
| 5 | The file has a layout that this build does not read: another version, an unknown critical tag or an unknown flag. This is not damage. |

The parts of the file before the problem show. A part after it shows
as `not read`.

## straum version

```text
straum version
```

Prints `straum` and its version. `--version` and `-V` do the same.

## straum help

```text
straum help [COMMAND]
```

Prints every command, a line each, with the exit statuses. With a
command, prints that command's flags, as `straum COMMAND --help` does.
`--help` and `-h` alone do the same as `help`.
