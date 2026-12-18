#!/usr/bin/env -S uv run --script
# /// script
# requires-python = "==3.14.*"
# dependencies = ["aiohttp", "asyncpg", "orjson", "psutil", "tabulate"]
#
# [tool.uv]
# exclude-newer = "2026-11-01T00:00:00Z"
# ///
"""Subscriptions of POST /subscribe on one month of New York taxi trips.

The script loads January's trips into a PostgreSQL of its own. It builds
Straum and starts `straum run` on bench/trips.sql, as bench/taxi.py does.
Then it opens the subscriptions to one ask of bench/taxi.py. With
--different-asks, the range of each ask starts one hour earlier than the
range of the ask before it, so no two subscriptions send an equal ask. A
writer inserts copies of random trips of 2024-01-17 at the given rate.
Each copy changes the answer of each ask that --ask accepts.

The table gives these measures:

- The time from a commit, when PostgreSQL returns it to the writer, to
  the first event past its LSN on each subscription.
- The bytes of each patch event, and the bytes of a new POST /ask.
- The CPU time of Straum with no commits and while the writer commits,
  without and with the subscriptions. The difference is the cost of the
  subscriptions.

After the last commit, the script sends each ask to POST /ask. The rows
event and the patches of each subscription must give the rows of the
answer to its ask at the same LSN. If they do not, the script stops with
an error.

One Python process reads all subscriptions. With many subscriptions,
this client can make the time to a patch longer.
"""

import argparse
import asyncio
import bisect
import datetime
import os
import random
import resource
import secrets
import statistics
import subprocess
import sys
import time

import aiohttp
import orjson
import psutil
import taxi
from answers import duration
from stack import (
    POSTGRES,
    POSTGRES_PORT,
    Stack,
    connected,
    run_environment,
    superuser_statements,
)

# The asks read January, and one month loads in the shortest time.
MONTHS = 1
# The writer copies card trips of this day, so a copy changes each ask in
# ASKS. A median, a mode or a distinct count can stay the same, and then
# no patch comes.
DAY = taxi.ONE_DAY
CARD = 1
ASKS = [
    "Trips",
    "Card trips",
    "Trips by pickup borough",
    "Fares by payment type",
    "Trips per hour, one day",
    "Trips per hour by borough, one month",
    "Trips per day by borough, one month",
    "Fares per week",
    "Tips by dropoff borough",
]
# One row for each hour and borough of a month: a copy changes one row.
DEFAULT_ASK = "Trips per hour by borough, one month"
# The trip columns that a copy takes: all but the identity.
COLUMNS_SQL = """SELECT string_agg(quote_ident(column_name), ', ' ORDER BY ordinal_position)
                   FROM information_schema.columns
                  WHERE table_name = 'yellow_trips' AND column_name <> 'id'"""
# How long each measure of the CPU time with no commits takes.
IDLE_SECONDS = 10
# The longest wait for a rows event, and for the patch of the last commit.
SETTLE_SECONDS = 30
# The longest --seconds. Straum closes a connection after 300 s
# (CONNECTION_DEADLINE in crates/straum-http/src/lib.rs). The other steps of
# a run need the remaining time.
LONGEST_SECONDS = 200
# Straum serves 984 connections at once (MAX_CONNECTIONS in
# crates/straum-http/src/lib.rs). A connection past them gets no reply, so
# --subscriptions stays below them.
MOST_HELD = 900
# The open files of this process. Straum gets the same limit, and it needs
# 1024 (OPEN_FILES in crates/straum-http/src/lib.rs).
OPEN_FILES = 4096


