#!/usr/bin/env -S uv run --script
# /// script
# requires-python = "==3.14.*"
# dependencies = [
#     "aiohttp", "asyncpg", "orjson", "psutil", "pyarrow", "tabulate",
# ]
#
# [tool.uv]
# exclude-newer = "2026-11-01T00:00:00Z"
# ///
"""Straum and PostgreSQL on six months of New York taxi trips, at the
major STRAUM_TEST_POSTGRES names, 18 by default.

Every mode loads the trips into a throwaway PostgreSQL and starts
`straum run` on bench/trips.sql. An answer of Straum must equal
PostgreSQL's before its time counts: decimals exactly, PostgreSQL's avg
rounded half to even at Straum's places. docs/src/performance.md has the
results of each mode.

Needs Docker, cargo, just and uv. Downloads go to bench/data, which git
ignores.
"""

import argparse
import asyncio
import bisect
import collections
import contextlib
import dataclasses
import datetime
import decimal
import functools
import json
import pathlib
import random
import socket
import statistics
import subprocess
import sys
import tempfile
import time

import aiohttp
import asyncpg
import orjson
import psutil
import stack
import tabulate
from answers import alike, duration, median
from materialized import (
    CHANGED_TRIPS,
    HYPERTABLE_STATEMENTS,
    INDEXES,
    MATERIALIZED_ASKS,
    continuous_statement,
    materialized_statement,
)

ROOT = pathlib.Path(__file__).resolve().parents[1]
SPEC = ROOT / "bench" / "trips.sql"
STRAUM = ROOT / "target" / "release" / "straum"

# The asks name a range from 2000 to 2030, which holds every trip, so each
# matches SQL without one; an ask may leave either end open too.
ALL_TIME = ["2000-01-01T00:00:00Z", "2030-01-01T00:00:00Z"]
ONE_DAY = ["2024-01-17T00:00:00-05:00", "2024-01-18T00:00:00-05:00"]
# January 2024 in UTC days, on the edges of the view's day buckets.
ONE_MONTH = ["2024-01-01T00:00:00Z", "2024-02-01T00:00:00Z"]

