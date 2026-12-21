# Aggregates 101

Which aggregates can Straum answer, and what must a cell keep for each?
Straum holds [cells](how-it-works.md#cells), never rows. So every
aggregate must meet two needs. Its cells must merge, because an ask
merges many cells into one answer per group. A row must be able to leave,
because a `DELETE` or `UPDATE` in PostgreSQL takes a row out of a cell.

## Merging

Take the amounts of two hours of events:

```text
              09:00         10:00                 both hours
amounts       10 20 30      40 50 60 70 500

min           10            40                    10
max           30            500                   500
sum           60            720                   780
count         3             5                     8
avg           20            144                   97.5
median        20            60                    45
```

Merged from each hour's own answer, `min`, `sum` and `count` come out
right. The merge of two counts is a sum, not a count. `avg` comes out
wrong: the average of 20 and 144 is 82, not 97.5, because the second hour
has more rows. So does `median`: the median of 20 and 60 is 40, not 45,
and no weight fixes it.

Aggregates fall in three classes by what a part must keep for the merge:

| Class | A part keeps | Examples |
| --- | --- | --- |
| Distributive | its own answer | `count`, `sum`, `min`, `max`, `bool_and`, `bool_or` |
| Algebraic | a few numbers, always the same few | `avg` (a sum and a count), variance, standard deviation |
| Holistic | more as it holds more values | median, percentiles, mode, `count(DISTINCT c)` |

`avg` is right once each hour keeps its sum and count: 780 over 8 is
97.5. A median has no such handful of numbers. Each part must keep a count
per value.

## Removing a row

Delete the event with an amount of 10 from the first hour. `sum` and
`count` subtract: 60 less 10 is 50, 3 less 1 is 2. The `min` was 10 and is
now 20, which a cell that kept only "10" cannot know. PostgreSQL would
scan the rows again, but Straum has no rows.

So for `min` and `max` a cell keeps a count per value, `10: 1, 20: 1,
30: 1`. Deleting 10 drops its count to zero, and 20 is the smallest value
left. `count(DISTINCT c)` uses the same counts. `bool_and` and `bool_or`
keep a count of true and of false.

## What a cell keeps

| Measure | A cell keeps | Cells merge by | A row leaves by |
| --- | --- | --- | --- |
| `count(*)` | its row count | adding | subtracting one |
| `count(c)` | a count of the nulls among its rows, the one a `sum` on its column keeps | adding | subtracting one |
| `sum(c)`, `avg(c)` | a sum, and a count of the nulls among its rows | adding both | subtracting both |
| `var_samp(c)`, `var_pop(c)`, `stddev_samp(c)`, `stddev_pop(c)` | the same, and a sum of squares | adding all three | subtracting all three |
| `min(c)`, `max(c)` | a count per value | taking the smaller or larger end | lowering the value's count |
| `count(DISTINCT c)`, `sum(DISTINCT c)`, `avg(DISTINCT c)` | a count per value, numbers kept as `min` and `max` keep them | counting and adding each value once | lowering the value's count |
| `percentile_disc(f) WITHIN GROUP (ORDER BY c)`, `mode() WITHIN GROUP (ORDER BY c)` | a count per value, the one `min` and `max` keep | gathering the counts, then counting up to the rank, or to the value counted most | lowering the value's count |
| `bool_and(c)`, `bool_or(c)` | a count of true and of false | adding both | subtracting one |

Every state is a count or a sum, so every one merges and takes a delete,
and every answer is exact. A float sum differs by the order of the
additions, and Straum can't subtract it exactly. So sums are integers, and
Straum refuses float columns.

A spec's author sees two effects. The first is memory. The first four rows
of the table cost a few numbers a cell. `min`, `max`, `percentile_disc` and
`count(DISTINCT c)` cost by the distinct values in each cell. A percentile,
a mode or a distinct count of numbers beside a `min` or `max` on its
column costs nothing more.

For example, `max(fare_amount)` per hour and
dropoff zone keeps 14,943,826 fares of the [taxi trips](performance.md) in
76 MiB, 5.3 bytes a fare. A column of `text`, `uuid`, `date` or `boolean`
keeps a hash map per cell. In a test of 40 values a cell, it used over 15
times as many bytes.

The second is rows counted twice: a dim that holds a key twice adds the
fact row twice ([Joining a dim](spec.md#joining-a-dim)). A sum of counts
doubles. A count per value keeps the same `min`, `max` and distinct values.

## Variance and standard deviation

A variance merges as `avg` does. Each cell keeps the count `n` of its
values, their sum and the sum of their squares:

```text
sum of (x - mean)^2  =  sum of x^2  -  (sum of x)^2 / n

var_pop   =  (n * sum of x^2 - (sum of x)^2) / n^2
var_samp  =  (n * sum of x^2 - (sum of x)^2) / (n * (n - 1))
```

For the two hours above, the sums of squares are 1400 and 262600. The
merged cell holds 264000, and the formula gives 26850, the variance of all
eight amounts. The mean of the two hours' own variances, 19915, is wrong.
A delete subtracts its value, its square and one from `n`.

Integers add and subtract exactly, so the three never drift. Straum
divides and rounds only when it answers. A standard deviation is the
square root of the merged variance. A `sum` or `avg` on the same column
shares the cell's sum and count.

## Median and percentiles

An exact median needs a count per value, and a `min` or `max` already
keeps the counts. So Straum has `percentile_disc`, which is exact and
follows deletes. The `usage` view of [Spec](spec.md#synopsis) holds three
such measures:

```sql
max(e.amount) AS top_amount,
percentile_disc(0.5) WITHIN GROUP (ORDER BY e.amount) AS median_amount,
percentile_disc(0.99) WITHIN GROUP (ORDER BY e.amount) AS p99_amount
```

`max` and both percentiles read one count per value of `e.amount`. An ask
over the two hours above gathers the counts of their cells,
`10 20 30 40 50 60 70 500`, and counts up to rank `ceil(fraction * n)`. The
median is the 4th of 8, 40, and p99 is the 8th, 500. That 40 is a value
the rows hold. The 45 in the first table, which `percentile_cont` would
give, lies between two. Delete the 500 and p99 is the 7th of 7, 70.

Straum takes the rank in float8, as PostgreSQL does, so the answer matches
PostgreSQL to the row. Straum skips nulls, and no values give null. The
answer keeps the column's type. [Measures](spec.md#measures) lists what
Straum refuses.

A percentile costs time in the ask, because it gathers every value of
every cell in its range. Over a long range it takes milliseconds, where a
`sum` takes microseconds. The median fare over the six months of
[benchmark](performance.md#results) trips takes about 25 ms.

Other systems answer with a sketch, a small summary that merges and gives
an approximate answer: t-digest, KLL, DDSketch and HyperLogLog. Only
DDSketch takes a delete. Straum's answers are exact and follow deletes, so
it has no sketch ([architecture decision record
ADR-0003](https://github.com/janbjorge/straum/blob/main/docs/adr/0003-straum-holds-cells-and-nothing-else.md)).
The sources behind this page are in
[AGGREGATES.md](https://github.com/janbjorge/straum/blob/main/research/AGGREGATES.md).

Next: [Setting up PostgreSQL](postgresql.md), to connect a database of your
own.
