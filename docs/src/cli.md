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

`straum COMMAND --help` prints a command's flags with their defaults.
`-h` works too, before a `--`.

A flag takes its value as the next word or after `=`. A word that starts with
`-` is a flag, up to a `--`. After a `--`, Straum takes a spec or a query as
written, as in `straum run -- -spec.sql`. Give each flag at most once.

A flag for seconds, rows or bytes takes a whole number above 0. A byte
count may end in `Ki`, `Mi`, `Gi` or `Ti`, powers of 1024.

`straum run` also reads each flag from a variable. The name is
`STRAUM_` and the flag in capitals, with `_` for `-`: `--max-lag` reads
`STRAUM_MAX_LAG`. A flag on the line wins. An empty variable is unset.
A bad value is a command line error that names the variable.

Straum ignores each other `STRAUM_` name, such as the `STRAUM_PORT` that
a Kubernetes Service can add to a pod. It ignores `STRAUM_SAVE_DIR`
without `--reload-every`. `straum plan` and `straum check` read only
`STRAUM_DSN`.

## Reaching a running Straum

`status`, `views`, `ask` and `shell` take these flags.

| Flag | Default | Meaning |
| --- | --- | --- |
| `--url URL` | `STRAUM_URL`, else `http://127.0.0.1:8080` | Where Straum serves HTTP, as `http://HOST:PORT`. The port is required and a user name is not allowed. An empty `STRAUM_URL` counts as unset. |
| `--timeout SECONDS` | `10` | How long each request may take, from 1 to 86400. |

The URL reaches Straum directly: plain HTTP, no TLS, and no proxy that
rewrites the reply into chunks. When nothing answers, the error ends
with `try: --url URL, or set STRAUM_URL`. One `--timeout` covers
connecting, sending and reading.

## Exit status

| Code | Meaning |
| --- | --- |
| 0 | Done. |
| 1 | Failed. |
| 2 | The command line is wrong; `straum` alone prints the help and exits with 2 too. |
| 3 | Straum is not ready yet, or busy. |
| 4 | `straum inspect` found a damaged save file. |
| 5 | `straum inspect` found a save file of a layout that this build does not read. |