# Each ask as PostgreSQL SQL over the raw tables, then as a Straum SQL ask
# over one of the views, whose values must be parameters.
ASKS = [
    (
        "Trips",
        "SELECT count(*) FROM yellow_trips",
        "SELECT trips FROM trips WHERE bucket >= $1 AND bucket < $2",
        ALL_TIME,
    ),
    (
        "Card trips",
        "SELECT count(*) FROM yellow_trips WHERE payment_type = 1",
        """SELECT trips FROM trips
            WHERE payment_type = $1 AND bucket >= $2 AND bucket < $3""",
        [1, *ALL_TIME],
    ),
    (
        "Trips by pickup borough",
        """SELECT z.borough, count(*)
             FROM yellow_trips t
             LEFT JOIN taxi_zones z ON z.location_id = t.pu_location_id
            GROUP BY z.borough""",
        """SELECT borough, trips FROM trips
            WHERE bucket >= $1 AND bucket < $2
            GROUP BY borough""",
        ALL_TIME,
    ),
    (
        "Fares by payment type",
        """SELECT payment_type, count(*), sum(fare_amount), avg(fare_amount)
             FROM yellow_trips
            GROUP BY payment_type""",
        """SELECT payment_type, trips, fare, avg_fare FROM trips
            WHERE bucket >= $1 AND bucket < $2
            GROUP BY payment_type""",
        ALL_TIME,
    ),
    (
        "Fare spread by payment type",
        """SELECT payment_type, var_samp(fare_amount), stddev_samp(fare_amount)
             FROM yellow_trips
            GROUP BY payment_type""",
        """SELECT payment_type, fare_variance, fare_deviation FROM trips
            WHERE bucket >= $1 AND bucket < $2
            GROUP BY payment_type""",
        ALL_TIME,
    ),
    (
        "Median fare",
        "SELECT percentile_disc(0.5) WITHIN GROUP (ORDER BY fare_amount) FROM yellow_trips",
        "SELECT median_fare FROM trips WHERE bucket >= $1 AND bucket < $2",
        ALL_TIME,
    ),
    (
        "p99 fare by payment type",
        """SELECT payment_type,
                  percentile_disc(0.99) WITHIN GROUP (ORDER BY fare_amount)
             FROM yellow_trips
            GROUP BY payment_type""",
        """SELECT payment_type, p99_fare FROM trips
            WHERE bucket >= $1 AND bucket < $2
            GROUP BY payment_type""",
        ALL_TIME,
    ),
    (
        "Most common fare by payment type",
        """SELECT payment_type, mode() WITHIN GROUP (ORDER BY fare_amount)
             FROM yellow_trips
            GROUP BY payment_type""",
        """SELECT payment_type, common_fare FROM trips
            WHERE bucket >= $1 AND bucket < $2
            GROUP BY payment_type""",
        ALL_TIME,
    ),
    (
        "Distinct fares by payment type",
        """SELECT payment_type, count(DISTINCT fare_amount), sum(DISTINCT fare_amount),
                  avg(DISTINCT fare_amount)
             FROM yellow_trips
            GROUP BY payment_type""",
        """SELECT payment_type, distinct_fares, distinct_fare_sum, distinct_fare_avg
             FROM trips
            WHERE bucket >= $1 AND bucket < $2
            GROUP BY payment_type""",
        ALL_TIME,
    ),
    (
        "Median fare per hour, one day",
        """SELECT date_trunc('hour', pickup_at),
                  percentile_disc(0.5) WITHIN GROUP (ORDER BY fare_amount)
             FROM yellow_trips
            WHERE pickup_at >= '2024-01-17' AND pickup_at < '2024-01-18'
            GROUP BY 1""",
        """SELECT bucket, median_fare FROM trips
            WHERE bucket >= $1 AND bucket < $2
            GROUP BY bucket""",
        ONE_DAY,
    ),
    (
        "Manhattan pickups, one week",
        """SELECT count(*)
             FROM yellow_trips t
             JOIN taxi_zones z ON z.location_id = t.pu_location_id
            WHERE z.borough = 'Manhattan'
              AND t.pickup_at >= '2024-01-08' AND t.pickup_at < '2024-01-15'""",
        """SELECT trips FROM trips
            WHERE borough = $1 AND bucket >= $2 AND bucket < $3""",
        ["Manhattan", "2024-01-08T00:00:00-05:00", "2024-01-15T00:00:00-05:00"],
    ),
    (
        "Trips per hour, one day",
        """SELECT date_trunc('hour', pickup_at), count(*)
             FROM yellow_trips
            WHERE pickup_at >= '2024-01-17' AND pickup_at < '2024-01-18'
            GROUP BY 1""",
        """SELECT bucket, trips FROM trips
            WHERE bucket >= $1 AND bucket < $2
            GROUP BY bucket""",
        ONE_DAY,
    ),
    # One month by borough, rows an hour then a day apart: the daily rows
    # read the view's day buckets, one stored bucket a row. Days are UTC
    # days, on the epoch grid, as date_bin with the epoch origin bins them.
    (
        "Trips per hour by borough, one month",
        """SELECT date_bin('1 hour', t.pickup_at, timestamptz 'epoch'), z.borough, count(*)
             FROM yellow_trips t
             LEFT JOIN taxi_zones z ON z.location_id = t.pu_location_id
            WHERE t.pickup_at >= '2024-01-01T00:00:00Z' AND t.pickup_at < '2024-02-01T00:00:00Z'
            GROUP BY 1, 2""",
        """SELECT bucket, borough, trips FROM trips
            WHERE bucket >= $1 AND bucket < $2
            GROUP BY bucket, borough""",
        ONE_MONTH,
    ),
    (
        "Trips per day by borough, one month",
        """SELECT date_bin('1 day', t.pickup_at, timestamptz 'epoch'), z.borough, count(*)
             FROM yellow_trips t
             LEFT JOIN taxi_zones z ON z.location_id = t.pu_location_id
            WHERE t.pickup_at >= '2024-01-01T00:00:00Z' AND t.pickup_at < '2024-02-01T00:00:00Z'
            GROUP BY 1, 2""",
        """SELECT buckets(bucket, '1 day'), borough, trips FROM trips
            WHERE bucket >= $1 AND bucket < $2
            GROUP BY buckets(bucket, '1 day'), borough""",
        ONE_MONTH,
    ),
    # 7-day rows start on Thursdays, the epoch's weekday. Open ends read
    # every bucket held, so a stray old trip makes a row of its own.
    (
        "Fares per week",
        """SELECT date_bin('7 days', pickup_at, timestamptz 'epoch'), count(*),
                  sum(fare_amount)
             FROM yellow_trips
            WHERE pickup_at IS NOT NULL
            GROUP BY 1""",
        """SELECT buckets(bucket, '7 days'), trips, fare FROM trips
            GROUP BY buckets(bucket, '7 days')""",
        [],
    ),
    (
        "Tips by dropoff borough",
        """SELECT z.borough, count(*), sum(t.tip_amount), avg(t.trip_distance),
                  sum(t.fare_amount)
             FROM yellow_trips t
             LEFT JOIN taxi_zones z ON z.location_id = t.do_location_id
            GROUP BY z.borough""",
        """SELECT borough, trips, tips, avg_distance, fare FROM dropoffs
            WHERE bucket >= $1 AND bucket < $2
            GROUP BY borough""",
        ALL_TIME,
    ),
]


