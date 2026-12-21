# Straum

Straum keeps aggregates of PostgreSQL tables in memory and answers
asks about them over HTTP, counts and sums in microseconds.

A dashboard runs the same `GROUP BY` over the same tables all day, and
PostgreSQL reads the rows again each time. Straum reads them once,
keeps each group as a cell, and follows every commit. A spec is a file
of views, each in a small subset of PostgreSQL's `CREATE VIEW`:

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

An ask is a `SELECT` over a view, every value a parameter:

```sh
curl --json '{
  "query": "SELECT region, events, amount FROM usage WHERE kind = $1 AND bucket >= $2 AND bucket < $3 GROUP BY region",
  "parameters": ["purchase", "2026-11-13T00:00:00Z", "2026-11-14T00:00:00Z"]
}' http://localhost:8080/ask
```

```json
{
  "as_of": "2026-11-14T09:12:40.118204573Z",
  "rows": [
    {"region": "eu", "events": 412, "amount": 18240.50},
    {"region": "us", "events": 655, "amount": 30117.25}
  ]
}
```

Every commit made before `as_of` is in the answer, and an ask never
touches PostgreSQL. [Performance](performance.md) times the same asks
against PostgreSQL.

![Straum between PostgreSQL and the apps that ask it](diagrams/overview.svg)

*A table owner runs the SQL `straum plan` prints, once. `straum run`
loads the tables and follows them. Apps ask over HTTP.*

## What it is good for

Straum suits a question that an app asks often about changing tables.
Examples are dashboard tiles such as events per hour or amounts by
region. The answer is a count, sum, average, minimum, maximum or
percentile by a few keys ([Measures](spec.md#measures)).

It also suits numbers that an app shows its own users, such as usage
this month. Make the account a key, and your backend puts the signed-in
account in each ask. Straum checks no one ([Who can
ask](deploy.md#who-can-ask)). It replaces a materialized view that a
schedule refreshes, or a rollup table that triggers keep.

## What you gain

Say the `usage` view above is the `GROUP BY` behind your dashboard. One
command copies the columns that the spec reads into Docker, and you
compare the ask with your own SQL ([Try it on your
data](your-data.md)). On six months of taxi trips, trips by borough took
PostgreSQL a second and Straum under a millisecond
([Performance](performance.md#results)).

Straum is a sidecar on the replication stream. It adds no extension,
table, trigger or index, so a managed service will do. The
[setup](postgresql.md#1-run-the-setup-sql) is a few lines of SQL. The
app writes as before, and only the dashboard changes: its query is now
an ask.

An app inserts an event. No trigger runs in its transaction, and
milliseconds later Straum adds the event to three cells: its hour, its
day and its week. Support corrects the amount of an event from March,
and Straum changes the three cells of that event. An account moves from
`eu` to `us`, and the next answer counts its events under `us`
([Following](how-it-works.md#following)). No refresh runs for either.

Two extensions keep a summary inside PostgreSQL instead.
[pg_ivm](https://github.com/sraoss/pg_ivm) is never behind, and each
write waits for it. TimescaleDB [continuous
aggregates](https://www.tigerdata.com/docs/learn/continuous-aggregates)
change when a refresh runs. Either leaves a table that any SQL can
read and join, which Straum does not.

Choose pg_ivm when the summary must be right inside the transaction.
Choose a continuous aggregate when the data is already in
TimescaleDB. Choose Straum when the database should stay as it is and
the work should leave it. With Straum, an answer may be
[milliseconds behind](performance.md#transactions). [Keeping the
answers current](performance.md#keeping-the-answers-current)
measures all three.

## What it is not

Straum is not a SQL engine, a replica, a cache or a durable store. It
answers only what its spec declares, and it keeps no table rows on
disk. PostgreSQL stays the source of truth. The name is Nynorsk for a
stream or current.

> [!WARNING]
> Straum is not stable yet. The spec, the asks and the flags may change.
> Each release lists its [breaking changes](deploy.md#get-straum).

[llms.txt](llms.txt) lists these pages for an agent.

Next: the [quick start](quick-start.md) runs Straum in Docker with one
command on a month of New York taxi trips and leaves you in its shell.
