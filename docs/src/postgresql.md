# Setting up PostgreSQL

Straum needs PostgreSQL 17 or newer, self-hosted or managed, and no
extension; its tests run on 17, 18 and 19. It connects as a role that
is not a superuser. A table owner runs the setup SQL, and a superuser
or the managed service gives the role replication. The [reload
mode](#reload-mode) needs no replication.

`--wal` picks the stream. `straum run` needs it or `--reload-every`,
and so does `straum plan` when it prints the setup SQL.
Logical decoding reads changes through a publication; the physical
write-ahead log (WAL) reads the WAL itself. The server's `wal_level`
decides which it can serve:

```sql
SHOW wal_level;
```

Pick a stream it serves, or change the setting, which takes a restart.
A managed service sets it through its own parameter ([Managed
services](#managed-services)):

| `wal_level` | `--wal logical` | `--wal physical` |
| --- | --- | --- |
| `logical` | Yes | Yes |
| `replica`, the default | From 19. On 17 and 18, set `logical` first | Yes |
| `minimal` | Set `logical` first | Set `replica` first |

What else each stream needs:

| | `--wal logical` | `--wal physical` |
| --- | --- | --- |
| Setup SQL | A role, `SELECT`, a publication and `REPLICA IDENTITY FULL` | A role, `SELECT` and one `GRANT EXECUTE` |
| Where | Any server, managed ones included | Not RDS or Aurora, which give no role a physical stream. Not shown to work on Cloud SQL or Azure ([below](#physical-wal-on-a-managed-service)) |
| Generated columns | Stored ones from 18, once the publication sets `publish_generated_columns = stored`; none on 17 | Stored ones |

Both give the same commits; the tests check that on a server running
both.

### Physical WAL on a managed service

On Amazon RDS and Aurora, the
[main user](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/Appendix.PostgreSQL.CommonDBATasks.Roles.rds_superuser.html)
is not a superuser and has no `REPLICATION`. Only such a role can
[give `REPLICATION`](https://www.postgresql.org/docs/current/sql-createrole.html),
and `rds_replication` covers logical slots only. Thus no role there
can open a physical stream.

Google documents only logical decoding for clients outside Cloud SQL
([replication](https://docs.cloud.google.com/sql/docs/postgres/replication)).
No Google page says that Cloud SQL refuses a physical stream.

Straum has not run with `--wal physical` on Azure Database for
PostgreSQL flexible server. A Microsoft moderator wrote in 2022 that
[streaming replication out of Azure is not supported](https://learn.microsoft.com/en-us/answers/questions/857554/azure-postgresql-flexible-server-external-streamin).
On 2026-07-08, an Azure test server on PostgreSQL 17 refused one with
"28000: no pg_hba.conf entry for replication connection".

Before you use `--wal physical` on a managed service, run the check
on your server:

```sh
straum check usage.sql --wal physical
```

The check opens a replication connection, so it shows the same
refusal ([straum check](cli.md#straum-check)).

### Reload mode

Use the reload mode on a managed PostgreSQL service that does not give
the `REPLICATION` attribute or logical decoding. With `--reload-every
SECONDS`, Straum follows no stream. It reads every table of the spec
again on each interval ([The reload
mode](how-it-works.md#the-reload-mode)). The role needs only `SELECT`
on the tables. The server needs no `wal_level` change, no publication
and no `REPLICA IDENTITY`.

`straum plan usage.sql --reload-every 60` prints only the role and
its grants. This line comes in place of the `wal_level` lines:

```sql
-- --reload-every: no WAL setting; the role needs only SELECT on the tables.
```

`straum check usage.sql --reload-every 60` opens no replication
connection. It still refuses a standby: give Straum the DSN of the
primary. [What Straum checks at start](#what-straum-checks-at-start)
gives the other checks of this mode.

With `--save-dir`, the start reads the system identifier and the
timeline with `pg_control_system()`, `pg_walfile_name(pg_lsn)` and
`pg_current_wal_insert_lsn()`
([A start in the reload mode](save-file.md#a-start-in-the-reload-mode)).
Stock PostgreSQL gives `EXECUTE` on them to `PUBLIC`. We did not test
this on a managed service. A role that may not run them fails the
start with this setup problem:

```text
Straum's role can't read the system identifier and the timeline for the save file: GRANT EXECUTE ON FUNCTION pg_control_system(), pg_walfile_name(pg_lsn), pg_current_wal_insert_lsn() TO straum
```

## 1. Run the setup SQL

`straum plan` prints the SQL to run once, as an owner of the tables
that has `CREATEROLE` and `CREATE` on the database. Each statement
runs on any PostgreSQL, managed ones included. A line that only a
superuser can run is a comment. Run it as a superuser, or use the
parameter or role of your managed service
([Managed services](#managed-services)). For `usage`:

```sh
straum plan usage.sql --wal logical
```

```sql
-- Straum setup: run once, as an owner of the tables that has CREATEROLE.
-- A line that only a superuser can run is a comment.
-- On a managed service, use its parameter or role for that line instead.
-- On 17 and 18, a superuser runs this and restarts the server:
-- ALTER SYSTEM SET wal_level = logical;
-- The role Straum connects as.
CREATE ROLE "straum" LOGIN;
-- Then give "straum" a password: \password "straum"
-- The role needs replication to read the stream; a superuser runs:
-- ALTER ROLE "straum" REPLICATION;
GRANT USAGE ON SCHEMA "public" TO "straum";
GRANT SELECT ON "public"."accounts", "public"."events" TO "straum";
-- If a policy of row-level security hides rows of a table, a superuser runs:
-- ALTER ROLE "straum" BYPASSRLS;
-- fact usage: Straum needs the old row of every update and delete; inserts cost no more.
ALTER TABLE "public"."events" REPLICA IDENTITY FULL;
-- dim accounts: Straum holds its key and the columns the views read, and follows it.
ALTER TABLE "public"."accounts" REPLICA IDENTITY FULL;
CREATE PUBLICATION "straum" FOR TABLE "public"."accounts", "public"."events";
```

With `--wal physical`, the `wal_level`, publication and `REPLICA
IDENTITY` lines go, with their comments. A comment says that
`wal_level` and `full_page_writes` keep their defaults, and one grant
comes in, as a superuser line:

```sql
-- Lets Straum start without waiting for the next checkpoint; a superuser runs:
-- GRANT EXECUTE ON FUNCTION pg_log_standby_snapshot() TO "straum";
```

Then run the check. It opens a replication connection, so it finds a
role without replication or a server that does not serve the stream:

```sh
straum check usage.sql --wal logical
```

[`straum plan`](cli.md#straum-plan) lists its flags, such as `--role`
and `--publication`.

### Managed services

A managed service has no superuser. Each service gives the superuser
lines of the setup SQL its own way, and its own page tells how. Where a
service gives no physical stream, use `--wal logical`. Where it gives
no logical decoding either, use the [reload mode](#reload-mode).

| Service | Logical decoding on 17 and 18 | Replication for the role |
| --- | --- | --- |
| Amazon RDS and Aurora | [`rds.logical_replication = 1`](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/PostgreSQL.Concepts.General.FeatureSupport.LogicalReplication.html), then a reboot | Grant the role [`rds_replication`](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/Appendix.PostgreSQL.CommonDBATasks.Roles.rds_superuser.html) |
| Google Cloud SQL | [`cloudsql.logical_decoding = on`](https://docs.cloud.google.com/sql/docs/postgres/replication/configure-logical-replication) | [`ALTER USER ... WITH REPLICATION`](https://docs.cloud.google.com/sql/docs/postgres/replication/configure-logical-replication) as `cloudsqlsuperuser` |
| Google AlloyDB | [`alloydb.logical_decoding = on`](https://docs.cloud.google.com/alloydb/docs/reference/database-flags) | No official page found |
| Azure flexible server | [`wal_level = logical`](https://learn.microsoft.com/en-us/azure/postgresql/flexible-server/concepts-logical), then a restart | [`ALTER ROLE ... WITH REPLICATION`](https://learn.microsoft.com/en-us/azure/postgresql/flexible-server/concepts-logical) as the admin |
| Neon | [Enable logical replication](https://neon.com/docs/guides/logical-replication-neon); it restarts the computes and cannot be undone | [`ALTER ROLE ... REPLICATION`](https://neon.com/docs/guides/logical-replication-neon) |

Connect Straum to the database itself, not to a pooler or a proxy.
[RDS Proxy](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/rds-proxy.html#rds-proxy.limitations-pg)
does not support the replication connection.

Straum's slot is temporary, so a failover of the server drops it.
Straum then stops. Whatever runs it starts it again, with a new slot.

A `SQL_ASCII` database keeps any byte, also bytes that are not UTF-8.
Straum refuses it, as it refuses it for the physical WAL.

### Physical WAL

Straum reads the WAL of PostgreSQL 17 to 19. The server needs
`full_page_writes = on` (the default), `wal_compression` set to `off`,
`pglz` or `lz4`, and a `UTF8` database. A spec table must not be
`UNLOGGED`, and a column the spec reads must not be a virtual
generated column (the default from 18): the WAL holds neither.

Straum also refuses `wal_compression = zstd` that `ALTER ROLE` or
`ALTER DATABASE` sets, because a writer with that role or database
writes zstd page images. The check does not see a `SET` in a writer's
session: do not set zstd in a session.

Straum stops on a row inserted, updated or deleted whose value in a
column the spec reads is stored out of line in the table's TOAST (The
Oversized-Attribute Storage Technique) table, since the page holds
only a pointer. PostgreSQL moves a row's largest values there until
the row fits in about 2 KB, so a short value can go too. The log
says:

```text
straum: a change no longer fits trips: a value of a column Straum reads is stored out of line, and the stream holds only a pointer to it, not the value
```

It stops too on a rewrite of a spec table: `TRUNCATE`, `VACUUM FULL`,
`CLUSTER`, or an `ALTER TABLE` that moves the rows to a new file. It
follows `ADD COLUMN`, `DROP COLUMN` and other data definition language
(DDL) that keeps the file once a snapshot sees the new columns, and
stops after 10 seconds without one. It also stops on DDL that puts
another column under the name of a column the spec reads, as a rename
or a drop and an add do. [The physical
stream](how-it-works.md#the-physical-stream) says why.

## 2. Connect

Straum reads its data source name (DSN) from the file `--dsn-file`
names, else from `STRAUM_DSN`, never from the command line.
`straum run` also takes the file from `STRAUM_DSN_FILE` when the line
has no `--dsn-file` ([Flags](cli.md#flags)). The DSN is a connection
string of libpq, PostgreSQL's own client, as psql takes it: a URL, or
`key=value` pairs.

```text
postgres://straum:PASSWORD@db.example.com:5432/app?sslmode=verify-full&sslrootcert=system
host=db.example.com dbname=app user=straum sslmode=verify-full sslrootcert=system
```

Each key means what it means to psql: a list of hosts, a Unix socket
as the host, `hostaddr`, `service`, a client certificate and the rest
([libpq's keys](https://www.postgresql.org/docs/current/libpq-connect.html#LIBPQ-PARAMKEYWORDS)).
In a URL, percent-encode `@`, `?` and `/` in the password as `%40`,
`%3F` and `%2F`. Straum refuses a raw `@` or `/` there: libpq would
read a part of the password as the host or the database. Straum does
not find each raw `?`: a `?` before a `/` hides a later `@` from its
check. Percent-encode all three in each password.

With `--wal`, the role has the `REPLICATION` attribute, so its DSN
gives more than the `SELECT` grants show. A holder of the DSN can open
a slot of its own and read every change in the database, past each
grant and each row-level security policy. With `--wal physical` it
reads the WAL of every database on the server. Protect the DSN as you
protect a superuser secret.

An empty `STRAUM_DSN` counts as unset, but an empty DSN file fails: a
secret that is mounted empty does not fall back to libpq's variables.
With neither the file nor `STRAUM_DSN`, Straum connects as psql does
with no DSN.

libpq takes each key that the DSN leaves out from the service file,
then from its variables, such as `PGHOST`, `PGUSER` and `PGPASSWORD`,
then from its defaults. The password can also come from the password
file, `~/.pgpass` or the file `PGPASSFILE` names. libpq reads that file
only when its owner alone can read it, and writes a warning to stderr
about one that others can read. Straum reads these keys through libpq
before each connection, so that warning comes twice for each
connection. A DSN that does not parse fails with
libpq's words, cut before the first part of the DSN: that part could
be a password.

Straum sets four keys after the DSN, so that they win. The
`application_name` is `straum`, the `client_encoding` is `UTF8`, and
`replication` is what each connection needs. `options` holds Straum's
TCP times, then the options of the DSN, the service file or
`PGOPTIONS`, then the session settings of Straum. A later option
replaces an earlier one. So the user's options replace the TCP times
([What Straum costs the server](#what-straum-costs-the-server)).
Straum's session settings replace the user's options.

A list of hosts, a host name with several addresses and
`load_balance_hosts=random` let libpq pick a server for each
connection. Straum keeps all connections of a start on the server that
the first connection reaches. After the DSN, each later connection gets
the `host` and `port` of that server, its IP address as `hostaddr`,
and `load_balance_hosts=disable`. `host` keeps the name that the DSN
gives, so `verify-full` and the password file check that name. The
other keys of the DSN stay, `target_session_attrs` among them, and
Straum's four keys come last.

A Unix socket has no `hostaddr`, and its `host` is the directory. An
IPv6 link-local address, in `fe80::/10`, gets no `hostaddr` either:
libpq gives it without its zone, and a connection to it without the
zone fails. Such a connection stays on its host, and takes the first of
its addresses that answers. Straum can't clear a list of `hostaddr`
values in the DSN. Thus the DSN `host=/run/pg,db hostaddr=,10.0.0.2`
fails at each later connection when the first goes over the Unix
socket:

```text
connection to PostgreSQL: could not match 1 host names to 2 hostaddr values
```

Leave `hostaddr` out of a DSN that lists a Unix socket or an IPv6
link-local address.

When that server takes no more connections, a connection of the start
fails, and Straum [stops](deploy.md#states). libpq's error names the
server. The next start picks a server again from the DSN. Thus after a
failover, the restart can reach another host of the list.

A connection that does not start within 10 s fails, unless the DSN,
the service file or `PGCONNECT_TIMEOUT` sets `connect_timeout`. Straum
signs in with each method that psql takes, except GSSAPI and OAuth: the
libpq that Straum builds in has neither. libpq writes to stderr each
notice that the server sends while the connection starts.

Use the server's direct endpoint, not a pooler: the replication
connection needs a session of its own.

### TLS

Straum adds no rule of its own to TLS: `sslmode` and each other `ssl`
key go to libpq as they are.

| `sslmode` | What libpq does |
| --- | --- |
| `disable` | Plain TCP |
| `allow` | Plain TCP, then TLS if the server refuses plain TCP; no check of the certificate, unless a root file exists |
| `prefer`, or omitted | TLS, then plain TCP if the server has no TLS or the TLS start fails; no check of the certificate, unless a root file exists |
| `require` | TLS; no check of the certificate, unless a root file exists |
| `verify-ca` | TLS; the certificate must chain to a root of `sslrootcert` |
| `verify-full` | TLS; as `verify-ca`, and the certificate must name the host |

> [!WARNING]
> A DSN without `sslmode` uses `prefer`, unless it gives
> `sslrootcert=system`. `prefer` does not check the certificate, and it
> falls back to plain TCP when the server, or a machine between, says
> that it has no TLS, or when the TLS start fails. Until 2026-12-01
> Straum checked the certificate and the host name for a DSN without
> `sslmode`. Give each DSN in production `sslmode=verify-full` and
> `sslrootcert`.

At start, Straum writes one warning to its log when `sslmode` is `prefer`
or `allow`, and a host is a TCP host that is not a loopback address.
Give `sslmode=verify-full`, or give `sslmode=disable` on purpose for a
private network, to stop the warning.

`verify-ca` and `verify-full` need roots. Without `sslrootcert`, libpq
reads `~/.postgresql/root.crt`, and fails as psql does when that file
does not exist. When the root file exists, `allow`, `prefer` and
`require` also check the chain, as `verify-ca` does. But a root file
protects neither `allow` nor `prefer` from a machine between.
`prefer` goes on over plain TCP when the check fails. `allow` tries
plain TCP first, and uses TLS only when the server refuses plain TCP.

`sslrootcert=system` trusts the roots of OpenSSL. libpq takes it only
with `verify-full`, and makes `verify-full` the default for a DSN with
no `sslmode`. The OpenSSL that Straum builds in finds those roots
through `SSL_CERT_FILE` or `SSL_CERT_DIR`. The image sets
`SSL_CERT_FILE` to its CA bundle. On another host, set `SSL_CERT_FILE`
to the host's bundle, such as `/etc/ssl/certs/ca-certificates.crt`.

Your provider may sign with its own certificate authority (CA), as
Amazon RDS and Cloud SQL do. Then download its bundle and name it with
`sslrootcert`. The [chart](deploy.md#kubernetes) mounts its bundle at
`/etc/straum-tls/ca.pem`:

```text
postgres://straum:PASSWORD@db.example.com/app?sslmode=verify-full&sslrootcert=/etc/straum-tls/ca.pem
```

## What Straum checks at start

Before it loads, Straum compares the server with the spec, logs every
problem at once with its fix, and [exits with 1](deploy.md#states) so
whatever runs it starts it again. A spec table must be a plain table
no table inherits from; a partitioned table, a view or a TimescaleDB
hypertable is refused. A table that inherits from a spec table after
the start stops Straum too ([Following](how-it-works.md#following)).
A line starts with the view, or with the dim, such as `accounts:`.
[`straum check`](cli.md#straum-check) runs these checks and loads
nothing.

Straum connects with `application_name` `straum` and confirms each
commit it reads. A `synchronous_standby_names` holding `*` or `straum`
could count it as a synchronous standby: a commit only Straum
confirmed is then lost on failover, and a Straum stopped holds up
commits. Straum refuses to start under one, and stops when a
configuration reload sets one. List your standbys by name instead.

```text
the server is a standby in recovery; give Straum the primary's DSN
PostgreSQL 16 is too old; Straum needs 17 or newer
synchronous_standby_names is 'ANY 1 (*)', which names Straum's connection, application_name straum: a commit only Straum confirmed could be lost on failover; name your standbys there, not * or straum
usage: Straum's role can't read public.events: GRANT SELECT ON public.events
usage: tables inherit from public.events; Straum reads a table without children
usage: row-level security filters what straum reads of public.events; Straum needs every row: ALTER ROLE straum BYPASSRLS, as a superuser
usage: column amount of public.events is double precision; Straum reads no float type, as its sums can't equal PostgreSQL's exactly: make it numeric(p, s) with p at most 18
usage: column kind of public.events is event_kind, an enum; write kind::text
view usage: join a joins account_id (an integer) to id (text); they must read alike
```

Logical decoding adds:

```text
wal_level is replica; Straum needs logical, which takes a restart
publication straum does not exist; run the SQL straum plan prints
usage: column amount of public.events is generated, which pgoutput on PostgreSQL 17 can't publish: read the columns it is computed from, or follow it with --wal physical
usage: publication straum leaves out generated column amount of public.events: ALTER PUBLICATION straum SET (publish_generated_columns = stored), or name it in the publication's column list
fact usage: Straum needs the whole old row of every update and delete: ALTER TABLE public.events REPLICA IDENTITY FULL
dim accounts: Straum needs the whole old row of every update and delete: ALTER TABLE public.accounts REPLICA IDENTITY FULL
usage: publication straum leaves out public.events: ALTER PUBLICATION straum ADD TABLE public.events
the database's encoding is SQL_ASCII; Straum reads UTF8 text
```

The physical WAL adds:

```text
full_page_writes is off; --wal physical needs on
wal_compression is zstd; --wal physical reads off, pglz and lz4
--wal physical reads the WAL of PostgreSQL 17 to 19, not 20; read it through logical decoding
the database's encoding is LATIN1; Straum reads UTF8 text
usage: public.events is unlogged, so the WAL holds none of its changes: ALTER TABLE public.events SET LOGGED
usage: column kind of public.events is virtual, so the WAL holds no value of it; --wal physical needs it STORED
```

The reload mode checks the first list, except
`synchronous_standby_names`, and refuses a `SQL_ASCII` database. It
does not check `wal_level`, the publication or `REPLICA IDENTITY`.

A start of a stream waits for every writing transaction open when it
began, in any database on the server, to end. The physical WAL also
waits for PostgreSQL to log which transactions run (the `GRANT
EXECUTE` speeds that up) and for the commits it read to reach the
load's snapshot. After a minute Straum names what holds it back and
stops:

```text
the start waited 60 s for transactions open on the server to end before its slot could be made: xid 7512; a long or prepared one (pg_prepared_xacts) holds the start back
--wal physical waited 60 s for PostgreSQL to log which transactions run; GRANT EXECUTE ON FUNCTION pg_log_standby_snapshot() TO Straum's role
--wal physical waited 60 s for transactions open before it started to end: xid 7512; a long or prepared one (pg_prepared_xacts) holds the start back
--wal physical waited 60 s for transactions it read the commits of to end: xid 7512; a synchronous standby that doesn't answer holds them
```

The last line says 10 s when it is the wait after DDL ([Physical
WAL](#physical-wal)). When the logical slot waits too long, Straum ends
the slot's session, which otherwise uses one of the `max_wal_senders`
until the transactions end.

The load holds every spec table in `ACCESS SHARE` mode until the last
one is loaded, so a rewrite waits for it. A rewrite that ended just
before would read empty in the load's snapshot, so Straum stops and
the next start loads the table whole. Straum waits at most 5 seconds
for each lock, so a session holding or queued for `ACCESS EXCLUSIVE`,
as an `ALTER TABLE` behind a long transaction is, stops the start
rather than stalls it. The read of the publication also waits for each
table of the publication that the spec does not read, and the error
names that table:

```text
usage: public.events was rewritten as Straum started
the start waited 5 s for a lock on public.events; another session holds or waits for one that blocks a read, as ALTER TABLE takes
```

## What Straum costs the server

Each Straum on a stream takes one replication connection and one slot,
out of `max_wal_senders` and `max_replication_slots`, of which managed
services often keep some. It also opens plain connections: one for the
WAL position, one for the watchdog, one for the load while the tables
load, and with `--wal physical` one more for table layouts; a role
`CONNECTION LIMIT` needs room for them. Run one Straum per database: a
second needs another slot and load, and with logical decoding the server
decodes the WAL once for each.

The server keeps WAL until Straum confirms it has read it, every
second; the commits read and not yet applied wait in Straum's memory,
since a stopped Straum starts over from a new slot. Past
`--max-retained-wal` (4 GiB by default) Straum stops, so one that
cannot keep up cannot fill the disk. A watchdog on its own connection
checks that every second, during loads too. Past the limit, or when it
cannot read the slot for 10 seconds, it ends the slot's session, even
if the rest of Straum is stuck. Some managed services, Azure among
them, fix `max_slot_wal_keep_size` at -1, so the flag is the only limit
there. A physical slot keeps WAL from the last checkpoint's redo point,
which the server keeps until its next checkpoint anyway. The watchdog
and `straum status` count from where the slot was made.

While the tables load, the stream reads on and Straum holds the commits
it reads in memory, up to `--max-stream-memory` (1 GiB by default), past
which it stops. None is applied until the load ends, but each is
confirmed once read, so a long load meets `--max-stream-memory`, not
`--max-retained-wal`. A physical slot then keeps a few MiB of WAL. A
logical slot's restart point moves only at the server's
running-transactions record, so it keeps the WAL written since the last
one, about 15 s of writes.

With logical decoding, `REPLICA IDENTITY FULL` makes each update and
delete of a spec table log its whole old row, so they write more WAL;
inserts don't.

Logical decoding also holds the changes of each open transaction until
its commit. Past `logical_decoding_work_mem`, 64 MB by default, the
server writes them to disk, and Straum receives them at the commit. Each
role may set this value, so the DSN can raise it for Straum alone
([Connect](#2-connect)):

```text
host=db.example.com dbname=app user=straum options='-c logical_decoding_work_mem=256MB'
```

The server then uses up to that memory while such a transaction is
open. `pg_stat_replication_slots` shows what the slot wrote to disk:

```sql
SELECT slot_name, spill_txns, spill_bytes FROM pg_stat_replication_slots;
```

The physical stream carries the whole server's WAL, every database.
Straum reads only its tables' pages and skips other records by their
headers. It holds the rows of pages changed since the last checkpoint
and the changes of open transactions, and stops past
`--max-page-memory` (1 GiB by default). A shorter `checkpoint_timeout`
lowers that memory and raises the WAL.

A load reads each spec table once, only the columns the views name,
however many views read it. A table that is both a dim and a fact table
is read once for each. Each load's snapshot holds back vacuum for the
whole database and makes `ALTER TABLE` on its tables wait. Straum ends
it right after the last table loads.

In the reload mode, each round is such a load. A round is one
read-only `REPEATABLE READ` transaction, so it holds back vacuum for
its time. It holds each spec table in `ACCESS SHARE` mode until it
ends, so a statement that rewrites or drops a spec table waits for
it. A round waits at most 5 seconds for each lock, as a start does,
and then fails.

The reload mode takes no slot and no replication connection. Straum
keeps one plain connection, idle between rounds, and opens a new one
for each round. Each read of a round fails after 60 s with no bytes
from the server. A failed round keeps the served store
([Reload mode](deploy.md#reload-mode)).

The slot is temporary, so PostgreSQL drops it when the connection
closes, crashes and deleted pods included. It does not move to a
standby, so after a failover the next start loads from the new primary.

A network cut stops Straum after 10 seconds, since the watchdog cannot
read the slot. The orchestrator then starts Straum again. The server
does not see the cut. `wal_sender_timeout`, 60 s by default, ends the
slot's session, which drops the slot. With the defaults of the server,
the other sessions can stay for hours, and a load's session holds back
vacuum. To prevent this, Straum gives each of its sessions these TCP
times:

```text
-c tcp_keepalives_idle=60 -c tcp_keepalives_interval=10 -c tcp_keepalives_count=6 -c tcp_user_timeout=60000
```

On Linux, the server then ends each session about 60 s after the cut,
idle or not. In tests on PostgreSQL 18, both kinds ended after 62 s to
68 s. With the defaults of the server, both were still there after 7
minutes. A server without `tcp_user_timeout` ends an idle session after
about 120 s. The DSN's `options` can give other values, and the server
then uses them. The server does not use a value that the role or the
database sets.

Next: [Deploying Straum](deploy.md), to run it next to your apps.