def ask_named(name: str) -> tuple[str, str, str, list]:
    return next(each for each in ASKS if each[0] == name)


def ask_body(query: str, parameters: list) -> bytes:
    return orjson.dumps({"query": query, "parameters": parameters})


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "mode",
        nargs="?",
        choices=MODES,
        default="asks",
        help="; ".join(f"{name}: {mode.__doc__}" for name, mode in MODES.items()),
    )
    parser.add_argument(
        "--subscriptions",
        type=int,
        default=100,
        help="subscribe: how many stay open, at most 900 (default 100)",
    )
    parser.add_argument(
        "--different-asks",
        action="store_true",
        help="subscribe: start the range of each ask one hour before the last one's,"
        " so that no two are equal",
    )
    args = parser.parse_args()
    mode = MODES[args.mode]
    if args.mode == "subscribe":
        mode = functools.partial(
            subscribe, count=args.subscriptions, different=args.different_asks
        )
    subprocess.run(["just", "build"], cwd=ROOT, check=True)
    settings = {
        # The defaults but for shared_buffers, sized as a server's would be.
        "wal_level": "logical",
        "shared_buffers": "2GB",
        # These only make the load faster.
        "full_page_writes": "off",
        "max_wal_size": "16GB",
        "checkpoint_timeout": "1h",
        "maintenance_work_mem": "1GB",
        "max_parallel_maintenance_workers": "4",
    }
    image = stack.POSTGRES_IMAGE
    environment = {}
    if args.mode == "continuous":
        image = stack.TIMESCALE_IMAGE
        settings["shared_preload_libraries"] = "timescaledb"
        # Send no reports out.
        settings["timescaledb.telemetry_level"] = "off"
        # Else the image changes the settings at the first start, and its
        # times do not compare with those of the other modes.
        environment["NO_TS_TUNE"] = "true"
    log("starting PostgreSQL")
    with stack.postgres(image, settings, environment) as server:
        # One month is enough for the subscriptions, which ask for January.
        months = 1 if args.mode == "subscribe" else 6
        log(f"loading {months} months")
        server.load_taxi_trips(months)
        asyncio.run(run(server, mode))


