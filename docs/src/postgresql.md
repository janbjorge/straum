# Setting up PostgreSQL

Straum needs PostgreSQL 17 or newer, with no extension, and a role that is not
a superuser. What does your server need? That depends on `wal_level`, which
decides if the server can serve the logical stream:

```sql
SHOW wal_level;
```

If it cannot, change the setting (this takes a restart) or use the [reload
mode](#reload-mode), which reads no WAL. A managed service sets it through its
own parameter ([Managed services](#managed-services)).

| `wal_level` | Logical stream |
| --- | --- |
| `logical` | Yes |
| `replica`, the default | From 19. On 17 and 18, set `logical` first |
| `minimal` | Set `logical` first |

The logical stream publishes stored generated columns from 18, once the
publication sets `publish_generated_columns = stored`. It publishes none on
17, and never a virtual one.

### Reload mode

Use the reload mode when a managed service gives no `REPLICATION` attribute or
no logical decoding. With `--reload-every SECONDS`, Straum reads every table
of the spec again on each interval ([The reload
mode](how-it-works.md#the-reload-mode)). The role needs only `SELECT`. The
server needs no `wal_level` change, no publication and no `REPLICA IDENTITY`.

`straum plan usage.sql --reload-every 60` prints only the role and its grants,
with this line in place of the `wal_level` lines:

```sql
-- --reload-every: no WAL setting; the role needs only SELECT on the tables.
```

`straum check` with `--reload-every` opens no replication connection. It still
refuses a standby, so give it the DSN of the primary. With `--save-dir`, the
start also reads the system identifier and the timeline ([A start in the
reload mode](save-file.md#a-start-in-the-reload-mode)). Stock PostgreSQL gives
`EXECUTE` on them to `PUBLIC`, but we did not test this on a managed service.
A role that may not run them fails the start, and the error gives the grant:
`GRANT EXECUTE ON FUNCTION pg_control_system(), pg_walfile_name(pg_lsn), pg_current_wal_insert_lsn() TO "straum"`

## 1. Run the setup SQL

`straum plan` prints the SQL to run once, as an owner of the tables that has
`CREATEROLE` and `CREATE` on the database. A line that only a superuser can
run is a comment. Run it as a superuser, or use the parameter or role of your
[managed service](#managed-services). For `usage`:

```sh
straum plan usage.sql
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
-- dim accounts: Straum holds its key and the columns the views read, and follows it. The key (id) needs a unique index.
ALTER TABLE "public"."accounts" REPLICA IDENTITY FULL;
CREATE PUBLICATION "straum" FOR TABLE "public"."accounts", "public"."events";
```

The publication names each table. Straum refuses a table that the
publication holds only `FOR TABLES IN SCHEMA` or `FOR ALL TABLES`. Such a
publication can lose a table for a time with no trace.

Straum also refuses a publication with `publish_via_partition_root`.

Then run the check. It opens a replication connection, so it finds a role
without replication or a server that does not serve the stream.
[`straum plan`](cli.md#straum-plan) lists the flags of the setup, such as
`--role` and `--publication`.

```sh
straum check usage.sql
```

### Managed services

A managed service has no superuser, so each service gives the superuser lines
its own way. Where it gives no logical decoding, use the [reload
mode](#reload-mode).

| Service | Logical decoding on 17 and 18 | Replication for the role |
| --- | --- | --- |
| Amazon RDS and Aurora | [`rds.logical_replication = 1`](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/PostgreSQL.Concepts.General.FeatureSupport.LogicalReplication.html), then a reboot | Grant the role [`rds_replication`](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/Appendix.PostgreSQL.CommonDBATasks.Roles.rds_superuser.html) |
| Google Cloud SQL | [`cloudsql.logical_decoding = on`](https://docs.cloud.google.com/sql/docs/postgres/replication/configure-logical-replication) | [`ALTER USER ... WITH REPLICATION`](https://docs.cloud.google.com/sql/docs/postgres/replication/configure-logical-replication) as `cloudsqlsuperuser` |
| Google AlloyDB | [`alloydb.logical_decoding = on`](https://docs.cloud.google.com/alloydb/docs/reference/database-flags) | No official page found |
| Azure flexible server | [`wal_level = logical`](https://learn.microsoft.com/en-us/azure/postgresql/flexible-server/concepts-logical), then a restart | [`ALTER ROLE ... WITH REPLICATION`](https://learn.microsoft.com/en-us/azure/postgresql/flexible-server/concepts-logical) as the admin |
| Neon | [Enable logical replication](https://neon.com/docs/guides/logical-replication-neon); it restarts the computes and cannot be undone | [`ALTER ROLE ... REPLICATION`](https://neon.com/docs/guides/logical-replication-neon) |

Connect Straum to the database itself, not to a pooler or a proxy. [RDS
Proxy](https://docs.aws.amazon.com/AmazonRDS/latest/UserGuide/rds-proxy.html#rds-proxy.limitations-pg)
does not support the replication connection. The slot is temporary, so a
failover drops it and Straum stops. Whatever runs it starts it again, with a
new slot.

## 2. Connect

Straum reads its data source name (DSN) from the file `--dsn-file` names, else
from `STRAUM_DSN`, never from the command line. `straum run` also reads
`STRAUM_DSN_FILE` ([Flags](cli.md#flags)). The DSN is a libpq connection
string, as psql takes it: a URL, or `key=value` pairs.

```text
postgres://straum:PASSWORD@db.example.com:5432/app?sslmode=verify-full&sslrootcert=system
host=db.example.com dbname=app user=straum sslmode=verify-full sslrootcert=system
```

Each key means what it means to psql ([libpq's
keys](https://www.postgresql.org/docs/current/libpq-connect.html#LIBPQ-PARAMKEYWORDS)).
In a URL, percent-encode `@`, `?` and `/` in the password as `%40`, `%3F` and
`%2F`. Straum refuses a raw `@` or `/`, but it does not find each raw `?`.

On the logical stream, the role has `REPLICATION`. So a holder of the DSN
can open a slot and read every change in the database, past each grant
and row-level security policy. Protect the DSN as a superuser secret.

An empty `STRAUM_DSN` counts as unset. An empty DSN file fails. So a secret
that is mounted empty does not fall back to libpq's variables. libpq
takes each key that the DSN leaves out from the service file. Then it
takes the key from its variables, such as `PGHOST`, and then from its
defaults.

Straum sets four keys after the DSN, so that they win. `application_name`
is `straum`, `client_encoding` is `UTF8`, and `replication` is what each
connection needs. `options` holds the TCP times, then the options of the
DSN, then the session settings of Straum. A later option replaces an
earlier one, so the options of the DSN replace the TCP times ([What
Straum costs the server](#what-straum-costs-the-server)).

A DSN can list hosts. Straum keeps all connections of a start on the
server that the first one reaches. The next start picks again, so after a
failover it can reach another host. Leave `hostaddr` out of a DSN that
lists a Unix socket. Straum does not reach a server at an IPv6 link-local
address
([ADR-0007](https://github.com/janbjorge/straum/blob/main/docs/adr/0007-postgresql-is-the-only-source.md)).

A connection that does not start within 10 s fails, unless `connect_timeout`
says otherwise. Straum signs in with each method that psql takes, except
GSSAPI and OAuth.

### TLS

Straum adds no rule to TLS: `sslmode` and each other `ssl` key go to libpq as
they are.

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
> `sslrootcert=system`. `prefer` does not check the certificate. It falls
> back to plain TCP when the server, or a machine between, says that it
> has no TLS. Until 2026-12-01 Straum checked the certificate for a DSN
> without `sslmode`. Give each production DSN `sslmode=verify-full` and
> `sslrootcert`.

A root file does not make `allow` or `prefer` safe against a machine between.
`prefer` goes on over plain TCP when the check fails, and `allow` tries plain
TCP first.

Straum logs one warning at start when `sslmode` is `prefer` or `allow` and a
host is a non-loopback TCP host. `verify-ca` and `verify-full` need roots:
without `sslrootcert`, libpq reads `~/.postgresql/root.crt`.
`sslrootcert=system` trusts the roots of OpenSSL, and libpq takes it only with
`verify-full`. The image sets `SSL_CERT_FILE` to its CA bundle. On another
host, set `SSL_CERT_FILE` or `SSL_CERT_DIR`.

If your provider signs with its own certificate authority (CA), as Amazon RDS
and Cloud SQL do, download its bundle and name it with `sslrootcert`. The
[chart](deploy.md#kubernetes) mounts its bundle at `/etc/straum-tls/ca.pem`:

```text
postgres://straum:PASSWORD@db.example.com/app?sslmode=verify-full&sslrootcert=/etc/straum-tls/ca.pem
```

## What Straum checks at start

Before it loads, Straum compares the server with the spec. It logs every
problem at once with its fix and [exits with 1](deploy.md#states), so
whatever runs it starts it again. [`straum check`](cli.md#straum-check)
runs these checks and loads nothing. Each message starts with the view or
the dim, such as `accounts:`.

The checks cover the server and each spec table. The server must be a
primary on PostgreSQL 17 or newer. Its `synchronous_standby_names` must
not hold `*` or `straum`, because Straum confirms each commit that it
reads. A commit that only Straum confirmed could be lost on failover.
Straum stops when a configuration reload sets one.

A spec table must be a plain table that no table inherits from. So Straum
refuses a partitioned table, a view and a TimescaleDB hypertable. A table
that inherits from a spec table after the start stops Straum too
([Following](how-it-works.md#following)). The role needs `SELECT`, and no
row-level security policy may hide rows. A float column, an enum column
and a join of columns of different types are errors. A dim whose key no
index proves unique is an error ([Joining a
dim](spec.md#joining-a-dim)). A database with `SQL_ASCII` encoding is an
error too.

Logical decoding adds checks of `wal_level`, of the publication and of
`REPLICA IDENTITY FULL` on each spec table. It also checks that the
publication carries each generated column that a view reads. The reload mode
runs the other checks, but not `synchronous_standby_names`.

A start of a stream waits for every writing transaction that was open when it
began, in any database on the server, to end. After a minute Straum names what
holds it back, such as a prepared transaction in `pg_prepared_xacts`, and
stops. It then ends the slot's session, which would use one of the
`max_wal_senders` until the transactions end.

The load holds every spec table in `ACCESS SHARE` mode until the last one
loads. A rewrite that ended just before would read empty in the snapshot
of the load. So Straum stops, and the next start loads the table whole.
Straum waits at most 5 seconds for each lock. A session that holds or
queues for `ACCESS EXCLUSIVE` stops the start rather than stalls it. An
`ALTER TABLE` behind a long transaction does this. Straum names the
tables that hold a lock.

## What Straum costs the server

Each Straum on a stream takes one replication connection and one slot, out of
`max_wal_senders` and `max_replication_slots`. It also opens plain connections
for the WAL position, the watchdog and the load, so a role `CONNECTION LIMIT`
needs room for them. Run one Straum for each database: a second needs another
slot and load, and logical decoding decodes the WAL once for each.

The server keeps WAL until Straum confirms it, every second. Past
`--max-retained-wal` (4 GiB by default) Straum stops, so one that cannot keep
up cannot fill the disk. A watchdog on its own connection checks this every
second, also during loads. It ends the slot's session at the limit, or when it
cannot read the slot for 10 seconds. Some managed services, Azure among them,
fix `max_slot_wal_keep_size` at -1, so the flag is the only limit there.

While the tables load, Straum holds the commits it reads in memory, up to
`--max-stream-memory` (1 GiB by default), past which it stops. A long load
meets this limit, not `--max-retained-wal`. A logical slot keeps about 15 s of
writes more, because its restart point moves only at the server's
running-transactions record.

`REPLICA IDENTITY FULL` makes each update and delete of a spec table log its
whole old row, so they write more WAL. Inserts do not. Logical decoding also
holds the changes of each open transaction until its commit, and writes them
to disk past `logical_decoding_work_mem` (64 MB by default). Each role may set
this value, so the DSN can raise it for Straum alone.
`pg_stat_replication_slots` shows what the slot wrote to disk.

```text
host=db.example.com dbname=app user=straum options='-c logical_decoding_work_mem=256MB'
```

A load reads each spec table once, only the columns that the views name.
Its snapshot holds back vacuum for the whole database and makes
`ALTER TABLE` on its tables wait. Straum ends it right after the last
table loads.

In the reload mode, each round is such a load. It is one read-only
`REPEATABLE READ` transaction that waits at most 5 seconds for each lock,
as a start does. The reload mode takes no slot and no replication
connection. Straum keeps one plain connection, idle between rounds, and
opens a new one for each round. A read of a round fails after 60 s with
no bytes from the server. A failed round keeps the served store
([Reload mode](deploy.md#reload-mode)).

A network cut stops Straum after 10 seconds, since the watchdog cannot read
the slot. The server does not see the cut. With its defaults, a session can
stay for hours, and a load's session holds back vacuum. So Straum gives each
of its sessions these TCP times:

```text
-c tcp_keepalives_idle=60 -c tcp_keepalives_interval=10 -c tcp_keepalives_count=6 -c tcp_user_timeout=60000
```

On Linux, the server then ends each session about 60 s after the cut, idle or
not. In tests on PostgreSQL 18, both kinds ended after 62 s to 68 s. With the
server's defaults, both were still there after 7 minutes. The `options` of the
DSN can give other values. The server ignores a value that the role or the
database sets.

Next: [Deploying Straum](deploy.md), to run it next to your apps.
