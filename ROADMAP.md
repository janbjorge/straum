# Roadmap

What Straum does not do yet, in the order we mean to take it. Decisions
live in [docs/adr/](docs/adr/); an item here names its record and goes
when it ships. An item under Parked says what would bring it back.

## Now: usage metering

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

## Next: agents

An agent can drive Straum through the `straum` command, the
`openapi.json` of the HTTP crate and `/llms.txt` (ADR-0023). These
steps remain:

1. Run `just agent-eval` against a model and record the score. The
   eval is in `bench/agent_eval.py`.
2. Add `straum check SPEC`, which runs the checks of `straum run`
   without a load.
3. Add `straum verify VIEW`, which compares a view with PostgreSQL.
4. Give each error a kind in `details`, only if the eval shows that
   agents need it.

## Parked

### A third-party PostgreSQL client

Straum's client is its own, about 1,400 lines on `postgres-protocol`
and `rustls` (ADR-0007). Surveyed on 2026-11-20:

- No released, established pure-Rust client reads the physical WAL.
  `tokio-postgres` has no replication; Materialize's fork has, from
  git only.
- `tokio-postgres` needs tokio inside `straum-pg`, behind functions that
  block, which `scripts/check-layers.py` refuses today.
- libpq does everything and needs a C compiler and OpenSSL, against
  ADR-0007 and ADR-0012.

Back when: a server asks for a sign-in Straum lacks and the fix below
is not enough; `tokio-postgres` ships replication; or a bug in the
client costs real time.

### Sign-in beyond SCRAM-SHA-256

Straum signs in with the Salted Challenge Response Authentication
Mechanism (SCRAM) or not at all. Managed servers also ask for a
password in the clear over TLS, which carries their identity tokens,
for SCRAM with channel binding, and old ones for MD5.
`postgres-protocol` has the functions; Straum doesn't call them.

Back when: a server Straum should follow asks for one.

### The TLS crypto

`rustls-graviola` keeps the build free of a C compiler (ADR-0012). It
calls itself very new, and aborts on a CPU without the instructions it
needs. `ring` and `aws-lc-rs` need a C compiler on Linux.

Back when: one of them builds without one, or graviola stops a start
on a server someone runs.

### An ask that pins each part of the rollup key

An ask can give each part of the rollup key with `=`. Then it reads at
most one cell in each bucket. The cell loop reads every cell of each
bucket that the ask covers, but each bucket has an index from cell key
to cell (`Cells::find`). The cell loop could find that one cell in the
index.

Back when: the cost benchmark (`just cost-bench`) shows that such an
ask spends its time on the cells of a bucket. Measure it first, then
find the cell in the index.

## Open in the records

- A reload of one table, and applying a large commit in pieces
  (ADR-0009).
- Percentile asks miss the 1 ms target; ADR-0005 lists the steps.
- Keeping the widest width for a time, and a sliding window
  (ADR-0010).
- One run for all subscriptions with the same ask, a list of the cells
  that each commit changed, and a resume from an LSN (ADR-0022).
- The subscription gap of 250 ms and the halves of turns and bytes are
  first values, until a bench sets the final values (ADR-0022).
