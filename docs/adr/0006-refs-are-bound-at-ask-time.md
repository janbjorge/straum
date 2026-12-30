# ADR-0006: Refs are bound at ask time

Status: Accepted 2026-11-11; revised 2026-12-30

## Context

Before M12 Straum held dim rows and joined in memory: 897 MiB on a
warehouse copy. M12 resolved dims in PostgreSQL as fact rows came in
and keyed cells by dim values: 84 MiB, but a dim change left old cells
as they were until a fact row changed and Straum started over. No dim
is immutable. The floor for a join view kept outside the database is
the fact at join-key grain plus each dim projected to its key and the
columns read (Quass et al. 1996; `research/JOINS.md`).

## Decision

A view is a fact and its refs. A ref joins columns of the fact to a
dim's key, as `INNER JOIN`, `LEFT OUTER JOIN`, `EXISTS` or `NOT
EXISTS`. So a join is a lookup from a fact column. `RIGHT` and `FULL`
add dim rows no fact points at, in no bucket, so the walker names the
kind to write instead.

A ref could once read its key from a column of a dim joined before it: a
chain. We dropped chains to keep a dim simple enough for one sentence.
No measurement settled this. The dim that the fact joins can hold the
column. The walker refuses a chain and names the column.

Keyed cells are keyed by the join columns. Each dim is held
projected to its key and the columns views read, fed from the stream
like a fact. Nothing is looked up after the load. An inner or semi
ref with no match drops the cell, an anti ref with one drops it, a
left ref reads nulls. The view's `WHERE` stands on every ask.

A dim key is unique: a cell finds one dim row or none. The setup check
refuses a dim when no index proves that. The index must not be partial.
It must not be deferrable. PostgreSQL checks a deferrable constraint at the
end of the statement, or at the commit when it is `INITIALLY DEFERRED`. The
stream can then show a key two times. When the dim already holds the key of
a row, the step fails (ADR-0009). A dim row with a null in its key matches
nothing, as in SQL.

A fact keeps bound cells, a second rollup, only when a ref's via column
is a rollup-key part no `by` key is. They are keyed by the `by` keys,
every column its refs read and the bucket, with the same widths and
measures. A fact row goes into both rollups, into the bound cells under
the dim rows it matches now. Asks read bound cells. Every other fact
with refs binds keyed cells at ask time.

A dim row is applied as it comes. When the row under a key changes,
the store walks each reading fact's hot keyed cells and moves those
naming the key (`Store::retarget`). It resolves join rows under the old
row, then the new. A dim truncate rebuilds bound cells whole. A
batched pass per commit was dropped: it held changed keys until it ran.

Rejected: a dim that holds a key more than one time. PostgreSQL's join
then repeats the fact row, so counts and sums scale and `min` and `max`
do not. Each ask needed a second cell loop for it, and a user needed a
table of the measures. We want one sentence to explain a dim. No
measurement settled this, but asks on that loop were three to nine times
slower.

## Consequences

- A dim change is seen by the next answer, and Straum doesn't stop.
- Every join kind is exact; a dim needs a unique index on its key, and
  `REPLICA IDENTITY FULL` (ADR-0007).
- Memory follows distinct join ids plus projections: the warehouse
  holds 12 million cells a width and 2 GiB, where M12 held 312 thousand
  and 84 MiB, because answering the join needs that memory.
- Without bound cells, a warehouse ask took 21.8 s over all time and
  31.7 ms over a day, against PostgreSQL's 3.2 s and 127 ms. With them,
  a joined view asks like an unjoined one.
- Bound cells only where a join adds a key: the benchmark went from 480
  to 296 MiB, and lock hold from 2.9 to 0.6 ms per 1,000 rows. An inner
  join on a key asks 5 to 24% slower.
- A commit changing many dim rows walks the hot keyed cells once per
  row. The load resolves each fact row once more for bound cells.
