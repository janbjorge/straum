# Try it on your data

Does Straum answer the queries your app runs, on your tables, and how
fast? One command starts Straum on your database and opens its shell.
Straum only reads your database.

You need Docker with Compose and a role that can `SELECT` the spec's
tables. The server needs no setup ([Reload mode](postgresql.md#reload-mode)).
Each dim needs a unique index on its key ([Joining a
dim](spec.md#joining-a-dim)).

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
the view has another name.

## 2. Run

In the same directory:

```sh
curl -fsSLO https://raw.githubusercontent.com/janbjorge/straum/main/docs/compose/try.yaml
export DATABASE_URL='postgres://reader:secret@db.example.com:5432/app?sslmode=require'
docker compose -f try.yaml run --rm shell
```

`DATABASE_URL` is a connection string. Your `PG*` variables do not reach
the container. For a database on your own machine, write
`host.docker.internal`, not `localhost`.

Straum reads the columns that the spec reads into memory. Then it opens the
shell:

```text
Straum at http://straum:8080. Tab completes; \? lists the commands, \q leaves.
straum>
```

Straum reads the tables again every 10 seconds ([The reload
mode](how-it-works.md#the-reload-mode)). `\d` lists the views and
`\rows usage` prints a view's rows.

## 3. Ask and compare

Ask in the shell. It prints the time of each ask:

```text
straum> SELECT region, events, amount FROM usage
        WHERE bucket >= $1 AND bucket < $2 GROUP BY region;
        '2026-11-01T00:00:00Z' '2026-12-01T00:00:00Z'
```

Then ask your database the same question in SQL, and compare the rows and
the time:

```sh
psql "$DATABASE_URL" -c "
  SELECT a.region, count(*) AS events, sum(e.amount) AS amount
    FROM events e LEFT JOIN accounts a ON a.id = e.account_id
   WHERE e.at >= '2026-11-01T00:00:00Z' AND e.at < '2026-12-01T00:00:00Z'
   GROUP BY a.region"
```

A write to your database shows in the answer after the next read of the
tables. [Asks](asks.md) explains the answer.

## 4. Stop

`\q` leaves the shell, and Straum keeps running. To reopen the shell,
run `docker compose -p straum-try exec straum /straum shell`.
To try a changed spec, stop Straum, then run step 2:

```sh
docker compose -p straum-try down
```

## When it fails

The command stops at the first step that fails. The log of Straum says why:

```sh
docker compose -p straum-try logs straum
```

## On the database itself

Each read of a table scans every row. For a large table, edit
`--reload-every` in `try.yaml`, and read [Reload
mode](deploy.md#reload-mode) for the lag and the memory.

To follow the changes as they commit, with no reload, `straum plan
usage.sql` prints the setup SQL. A table owner runs it once ([Setting up
PostgreSQL](postgresql.md)). Then start `straum run usage.sql` with a DSN
in `STRAUM_DSN`, or with libpq's variables, and ask.

For a dev stack beside your app, copy the `straum` service of
[`try.yaml`](https://github.com/janbjorge/straum/blob/main/docs/compose/try.yaml).
Start with few keys: memory grows with each distinct key and bucket
([Cells](how-it-works.md#cells)).

Next: [How Straum works](how-it-works.md), what Straum keeps and how it
stays current.
