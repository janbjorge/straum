# Spec

A spec is a file of `CREATE VIEW` statements, one per table you
aggregate, in a small subset of PostgreSQL's syntax. The one item of
Straum's own is `buckets(...)`, the view's time ([Time](#time)).
Straum never creates the view in PostgreSQL. It loads the table and
copies only the columns the view reads.

Straum SQL has one spelling per meaning and infers nothing
([ADR-0004](https://github.com/janbjorge/straum/blob/main/docs/adr/0004-specs-are-a-strict-postgresql-create-view-subset.md)).
Anything the synopsis does not show is an error that names the
construct and says what to write.

## Synopsis

```text
CREATE VIEW view AS
SELECT time AS name,
       key AS name, ...
       measure AS name, ...
FROM schema.table AS alias
[ INNER JOIN | LEFT OUTER JOIN
    schema.table AS alias ON alias.column = alias.column [AND ...] ] ...
[ WHERE condition [AND ...] ]
GROUP BY position, ...

time       buckets(alias.column, 'width' [, 'width' ...])
           buckets(alias.column, keep('width', 'duration')
                   [, keep('width', 'duration') ...], 'width' [, 'width' ...])

key        alias.column
           alias.column::text
           (alias.column IS [NOT] NULL)

measure    count(*)
           count([DISTINCT] alias.column)
           sum([DISTINCT] alias.column)    min(alias.column)
           max(alias.column)       avg([DISTINCT] alias.column)
           bool_and(alias.column)  bool_or(alias.column)
           var_samp(alias.column)  var_pop(alias.column)
           stddev_samp(alias.column)  stddev_pop(alias.column)
           percentile_disc(fraction) WITHIN GROUP (ORDER BY alias.column)
           mode() WITHIN GROUP (ORDER BY alias.column)
           each of these [FILTER (WHERE condition [AND ...])]

condition  alias.column = literal
           alias.column IN (literal, literal, ...)
           alias.column IS [NOT] NULL
           [NOT] EXISTS (SELECT 1 FROM schema.table AS alias
                         WHERE alias.column = alias.column [AND ...])

width      15 minutes, 1 hour, 1 day: a count above 0 of seconds,
           minutes, hours or days, in the largest unit that divides
           it, singular for one
duration   1 day, 14 days: written as a width is
literal    42, -7, 0, 'text', true, false: an integer with no leading
           zero, and 0 with no sign
fraction   0, 0.5, 0.99, 1: digits from 0 to 1, at most 19 past the point,
           written shortest: one digit before the point, no zero ending it
```

What the synopsis can't show:

| Of | Rule |
| --- | --- |
| A spec | One or more views, `;` between them, never empty. `CREATE OR REPLACE VIEW` and view options such as `WITH (...)` are refused. |
| A view | One time, at least one measure, any number of keys, in any order. |
| Columns | The time, a measure and a null-ness key read the fact table; a key or a condition may read a dim too. |
| `IN` | Two values or more; for one, write `=`. |
| `EXISTS` | In the view's `WHERE` only, not in a `FILTER`. |
| Spelling | `=` for equal, never `==`. `IS NOT NULL`, never `NOTNULL`. `GROUP BY 1`, never `01`. `'1 hour'`, never `'60 minutes'`. |
| Identifiers | Unquoted and lowercase: a letter or `_`, then letters, digits and `_`, at most 63 bytes. Function names too: `count`, not `COUNT`. Keywords such as `SELECT`, `AS` and `GROUP BY` take any case. |
| Names | The view, the time, a key or a measure needs a name an ask can say, so not a word SQL reserves, such as `user`, `all` or `from`. |

```text
line 3: user is a word SQL reserves in an ask; name it otherwise
```

A view over `events` and their `accounts`, with a null-ness key and
two filtered measures:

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

Straum keeps one cell per distinct hour, `kind`, `account_id` and
`has_device`. An ask reads `region` from the account's row in
`accounts`, merges cells and never reads a row.

## The tables

`FROM` names the fact table, whose rows the view counts. A table it
joins is a dim. Each layer uses only its own names:

| Where | Written | Example |
| --- | --- | --- |
| `FROM`, `JOIN`, `EXISTS` | `schema.table AS alias`, always both | `public.events AS e` |
| The rest of the view | `alias.column` | `e.amount`, `a.region` |
| Asks | the `AS name` of a key or measure | `region`, `amount` |

Never leave out the schema or the alias, not even for `public`. Straum refuses
`FROM events` with `table events must be schema.table`.

The fact table needs no primary key. The [setup
SQL](postgresql.md#1-run-the-setup-sql) sets `REPLICA IDENTITY FULL`
on every spec table.

## Keys

Every `SELECT` item that is not a measure is a key: a fact column
(`e.kind`), a dim column (`a.region`), a
[null-ness key](#null-ness-keys) or the [time](#time). A cell is one
distinct combination of the fact table's keys, the
[join columns](#joining-a-dim) and the bucket. A dim column is not
part of the cell: an ask reads it through the join
([Dims](how-it-works.md#dims)).

An ask reaches an item only by its `AS name`: `region`, never
`a.region`. Names are unique within a view. `GROUP BY` lists the keys
by their positions in `SELECT`.

A key column is an integer type, `numeric(p, s)`, `boolean`, `text`,
`varchar`, `date` or `uuid`, or an [enum written
`::text`](#enum-columns). Wherever the view reads a column:

| Column | Rule |
| --- | --- |
| `numeric` | Declared `numeric(p, s)` with `p` at most 18 and `s` at most 38. A bare `numeric` has no fixed scale and is refused. |
| `real`, `double precision` | Refused: a float's sums can't equal PostgreSQL's exactly ([Aggregates 101](aggregates.md)). |
| `character(n)` | Refused as a key, a join column or the column of `count(DISTINCT ...)`: PostgreSQL compares it without its trailing spaces, so `'ab'` finds `'ab   '`, and Straum compares text whole. |
| A nondeterministic collation | Refused as a key, a join column or the column of `count(DISTINCT ...)`: PostgreSQL can find `'a'` equal to `'A'`, and Straum compares bytes. |

## Time

Every view has exactly one time, a `buckets` item:

```sql
buckets(e.at, '1 hour', '1 day', '7 days') AS bucket
```

| Part | Rule |
| --- | --- |
| Column | A `timestamptz` or `timestamp` of the fact table. A `timestamp` has no zone: its buckets and ask bounds are wall clock, and answers print them with a `Z` that means nothing. |
| Widths | Every bucket width Straum keeps, narrowest first. Each row goes in a bucket of the first, which is at most `1 day` and divides a day: `15 minutes` does, `7 minutes` doesn't. Each wider width is a whole multiple of the one before. |
| Name | The view's own: `bucket` here, `pickup` or `hour` just as well. Asks group and bound the time by it; no key or measure of the view may share it. |

Straum keeps a row whose time is null, `infinity` or `-infinity`, but never
answers it. Any other value Straum can't read, such as a `NaN`, stops the load
or the stream.

In PostgreSQL the item is `date_bin` at the first width, from the
epoch of the column's type:

```sql
date_bin('1 hour', e.at, timestamptz 'epoch') AS bucket
```

Straum refuses `date_bin`, `date_trunc` and `time_bucket` in a spec. It names
the `buckets` item to write.

Wider widths let an ask read far fewer cells
([How Straum works](how-it-works.md#answering-an-ask)) and answer [a
row per day or week](asks.md#rows-a-day-or-a-week-apart). Each width
costs memory.

Every width is a fixed grid counted from the epoch, 1970-01-01 00:00
UTC. A width that divides a day starts a bucket on every UTC midnight,
so `1 day` is a UTC day. A wider one starts wherever the count lands.
The epoch was a Thursday, so `7 days` buckets run Thursday to
Thursday, not as calendar weeks. January 2024 in `7 days` buckets:

```text
2023-12-28T00:00:00Z to 2024-01-04T00:00:00Z
2024-01-04T00:00:00Z to 2024-01-11T00:00:00Z
2024-01-11T00:00:00Z to 2024-01-18T00:00:00Z
2024-01-18T00:00:00Z to 2024-01-25T00:00:00Z
2024-01-25T00:00:00Z to 2024-02-01T00:00:00Z
```

PostgreSQL's `date_bin('7 days', e.at, timestamptz 'epoch')` gives the
same buckets. A month or a local day is no fixed number of seconds, so
neither is a width.

### Keeping a width for a time

```sql
buckets(e.at, keep('1 hour', '14 days'), '1 day', '7 days') AS bucket
```

`keep('width', 'duration')` in place of a width keeps the buckets of that
width only for the duration. A bare width keeps every bucket. Here Straum
keeps hours for 14 days, and days and weeks for good. Spell both strings as
widths: `14 days`, never `2 weeks`. Write `keep` only in the `buckets` item of
a view.

The narrowest width holds most of the cells. If you keep it for a recent
window, it bounds memory by time, not by the size of the tables. PostgreSQL
still holds every row, so a restart loads them all again.

| Rule | Error from `straum plan` |
| --- | --- |
| The widest width keeps every bucket. | `view usage: 7 days is the widest width and keeps every bucket; only a narrower width can be kept for a time` |
| The duration is a whole multiple of the next wider width. | `view usage: 1 hour is kept for 36 hours, not a whole multiple of 1 day, the next wider width; keep it for 1 day or a multiple of it` |
| The widths kept for a time run on from the narrowest. | `view usage: 1 day is kept for a time but a narrower width is not; keep every narrower width for a time too` |
| A wider width is kept no shorter than a narrower one. | `view usage: 1 day is kept for 7 days, less than the 14 days a narrower width is kept for; keep each width at least as long as the narrower ones` |

Each width kept for a time has a horizon: PostgreSQL's time less the duration,
floored to the next wider width. PostgreSQL's time is the snapshot's `now()`
at load, then the time of each streamed commit.

With `now()` at 2024-03-15T05:47:13Z, Straum keeps the hours above from
2024-03-01T00:00:00Z. The horizon never moves back. A snapshot or commit more
than one day ahead of the clock of Straum does not move it. Straum logs a
line.

The horizon follows the server's clock, not the times in the rows.
Past data loaded today under `keep('1 hour', '14 days')` holds no hour
at all.

A `timestamp` has no zone, so the horizon reads its wall clock as UTC.
Rows written west of UTC, such as `America/New_York`, look older by the
offset, and their buckets can drop that many hours early. Add the
offset to the duration and round up to a whole multiple of the next
wider width. A `timestamptz` has no such offset.

Straum drops the buckets before the horizon and never makes them again. Wider
widths stay exact when an older row changes. Straum never drops a row with a
null time. Straum refuses an ask that would read the buckets of a width before
its horizon ([Widths kept for a time](asks.md#widths-kept-for-a-time)).

## Joining a dim

```sql
INNER JOIN public.accounts AS a ON a.id = e.account_id
LEFT OUTER JOIN public.accounts AS referrer ON referrer.id = e.referrer_id
```

A join is a lookup: each fact row finds one dim row or none. The dim columns
that the view selects, here `a.region AS region`, are keys. Straum reads them
as the dim is now. If an account moves from `eu` to `us`, all its events move
to `us` in the next answer ([Dims](how-it-works.md#dims)). The join itself has
no value: asks group and filter by `region` or `account_id`, never by `a`.

A join points from a column of the fact to the key of a dim. In an `ON`
equality, the column of the joined table goes on the left, and a column of the
fact goes on the right. Both columns have the same type, column for column.

Each fact row must find one dim row at most. So a dim needs a primary key or a
unique index on its key, or on some of the key columns. The index must not be
partial or deferrable. Straum refuses any other dim at its
[start](postgresql.md#what-straum-checks-at-start):

```text
dim accounts: Straum needs a unique index on the key (id) of public.accounts, not partial and not deferrable: ALTER TABLE "public"."accounts" ADD PRIMARY KEY ("id"), or CREATE UNIQUE INDEX ON "public"."accounts" ("id")
```

A unique index permits many rows with a null in the key. Such a dim row
matches no fact row, as in PostgreSQL's join.

A join has one of two kinds:

- `LEFT OUTER JOIN` keeps each fact row. The dim columns are null where no
  dim row matches. The dim key column, such as `referrer.id`, is then null
  too, but the fact column joined to it keeps its value. So Straum refuses the
  dim key column as a key, a measure's column, a filter or the right side of
  another `ON`. Write the fact column joined to it, or join with
  `INNER JOIN`.
- `INNER JOIN` drops a fact row that no dim row matches. A dim key column such
  as `a.id` reads the fact column joined to it, `e.account_id`, wherever you
  write it.

Straum refuses these joins:

- A `RIGHT` or `FULL` join, because it adds dim rows that no fact row points
  at. Write `INNER` or `LEFT OUTER`.
- A join that reads its key from a column of another dim, such as
  `INNER JOIN public.regions AS r ON r.name = a.region`. To select a column of
  `regions`, hold that column in `accounts`, the dim that the fact joins. The
  one exception is the key column of an `INNER JOIN` dim, such as `a.id`,
  because it reads the fact column joined to it.

A join selects at least one dim column besides its key columns. You can select
a column under two names. Each name is a key. The fact column joined on,
`e.account_id`, keys the cells if you select it or not, so a dim with many
rows gives many cells.

Two joins can point at one dim table, each reading its own columns.
A dim table is one dim however many views join it, and all must join
it on the same key columns. A dim goes by its table's name without the
schema, in one namespace with the views: `crm.accounts` and
`billing.accounts` can't both be dims.

## Semi and anti joins

```sql
WHERE EXISTS (SELECT 1 FROM public.accounts AS known WHERE known.id = e.account_id)
```

`EXISTS` keeps a fact row that a dim row matches. `NOT EXISTS` keeps a fact
row that no dim row matches. Both follow the dim as it is now, and both take
the equalities of `ON`. You cannot select or filter on a column of the
subquery's table, and no join can read its key from one.

## The view's WHERE

```sql
WHERE e.kind IN ('purchase', 'refund') AND a.region = 'eu'
```

The view's conditions are those of a `FILTER`, below, on columns the
view selects as keys. `WHERE` removes the row before it groups. A
`FILTER` on every measure keeps a group that has no matching row, with
a count of 0 and a null sum.

## Null-ness keys

```sql
(e.device_id IS NOT NULL) AS has_device
```

A null-ness key is a boolean. Asks group and filter it under its name, as a
column. Its column can have any type that Straum reads, a time included. The
column cannot be the time column of the view: a row with no time is never
answered, so the key could never be true. In the view's `WHERE` or a `FILTER`,
write `e.device_id IS NOT NULL`, not `has_device`. PostgreSQL has no column by
the key's name.

## Enum columns

```sql
e.kind::text AS kind
```

If `kind` is an enum, the view reads it as its label. The key is then a text
key. Asks filter it with a string, and answers sort it as text, not in the
type's order
([ADR-0004](https://github.com/janbjorge/straum/blob/main/docs/adr/0004-specs-are-a-strict-postgresql-create-view-subset.md)).

Write `::text` wherever the view reads the column. Spell it the same in every
place and every view: on a key, in a null-ness key `(e.kind::text IS NULL)`,
in a `FILTER` and in `WHERE`. Write it nowhere else, and only on enums. Straum
refuses an enum column without it.

Straum reads the labels of the type at start. A literal in a `FILTER` or the
view's `WHERE` must be one of them. Straum reads a label that you add later as
it comes. If you rename a label, Straum stops, because the loaded rows hold
the old text.

## Measures

| Measure | Input column | Answer |
| --- | --- | --- |
| `count(*)` | | an integer |
| `count(c)` | an integer type, `numeric(p, s)`, `boolean`, `text`, `timestamptz`, `timestamp`, `date` or `uuid` | an integer |
| `count(DISTINCT c)` | an integer type, `numeric(p, s)`, `boolean`, `text`, `date` or `uuid` | an integer |
| `sum(c)`, `min(c)`, `max(c)` | an integer type, or `numeric(p, s)` with `p` at most 18 and `s` at most 38 | an exact decimal in `c`'s scale |
| `avg(c)` | the same | a decimal rounded half to even at four places past `c`'s scale, its trailing zeros dropped |
| `sum(DISTINCT c)`, `avg(DISTINCT c)` | the same | as `sum(c)` and `avg(c)`, of each value once |
| `percentile_disc(f) WITHIN GROUP (ORDER BY c)` | the same | a value of `c`, in `c`'s scale |
| `mode() WITHIN GROUP (ORDER BY c)` | the same | a value of `c`, in `c`'s scale |
| `var_samp(c)`, `var_pop(c)` | the same | a decimal rounded half to even at four places past twice `c`'s scale |
| `stddev_samp(c)`, `stddev_pop(c)` | the same | a decimal rounded half to even at four places past `c`'s scale |
| `bool_and(c)`, `bool_or(c)` | `boolean` | `true` or `false` |

A measure's column is one of the fact table. Sums are exact: Straum
adds integers, numeric values scaled by their column's scale
([ADR-0003](https://github.com/janbjorge/straum/blob/main/docs/adr/0003-straum-holds-cells-and-nothing-else.md)).
A variance is in `c`'s units squared, so its scale is twice `c`'s
([Variance and standard
deviation](aggregates.md#variance-and-standard-deviation)).

`percentile_disc(f)` is the value at rank `ceil(f * n)` of the `n`
non-null values, at least the first, and null when there are none
([Median and percentiles](aggregates.md#median-and-percentiles)).
`mode()` is the value that the most rows hold. If values tie, it is the least
of them, as PostgreSQL takes the first in order. It is null when `c` has no
non-null value. Both take `ORDER BY alias.column` alone, in ascending order:
no `ASC`, `DESC`, array, `USING`, `NULLS` or expression. `percentile_disc`
takes one fraction as the synopsis writes it, `mode()` none.

Refused: `percentile_cont`, the hypothetical-set aggregates, `variance`
and `stddev`. Write `var_samp` and `stddev_samp`.

A measure may take a `FILTER`:

```sql
count(*) FILTER (WHERE e.kind = 'purchase') AS purchases
count(*) FILTER (WHERE e.device_id IS NOT NULL) AS from_devices
```

`=` and `IN` take a column that the view selects as a key. `IS NULL` and `IS
NOT NULL` take a column with a null-ness key. The second filter is why the
view has `has_device`. A condition comes once in a `FILTER` or the view's
`WHERE`, and a literal once in an `IN`.

A literal must fit its column. A `date` or `uuid` literal is a string. Spell
it as PostgreSQL prints the value: `'2024-01-15'`, `'0044-03-15 BC'` or
`'infinity'` for a date, lowercase hex in groups of 8-4-4-4-12 for a uuid. A
date or a uuid is a key, never a `sum`, `min` or `max`.

## Checking a spec

`straum plan FILE` prints the setup SQL. If the spec has an error, it prints
what is wrong, with the file name on each line, and exits with status 1.
Straum reads the spec in two passes and reports every problem from the first
pass that finds any. The first pass names the line of each problem. It lists
the first 50, then says how many more there are:

```text
straum: usage.sql: line 6: JOIN, write INNER JOIN, `JOIN public.accounts AS a ON a.id = e.account_id` is not in Straum SQL, the PostgreSQL subset made only for Straum
straum: usage.sql: line 3: unknown table alias a
```

The second pass checks the views against each other and against their own
rules, such as names declared twice and widths:

```text
straum: usage.sql: usage declared twice: views and dims share one namespace, and a dim goes by its table's name without the schema
straum: usage.sql: view usage: width of 7 minutes does not divide a day
```

`straum run` checks the tables themselves, such as a missing column or
a wrong type, [when it starts](postgresql.md#what-straum-checks-at-start).
