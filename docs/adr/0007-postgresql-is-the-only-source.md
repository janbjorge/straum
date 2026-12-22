# ADR-0007: PostgreSQL is the only source

Status: Accepted 2026-11-10; revised 2026-12-22

## Context

`tokio-postgres` has no replication mode, and `supabase/etl` owns the
slot and the copy. Straum's own client on `postgres-protocol`, about
1,400 lines with its TLS, signed in with SCRAM-SHA-256 or trust only.
It had no password file, service file, client certificate or Unix
socket, and each was more code to own. The first load ran one
`GROUP BY` per fact in PostgreSQL. It hashed the whole table there,
could spill and ran spec text on the server. It came back as text,
9.4 s on the taxi month. Taking a row out of a cell needs the old row.
A Parquet feed once saved the benchmark a minute, at the cost of two
crates, a second binary, an unauthenticated socket and a manifest
format.

## Decision

`straum-pg` connects through libpq, PostgreSQL's own C client, built
from source and linked static (`straum-libpq`). libpq does the
connection, the sign-in, TLS, the queries and the copies; Straum
decodes pgoutput v1 and binary `COPY` itself. Its own client
was dropped on 2026-12-01. The slot is temporary.
It exports its snapshot, and a plain connection takes that up and
reads the catalog and the first load in it, so load and stream meet at
one point. The slot's connection starts streaming only once the
snapshot is taken up, since PostgreSQL keeps it only until that
connection's next command; from then on the stream thread reads beside
the load. Another plain connection reads
the WAL position. Until 2026-11-23 the load ran on the slot's own
connection, in a transaction that used its snapshot, and nothing read
the slot until the last load.

A start runs from one `Source::open` to the next, or to the end of the
process. Each open makes a new slot and a new snapshot.
`straum check` is a start of its own. The first connection of a start
picks the server. libpq picks it from a list of hosts, the addresses of
a host name or `load_balance_hosts=random`. Each later connection of
the start gets keys after the DSN that keep it on that server.

The keys are `host`, `port`, `hostaddr` and
`load_balance_hosts=disable`. `host` is the name or the socket
directory that the DSN gives, so TLS and the password file check that
name. `hostaddr` is the IP address that the first connection reached.
An IPv6 link-local address gets no `hostaddr`: libpq gives it without
its zone, and a connection to it needs the zone. `host` and
`load_balance_hosts=disable` then keep the connection on its host.

The snapshot, the slot, the watchdog and each reading of the WAL thus
see one server. The keys hold for one start, so a second open, as in
the tests, picks again. In production a process opens once: any
failure ends it (ADR-0009).

A load is `COPY (SELECT <columns> FROM <table>) TO STDOUT (FORMAT
binary)` per dim and per fact table. One copy of a fact table carries
each column any of its views reads, once; Straum hands each view its
own columns and groups the rows. A copy per view was dropped on
2026-11-22: PostgreSQL 18 took 1802 ms to send the taxi month once for
each of the benchmark's two views, and 1304 ms to send the columns of
both once. A table read as a dim and as a fact table is still copied
for each, since dims load first. A reader thread decodes batches of
8192 rows or a quarter of `--max-stream-memory` bytes, four in flight; each width fills on its own thread. The
snapshot commits right after the last load.

Every table a spec names, fact or dim, has `REPLICA IDENTITY FULL` and
is named in the publication, `FOR TABLE`; `straum plan` prints both and every
start checks them, naming the fix. Updates and deletes apply from the old row the
WAL carries; truncate empties the cells or the projection. No table
needs a primary key, and there is no `key` or `append` option.

A publication `FOR TABLES IN SCHEMA` or `FOR ALL TABLES` is refused. `SET
UNLOGGED` or `SET SCHEMA` takes a table out of it and back with no write
to its rows, and a change made between does not come. A version of the
`pg_class` row was rejected: `TRUNCATE` writes that row too.

`publish_via_partition_root` is refused too: a spec table attached to a
published root sends its changes as the root's.

PostgreSQL is the only source: `straum-pg` is the one adapter behind
`Source`, and `straum` the one binary. Demos and benchmarks run on a
throwaway PostgreSQL holding the taxi trips, through `bench/taxi.py`.

Straum runs on PostgreSQL 17 and newer. The start check refuses older
servers, naming the
floor. CI runs 17, 18 and
19, picked by `STRAUM_TEST_POSTGRES`; locally 18.
Tests start PostgreSQL with `docker compose`, one project per test,
so each server has its own network and container name.
16 was dropped: it logs prune and vacuum as separate records, a second
parser for the physical stream (ADR-0008).

## Consequences

- A list of hosts gives a failover at a restart, never within a start.
  A start whose server takes no more connections fails (ADR-0009).
  `hostaddr` makes libpq name the address in the errors of a later
  connection, not the host name.
- Straum can't clear a list of `hostaddr` values in the DSN. A start
  whose first connection goes over a Unix socket or to a link-local
  address then fails at its next connection.