class Subscription:
    """One open POST /subscribe: its rows by row key, and the LSN, the
    arrival time and the bytes of each rows and patch event."""

    def __init__(self, response: aiohttp.ClientResponse, body: bytes) -> None:
        self.response = response
        self.body = body
        self.key: list[str] | None = None
        self.rows: dict[tuple, dict] = {}
        self.ids: list[int] = []
        self.arrivals: list[float] = []
        self.rows_bytes = 0
        self.patch_bytes: list[int] = []
        # The id of the last event, as_of events too.
        self.last = 0
        # Why the stream stopped, or None while it runs.
        self.stopped: str | None = None
        self.ready = asyncio.Event()
        self.task = asyncio.create_task(self.read())

    async def read(self) -> None:
        buffer = bytearray()
        try:
            async for chunk in self.response.content.iter_any():
                arrived = time.perf_counter()
                buffer += chunk
                for frame in split_frames(buffer):
                    self.apply(*parse(frame), len(frame) + 2, arrived)
            self.stopped = "the stream stopped with no end event"
        # Each fault stops this subscription, and the run stops at its next
        # check.
        except (aiohttp.ClientError, ValueError, KeyError, TypeError) as error:
            self.stopped = f"{type(error).__name__}: {error}"
        finally:
            self.ready.set()

    def apply(
        self, position: int, event: str, data: bytes, size: int, arrived: float
    ) -> None:
        if position < self.last:
            raise ValueError(f"an event went back from {lsn_text(self.last)}")
        self.last = position
        match event:
            case "rows":
                answer = orjson.loads(data)
                self.key = answer["key"]
                self.rows = keyed(answer["rows"], answer["key"])
                self.rows_bytes = self.rows_bytes or size
                self.ready.set()
            case "patch":
                if self.key is None:
                    raise ValueError("a patch came before the rows event")
                patch = orjson.loads(data)
                for deleted in patch["delete"]:
                    if self.rows.pop(row_key(deleted, self.key), None) is None:
                        raise ValueError(
                            f"a patch deletes a row that it does not hold: {deleted}"
                        )
                for row in patch["upsert"]:
                    self.rows[row_key(row, self.key)] = row
                self.patch_bytes.append(size)
            case "error":
                raise ValueError(f"an error event came: {orjson.loads(data)}")
            case "end":
                raise ValueError(
                    "an end event came: Straum stops, or the deadline came"
                )
            case _:
                # as_of and each event that this script does not know.
                return
        self.ids.append(position)
        self.arrivals.append(arrived)

    def close(self) -> None:
        self.task.cancel()
        self.response.close()


def split_frames(buffer: bytearray) -> list[bytes]:
    """The whole frames at the start of `buffer`. The buffer keeps the
    rest. A blank line ends a frame, and the JSON has no newline."""
    frames = []
    while (end := buffer.find(b"\n\n")) >= 0:
        frames.append(bytes(buffer[:end]))
        del buffer[: end + 2]
    return frames


def parse(frame: bytes) -> tuple[int, str, bytes]:
    """The id, the event name and the data of one frame."""
    fields = {}
    for line in frame.split(b"\n"):
        name, _, value = line.partition(b":")
        fields[name] = value.removeprefix(b" ")
    return taxi.lsn(fields[b"id"].decode()), fields[b"event"].decode(), fields[b"data"]


def row_key(row: dict, key: list[str]) -> tuple:
    return tuple(row[name] for name in key)


def keyed(rows: list[dict], key: list[str]) -> dict[tuple, dict]:
    """`rows` by row key. Two rows with one row key are an error."""
    held = {row_key(row, key): row for row in rows}
    if len(held) != len(rows):
        raise ValueError(f"{len(rows) - len(held)} rows repeat a row key")
    return held


def lsn_text(position: int) -> str:
    return f"{position >> 32:X}/{position & 0xFFFFFFFF:X}"