async def run(server: stack.Postgres, mode) -> None:
    pg = await asyncpg.connect(
        f"postgres://postgres:{server.password}@{server.address}/postgres",
        server_settings={"timezone": "America/New_York"},
    )
    # The asks over a week or a day read this index.
    await pg.execute("CREATE INDEX ON yellow_trips (pickup_at)")
    await pg.execute("VACUUM ANALYZE")
    await pg.execute(subprocess.check_output([STRAUM, "plan", SPEC], text=True, env={}))
    await pg.execute(f"ALTER ROLE straum REPLICATION PASSWORD '{server.password}'")
    dsn = (
        f"postgres://straum:{server.password}@{server.address}/postgres?sslmode=disable"
    )
    await mode(pg, functools.partial(serve, dsn))


@dataclasses.dataclass(frozen=True)
class Straum:
    """A `straum run` that is ready."""

    url: str
    http: aiohttp.ClientSession
    process: psutil.Process
    seconds_to_ready: float


@contextlib.asynccontextmanager
async def serve(dsn: str, *flags: str, spec: pathlib.Path = SPEC):
    """`straum run` on `spec` with `flags`, once it is ready."""
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        address = f"127.0.0.1:{s.getsockname()[1]}"
    started = time.perf_counter()
    # Only the DSN, so the caller's STRAUM_* and PG* variables change nothing.
    server = await asyncio.create_subprocess_exec(
        *[STRAUM, "run", spec, "--listen", address, *flags], env={"STRAUM_DSN": dsn}
    )
    try:
        async with aiohttp.ClientSession(
            f"http://{address}",
            headers={"Content-Type": "application/json"},
            connector=aiohttp.TCPConnector(limit=0),
            timeout=aiohttp.ClientTimeout(total=None),
        ) as http:
            while not await is_ready(http):
                if server.returncode is not None:
                    raise SystemExit("taxi: straum stopped")
                await asyncio.sleep(0.05)
            seconds = time.perf_counter() - started
            yield Straum(f"http://{address}", http, psutil.Process(server.pid), seconds)
    finally:
        with contextlib.suppress(ProcessLookupError):
            server.terminate()
        await server.wait()


async def is_ready(http: aiohttp.ClientSession) -> bool:
    with contextlib.suppress(aiohttp.ClientError):
        async with http.get("/readyz") as response:
            return response.status == 200
    return False


async def shell(pg: asyncpg.Connection, serve) -> None:
    """opens straum shell at the trips"""
    async with serve() as straum:
        process = await asyncio.create_subprocess_exec(
            STRAUM, "shell", "--url", straum.url
        )
        await process.wait()


async def asks(pg: asyncpg.Connection, serve, summary: str = "") -> None:
    """times each ask on PostgreSQL and on Straum (default)"""
    trips, size = await pg.fetchrow(
        "SELECT count(*), pg_total_relation_size('yellow_trips') FROM yellow_trips"
    )
    rows = []
    async with serve() as straum:
        ready = f"ready in {straum.seconds_to_ready:.1f} s"
        held = mebibytes(memory(straum.process))
        log("asking")
        for name, sql, query, parameters in ASKS:
            body = ask_body(query, parameters)
            row = [name, await check(pg, straum.http, name, sql, body)]
            row.append(duration(await median(lambda sql=sql: pg.fetch(sql))))
            if summary:
                row.append(await summary_time(pg, straum.http, name, body))
            row.append(duration(await median(lambda body=body: ask(straum.http, body))))
            rows.append(row)
    summaries = [summary] if summary else []
    print(f"PostgreSQL: {trips:,} trips, {mebibytes(size)}. Straum: {ready}, {held}.\n")
    print_table(["Ask", "Rows", "PostgreSQL", *summaries, "Straum"], rows)


async def summary_time(
    pg: asyncpg.Connection, http: aiohttp.ClientSession, name: str, body: bytes
) -> str:
    """The time of the ask over the views of bench/materialized.py."""
    sql = MATERIALIZED_ASKS[name]
    if sql is None:
        return "needs the raw rows"
    await check(pg, http, f"{name}, from the hourly rows", sql, body)
    return duration(await median(lambda: pg.fetch(sql)))


