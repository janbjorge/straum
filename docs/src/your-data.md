# Try it on your data

Does Straum answer the queries your app runs, on your tables? One
command finds out: Straum's shell opens on a copy of your tables in
Docker. Straum only reads your database.

You need Docker with Compose and a role that can `SELECT` the spec's
tables.

## 1. Write a spec

In an empty directory, save this as `usage.sql`:

```sql
CREATE VIEW usage AS
SELECT buckets(e.at, '1 hour', '1 day', '7 days') AS bucket,
       e.kind AS kind,
       e.account_id AS account_id,
       a.region AS region,
       (e.device_id IS NOT NULL) AS has_device,
       count(*) AS events,
       sum(e.amount) AS amount,
       avg(e.amount) AS avg_amount,
       max(e.amount) AS top_amount,
       percentile_disc(0.5) WITHIN GROUP (ORDER BY e.amount) AS median_amount,
       percentile_disc(0.99) WITHIN GROUP (ORDER BY e.amount) AS p99_amount,
       count(*) FILTER (WHERE e.kind = 'purchase') AS purchases,
       count(*) FILTER (WHERE e.device_id IS NOT NULL) AS from_devices
FROM public.events AS e
LEFT OUTER JOIN public.accounts AS a ON a.id = e.account_id
GROUP BY 1, 2, 3, 4, 5;
```

Change the tables, keys and measures to the `GROUP BY` your app runs most
([Spec](spec.md) has every rule). Keep the file name `usage.sql`, also when
the views have other names.

## 2. Run

In the same directory:

```sh
curl -fsSLO https://raw.githubusercontent.com/janbjorge/straum/main/docs/compose/try.yaml
export DATABASE_URL='postgres://reader:secret@db.example.com:5432/app?sslmode=require'
docker compose -f try.yaml run --rm shell
```

`DATABASE_URL` is any connection string that `psql` takes. Your `PG*`
variables do not reach the containers. For a database on your own machine,
write `host.docker.internal`, not `localhost`.

The command copies the rows of the columns the spec reads. Then it
starts Straum on the copy and opens the shell:

```text
Straum at http://straum:8080. Tab completes; \? lists the commands, \q leaves.
straum>
```

`\d` lists the views and `\rows usage` prints a view's rows.

## 3. Ask and compare

Ask in the shell or with `curl`:

```sh
curl --json '{
  "query": "SELECT region, events, amount FROM usage WHERE bucket >= $1 AND bucket < $2 GROUP BY region",
  "parameters": ["2026-11-01T00:00:00Z", "2026-12-01T00:00:00Z"]
}' http://127.0.0.1:8080/ask
```

Then ask the copy in SQL and compare:

```sh
docker compose -p straum-try exec postgres psql -U postgres -c "
  SELECT a.region, count(*) AS events, sum(e.amount) AS amount
    FROM events e LEFT JOIN accounts a ON a.id = e.account_id
   WHERE e.at >= '2026-11-01T00:00:00Z' AND e.at < '2026-12-01T00:00:00Z'
   GROUP BY a.region"
```

Write to the copy through that `psql` and ask again: the answer
follows the write. [Asks](asks.md) explains the answer.

## 4. Stop

`\q` leaves the shell, and Straum keeps running. To reopen the shell,
run `docker compose -p straum-try exec straum /straum shell`.
To try a changed spec, remove everything, then run step 2:

```sh
docker compose -p straum-try down --volumes
```

## When it fails

The command stops at the first step that fails. The log of the export names
each column that it cannot copy, and why
([`straum plan --copy`](cli.md#straum-plan) lists the reasons):

```sh
docker compose -p straum-try logs export
```

## Copy once, from a clone

Step 2 reads your database each time. To copy once, work from a clone
of the repository. You need the [`straum` binary](deploy.md#get-straum),
`psql`, `just`, [uv](https://docs.astral.sh/uv/) and Docker with
Compose:

```sh
straum plan usage.sql --copy copy
psql "$DATABASE_URL" -f copy/export.sql
just try usage.sql --data copy
```

`just try` loads `copy/` into a new PostgreSQL, starts Straum and opens
the shell. It prints a free port, unless `--port` names one
([Who can ask](deploy.md#who-can-ask)). `just try --help` lists the
other flags.

## On the database itself

Once the answers hold, `straum plan usage.sql` prints the setup SQL.
A table owner runs it once ([Setting up PostgreSQL](postgresql.md)).
Then start `straum run usage.sql` with a DSN in `STRAUM_DSN`, or with
libpq's variables, and ask.

For a dev stack beside your app, copy the `plan`, `apply` and `straum`
services of
[`try.yaml`](https://github.com/janbjorge/straum/blob/main/docs/compose/try.yaml).
Start `plan` after your migrations. Start PostgreSQL with
`-c wal_level=logical`. Start with few keys: memory grows with each distinct
key and bucket ([Cells](how-it-works.md#cells)).

Next: [How Straum works](how-it-works.md), what Straum keeps and how it
stays current.
