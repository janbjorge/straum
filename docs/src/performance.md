# Performance

How fast is an ask, and how much memory does it need? Straum keeps the
aggregates of a view in memory, so an ask costs what its cells cost, not
what the table holds. The benchmark uses the Taxi and Limousine
Commission (TLC) yellow trips of January to June 2024: 20,332,093 trips.
Each ask goes to PostgreSQL, to a materialized view, to a TimescaleDB
continuous aggregate and to Straum, and every answer must be equal.
[Running it yourself](#running-it-yourself) gives the commands and the
machine.

## Results

![Time to answer four of the asks, on a log scale](diagrams/perf-asks.svg)

PostgreSQL reads every trip for an ask over all time. A materialized
view and a continuous aggregate keep a row for each hour and key.
Straum reads its cells of the widest width that fits the range. Most
asks take less than a millisecond, and the HTTP round trip is most of
that time. PostgreSQL answers any query over the raw rows; Straum
answers only what its views keep.

A median, percentile, mode or distinct count does not merge from rows per
hour ([Merging](aggregates.md#merging)). So only PostgreSQL and Straum
answer those asks here. Straum reads each fare of the cells in range for
them, so the four over six months take 8.2 to 36.2 ms. Those four miss
the target of 1 ms. The month of hourly rows by borough, with 4,454 rows,
misses it too
([ADR-0005](https://github.com/janbjorge/straum/blob/main/docs/adr/0005-asks-are-straum-sql-with-parameters.md)).

The chart shows four of the sixteen asks. Each time is the median of at
least five runs over a second.

<details>
<summary>Each time, from runs of 2026-11-19 to 2026-12-18</summary>

| Ask | Rows | PostgreSQL | Materialized view | Continuous aggregate | Straum |
| --- | ---: | ---: | ---: | ---: | ---: |
| Trips | 1 | 214.8 ms | 31.4 ms | 40.7 ms | 146 µs |
| Card trips | 1 | 381.8 ms | 27.2 ms | 37.5 ms | 223 µs |
| Trips by pickup borough | 8 | 1,058.8 ms | 52.2 ms | 61.0 ms | 269 µs |
| Fares by payment type | 6 | 795.3 ms | 61.2 ms | 67.0 ms | 340 µs |
| Fare spread by payment type | 6 | 839.9 ms | 68.3 ms | 72.9 ms | 437 µs |
| Median fare | 1 | 4,839.8 ms | | | 25.2 ms |
| p99 fare by payment type | 6 | 8,670.9 ms | | | 22.1 ms |
| Most common fare by payment type | 6 | 9,550.7 ms | | | 36.2 ms |
| Distinct fares by payment type | 6 | 10,972.6 ms | | | 8.2 ms |
| Median fare per hour, one day | 24 | 47.7 ms | | | 669 µs |
| Manhattan pickups, one week | 1 | 84.2 ms | 3.1 ms | 2.3 ms | 236 µs |
| Trips per hour, one day | 24 | 16.8 ms | 903 µs | 973 µs | 164 µs |
| Trips per hour by borough, one month | 4,454 | 964.9 ms | 30.7 ms | 32.3 ms | 2.7 ms |
| Trips per day by borough, one month | 243 | 966.0 ms | 27.1 ms | 24.9 ms | 395 µs |
| Fares per week | 31 | 2,154.9 ms | 61.6 ms | 65.4 ms | 233 µs |
| Tips by dropoff borough | 8 | 1,746.0 ms | 58.0 ms | 61.8 ms | 225 µs |

</details>

## Keeping the answers current

A materialized view and a continuous aggregate change when a refresh
runs, and a schedule or a client starts the refresh. Straum applies
each commit when it comes from the stream. The chart shows the time of
that work for 1,000 changed trips, without the wait for a refresh to
start.

![Time to apply 1,000 changed trips to the hourly rows, on a log
scale](diagrams/perf-fresh.svg)

A refresh of a materialized view reads every trip, so it takes the same
time however few trips changed. TimescaleDB tracks the changed rows of
the hypertable, and a refresh updates their buckets. So the refresh time
follows how far the changes spread. It takes 8.8 ms for one day and 24.8
s for six months, longer than the 22.0 s of a full build. The time of
Straum follows the rows of the commit ([Transactions](#transactions)).

## Transactions

Straum holds a transaction until its commit, then applies it whole
under its write lock, so each ask waits for the apply. `just taxi
transactions` updates the fare of the first N trips in one transaction,
while a client asks for one day of hour buckets without a pause. After
each transaction, the fares by payment type must equal PostgreSQL's.

![Commit to applied and the longest ask meanwhile, against the rows of one
transaction](diagrams/perf-transactions.svg)

The lock holds for about 1.2 ms for each 1,000 rows. The rows of an open
transaction wait in memory, about 480 bytes each, so 1,000,000 rows
grew Straum by 457 MiB. So `--max-transaction-rows` is 100,000 by
default: at that size an ask waits up to 118 ms. A larger transaction
is cheaper to [stop and load again](how-it-works.md#following).

<details>
<summary>Each time</summary>

| Rows changed | Commit to applied | Longest ask meanwhile | Memory grown |
| ---: | ---: | ---: | ---: |
| 1,000 | 11.7 ms | 1.8 ms | 1 MiB |
| 10,000 | 93.3 ms | 12.4 ms | 3 MiB |
| 100,000 | 827.5 ms | 118.1 ms | 56 MiB |
| 1,000,000 | 8.5 s | 1,238.7 ms | 457 MiB |

</details>

## Subscriptions

`just taxi subscribe` opens 100 [subscriptions](asks.md#subscriptions)
to the ask "Trips per hour by borough, one month" on the taxi month,
while a writer commits 10 times a second.

Subscriptions to the same ask share one feed. An event came 138 ms after
its commit at the median, for 2.9% of a core. Subscriptions to different
ranges have a feed each, and each feed runs its whole ask after a commit. 20
of them used 23.4% of a core, and 100 used 113.1%. A patch held less than
300 bytes, and a `POST /ask` of the same ask held 287 KB.

<details>
<summary>Each measure</summary>

| Measure | 100 equal asks | 20 different asks | 100 different asks |
| --- | ---: | ---: | ---: |
| Commit to event, median | 137.9 ms | 234.8 ms | 163.5 ms |
| Commit to event, p99 | 263.8 ms | 1,166.7 ms | 706.8 ms |
| Commit to event, max | 266.9 ms | 1,512.1 ms | 1,678.7 ms |
| Bytes of a patch, median | 198 | 267 | 263 |
| Bytes of a `POST /ask` | 287,372 | 287,372 | 287,373 |
| Straum CPU of the subscriptions | 2.9% of a core | 23.4% of a core | 113.1% of a core |

</details>

## Memory

Memory follows [cells](how-it-works.md#cells), and the columns in
`GROUP BY` decide how many there are. The two views of this benchmark
held 202 MiB with every measure. On disk, the trips table and its
indexes take 2,475 MiB in PostgreSQL, the materialized views 245 MiB
and the continuous aggregates 519 MiB.

In the [reload mode](how-it-works.md#the-reload-mode), two stores are in
memory during a round. Size `--max-memory` and the memory limit of the pod
above two times the store ([Reload mode](deploy.md#reload-mode)). A round
held about 2.00 times the resident memory after the first load. 2.2 times
covered each measured round. Size from the resident memory after the
first load, which `straum status` shows.

Between rounds, the resident memory grows over many rounds toward the
peak. It was 203 MiB after the first load, 304 MiB after 60 rounds at an
interval of 30 s, and 382 MiB after 255 rounds at an interval of 10 s.
The peak of a round did not grow.
[ADR-0028](https://github.com/janbjorge/straum/blob/main/docs/adr/0028-a-reload-reads-every-table-again-when-no-stream-is-available.md)
has the measured rounds.

### Keeping widths for a time

The narrowest width holds most cells. Keep it for a recent window only,
and memory follows time, not the size of the tables ([Keeping a width
for a time](spec.md#keeping-a-width-for-a-time)). `just taxi retention`
runs Straum three times on the views of the benchmark. When Straum kept
only the hours for a window, the memory held fell from 207 MiB to 64 MiB.
When it kept the days too, the memory fell to 53 MiB. Asks within the
window take as long as before. Straum refuses asks outside it.

![Memory Straum held, by the widths kept](diagrams/perf-retention.svg)

### A wide key

`just taxi-month` reads one month with a wider view: 15 minute buckets
keyed by payment type, vendor, pickup zone, dropoff zone and the pickup
zone's names. The two zones together are nearly unique for each trip,
so the month's 2,964,624 trips give 2,322,783 cells. An ask over every
key reads each cell, and takes about half the time that PostgreSQL
takes. An ask by borough takes 11.3 to 16.3 ms, against 4.1 to 4.3 s.

### A warehouse's tables

A copy of a production database, not in the repository, holds
13,116,878 tasks and two dims. Its view keeps about 11.9 million cells,
and Straum held 1,998 to 2,378 MiB: 88 to 104 bytes a cell. Asks took
0.6 to 89.2 ms, against 5 to 1,448 ms in PostgreSQL. Each change to the
tasks or to a dim applied, and Straum did not stop.

## Running it yourself

```sh
just taxi               # the asks: PostgreSQL and Straum
just taxi materialized  # and the materialized views
just taxi continuous    # and the continuous aggregates
just taxi transactions  # one large transaction
just taxi retention     # widths kept for a time
just taxi subscribe     # subscriptions
just taxi-month         # the wide key
```

Each needs Docker, a Rust toolchain, [just](https://just.systems) and
[uv](https://docs.astral.sh/uv/). The first run downloads the trips
into `bench/data/`, which git ignores, and the loader pins the SHA-256
of each file. `just postgres=17 taxi` picks another PostgreSQL major,
and `just taxi --help` lists the other modes. A run of `just taxi` takes
about 6 minutes once the data is there. PostgreSQL needs most of that time.

The runs are on an Apple M2 Pro with 16 GB: PostgreSQL 18.7 in Docker
Desktop with 10 CPUs, and Straum's release build on the same machine.
PostgreSQL has its defaults, except `shared_buffers` at 2 GB, and an
index on `pickup_at`. Other work ran on the machine during some runs,
so the times are rough. Answers are equal when each decimal matches to
the last digit.

`bench/trips.sql` holds two views. `trips` is the [quick start's
view](quick-start.md#2-the-spec) with more measures of the fare.
`dropoffs` is the other end of the same trips: tips, the average
distance and fares for each hour and dropoff zone. At the hour width,
`trips` keeps 1,157,581 cells and `dropoffs` 713,457.

```sql
CREATE VIEW dropoffs AS
SELECT buckets(dropoffs.pickup_at, '1 hour', '1 day', '7 days') AS bucket,
       dropoffs.do_location_id AS do_location_id,
       dropoff.borough AS borough,
       count(*) AS trips,
       sum(dropoffs.tip_amount) AS tips,
       avg(dropoffs.trip_distance) AS avg_distance,
       sum(dropoffs.fare_amount) AS fare
FROM public.yellow_trips AS dropoffs
LEFT OUTER JOIN public.taxi_zones AS dropoff ON dropoff.location_id = dropoffs.do_location_id
GROUP BY 1, 2, 3;
```

`bench/taxi.py` holds the SQL of each ask, for PostgreSQL and for
Straum.

Every rule of a [spec](spec.md), every [ask and endpoint](asks.md) and
every [command and flag](cli.md) are in the reference.
