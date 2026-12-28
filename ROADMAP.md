# Roadmap

What Straum does not do yet, in the order we mean to take it. Decisions
live in [docs/adr/](docs/adr/); an item here names its record and goes
when it ships. An item under Parked says what would bring it back.

## Now: the launch

A billing service, for example Stripe Meters, Lago or OpenMeter,
charges each account for its usage. Many apps write a row for each use
into their own tables. Straum can keep the sums of these rows and give
them to the billing service. The binary needs no change for this. An
ask with the bounds of a month reads the day buckets of the view.

The guide page `docs/src/use-cases/usage-metering.md` shows the asks.
These steps remain:

1. Write a Python script, run with uv. The script asks Straum for the
   sum of each account in the last hour and sends it to Stripe Meters.
   It uses the usage events that `just usage-events` makes from the
   Azure Functions trace.
2. Find out if users want this. Show it in a Show HN post and in a
   Railway template.

## Now: the reload mode

`straum run`, `straum check` and `straum plan` take
`--reload-every` (ADR-0028), and a restart serves the save file. The
reload mode replaced the physical stream (ADR-0008), which is removed.
This step remains:

1. A time bound of the load, so that a round reads only the rows that
   the store keeps. This step needs "keeping the widest width for a
   time" first (ADR-0010). The widest width keeps every bucket, so
   each load needs each row.

## Next: the frame of an answer

An answer is a frame: the columns, then the rows (ADR-0025). Each
column has a name, a role and a type. These steps remain:

1. Find out if the domain knows the PostgreSQL type of each measure,
   for example `avg` of an `int` or a percentile.
2. Give `AnswerColumn` its role and its type. Give the type of each
   key and each measure to the views of `/views`.
3. Send `columns` before `rows` in `/ask` and in the `rows` event
   of `/subscribe`. Change `openapi.json` and the guide in the same
   commit.

## Then: a client for a dashboard tool

A client for one dashboard tool, for example a Grafana data source
plugin. The client lives in its own repository and reads only
`/views` and the frame (ADR-0025). No crate names the tool.

Start it only when users of the launch ask for a dashboard tool.

## Parked

### Agents

An agent can drive Straum through the `straum` command, the
`openapi.json` of the HTTP crate and `/llms.txt` (ADR-0023). These
steps remain:

1. Add `straum verify VIEW`, which compares a view with PostgreSQL.
2. Give each error a kind in `details`, only if use shows that agents
   need it.

Back when: the launch shows that users drive Straum with an agent.

### The PostgreSQL wire protocol

A tool that speaks the PostgreSQL wire protocol could ask Straum with
no client of its own. Such a tool writes SQL with literals, and
ADR-0005 refuses a literal. The protocol would be a new adapter crate
beside `straum-http` (ADR-0025).

Back when: users need a tool that has no client, and ADR-0005 allows
the literals of that tool.

### An ask that pins each part of the rollup key

An ask can give each part of the rollup key with `=`. Then it reads at
most one cell in each bucket. The cell loop reads every cell of each
bucket that the ask covers, but each bucket has an index from cell key
to cell (`Cells::find`). The cell loop could find that one cell in the
index.

Back when: the cost benchmark (`just cost-bench`) shows that such an
ask spends its time on the cells of a bucket. Measure it first, then
find the cell in the index.

### A DSN that names its own `application_name`

Straum sets `application_name` to `straum` after the DSN, so a DSN
cannot name its connections. libpq has `fallback_application_name`,
which it sends only when nothing sets `application_name`. With it, a
DSN could give its own name. The check of `synchronous_standby_names`
(`crates/straum-pg/src/catalog/mod.rs`) would then read the name of
the connection, not the constant `straum`.

Back when: a user asks for a name of their own in `pg_stat_activity`.
Then read the name of the connection from the server in the check.

### A cancel request at a stop

At a stop, Straum shuts the socket of each connection, and `PQfinish`
sends Terminate. A cancel request (`PQcancel`) before that would end a
query that runs on the server at once.

Back when: `pg_stat_activity` shows a query of Straum's that runs on
after a stop.

### A password file from a Secret in the chart

The chart gives Straum the DSN only, as `STRAUM_DSN` from a Secret
(`deploy/helm/straum/values.yaml`). A Secret that the chart mounts as
the password file would keep the password out of the DSN. libpq reads
that file only when its group and others have no access to it.

Back when: a user asks to keep the password out of the DSN.

### An ask that waits for its write

A client that needs its own write reads `caught_up` from `/status`,
then asks
([Seeing your own write](docs/src/asks.md#seeing-your-own-write)). The
two requests must reach the same Straum. An `after` field could hold
the ask until `caught_up` is at that LSN, and then answer. Then one
request is enough, on any Straum. The field changes the API, so it
needs an ADR.

Back when: a user runs more than one Straum behind one address and
needs their own write in the answer.

### More than one Straum

Each pod makes its own slot, uses one WAL sender and loads each table
in full. research/REPLICAS.md gives two steps. First, a new pod seeds
from the save of a ready peer, then streams from PostgreSQL. A deploy
then has no full load and no gap in answers. Second, one leader holds
the only slot, and the other pods stream its commits. Do the first step
before the second.

Back when: one pod cannot serve the asks at a measured rate, a user
needs a Straum that stays up when a pod stops, or the gap in answers
at a deploy is a problem.

### The flags of the logical mode in the reload mode

The reload mode takes `--publication`, `--max-retained-wal` and
`--max-transaction-rows`, and ignores them. These flags apply only
to the logical mode. Decide later if the reload mode refuses them, as
the logical mode refuses `--save-dir`.

Back when: a user sets one of these flags in the reload mode and
expects it to have an effect.

## Open from the security audit

An audit on 2026-12-18 found these. The full text is in the git history
of `SECURITY-AUDIT.md`.

- A body of 1 MiB for `/ask` or `/subscribe` can use many times its size
  while Straum parses it. The budget for answers counts only the raw
  bytes. This item is on hold, because a limit on the count of parameters
  goes against the rule of no caps.
- Many idle connections to the health port can make `/livez` fail, and
  then the kubelet starts the pod again. The chart value
  `networkPolicy.enabled` keeps other pods away from that port, but it is
  off by default.
- Straum gives one warning for `sslmode` `prefer` or `allow`, and does
  not refuse them. It sets no `require_auth`, so a machine between can
  ask for the password as plain text.
- `load.sql` runs `schema.sql` with `\i`, and does not check its lines. A
  source that is not trusted can run a shell command on the loading host.
- The quick start and `docs/compose/try.yaml` use files from `main` and
  images with no digest.
- `try.yaml` gives the DSN in the environment, so `docker inspect` shows
  the password.
- The build stage of the `Dockerfile` installs `make` and `perl` with no
  version.

## Open in the records

- A reload of one table, and applying a large commit in pieces
  (ADR-0009).
- Percentile asks miss the 1 ms target; ADR-0005 lists the steps.
- Keeping the widest width for a time, and a sliding window
  (ADR-0010).
- A touch for each key value, a part after a dim change or of an ask with
  an open end, and states that share their rows in pieces (ADR-0024).
- A resume from an LSN, and admission by the measured time of each run
  (ADR-0022).
