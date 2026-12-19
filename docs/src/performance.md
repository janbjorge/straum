# Performance

Straum keeps the aggregates of a view in memory, so an ask costs what
its cells cost, not what the table holds. This page measures that on
six months of New York taxi trips: the Taxi and Limousine Commission
(TLC) yellow trips of January to June 2024, 20,332,093 trips. Each ask
goes to PostgreSQL, to a materialized view, to a TimescaleDB continuous
aggregate and to Straum, and every answer must be equal. [Running it
yourself](#running-it-yourself) gives the commands, the machine and the
views.

## Results

![Time to answer four of the asks, on a log scale](diagrams/perf-asks.svg)

PostgreSQL reads every trip for an ask over all time, and the trips of
a day or a week through its index for the others. The materialized view
and the continuous aggregate keep a row for each hour and key, and read
the hours in the ask's range. Straum reads its cells of the widest
width that fits the range. Most asks take less than a millisecond, and
the HTTP round trip is most of that time. PostgreSQL answers any query
over the raw rows; Straum answers only what its views keep.

A median, percentile, mode or distinct count does not merge from rows
per hour ([Merging](aggregates.md#merging)), so only PostgreSQL and
Straum answer those asks here. Straum reads each fare of the cells in
range for them ([Median and percentiles](aggregates.md#median-and-percentiles)),
so the four over six months take 8.2 to 36.2 ms. Those four, and the
month of hourly rows by borough with 4,454 rows, miss the target of
1 ms ([ADR-0005](https://github.com/janbjorge/straum/blob/main/docs/adr/0005-asks-are-straum-sql-with-parameters.md)).

The chart shows four of the sixteen asks, and the block below has each
time. Each time is the median of at least five runs over a second.
PostgreSQL and Straum come from a run on 2026-11-19, the materialized
view from 2026-11-20 and the continuous aggregate from 2026-12-18.

<details>
<summary>Each time</summary>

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

![Time to apply 1,000 changed trips to the hourly rows, on a log scale](diagrams/perf-fresh.svg)

A refresh of a materialized view reads every trip, so it takes the same
time however few trips changed. TimescaleDB tracks the changed rows of
the hypertable, and a refresh updates their buckets. So the refresh
time follows how far the changes spread: milliseconds for one day, and
longer than a full build for six months. Straum's time follows the rows
of the commit ([Transactions](#transactions)).

<details>
<summary>How the bench builds and measures the summaries</summary>

`just taxi materialized` builds one materialized view for each view of
`bench/trips.sql`, with its keys at one hour and a unique index for a
concurrent refresh. `just taxi continuous` runs on the
`timescale/timescaledb` image, TimescaleDB 2.32.3, and copies the trips
into a hypertable on `pickup_at`. It builds a continuous aggregate with
the same names, keys and measures. Straum refuses a hypertable ([What
Straum checks at start](postgresql.md#what-straum-checks-at-start)), so
it reads the plain table on the same server.

`bench/materialized.py` writes both. They keep counts and sums, which
add across buckets, and each answer must equal Straum's. Each refresh
time is the median of three. Before a refresh of a continuous
aggregate, an `UPDATE` sets `fare_amount` to itself in 1,000 trips,
which changes no answer. With real-time aggregation on, the continuous
aggregate answered 0.3 to 22.3 ms slower in this run.

| Summary | Rows | Size | Build | Refresh |
| --- | ---: | ---: | ---: | ---: |
| `trips_hourly`, materialized view | 1,157,581 | 153 MiB | 9,171.5 ms | 7,855.1 ms, concurrently 10,819.7 ms |
| `dropoffs_hourly`, materialized view | 713,457 | 91 MiB | 6,794.4 ms | 6,934.4 ms, concurrently 9,320.0 ms |
| `trips_hourly`, continuous aggregate | 1,157,581 | 307 MiB | 21,974.2 ms | 8.8 ms for one day, 24,780.2 ms for six months |
| `dropoffs_hourly`, continuous aggregate | 713,457 | 212 MiB | 18,307.6 ms | 6.3 ms for one day, 20,369.9 ms for six months |

</details>

## Transactions

Straum holds a transaction until its commit, then applies it whole
under its write lock, so each ask waits for the apply. `just taxi
transactions` updates the fare of the first N trips in one transaction,
while a client asks for one day of hour buckets without a pause. After
each transaction, the fares by payment type must equal PostgreSQL's.
One run on 2026-11-17.

![Commit to applied and the longest ask meanwhile, against the rows of one transaction](diagrams/perf-transactions.svg)

Most of the time goes to PostgreSQL, which decodes the transaction, and
to Straum, which reads it outside the lock. The lock holds for about
1.2 ms for each 1,000 rows. The rows of an open transaction wait in
memory, about 480 bytes each, so 1,000,000 rows grew Straum by 457 MiB.
So `--max-transaction-rows` is 100,000 by default: at that size an ask
waits up to 118 ms. A larger transaction is cheaper to [stop and load
again](how-it-works.md#following).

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

`just taxi subscribe` opens 100 [subscriptions](asks.md#subscriptions) to
the ask "Trips per hour by borough, one month" on the taxi month. A
writer commits 10 times a second. Subscriptions to the same ask share
one feed: an event came 134 ms after its commit at the median, for
1.4% of a core. 100 subscriptions to different ranges have a feed each:
173 ms at the median, 1.4 s at the 99th percentile, for 14.1% of a
core. A patch held about 1 KB, and a `POST /ask` of the same ask
287 KB. Runs on 2026-12-02; `just taxi subscribe --help` lists the flags.

<details>
<summary>Each measure</summary>

| Measure | 100 equal asks | 20 different asks | 100 different asks |
| --- | ---: | ---: | ---: |
| Commits | 200, 10.0 a second | 200, 10.0 a second | 200, 10.0 a second |
| Patch events | 8,000 | 1,590 | 5,905 |
| Commit to event, median | 134.4 ms | 129.0 ms | 172.7 ms |
| Commit to event, p99 | 254.7 ms | 251.6 ms | 1,382.2 ms |
| Commit to event, max | 260.0 ms | 254.6 ms | 3,514.0 ms |
| Bytes of a patch, median | 956 | 965 | 1,222 |
| Bytes of a `POST /ask` | 287,372 | 287,372 | 287,372 |
| Straum CPU, no commits, no subscriptions | 0.6% of a core | 0.6% of a core | 0.5% of a core |
| Straum CPU, no commits, with the subscriptions | 0.6% of a core | 0.8% of a core | 0.8% of a core |
| Straum CPU, commits, no subscriptions | 0.7% of a core | 0.7% of a core | 0.5% of a core |
| Straum CPU, commits, with the subscriptions | 2.0% of a core | 5.1% of a core | 14.6% of a core |
| Straum CPU of the subscriptions, commits | 1.4% of a core | 4.4% of a core | 14.1% of a core |

</details>

## Physical WAL

`just wal-bench` measures how fast Straum reads the [physical
write-ahead log (WAL)](postgresql.md#physical-wal). It captures the WAL
of 1,000,000 trips copied, inserted, updated and deleted, then reads it
again with no socket in the way. Straum's pipeline read 520 MiB/s, 3.5
times the rate at which PostgreSQL wrote it. Straum skips the WAL of
other tables by their block headers, at 6,200 MiB/s. Timings drift with
the machine, so two tests in `crates/straum-pg/src/wal/pipeline/tests.rs`
count allocations instead. One run on 2026-11-16.

<details>
<summary>Each phase</summary>

| Phase | WAL | Records | Images | PostgreSQL wrote | Records read | Pipeline read | Rows/s | Against PostgreSQL | Pass-through read |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| copy | 128.1 MiB | 1,044,744 | 10 | 1.6 s | 2,989 MiB/s | 525 MiB/s | 4,100,208 | 6.4x | 7,411 MiB/s |
| insert | 173.3 MiB | 2,033,148 | 3 | 1.1 s | 2,100 MiB/s | 538 MiB/s | 3,104,631 | 3.4x | 5,386 MiB/s |
| update | 356.9 MiB | 3,008,774 | 13,447 | 2.3 s | 2,332 MiB/s | 538 MiB/s | 1,507,147 | 3.5x | 6,401 MiB/s |
| delete | 137.7 MiB | 1,010,911 | 10,712 | 480.2 ms | 2,977 MiB/s | 457 MiB/s | 3,321,773 | 1.6x | 5,945 MiB/s |
| all | 795.9 MiB | | | 5.4 s | 2,452 MiB/s | 520 MiB/s | 2,613,459 | 3.5x | 6,200 MiB/s |

</details>

## Memory

Memory follows [cells](how-it-works.md#cells), and the columns in
`GROUP BY` decide how many there are. On 2026-11-20 the two views of
this benchmark held 202 MiB with every measure. The table and its
indexes take 2,475 MiB in PostgreSQL, the materialized views 245 MiB
and the continuous aggregates 519 MiB on disk.

In the [reload mode](how-it-works.md#the-reload-mode), two stores are
in memory during a round: the served store and the new one. Size
`--max-memory` and the memory limit of the pod above two times the
store ([Reload mode](deploy.md#reload-mode)). In the Linux image, a
round held approximately 2.00 times the resident memory after the
first load
([A reload round on the trips](#a-reload-round-on-the-trips)). Leave
a margin: 2.2 times covered each measured round. Size from the
resident memory after the first load, which `straum status` shows.
Over many rounds, the resident memory between rounds increases toward
the peak.

### A reload round on the trips

On 2026-12-19, `straum run bench/trips.sql --reload-every 60` ran on
the six months, with `--max-lag 3600` and `--save-dir`. `just taxi
shell` started PostgreSQL with the trips, and the binary of `just
build` ran by hand beside it. Each load and each round read 20,332,093
rows. A start with no save was ready 12.43 to 12.75 s after the start,
in five starts. In three later rounds, the load took 12.7, 12.7 and
12.9 s, and the time from the snapshot to the end of the save was 13.1
to 13.3 s.

Each of four saves after a swap took 0.4 s, and the save file had 406
MiB. A restart that served a save younger than the interval was ready
0.51 to 0.52 s after the start, in three restarts. Other work ran on
the machine during the runs.

The memory numbers come from the Linux image of `just image` (musl),
on the same day. The image ran in Docker on an Apple M2 Pro (arm64),
with PostgreSQL 18. Each measured round peaked at 400 to 407 MiB of
resident memory, because two stores were in memory. The longest run
had 255 rounds. The binary of `just build` on macOS peaked at 2.25 to
2.58 times the resident memory before a round, because macOS gives
memory back late.

Between rounds, the resident memory increased over the rounds. After
the first load, Straum held about 203 MiB. After 60 rounds at an
interval of 30 s, it held 304 MiB. After 255 rounds at an interval of
10 s, it held 382 MiB at its lowest point between two rounds. The peak
of a round did not increase.

Some runs had a container memory limit of 2.05 to 2.3 times the
resident memory after the first load. Their save directory was on a
volume. Straum completed the first load, four rounds and each save.
At the limit, the kernel freed the page cache of the save file and
stopped no process.

A run had 60 rounds, a limit of 2.3 times, `--max-memory` at 2.2
times and a save directory. It skipped no round and stopped no
process. With `--max-memory` at 1.9 times, Straum skipped each round
and served the store of the first load. At 2.1 times and above, each
round completed.

### Keeping widths for a time

The narrowest width holds most cells. Keep it for a recent window only,
and memory follows time, not the size of the tables ([Keeping a width
for a time](spec.md#keeping-a-width-for-a-time)). `just taxi retention` runs
Straum three times on the benchmark's views. Asks within the window
take as long as before, and asks outside it are refused.

![Memory Straum held, by the widths kept](diagrams/perf-retention.svg)

<details>
<summary>How the bench keeps the widths, and each time</summary>

`bench/retention.py` writes the specs and their asks. A duration counts
back from PostgreSQL's time, and the trips are from 2024. So each
duration is offset by the gap from the newest trip before July 2024 to
the server's `now()`. The hours are kept from 14 days before that
trip's day, the days from 91 days before its 7-day bucket. One run on
2026-11-24; cells are those at the narrowest width, both views together.

| Run | Kept for a time | Ready | Held | Against a | Cells | Per week | Per day | Per hour by borough, 14 days |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| a | none | 13.1 s | 207 MiB | 100% | 1,871,038 | 233 µs | 631 µs | 1.5 ms |
| b | 1 hour: 892 days | 12.4 s | 64 MiB | 31% | 172,980 | 241 µs | 614 µs | 1.5 ms |
| c | 1 hour: 892 days; 1 day: 973 days | 12.4 s | 53 MiB | 26% | 172,980 | 232 µs | 423 µs | 1.5 ms |

</details>

### A wide key

`just taxi-month` reads one month with a wider view: 15 minute buckets
keyed by payment type, vendor, pickup zone, dropoff zone and the pickup
zone's names. The two zones together are nearly unique for each trip,
so the month's 2,964,624 trips give 2,322,783 cells at 15 minutes. An
ask over every key reads each cell, and takes about half the time that
PostgreSQL takes. An ask by borough takes 11.3 to 16.3 ms, against 4.1 to 4.3 s.

<details>
<summary>Each step, and the cells for each width</summary>

| Step or ask | Groups | Straum | PostgreSQL |
| --- | ---: | ---: | ---: |
| Load | | 2.0 s | |
| 200 streamed commits | | 5.1 s | |
| A zone renamed, one commit | | 2.4 ms | |
| A zone moved to a new key, one commit | | 2.1 ms | |
| A trip in the renamed zone, one commit | | 2.4 ms | |
| Every key | 2,322,783 to 2,329,715 | 2.7 to 3.2 s | 6.3 to 6.4 s |
| By pickup borough | 8 | 11.3 to 16.3 ms | 4.1 to 4.3 s |

| Rollup | Cells | Trips a cell |
| --- | ---: | ---: |
| Raw trips | 2,964,624 | 1.0 |
| 15 minutes | 2,322,783 | 1.3 |
| 1 hour | 1,685,731 | 1.8 |
| 15 minutes, no dropoff zone | 568,612 | 5.2 |
| 1 day | 519,726 | 5.7 |
| 7 days | 199,398 | 14.9 |

</details>

### A warehouse's tables

A copy of a production database, not in the repository, holds
13,116,878 tasks and two dims. The view keeps about a cell for each
task, 11.9 million cells. Straum held 1,998 to 2,378 MiB: 88 to 104
bytes a cell, with the projections of the dims. Asks took 0.6 to
89.2 ms, against 5 to 1,448 ms in PostgreSQL. Each change to the tasks
or to a dim applied, and Straum did not stop.

<details>
<summary>Each change and each ask</summary>

| Change | Rows | Applied |
| --- | ---: | ---: |
| New tasks for one organization, completed now | 1,000 | 99 ms |
| Open tasks completed, one in fifty | 19,024 | 5.9 s |
| Completed tasks of one day cancelled, one in twenty | 1,873 | 111 ms |
| Tasks of one day deleted, one in thirty | 7,426 | 95 ms |
| Task groups of one day recategorised | 3,365 | 208 ms |
| Storage locations retyped, one in ten | 85,196 | 1.1 s |
| Task groups deleted, one in a hundred | 56,875 | 3.8 s |

| Ask | Rows | PostgreSQL, first | PostgreSQL, second | Straum |
| --- | ---: | ---: | ---: | ---: |
| Picks by organization, one day | 44 | 33 ms | 15 ms | 0.9 ms |
| Picks by organization and category, one week | 110 | 1,448 ms | 751 ms | 89.2 ms |
| Live picks by location type, one day | 3 | 127 ms | 100 ms | 6.7 ms |
| Picks per hour for one organization, one day | 16 | 14 ms | 5 ms | 0.6 ms |

</details>

## Running it yourself

```sh
just taxi               # the asks: PostgreSQL and Straum
just taxi materialized  # and the materialized views
just taxi continuous    # and the continuous aggregates
just taxi transactions  # one large transaction
just taxi retention     # widths kept for a time
just taxi subscribe     # subscriptions
just wal-bench          # the physical WAL
just taxi-month         # the wide key
```

Each needs Docker, a Rust toolchain, [just](https://just.systems) and
[uv](https://docs.astral.sh/uv/). The first run downloads the trips
into `bench/data/`, which git ignores. The loader pins the SHA-256 of
each file, since these counts hold only for those bytes. `just
postgres=17 taxi` picks another PostgreSQL major, and `just taxi
--help` lists the other modes and `--wal physical`.

The runs are on an Apple M2 Pro with 16 GB: PostgreSQL 18.7 in Docker
Desktop with 10 CPUs, and Straum's release build on the same machine.
One Python client times each side, with asyncpg for PostgreSQL and
aiohttp with orjson for Straum. PostgreSQL has its defaults, except
`shared_buffers` at 2 GB, and an index on `pickup_at`. Other work ran
on the machine during some runs, so the times are rough.

Answers are equal when each decimal matches to the last digit.
PostgreSQL's `avg`, variance and standard deviation are rounded half
to even at the places that Straum gives. A run of `just taxi` takes
about 80 seconds once the data is there.

### The views

`bench/trips.sql` holds two views. `trips` is the [quick start's
view](quick-start.md#2-the-spec) with more measures of the fare:
variance, standard deviation, median, p99, mode, and the count, sum and
average of distinct fares. `dropoffs` is the other end of the same
trips: tips, the average distance and fares for each hour and dropoff
zone. At the hour width, `trips` keeps 1,157,581 cells and `dropoffs`
713,457.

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

### The asks

<details>
<summary>The SQL of each ask</summary>

PostgreSQL gets the query anyone would write over the raw tables, in a
session whose time zone is New York's, as the TLC's times are.

```sql
-- Trips
SELECT count(*) FROM yellow_trips;

-- Card trips
SELECT count(*) FROM yellow_trips WHERE payment_type = 1;

-- Trips by pickup borough
SELECT z.borough, count(*)
  FROM yellow_trips t
  LEFT JOIN taxi_zones z ON z.location_id = t.pu_location_id
 GROUP BY z.borough;

-- Fares by payment type
SELECT payment_type, count(*), sum(fare_amount), avg(fare_amount)
  FROM yellow_trips
 GROUP BY payment_type;

-- Fare spread by payment type
SELECT payment_type, var_samp(fare_amount), stddev_samp(fare_amount)
  FROM yellow_trips
 GROUP BY payment_type;

-- Median fare
SELECT percentile_disc(0.5) WITHIN GROUP (ORDER BY fare_amount) FROM yellow_trips;

-- p99 fare by payment type
SELECT payment_type,
       percentile_disc(0.99) WITHIN GROUP (ORDER BY fare_amount)
  FROM yellow_trips
 GROUP BY payment_type;

-- Most common fare by payment type
SELECT payment_type, mode() WITHIN GROUP (ORDER BY fare_amount)
  FROM yellow_trips
 GROUP BY payment_type;

-- Distinct fares by payment type
SELECT payment_type, count(DISTINCT fare_amount), sum(DISTINCT fare_amount),
       avg(DISTINCT fare_amount)
  FROM yellow_trips
 GROUP BY payment_type;

-- Median fare per hour, one day
SELECT date_trunc('hour', pickup_at),
       percentile_disc(0.5) WITHIN GROUP (ORDER BY fare_amount)
  FROM yellow_trips
 WHERE pickup_at >= '2024-01-17' AND pickup_at < '2024-01-18'
 GROUP BY 1;

-- Manhattan pickups, one week
SELECT count(*)
  FROM yellow_trips t
  JOIN taxi_zones z ON z.location_id = t.pu_location_id
 WHERE z.borough = 'Manhattan'
   AND t.pickup_at >= '2024-01-08' AND t.pickup_at < '2024-01-15';

-- Trips per hour, one day
SELECT date_trunc('hour', pickup_at), count(*)
  FROM yellow_trips
 WHERE pickup_at >= '2024-01-17' AND pickup_at < '2024-01-18'
 GROUP BY 1;

-- Trips per hour by borough, one month
SELECT date_bin('1 hour', t.pickup_at, timestamptz 'epoch'), z.borough, count(*)
  FROM yellow_trips t
  LEFT JOIN taxi_zones z ON z.location_id = t.pu_location_id
 WHERE t.pickup_at >= '2024-01-01T00:00:00Z' AND t.pickup_at < '2024-02-01T00:00:00Z'
 GROUP BY 1, 2;

-- Trips per day by borough, one month
SELECT date_bin('1 day', t.pickup_at, timestamptz 'epoch'), z.borough, count(*)
  FROM yellow_trips t
  LEFT JOIN taxi_zones z ON z.location_id = t.pu_location_id
 WHERE t.pickup_at >= '2024-01-01T00:00:00Z' AND t.pickup_at < '2024-02-01T00:00:00Z'
 GROUP BY 1, 2;

-- Fares per week
SELECT date_bin('7 days', pickup_at, timestamptz 'epoch'), count(*),
       sum(fare_amount)
  FROM yellow_trips
 WHERE pickup_at IS NOT NULL
 GROUP BY 1;

-- Tips by dropoff borough
SELECT z.borough, count(*), sum(t.tip_amount), avg(t.trip_distance),
       sum(t.fare_amount)
  FROM yellow_trips t
  LEFT JOIN taxi_zones z ON z.location_id = t.do_location_id
 GROUP BY z.borough;
```

Straum gets the same asks over the views, every value a parameter;
`bench/taxi.py` holds both. Where the SQL has no range, the ask's is
2000 to 2030, which holds every trip; Fares per week leaves its range
open instead, so it reads every bucket Straum holds. An example:

```sql
-- Trips by pickup borough
SELECT borough, trips FROM trips
 WHERE bucket >= $1 AND bucket < $2
 GROUP BY borough
```

</details>

Every rule of a [spec](spec.md), every [ask and endpoint](asks.md) and
every [command and flag](cli.md) are in the reference.
