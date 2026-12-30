# How Straum works

Straum loads each view's rows once into cells, keeps them current from
PostgreSQL's replication stream, and answers every ask from the cells
alone. [Design](design.md) names the code behind each step.

## Load once, follow every commit

`straum run` loads each view and each dim once from a snapshot, then
applies every commit the snapshot did not see, exactly once. [The logical
stream](#the-logical-stream) says how the two meet. Where the server gives
no logical decoding, [the reload mode](#the-reload-mode) loads again on an
interval.

Straum copies each dim and each fact table with one binary `COPY`. It
groups the rows into cells as they arrive, so it never holds a table's
rows. Straum copies a table that two views read once. Straum installs
nothing in PostgreSQL, and its slot is temporary, so each start loads
again.

## Cells

A cell is one distinct value of a view's cell key: its fact table's keys,
its join columns and its bucket. In the `usage` view of the
[introduction](introduction.md), that is one cell per hour, `kind`,
`account_id` and `has_device`. A dim column such as `region` is not
part of the cell ([Dims](#dims)). Each width in `buckets(...)` keeps its
own cells.

![Where a row's time puts it](diagrams/buckets.svg)

*Straum floors the time of a row to each width, aligned to 1970-01-01.*

A measure is an aggregate that the view names, such as
`sum(e.amount) AS amount`. A cell keeps a row count plus the counts and
sums that each measure needs. So Straum can add or remove a row exactly
([Aggregates 101](aggregates.md)).
`FILTER` names parts of the cell key, so a cell counts whole or not at all.

![A row adds to its cell](diagrams/cell.svg)

*A row adds to its cell. A delete subtracts the same numbers, so the row is
never kept.*

Memory per width:

```text
cells <= min(rows, distinct key combinations x buckets)
```

The [benchmark](performance.md#memory) has measured numbers. A width
[kept for a time](spec.md#keeping-a-width-for-a-time) holds only its
recent buckets.

## Dims

A dim is a lookup table. For each event, a view reads a column of the dim
row that the event points at, as that row is now. For example, an event
holds the id of its account, and the row of that account holds the region.

The `usage` view groups events by `region`, but `events` has no
`region`. It is a column of `accounts`, which the view joins:

```sql
FROM public.events AS e
LEFT OUTER JOIN public.accounts AS a ON a.id = e.account_id
```

The `FROM` table, `events`, is the fact table: each row is something
that happened. A joined table, `accounts`, is a dim: each row describes
something the fact rows point at. Each event finds one dim row or none,
because a dim key is unique.

A cell keeps the join column, `account_id`, not `region`. Beside the
cells, Straum keeps a projection of each dim: its key and the columns the
views read, here `id` and `region`. An ask by region looks up each cell's
`account_id` in the projection:

![Cells keep the join column; an ask reads the dim through it](diagrams/dims.svg)

*A dim change moves none of these cells. The next ask reads the new region.*

If account 7 moves from `eu` to `us`, one projection row changes. The next
answer counts all its events under `us`, the old events too. The cost is
that a join column with many distinct values means many cells. [Joining a
dim](spec.md#joining-a-dim) has the rules for a join.

Straum holds every row of a dim in memory, so a dim is a small table, not
a log. A dim past `--max-dim-rows` rows stops the load
([`straum run`](cli.md#straum-run)).

Bound cells are a copy of the counts and sums that only makes asks fast. If a
view selects `a.region` but not `e.account_id`, an ask by region would have
to merge one cell for each account. So Straum also keeps the same counts by
the values of the dim columns, here `region`, and an ask reads those. When a
dim row changes, Straum moves the counts of that key from the old values to
the new values. The answers are the same with or without bound cells
([ADR-0006](../adr/0006-refs-are-bound-at-ask-time.md)).

## Following

Each transaction applies whole, under one write lock, with nothing read
from PostgreSQL in between. An insert adds its row to a cell, or to a
projection for a dim. An update removes the old row and adds the new one.
A delete removes the old row.

![Following and answering at once](diagrams/follow.svg)

*The stream thread hands the writer whole commits and reports what it has
read. The writer takes the write lock once for all commits queued; asks
take the read lock.*

A long ask delays the writer, which shows as lag. The stream reads at
most 64 MiB of commits ahead of the writer, or `--max-stream-memory` if
that is less. It confirms them, so PostgreSQL can recycle write-ahead log
(WAL). While the tables load, the stream holds every commit up to
`--max-stream-memory` bytes. So the WAL that the server keeps does not grow
with the load ([What Straum costs the server](postgresql.md)).

Straum stops with exit 1 when a change does not fit what it holds.
Examples are an update whose old row is missing and a dim row whose key
the dim already holds. The next start loads from a new slot. Straum also
stops on a transaction above `--max-transaction-rows` or
`--max-stream-memory`. The new snapshot brings those rows in through the
bulk `COPY` ([benchmark](performance.md#transactions)). A lost connection
and each limit in [States](deploy.md#states) stop Straum too.

Straum checks the schema once a second. The check waits for no lock on a
table.

| A change to a spec table | Straum |
| --- | --- |
| Renamed away, or replaced by another table under its name | stops |
| Another table now inherits from it | stops |
| `ALTER COLUMN .. TYPE`, for which logical decoding sends no rows | stops |
| On logical decoding, a column that Straum reads can now be another column, as after a swap of two names | stops |
| On logical decoding, the publication drops it or changes after the load | stops |
| `synchronous_standby_names` reloaded to name the connection ([checks](postgresql.md#what-straum-checks-at-start)) | stops |
| `VACUUM FULL`, `CLUSTER`, a column `GRANT`, `SET STATISTICS`, `SET STORAGE`, `SET DEFAULT`, `SET NOT NULL`, `DROP NOT NULL` | stops nothing |

Do not alter the publication while Straum runs. pgoutput does not send a
change that a commit made while the publication left out a spec table,
filtered its rows or left out an action. This holds also when you change
the publication back before the check.

Do not rename a column or an enum label that Straum reads and then rename
it back while Straum runs. Straum does not see a rename that you undo
before the next check. A row that you change between the two renames can
then be wrong until the next start.

## The logical stream

Without `--reload-every`, Straum opens a temporary logical slot at a
log sequence number (LSN), L, with a snapshot at L. Straum loads from
the snapshot on a connection of its own. The slot already streams every
commit after L. The writer applies those commits when the last table is
loaded.

![The load and the stream split the commits at L](diagrams/start.svg)

*Commits up to L come in with the load, later ones through the slot.*

PostgreSQL decodes the WAL with its pgoutput plugin and sends each
transaction at its commit. An `UPDATE` of `events` arrives as:

```text
Begin     the LSN of the commit
Relation  public.events and its columns, before its first change
Update    the old row and the new row, each column as text
Commit    the end of the commit and its time
```

Straum keeps no rows, so the old row says which cell an update or delete
leaves, and what to subtract. `REPLICA IDENTITY FULL` logs it whole; by
default, PostgreSQL logs at most the key. Straum reads the spec's columns
and skips the rest. A truncate empties the table's cells or projection.

## The reload mode

`--reload-every SECONDS` follows no stream. Each round reads every
spec table again in one snapshot, into a new store beside the served
store, then swaps the new store in. Asks answer the served store until
the swap. A round needs only `SELECT`, no slot and no publication
([Reload mode](postgresql.md#reload-mode)).
[A reload round](design.md#a-reload-round) names the code.

The position of a swap is a label of the store. A commit below it can be
absent until the next round, so a client must not use the position to
read its own write. With `--save-dir`, Straum saves the store after each
swap, and a start can serve that save
([A start in the reload mode](save-file.md#a-start-in-the-reload-mode)).
Lag, memory and the choice of the interval are in [Reload
mode](deploy.md#reload-mode).

## Answering an ask

This ask reads the purchases of two regions over the hour from 9:00 UTC:

```sql
SELECT region, events, amount FROM usage
WHERE kind = $1 AND region IN ($2, $3)
  AND bucket >= $4 AND bucket < $5
GROUP BY region
```

```text
some cells of usage at 2026-11-13T09:00:00Z, one per hour,
kind, account_id and has_device

  kind      account_id  has_device | events   amount
  purchase  7           true       |      2   220.00   account 7 is eu -> eu
  signup    7           false      |      1     0.00   kind is not purchase
  purchase  18          true       |      2    70.00   account 18 is apac, not asked
  purchase  132         true       |     70  5000.00   account 132 is us -> us
  purchase  132         false      |     31  2111.19   account 132 is us -> us
  refund    132         true       |     45  2229.10   kind is not purchase
  purchase  138         false      |    172  7658.10   account 138 is us -> us

accounts, projected: 7 -> eu, 18 -> apac, 132 -> us, 138 -> us, ...

answer: eu 2 220.00, us 273 14769.29
```

An ask reads the cells in its range and adds each cell to its group. It
adds the cell to each measure whose filter holds. Then it keeps the
groups that meet `HAVING` and sorts them by key. It never touches
PostgreSQL or reads a row, so its cost follows the cells that it reads.

![How an ask range is read](diagrams/cover.svg)

*Each width takes the whole buckets inside the range. The ends fall to the
next narrower width. The widths change the cell count, never the answers.*

Every answer carries `as_of` and includes every commit before it.
Following is asynchronous, so an answer can predate your own commit;
[Seeing your own write](asks.md#seeing-your-own-write) says how to wait.

Next: [Aggregates 101](aggregates.md), what each measure keeps in a cell.