- The build compiles libpq and OpenSSL from C, and stays static
  (ADR-0012). Straum owns only the protocol work on bytes: binary
  `COPY`, pgoutput and keepalives (ADR-0002). Each sign-in
  method of libpq works but two: GSSAPI and OAuth. `pq-src` defines no
  `ENABLE_GSS` and builds no libcurl for OAuth. The DSN is any
  connection string of libpq's. libpq takes each key that it leaves
  out from its variables, a service file, the password file or its
  defaults, as for psql.
- `Conninfo::resolve` in `straum-libpq` reads what libpq would sign in
  with, and opens no connection. It adds
  `max_protocol_version=straum-resolve`, which libpq refuses after it
  reads the password file and before it opens a socket. The libpq
  documentation does not describe that order: it comes from libpq's
  code. `resolve_opens_no_connection` and
  `resolve_reads_the_string_then_the_password_file` fail when a release
  of libpq changes the order. Run them after each update of `pq-src`.
- libpq keeps no SQLSTATE for a start that failed. So the retry for
  PostgreSQL 16, without `transaction_timeout`, looks for the name of
  that setting in libpq's error text (`crates/straum-pg/src/wire.rs`).
  If the error text does not name the setting, Straum does not retry.
  The error then does not say that the server is too old.
- Each connection sends one `SET` of `DateStyle` and `TimeZone` after
  the start. That is one round trip more than Straum's own client,
  which sent them as startup settings. libpq sends `PGDATESTYLE` and
  `PGTZ` as startup settings after `options`, so they win over the
  settings in `options`.
- libpq did not make the load slower. In the load step of
  `just taxi-month` on one Mac, the taxi month loaded in 3.000 s through
  libpq and in 3.167 s through Straum's own client, the mean of 3 runs.
- A load holds about 1.2 MB per column beside the store. The taxi month
  loads in 1.9 to 2.0 s; PostgreSQL alone copies it out in 1.4 s.
  Nothing from the spec runs in PostgreSQL.
- A load holds `AccessShareLock` and pins xmin until its snapshot
  commits; held longer, it blocked a test's `ALTER TABLE`.
- The load takes one plain connection more while it runs, which a
  role's `CONNECTION LIMIT` must leave room for. The stream confirms
  all the WAL it reads during the load, the commits held in memory.
- `FULL` adds WAL on `UPDATE` and `DELETE` only. A row's identity is
  the whole row, so a dim row held twice comes out once per delete.
- From 19 a logical slot turns on decoding under `wal_level = replica`
  (PostgreSQL `67c20979ce7`); the start check reads
  `server_version_num` and accepts `replica` there.
- Docker with Compose is the one thing tests need beside Rust, and
  no crate drives it. A newer release's
  quirk is found by CI, not a user. A server still on 16 can't run
  Straum.
- A benchmark of Straum alone loads the trips into PostgreSQL first,
  about a minute.
- Start details that the design page once held. After the DSN, Straum
  adds the `host` and `port` of the first connection, and
  `load_balance_hosts=disable`. It adds the address as `hostaddr` too,
  unless that address is IPv6 link-local. With `--save-dir` the first
  connection is that of `Source::origin`, else that of `Source::open`.
- When PostgreSQL makes no slot within the wait of the start,
  `slot_wait` names the open transactions and ends the session of the
  slot. `hold_tables` waits at most 5 s for each lock and names the
  tables that hold one longer. A table rewritten after the snapshot fails
  the start, since its new file reads empty in the snapshot.
- `Source::open` returns the snapshot's time, its `now()`. The writer
  advances the new store to it before any table loads. A time more than
  one day ahead of the clock of Straum moves no horizon.
- Before the first copy the writer reads `pg_class.reltuples` (-1 for a
  table never analysed) and `pg_relation_size` in the snapshot. A dim
  load stops before the batch that takes its count past
  `--max-dim-rows`. A load hands rows over in batches of 8,192 rows or a
  quarter of `--max-stream-memory` bytes, and each width adds a batch on a
  thread of its own.
- The stream thread counts the bytes and changes of a commit before it
  queues it, and the writer subtracts them with no new scan. While the
  tables load, only `--max-stream-memory` bounds the queue. From the first
  `Stream::next` it holds at most 64 commits, 200,000 changes or
  `--max-stream-memory` bytes, and an empty queue takes one commit of any
  size. The thread confirms what it read every second, so the server does
  not end the stream at `wal_sender_timeout`.
- A DSN may list hosts, give a host name with several addresses or set
  `load_balance_hosts=random`. Straum keeps all connections of a start
  on the server that the first one reaches. After the DSN, each later
  connection gets the `host` and `port` of that server, its IP address
  as `hostaddr`, and `load_balance_hosts=disable`. `host` keeps the name
  that the DSN gives, so `verify-full` and the password file check that
  name. The other keys of the DSN stay, `target_session_attrs` among
  them, and Straum's four keys come last.
- A Unix socket has no `hostaddr`, and an IPv6 link-local address gets
  none, because libpq gives it without its zone. Such a connection stays
  on its host and takes the first of its addresses that answers. Straum
  cannot clear a list of `hostaddr` values in the DSN.
- libpq writes the warning about a password file that others can read
  to stderr. Straum reads the keys through libpq before each connection,
  so the warning comes twice for each connection.