# Each refresh is timed this many times, and the median counts.
REFRESH_RUNS = 3


async def timed(pg: asyncpg.Connection, *statements: str) -> float:
    start = time.perf_counter()
    for statement in statements:
        await pg.execute(statement)
    return time.perf_counter() - start


async def materialized(pg: asyncpg.Connection, serve) -> None:
    """times the asks on materialized views too, and their build and refresh"""
    rows = []
    for name, keys in INDEXES.items():
        log(f"building and refreshing {name}")
        index = f"CREATE UNIQUE INDEX ON {name} {keys}"
        row = [name, duration(await timed(pg, materialized_statement(name), index))]
        for how in ["", "CONCURRENTLY"]:
            refresh = f"REFRESH MATERIALIZED VIEW {how} {name}"
            times = [await timed(pg, refresh) for _ in range(REFRESH_RUNS)]
            row.append(duration(statistics.median(times)))
        # The size and the answers are those after an autovacuum.
        await pg.execute(f"VACUUM ANALYZE {name}")
        size = await pg.fetchval(f"SELECT pg_total_relation_size('{name}')")
        rows.append([*row, mebibytes(size)])
    headers = ["Materialized view", "Build", "Refresh", "Refresh concurrently", "Size"]
    print_table(headers, rows)
    await asks(pg, serve, "Materialized view")


async def continuous(pg: asyncpg.Connection, serve) -> None:
    """times the asks on TimescaleDB continuous aggregates too, and their upkeep"""
    log("copying the trips into a hypertable")
    await timed(
        pg, "CREATE EXTENSION IF NOT EXISTS timescaledb", *HYPERTABLE_STATEMENTS
    )
    await pg.execute("VACUUM ANALYZE")
    log("building and refreshing the continuous aggregates")
    built = {name: await timed(pg, continuous_statement(name)) for name in INDEXES}
    times = collections.defaultdict(list)
    for _ in range(REFRESH_RUNS):
        for change, update in CHANGED_TRIPS.items():
            await pg.execute(update)
            for name in INDEXES:
                refresh = f"CALL refresh_continuous_aggregate('{name}', NULL, NULL)"
                times[name, change].append(await timed(pg, refresh))
    await pg.execute("VACUUM ANALYZE")
    rows = []
    for name in INDEXES:
        size = await pg.fetchval(
            """SELECT hypertable_size(format('%I.%I',
                      materialization_hypertable_schema,
                      materialization_hypertable_name)::regclass)
                 FROM timescaledb_information.continuous_aggregates
                WHERE view_name = $1""",
            name,
        )
        refreshes = [statistics.median(times[name, change]) for change in CHANGED_TRIPS]
        rows.append([name, *map(duration, [built[name], *refreshes]), mebibytes(size)])
    refreshed = [f"Refresh, {change}" for change in CHANGED_TRIPS]
    print_table(["Continuous aggregate", "Build", *refreshed, "Size"], rows)
    await asks(pg, serve, "Continuous aggregate")