`status` exits with 3 while `/status` says not ready. `views` and `ask`
exit with 3 only while Straum loads or is busy ([Errors](asks.md#errors)).
A script waits on 3 and tries again; the other failures need a change
first. `straum run` exits with 1 on any failure, for whatever runs it to
start it again ([States](deploy.md#states)).

## straum run

```text
straum run FILE [flags]
straum run FILE --reload-every SECONDS [flags]
```

It loads every table that the [spec](spec.md) in `FILE` names, follows their
changes and answers [asks](asks.md) over HTTP.

| Flag | Default | Meaning |
| --- | --- | --- |
| `--listen ADDRESS` | `127.0.0.1:8080` | Where to serve HTTP. The default reaches this host only ([Who can ask](deploy.md#who-can-ask)). |
| `--health-listen ADDRESS` | Off | Where to serve `/livez`, `/readyz` and `/status` alone ([Connections](deploy.md#connections)). |
| `--allow-hosts NAME:PORT,...` | On loopback its names, else any | The only `Host` names a request may use, each with the client's port, `localhost:8080` say. Any other gets 421 ([Who can ask](deploy.md#who-can-ask)). |
| `--reload-every SECONDS` | Off | Read every table again on this interval, in place of the [logical stream](how-it-works.md#the-logical-stream): the [reload mode](how-it-works.md#the-reload-mode). Whole seconds from 1 to 86400. The role needs only `SELECT` ([Reload mode](postgresql.md#reload-mode)). `--max-retained-wal`, `--max-transaction-rows` and `--publication` have no effect then. |
| `--publication NAME` | `straum` | The publication `straum plan` made. |
| `--dsn-file FILE` | `STRAUM_DSN_FILE`, else `STRAUM_DSN`, else none: libpq's variables, service file and defaults, as for psql | A file holding the [data source name (DSN)](postgresql.md#2-connect). An empty file fails. |
| `--max-lag SECONDS` | `30` | How far behind PostgreSQL before `/readyz` turns off. The minimum is 2. With `--reload-every`, it must be longer than the interval ([Reload mode](deploy.md#reload-mode)). |
| `--max-retained-wal BYTES` | `4Gi` | WAL retained for the slot before Straum stops ([watchdog](postgresql.md#what-straum-costs-the-server)). |
| `--max-transaction-rows ROWS` | `100000` | Rows one transaction may change in the spec's tables before Straum [stops](how-it-works.md#following) ([Large transactions](deploy.md#large-transactions)). |
| `--max-answer-rows ROWS` | `100000` | Rows an ask may get. An ask with more is [refused with 400](asks.md#errors). |
| `--max-stream-memory BYTES` | `1Gi` | Commits Straum may hold ahead of the writer. Past it, Straum [stops](how-it-works.md#following) while the tables load. A transaction with more bytes stops Straum too ([Large transactions](deploy.md#large-transactions)). Without `--max-memory`, it also bounds ask bodies, unsent answers and subscriptions ([Connections](deploy.md#connections)). Then the memory on top of the cells can be up to three times the limit. |
| `--max-dim-rows ROWS` | `5000000` | Rows one [dim](how-it-works.md#dims) may hold. A dim past this stops Straum while it loads. The check uses the estimate of PostgreSQL, and the load counts the rows. Straum does not check a dim that grows after the load. |
| `--max-memory BYTES` | Off | Resident memory Straum may hold before it [stops](deploy.md#states). Set it under the memory limit of the pod or host ([Kubernetes](deploy.md#kubernetes)). A quarter of it bounds ask bodies, unsent answers and subscriptions ([Connections](deploy.md#connections)). |
| `--save-dir DIRECTORY` | Off | Only with `--reload-every`: the directory of the [save file](save-file.md#the-file-of-straum-run). A start serves its store when each check passes, else it loads in full ([A start in the reload mode](save-file.md#a-start-in-the-reload-mode)). |

These command lines are errors, and exit with 2:

```text
--reload-every takes whole seconds from 1 to 86400, not "0"
--max-lag must be longer than --reload-every
--save-dir takes --reload-every: the logical stream saves nothing
```

It logs to stderr, and each line starts with `straum: `. The lines name the
address, then each table to load with its estimated rows and size. Next they
name each dim and the views of each fact table as they finish loading, then
say that it streams. `unknown rows` marks a table that neither `ANALYZE` nor
`VACUUM` has read. A failure logs a line per problem and exits with 1.

With `--save-dir`, a start says if it serves the save or loads in full,
and why, and each save says its LSN. With `--reload-every`, each round
logs `opened a snapshot` in place of `opened a stream`. A failed round
logs `the reload failed, and Straum serves the store at` and keeps the
served store ([Reload mode](deploy.md#reload-mode)).

On SIGTERM, SIGINT or SIGHUP it stops accepting, finishes the asks in
flight for at most 10 seconds and exits. A second signal ends that wait
at once.

## straum plan

```text
straum plan FILE [flags]
straum plan FILE --reload-every SECONDS [flags]
straum plan FILE... --copy DIR
straum plan FILE... --tables
```

It prints the [setup SQL](postgresql.md#1-run-the-setup-sql) for the spec in
`FILE`. If the spec has an error, it prints what is wrong and exits with 1.
`--copy` and `--tables` take several specs. If two specs read a table, the
table comes once, with the columns both read.

| Flag | Default | Meaning |
| --- | --- | --- |
| `--reload-every SECONDS` | | The setup of the [reload mode](postgresql.md#reload-mode): the role and its grants only. |
| `--publication NAME` | `straum` | The publication to make; give `straum run` the same name. |
| `--role NAME` | The user that libpq signs in as, when a DSN is set or one of `PGHOST`, `PGHOSTADDR`, `PGPORT`, `PGDATABASE`, `PGUSER`, `PGPASSWORD`, `PGPASSFILE` and `PGSERVICE`; else `straum` | The role `straum run` connects as. |
| `--dsn-file FILE` | `STRAUM_DSN`, else libpq's variables and service file | Straum reads the files and opens no connection. The user that libpq signs in as gets libpq's password as a SCRAM-SHA-256 verifier. Another role gets a `\password` line. |
| `--copy DIR` | | Write `export.sql` and `load.sql` into `DIR` instead of the SQL. No DSN is read. |
| `--tables` | | Print the tables the specs name, one per line, quoted, for `pg_dump -t`. No DSN is read. |
| `--out FILE` | stdout | Write the SQL, or the tables, to this file, with mode 0600, because the SQL can hold a password hash. |

`--copy` goes with neither `--tables` nor `--out`. Neither goes with
`--reload-every`, `--publication`, `--role` or `--dsn-file`: Straum
refuses the line.

### Copying the tables

`--copy DIR` writes two psql scripts into `DIR` and prints the commands
that run them. Straum reads no database; psql connects.

```sh
straum plan usage.sql --copy copy
psql "$SOURCE" -f copy/export.sql
psql "$DESTINATION" -f copy/load.sql
```

`export.sql` runs in one read-only repeatable-read transaction and needs
`SELECT` on the columns the specs read. It checks every column first and
stops, and it names each column that it cannot copy. It cannot copy a table or
column that the source lacks, or one that the role cannot read. It cannot copy
a type that is neither built in nor an enum. It cannot copy a table that a row
security policy would filter.

Then it writes `schema.sql` and one CSV per table. A table locked for more
than 5 s stops it.

`load.sql` creates the tables, loads the CSVs in one transaction and
runs `ANALYZE`. Indexes, keys and defaults stay behind. It runs
`schema.sql` with `\i`, and a `\!` line there runs a shell command on
the loading host. Run `load.sql` only with a source that you trust. The
first error stops either script, and psql exits with 3. `-v dir=PATH`
points them at another directory.

## straum check

```text
straum check FILE [flags]
straum check FILE --reload-every SECONDS [flags]
```

It runs the checks of a `straum run` start, then exits. It makes no slot and
loads no rows ([What Straum checks at
start](postgresql.md#what-straum-checks-at-start)). Without `--reload-every`,
it also opens a replication connection, which fails for a role without
`REPLICATION`. It logs each problem and exits with 1, or prints one line and
exits with 0. A start can still fail after a check passes.

| Flag | Default | Meaning |
| --- | --- | --- |
| `--reload-every SECONDS` | | Check for the [reload mode](postgresql.md#reload-mode). |
| `--publication NAME` | `straum` | The publication `straum run` reads. |
| `--dsn-file FILE` | `STRAUM_DSN`, else none: libpq's variables, service file and defaults, as for psql | The DSN `straum run` connects with. An empty file fails. |

## straum status

```text
straum status [--url URL] [--timeout SECONDS] [--json]
```

It prints what the Straum at `--url` has done, from its `GET /status`.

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
| `applied` | The last commit applied and when it committed. The time is unknown at the position where the stream started, and in the [reload mode](how-it-works.md#the-reload-mode). |
| `as of` | The `as_of` that answers carry. |
| `lag`, `WAL retained` | Against `--max-lag` and `--max-retained-wal`. On a quiet server the lag runs ahead of `applied`. The reload mode holds no WAL. |
| `applying` | Commits and changes applied each second. With `lag`, it tells a Straum that catches up from one that falls behind. |
| `memory` | Resident memory at the last reading, against `--max-memory`. |
| `last save`, `save error` | Only with `--save-dir`: the last good save, and why and when the last save failed. A failed save does not change `ready`. |
| `version` | The version of the Straum serving, as [`straum version`](#straum-version) prints it. |

It exits with 3 while `ready` is no, so a script can wait for Straum:

```sh
until straum status > /dev/null; do sleep 1; done
```

`--json` prints the same facts as one JSON object, null where unknown, as
`GET /status` sends with `Accept: application/json`
([endpoints](asks.md#endpoints)). The lines may change, so a script reads
the JSON:

```sh
straum status --json | jq -e .ready
```

## straum views

```text
straum views [--url URL] [--timeout SECONDS] [--json]
```

It prints every view of the Straum at `--url` and how much of it Straum holds,
from its `GET /views`.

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
| `buckets` | The bucket widths the view keeps, each with its [cells](how-it-works.md#cells). A width [kept for a time](spec.md#keeping-a-width-for-a-time) also shows its horizon. |
| `holds` | The cells at the narrowest width, then the range of every bucket the view holds, which an ask without bounds reads. A few trips carry a wrong year, hence 2002. |
| `keys` | Every name an ask may group or filter by, with the type a parameter for it must have. |
| `measures` | The names an ask may select after the keys. |
| `asked as` | The keys of the views that read a dim's columns. An ask names a view, never a dim. |

While Straum loads the tables, the command prints `not ready: ` and why, and
exits with 3. `--json` prints the same facts as `GET /views` sends with
`Accept: application/json`, without the cells and the dims.

## straum ask

```text
straum ask [--url URL] [--timeout SECONDS] [--json] QUERY [PARAMETER...]
```

It sends `QUERY` to the Straum at `--url` and prints the answer as a table.
Put flags before the query. Every word after it is a parameter, the value of
`$1`, `$2` and on, `-h` and negative numbers included. A query that starts
with `-` follows a `--`.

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

The table holds what the [JSON answer](asks.md#the-answer) holds. Text has no
quotes, and a null prints as `null`. The text `null` prints as `\null`. Straum
prints a backslash, each control character and each text mark as JSON writes
them, `\\`, `\n` or `\u001b`. So data cannot break a line or reach the
terminal as an escape sequence. At a terminal, `straum` also writes each other
control character of a server reply as `\xNN`.

`--json` prints the JSON answer itself. Errors go to stderr and stdout
stays empty: the URL and the status of the reply, then the reply as
Straum sent it.

Straum reads the type of a parameter from how you write it:

| Written | Sent as |
| --- | --- |
| `7`, `-7`, `+7`, `9223372036854775808` | A number, exactly as written but without a leading `+`, however many digits. |
| `20.5`, `-0.05` | A number, exactly as written: digits on both sides of the point. |
| `true`, `false` | A boolean. |
| `'7'`, `'20.5'`, `'true'` | The string inside the single quotes. |
| Anything else | A string, such as `Queens`, `2024-01-17T05:00:00Z`, `.5` or `007`. |

Write the string 7 as `"'7'"`. If Straum can't answer an ask, the command
prints the first line of the reply and each error, and exits with 1:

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

It opens a prompt at the Straum at `--url`. The prompt takes these commands:

| Command | Prints |
| --- | --- |
| `\d` | Every view, as `straum views` does. |
| `\d VIEW` | The view's `CREATE VIEW` statement as the spec wrote it, with the comments right above it. |
| `\rows VIEW [START [COUNT]]` | The rows PostgreSQL would give for the view: every measure by the bucket and every key. `COUNT` rows, 1000 at most and by default, from row `START`, 0 by default. A negative `START` counts from the end. |
| `QUERY; PARAMETER...` | An ask, as `straum ask` does: the query, a semicolon, then the values of `$1`, `$2` and on. Quote a value with spaces: `'Staten Island'`. |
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

### In the shell

A command that starts with `\` is one line. An ask may take several lines. It
ends at the line with its semicolon, so its parameters go on that line. A
semicolon in a single-quoted string is part of the ask.

A blank line sends an ask with no parameters. The semicolon is the shell's,
and Straum refuses one at the end of an ask. Ctrl-C at the prompt drops the
lines that you typed.

At a terminal, an ask and `\rows` end in a `Time` line. It shows the time of
the whole request, then in parentheses the
[`Server-Timing`](asks.md#the-answer) of the reply, which is the time in
Straum. `\rows` reads every cell of the view, so on a large view it takes as
long as an ask over all its buckets.

Tab completes keys, measures and views, by the position of the cursor. It also
completes a whole condition with the next free parameter, a `HAVING`
comparison, and the start or end of the buckets held. The right arrow takes
the dimmed hint and Ctrl-R searches the history. The shell keeps the history
in `$XDG_STATE_HOME/straum/history` when that variable holds an absolute path,
else in `~/.local/state/straum/history`. Without a home directory, as in the
image, it keeps none. `NO_COLOR` turns off the dimming.

### On a pipe

If input or output is not a terminal, the shell prints no prompt, completes
nothing and times nothing. So a script gets the same output each run:

```sh
printf '%s\n' '\d' '\rows trips' | straum shell
```

An ask takes lines as at a terminal, and the end of input ends one.
Answers go to stdout. A failed command says why on stderr and the shell
reads the next, as psql does. If any failed, it exits with 1 after the
last.

## straum inspect

```text
straum inspect FILE
```

It reads the [save file](glossary.md#saved-state) `FILE` and prints each part
of it (ADR-0026). It stops at the first problem and prints it with its byte
offset, section and save frame. It takes no flag, reads no variable and opens
no connection. It does not lock or change `FILE`, so it can read a file that a
running Straum holds.

```text
$ straum inspect /data/straum.save
file:               /data/straum.save, 254 bytes
version:            2
file id:            11111111111111111111111111111111
LSN:                1/6B374800
timeline:           3
system identifier:  7312345678901234567
spec hash:          abababababababababababababababababababababababababababababababab
schema hash:        cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd
format fingerprint: 0123456789abcdef
section 0:          HEADER, critical, flags 0x1, 92 bytes at byte 28
  frames:           1 read, each CRC matches
section 1:          tag 7, unknown, optional, flags 0x0, 10 bytes at byte 148
  frames:           3 read, each CRC matches
END:                at byte 202, 2 sections, matches
problem:            none, the file is whole
```

| Line | Shows |
| --- | --- |
| `file`, `version`, `file id` | The path with its length, the layout version and the 16 random bytes of this save, in hex. |
| `LSN` to `format fingerprint` | The fields of HEADER. |
| `section N` | The tag, critical or optional, the flags, the length and the start byte. `unknown` marks a tag that this build does not know ([The file of straum run](save-file.md#the-file-of-straum-run)). |
| `frames` | The save frames read and the CRC result of each. |
| `END` | Where END starts, the sections that it counts, and whether it matches them. |
| `problem` | The first problem, or `none`. |

The problem also goes to stderr, after the path. The exit code tells
the types of problem apart ([Exit status](#exit-status)). A part after the
problem shows as `not read`.

## straum version

```text
straum version
```

It prints `straum` and its version. `--version` and `-V` do the same.

## straum help

```text
straum help [COMMAND]
```

It prints every command with the exit statuses, or the flags of one command,
as `straum COMMAND --help` does.