def main() -> int:
    parser = argparse.ArgumentParser(
        description=__doc__.splitlines()[0],
        epilog="Needs Docker, cargo and uv. Downloads go to bench/data.",
    )
    parser.add_argument(
        "--subscriptions",
        type=int,
        default=100,
        help="the subscriptions that stay open while the writer commits (default 100)",
    )
    parser.add_argument(
        "--commits-per-second",
        type=float,
        default=10,
        help="the commits of the writer in each second (default 10)",
    )
    parser.add_argument(
        "--seconds",
        type=float,
        default=30,
        help="how long the writer commits, once without and once with the"
        f" subscriptions, less than {LONGEST_SECONDS} (default 30)",
    )
    parser.add_argument(
        "--ask",
        choices=ASKS,
        default=DEFAULT_ASK,
        metavar="NAME",
        help="the ask of bench/taxi.py that each subscription sends: "
        + "; ".join(ASKS)
        + f" (default {DEFAULT_ASK})",
    )
    parser.add_argument(
        "--different-asks",
        action="store_true",
        help="start the range of each ask one hour earlier than the ask before it,"
        " so that no two subscriptions send an equal ask (default: equal asks)",
    )
    args = parser.parse_args()
    if not 0 < args.seconds < LONGEST_SECONDS:
        parser.error(f"give --seconds more than 0 and less than {LONGEST_SECONDS}")
    if args.commits_per_second * args.seconds < 1:
        parser.error("give --commits-per-second and --seconds for one commit or more")
    if not 1 <= args.subscriptions < MOST_HELD:
        parser.error(f"give --subscriptions from 1 to less than {MOST_HELD}")
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    if soft < OPEN_FILES:
        resource.setrlimit(resource.RLIMIT_NOFILE, (min(OPEN_FILES, hard), hard))
    straum = taxi.build()
    # The plan takes only the role from these, and reaches no host.
    environment = run_environment(os.environ)
    environment["PGUSER"] = "straum"
    environment["PGHOST"] = "localhost"
    plan = subprocess.check_output(
        [straum, "plan", taxi.SPEC, "--wal", "logical"], text=True, env=environment
    )
    password = secrets.token_hex(16)
    with Stack(
        "straum-subscribe", {POSTGRES: taxi.postgres(password, "logical")}
    ) as stack:
        log(f"starting PostgreSQL in stack {stack.name}")
        stack.up(POSTGRES)
        return asyncio.run(run(stack, straum, plan, password, args))


async def run(
    stack: Stack, straum: str, plan: str, password: str, args: argparse.Namespace
) -> int:
    port = stack.port(POSTGRES, POSTGRES_PORT)
    url = f"postgres://postgres:{password}@127.0.0.1:{port}/postgres"
    async with connected(url) as pg:
        log(f"loading {MONTHS} month")
        stack.load_taxi_trips(MONTHS)
        for statement in superuser_statements(plan):
            await pg.execute(statement)
        await pg.execute(f"ALTER ROLE straum PASSWORD '{password}'")
        trips = await pg.fetchval(
            f"""SELECT array_agg(id) FROM yellow_trips
                 WHERE payment_type = {CARD}
                   AND pickup_at >= '{DAY[0]}' AND pickup_at < '{DAY[1]}'"""
        )
        if not trips:
            raise SystemExit(f"subscribe: no card trip from {DAY[0]} to {DAY[1]}")
        columns = await pg.fetchval(COLUMNS_SQL)
        insert = (
            f"INSERT INTO yellow_trips ({columns})"
            f" SELECT {columns} FROM yellow_trips WHERE id = $1"
        )
        bodies = ask_bodies(args.ask, args.subscriptions, args.different_asks)
        dsn = f"postgres://straum:{password}@127.0.0.1:{port}/postgres?sslmode=disable"
        async with (
            taxi.serve(straum, dsn, "--wal", "logical") as (
                http,
                _,
                process,
                straum_url,
            ),
            aiohttp.ClientSession(
                straum_url,
                connector=aiohttp.TCPConnector(limit=0),
                timeout=aiohttp.ClientTimeout(total=None),
                headers={"Content-Type": "application/json"},
            ) as streams,
        ):
            log("measuring the CPU time with no subscriptions")
            idle_none = await idle_cpu(process)
            log(
                f"committing {args.commits_per_second} times a second"
                ", no subscriptions"
            )
            busy_none, _, _ = await busy_cpu(process, pg, insert, trips, args)
            log(f"opening {args.subscriptions} subscriptions")
            subscriptions: list[Subscription] = []
            try:
                for body in bodies:
                    subscriptions.append(await subscribe(streams, body))
                log(f"measuring the CPU time with {args.subscriptions} subscriptions")
                idle_some = await idle_cpu(process)
                stop_on_failure(subscriptions)
                log(f"committing {args.commits_per_second} times a second")
                busy, commits, elapsed = await busy_cpu(
                    process, pg, insert, trips, args
                )
                await settle(subscriptions, commits[-1][0])
                ask_bytes, answer_rows = await verify(http, subscriptions)
            finally:
                for each in subscriptions:
                    each.close()
    since = sorted(
        arrival - committed
        for each in subscriptions
        for arrival, committed in first_events(each, commits)
    )
    patches = sorted(size for each in subscriptions for size in each.patch_bytes)
    if not patches:
        raise SystemExit("subscribe: no patch event came")
    patch = statistics.median(patches)
    table = [
        ("Ask", args.ask),
        ("Different asks", "yes" if args.different_asks else "no"),
        ("Rows of the answer", f"{answer_rows:,}"),
        ("Subscriptions", f"{len(subscriptions):,}"),
        ("Commits", f"{len(commits):,}, {len(commits) / elapsed:.1f} a second"),
        ("Patch events", f"{len(patches):,}"),
        ("Commit to event, median", duration(statistics.median(since))),
        ("Commit to event, p99", duration(since[int(len(since) * 0.99)])),
        ("Commit to event, max", duration(since[-1])),
        ("Bytes of a patch, median", f"{patch:,.0f}"),
        ("Bytes of a patch, max", f"{patches[-1]:,}"),
        ("Bytes of the rows event", f"{subscriptions[0].rows_bytes:,}"),
        ("Bytes of a POST /ask", f"{ask_bytes:,}"),
        ("Median patch against a POST /ask", f"{patch / ask_bytes:.2%}"),
        ("Straum CPU, no commits, no subscriptions", core(idle_none)),
        (
            f"Straum CPU, no commits, {len(subscriptions):,} subscriptions",
            core(idle_some),
        ),
        ("Straum CPU, commits, no subscriptions", core(busy_none)),
        (f"Straum CPU, commits, {len(subscriptions):,} subscriptions", core(busy)),
        ("Straum CPU of the subscriptions, commits", core(busy - busy_none)),
    ]
    taxi.print_table(table, ["Measure", "Value"], "lr")
    return 0