async def retention(pg: asyncpg.Connection, serve) -> None:
    """the memory that widths kept for a time save"""
    # A width is kept for a time back from now, and the trips are of 2024. So
    # each time gets the days since the newest trip. A few trips have a wrong,
    # later year.
    days = await pg.fetchval(
        """SELECT extract(day FROM now() - max(pickup_at))::int FROM yellow_trips
            WHERE pickup_at < '2024-07-01T00:00:00Z'"""
    )
    hours = f"keep('1 hour', '{days + 14} days')"
    # A multiple of the next wider width, 7 days.
    keep_days = f"keep('1 day', '{(days + 91) // 7 * 7 + 7} days')"
    # The last 14 days, which each run holds by the hour.
    start, end = "2024-06-17T00:00:00Z", "2024-07-01T00:00:00Z"
    _, sql, query, _ = ask_named("Trips per hour by borough, one month")
    sql = sql.replace(ONE_MONTH[0], start).replace(ONE_MONTH[1], end)
    _, weekly_sql, weekly, _ = ask_named("Fares per week")
    rows = []
    for kept, widths in [
        ("every width", "'1 hour', '1 day', '7 days'"),
        ("hours of 14 days", f"{hours}, '1 day', '7 days'"),
        ("hours of 14 days, days of 91 days", f"{hours}, {keep_days}, '7 days'"),
    ]:
        log(f"keeping {kept}")
        with tempfile.NamedTemporaryFile("w", suffix=".sql") as spec:
            spec.write(SPEC.read_text().replace("'1 hour', '1 day', '7 days'", widths))
            spec.flush()
            async with serve(spec=spec.name) as straum:
                row = [kept, mebibytes(memory(straum.process))]
                for sql_side, body in [
                    (weekly_sql, ask_body(weekly, [])),
                    (sql, ask_body(query, [start, end])),
                ]:
                    await check(pg, straum.http, kept, sql_side, body)
                    seconds = await median(lambda body=body: ask(straum.http, body))
                    row.append(duration(seconds))
        rows.append(row)
    print_table(["Kept", "Memory", "Fares per week", "Trips per hour, 14 days"], rows)


async def transactions(pg: asyncpg.Connection, serve) -> None:
    """what one large transaction costs Straum"""
    _, sql, query, parameters = ask_named("Fares by payment type")
    fares = ask_body(query, parameters)
    rows = []
    # The cap is out of the way: this measures what it would prevent.
    async with serve("--max-transaction-rows", "10000000") as straum:
        resident = straum.process.memory_info().rss
        for n in [1_000, 10_000, 100_000, 1_000_000]:
            log(f"updating {n:,} rows in one transaction")
            applied, longest, peak = await transaction(pg, straum, n)
            await check(pg, straum.http, f"fares after {n:,} rows", sql, fares)
            grown = mebibytes(max(0, peak - resident))
            rows.append([f"{n:,}", duration(applied), duration(longest), grown])
    print_table(
        ["Rows changed", "Commit to applied", "Longest ask meanwhile", "Memory grown"],
        rows,
    )


async def transaction(
    pg: asyncpg.Connection, straum: Straum, n: int
) -> tuple[float, float, int]:
    """Changes `n` rows in one transaction: the seconds from its commit until
    Straum had applied it, the longest ask meanwhile, and Straum's largest
    resident set meanwhile, in bytes."""
    before = lsn(await pg.fetchval("SELECT pg_current_wal_lsn()::text"))
    finished = asyncio.Event()
    asker = asyncio.create_task(longest_ask(straum.http, finished))
    await pg.execute(
        f"UPDATE yellow_trips SET fare_amount = fare_amount + 1 WHERE id <= {n}"
    )
    committed = time.perf_counter()
    peak = 0
    # The update is the next commit after `before`, so Straum is past it once
    # its applied position is. The rows wait in Straum meanwhile.
    while await applied_lsn(straum.http) <= before:
        peak = max(peak, straum.process.memory_info().rss)
        await asyncio.sleep(0.002)
    took = time.perf_counter() - committed
    finished.set()
    return took, await asker, max(peak, straum.process.memory_info().rss)


async def longest_ask(http: aiohttp.ClientSession, finished: asyncio.Event) -> float:
    """Asks for one day of hour buckets, as a dashboard does, back to back
    until `finished`: the seconds of the longest ask."""
    _, _, query, parameters = ask_named("Trips per hour, one day")
    body = ask_body(query, parameters)
    longest = 0.0
    while not finished.is_set():
        start = time.perf_counter()
        await ask(http, body)
        longest = max(longest, time.perf_counter() - start)
    return longest


async def applied_lsn(http: aiohttp.ClientSession) -> int:
    """The applied position in /status, or 0 while it has none."""
    async with http.get("/status") as response:
        for line in (await response.text()).splitlines():
            if line.startswith("applied:") and "/" in line:
                return lsn(line.removeprefix("applied:").split(",")[0])
    return 0


COMMITS_PER_SECOND = 10
WRITE_SECONDS = 30
# A copy of a card trip of 2024-01-17, which changes one row of the answer.
INSERT = """INSERT INTO yellow_trips (vendor_id, pickup_at, pu_location_id,
                   do_location_id, payment_type, fare_amount, tip_amount, trip_distance)
            SELECT vendor_id, pickup_at, pu_location_id,
                   do_location_id, payment_type, fare_amount, tip_amount, trip_distance
              FROM yellow_trips WHERE id = $1"""


async def subscribe(
    pg: asyncpg.Connection, serve, count: int = 100, different: bool = False
) -> None:
    """what POST /subscribe sends for a commit, and its cost"""
    trips = await pg.fetchval(
        f"""SELECT array_agg(id) FROM yellow_trips WHERE payment_type = 1
               AND pickup_at >= '{ONE_DAY[0]}' AND pickup_at < '{ONE_DAY[1]}'"""
    )
    name, _, query, (start, end) = ask_named("Trips per hour by borough, one month")
    first = datetime.datetime.fromisoformat(start)
    bodies = []
    for number in range(count):
        earlier = first - datetime.timedelta(hours=number if different else 0)
        bodies.append(ask_body(query, [f"{earlier:%Y-%m-%dT%H:%M:%SZ}", end]))
    # The LSN, the arrival and the bytes of each patch, for each subscription.
    streams: list[list[tuple[int, float, int]]] = []
    async with serve() as straum, asyncio.TaskGroup() as group:
        log("committing with no subscriptions")
        cpu_without, _ = await write(pg, straum.process, trips)
        log(f"committing with {count} subscriptions")
        readers = []
        for body in bodies:
            opened = asyncio.Event()
            streams.append([])
            reader = follow(straum.http, body, opened, streams[-1])
            readers.append(group.create_task(reader))
            await asyncio.wait_for(opened.wait(), 30)
        cpu_with, commits = await write(pg, straum.process, trips)
        last, _ = commits[-1]
        async with asyncio.timeout(30):
            while any(not patches or patches[-1][0] <= last for patches in streams):
                await asyncio.sleep(0.01)
        async with straum.http.post("/ask", data=bodies[0]) as response:
            ask_bytes = len(await response.read())
        for reader in readers:
            reader.cancel()
    since = []
    for patches in streams:
        for position, committed in commits:
            # The first patch past the position before a commit holds it.
            index = bisect.bisect_right(patches, position, key=lambda patch: patch[0])
            since.append(patches[index][1] - committed)
    since.sort()
    patch_bytes = statistics.median(size for patches in streams for *_, size in patches)
    print(f"{count} {'different' if different else 'equal'} asks: {name}.\n")
    rows = [
        ("Commit to event, median", duration(statistics.median(since))),
        ("Commit to event, p99", duration(since[int(len(since) * 0.99)])),
        ("Commit to event, max", duration(since[-1])),
        ("Bytes of a patch, median", f"{patch_bytes:,.0f}"),
        ("Bytes of a `POST /ask`", f"{ask_bytes:,}"),
        ("Straum CPU of the subscriptions", f"{cpu_with - cpu_without:.1%} of a core"),
    ]
    print_table(["Measure", "Value"], rows)