def ask_bodies(name: str, count: int, different: bool) -> list[bytes]:
    """The body of each subscription: the ask `name` of bench/taxi.py. With
    `different`, the range of each ask starts one hour earlier than the
    range of the ask before it. One hour keeps the start on a bucket edge."""
    query, parameters = next(
        (query, parameters)
        for each, _, query, parameters in taxi.ASKS
        if each == name
    )
    if not different:
        return [orjson.dumps({"query": query, "parameters": parameters})] * count
    if len(parameters) < 2:
        raise SystemExit(f"subscribe: the ask {name!r} has no range to move")
    *rest, start, end = parameters
    first = datetime.datetime.fromisoformat(start)
    return [
        orjson.dumps(
            {
                "query": query,
                "parameters": [
                    *rest,
                    # Straum takes Z, not +00:00, for a zero offset.
                    (first - datetime.timedelta(hours=number))
                    .isoformat()
                    .replace("+00:00", "Z"),
                    end,
                ],
            }
        )
        for number in range(count)
    ]


async def subscribe(http: aiohttp.ClientSession, body: bytes) -> Subscription:
    """A subscription once its rows event came."""
    response = await http.post("/subscribe", data=body)
    if response.status != 200 or response.content_type != "text/event-stream":
        said = await response.text()
        response.release()
        raise SystemExit(
            f"subscribe: POST /subscribe replied {response.status}"
            f" {response.content_type}: {said[:200]}"
        )
    opened = Subscription(response, body)
    try:
        await asyncio.wait_for(opened.ready.wait(), SETTLE_SECONDS)
    except TimeoutError:
        opened.close()
        raise SystemExit(f"subscribe: no rows event in {SETTLE_SECONDS} s") from None
    stop_on_failure([opened])
    return opened


def stop_on_failure(subscriptions: list[Subscription]) -> None:
    for number, each in enumerate(subscriptions, 1):
        if each.stopped is not None:
            raise SystemExit(f"subscribe: subscription {number}: {each.stopped}")


def cpu_seconds(process: psutil.Process) -> float:
    times = process.cpu_times()
    return times.user + times.system


async def idle_cpu(process: psutil.Process) -> float:
    """The CPU seconds of Straum in each second, over IDLE_SECONDS with no
    commits."""
    before = cpu_seconds(process)
    await asyncio.sleep(IDLE_SECONDS)
    return (cpu_seconds(process) - before) / IDLE_SECONDS


def core(seconds: float) -> str:
    return f"{seconds:.1%} of a core"