async def write(
    pg: asyncpg.Connection, process: psutil.Process, trips: list[int]
) -> tuple[float, list[tuple[int, float]]]:
    """Commits at COMMITS_PER_SECOND for WRITE_SECONDS: the part of a core
    that Straum used, and for each commit the WAL position before it and the
    time when it returned."""
    commits = []
    before = process.cpu_times()
    start = time.perf_counter()
    for number in range(COMMITS_PER_SECOND * WRITE_SECONDS):
        due = start + number / COMMITS_PER_SECOND
        await asyncio.sleep(max(0.0, due - time.perf_counter()))
        position = lsn(await pg.fetchval("SELECT pg_current_wal_insert_lsn()::text"))
        await pg.execute(INSERT, random.choice(trips))
        commits.append((position, time.perf_counter()))
    elapsed = time.perf_counter() - start
    after = process.cpu_times()
    used = after.user + after.system - before.user - before.system
    return used / elapsed, commits


async def follow(
    http: aiohttp.ClientSession,
    body: bytes,
    opened: asyncio.Event,
    patches: list[tuple[int, float, int]],
) -> None:
    """Adds each patch of a new POST /subscribe to `patches`. Sets `opened`
    when the rows event comes."""
    async with http.post("/subscribe", data=body) as response:
        buffer = b""
        async for chunk in response.content.iter_any():
            arrived = time.perf_counter()
            # A blank line ends a frame, and the JSON has no newline.
            *frames, buffer = (buffer + chunk).split(b"\n\n")
            for frame in frames:
                fields = dict(line.split(b": ", 1) for line in frame.split(b"\n"))
                match fields[b"event"]:
                    case b"rows":
                        opened.set()
                    case b"patch":
                        position = lsn(fields[b"id"].decode())
                        patches.append((position, arrived, len(frame) + 2))
                    case b"error" | b"end":
                        raise SystemExit(f"taxi: {frame.decode()}")
    raise SystemExit(f"taxi: POST /subscribe ended with status {response.status}")


async def check(
    pg: asyncpg.Connection,
    http: aiohttp.ClientSession,
    name: str,
    sql: str,
    body: bytes,
) -> int:
    """Fails unless both sides answer alike; the rows they answered."""
    expected = [list(row.values()) for row in await pg.fetch(sql)]
    # orjson reads a decimal as a float, which rounds.
    exact = functools.partial(json.loads, parse_float=decimal.Decimal)
    got = [list(row.values()) for row in await ask(http, body, exact)]
    if not alike(got, expected):
        raise SystemExit(f"taxi: {name}: Straum answered {got}, PostgreSQL {expected}")
    return len(got)


async def ask(http: aiohttp.ClientSession, body: bytes, decode=orjson.loads) -> list:
    async with http.post("/ask", data=body) as response:
        reply = await response.read()
    if response.status != 200:
        raise SystemExit(f"taxi: straum answered {response.status}: {reply.decode()}")
    return decode(reply)["rows"]


def memory(process: psutil.Process) -> int:
    """The bytes `process` holds. On macOS the resident set leaves out
    pages the system compressed, which a busy machine does at once, so
    this reads the footprint, which counts them."""
    if sys.platform != "darwin":
        return process.memory_info().rss
    with tempfile.NamedTemporaryFile(suffix=".json") as report:
        subprocess.run(
            ["/usr/bin/footprint", "-p", str(process.pid), "-j", report.name],
            check=True,
            capture_output=True,
        )
        return json.load(report)["processes"][0]["footprint"]


def mebibytes(count: int) -> str:
    return f"{count / 2**20:,.0f} MiB"


def lsn(text: str) -> int:
    high, low = text.split("/")
    return (int(high, 16) << 32) | int(low, 16)


def print_table(headers: list[str], rows: list) -> None:
    align = ["left", *["right"] * (len(headers) - 1)]
    print(
        tabulate.tabulate(
            rows, headers, tablefmt="pipe", colalign=align, disable_numparse=True
        )
    )
    print()


def log(message: str) -> None:
    print(f"taxi: {message}", file=sys.stderr, flush=True)


MODES = {
    "asks": asks,
    "transactions": transactions,
    "materialized": materialized,
    "continuous": continuous,
    "retention": retention,
    "subscribe": subscribe,
    "shell": shell,
}

if __name__ == "__main__":
    main()