async def busy_cpu(
    process: psutil.Process, pg, insert: str, trips: list[int], args: argparse.Namespace
) -> tuple[float, list[tuple[int, float]], float]:
    """The CPU seconds of Straum in each second while the writer commits,
    the commits, and how long the writer took."""
    before = cpu_seconds(process)
    start = time.perf_counter()
    commits = await write(pg, insert, trips, args.commits_per_second, args.seconds)
    elapsed = time.perf_counter() - start
    return (cpu_seconds(process) - before) / elapsed, commits, elapsed


async def write(
    pg, insert: str, trips: list[int], rate: float, seconds: float
) -> list[tuple[int, float]]:
    """Inserts a copy of a random trip of `trips` `rate` times a second for
    `seconds`. Gives the WAL position before each commit, and the time when
    the commit returned."""
    commits = []
    start = time.perf_counter()
    for number in range(int(rate * seconds)):
        await asyncio.sleep(max(0.0, start + number / rate - time.perf_counter()))
        # The commit comes after this position, and no other client writes.
        # So the first event past the position holds the commit.
        before = taxi.lsn(await pg.fetchval("SELECT pg_current_wal_insert_lsn()::text"))
        await pg.execute(insert, random.choice(trips))
        commits.append((before, time.perf_counter()))
    return commits


async def settle(subscriptions: list[Subscription], position: int) -> None:
    """Waits until each subscription has an event past `position`."""
    deadline = time.monotonic() + SETTLE_SECONDS
    while behind := sum(each.last <= position for each in subscriptions):
        stop_on_failure(subscriptions)
        if time.monotonic() > deadline:
            raise SystemExit(
                f"subscribe: {behind} subscriptions sent no event past"
                f" {lsn_text(position)} in {SETTLE_SECONDS} s"
            )
        await asyncio.sleep(0.01)


async def ask_now(http: aiohttp.ClientSession, body: bytes) -> tuple[bytes, str]:
    """The reply of a new POST /ask of `body`, and its Straum-LSN header."""
    async with http.post("/ask", data=body) as response:
        reply = await response.read()
    if response.status != 200:
        said = reply.decode(errors="replace")
        raise SystemExit(
            f"subscribe: POST /ask replied {response.status}: {said[:200]}"
        )
    at = response.headers.get("Straum-LSN", "")
    if "/" not in at:
        raise SystemExit(f"subscribe: POST /ask gave the Straum-LSN header {at!r}")
    return reply, at


async def verify(
    http: aiohttp.ClientSession, subscriptions: list[Subscription]
) -> tuple[int, int]:
    """Stops unless the rows of each subscription are the rows of a new
    POST /ask of its ask at the same LSN. Gives the bytes and the rows of
    the answer to the ask of the first subscription."""
    stop_on_failure(subscriptions)
    answers: dict[bytes, tuple[bytes, str, dict[tuple, dict]]] = {}
    for number, each in enumerate(subscriptions, 1):
        if each.body not in answers:
            reply, at = await ask_now(http, each.body)
            rows = keyed(orjson.loads(reply)["rows"], each.key or [])
            answers[each.body] = (reply, at, rows)
        reply, at, expected = answers[each.body]
        if each.last != taxi.lsn(at):
            raise SystemExit(
                f"subscribe: subscription {number} is at {lsn_text(each.last)},"
                f" and POST /ask at {at}"
            )
        differ = [
            key
            for key in expected.keys() | each.rows.keys()
            if expected.get(key) != each.rows.get(key)
        ]
        if differ:
            raise SystemExit(
                f"subscribe: subscription {number}: {len(differ)} rows are not"
                f" the rows of POST /ask at {at}, for example the row key {differ[0]}"
            )
    reply, _, expected = answers[subscriptions[0].body]
    return len(reply), len(expected)


def first_events(
    subscription: Subscription, commits: list[tuple[int, float]]
) -> list[tuple[float, float]]:
    """For each commit, the arrival of the first rows or patch event past
    its position, and the time when the commit returned."""
    return [
        (
            subscription.arrivals[bisect.bisect_right(subscription.ids, before)],
            committed,
        )
        for before, committed in commits
    ]


def log(message: str) -> None:
    print(f"subscribe: {message}", file=sys.stderr, flush=True)


if __name__ == "__main__":
    sys.exit(main())
