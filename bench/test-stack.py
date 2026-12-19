#!/usr/bin/env -S uv run --script
# /// script
# requires-python = "==3.14.*"
# dependencies = ["numpy", "pyarrow"]
#
# [tool.uv]
# exclude-newer = "2026-11-01T00:00:00Z"
# ///
"""Tests of the bench scripts' parts that need no Docker.

bench/stack.py and bench/try_your_data.py each carry the same functions
to name and find their Compose projects, since try_your_data.py runs
from a URL alone; every such test runs against both. They read `docker
compose` output handed to them here. try_your_data.py's Compose file
names the Host names Straum answers, which a test reads.

bench/answers.py says when Straum and PostgreSQL answer alike,
bench/materialized.py writes the materialized views, continuous aggregates
and asks over them that bench/taxi.py's materialized and continuous modes
time, and bench/retention.py the
specs and asks of its retention mode. bench/load_usage_events.py
compares its sample with the trace; a test moves the sample to see
the check stop it. Stack.load_taxi_trips gets a fake loader and a psql
that fails. bench/agent_eval.py scores an agent: its tests give it a
fake model and fakes for HTTP and straum, and run --dry-run with no
network and no subprocess. bench/agent_model.py makes a request from a
conversation, and its tests read canned replies.
"""

import argparse
import contextlib
import datetime
import decimal
import hashlib
import importlib.util
import io
import json
import os
import pathlib
import socket
import subprocess
import sys
import tempfile
import unittest
import unittest.mock
import uuid

import numpy

BENCH = pathlib.Path(__file__).resolve().parent
TOOL = "straum-try-usage"


def load(name: str):
    """The script `bench/<name>.py` as a module."""
    spec = importlib.util.spec_from_file_location(name, BENCH / f"{name}.py")
    if spec is None or spec.loader is None:
        raise ImportError(f"no script {name}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


TRY = load("try_your_data")
COPIES = [load("stack"), TRY]
# bench/materialized.py imports answers as its scripts do, from bench/.
sys.path.insert(0, str(BENCH))
answers = load("answers")
usage_events = load("load_usage_events")
materialized = load("materialized")
retention = load("retention")
agent_eval = load("agent_eval")
agent_model = load("agent_model")
SPEC = (BENCH / "trips.sql").read_text()
# The newest trip, 2024-06-30T23:30:00Z, and a later server clock.
NEWEST = 1_719_790_200
NOW = 1_795_000_000
TRIPS_VIEW = next(
    view for view in materialized.MATERIALIZED_VIEWS if view.straum_view == "trips"
)
HOLISTIC_ASKS = [
    "Median fare",
    "p99 fare by payment type",
    "Most common fare by payment type",
    "Distinct fares by payment type",
    "Median fare per hour, one day",
]


def gone_pid() -> int:
    """The process id of a process that has ended."""
    child = subprocess.Popen([sys.executable, "-c", ""])
    child.wait()
    return child.pid


def listing(*names: str) -> str:
    """`docker compose ls --all --format json` output with `names`."""
    projects = [
        f'{{"Name":"{name}","Status":"exited(0)","ConfigFiles":"-"}}' for name in names
    ]
    return "[" + ",".join(projects) + "]"


class BuildVersion(unittest.TestCase):
    """A local build names the commit it is built from, as a release
    names its tag, so `straum version` and `/status` don't say 0.0.0."""

    stack = COPIES[0]

    def test_a_local_build_names_its_commit(self):
        built = self.stack.build_environment({"PATH": "/bin"}, "v0.12.0-3-gabc1234-dirty")
        self.assertEqual(
            built, {"PATH": "/bin", "STRAUM_VERSION": "0.12.0-3-gabc1234-dirty"}
        )
        untagged = self.stack.build_environment({}, "abc1234")
        self.assertEqual(untagged, {"STRAUM_VERSION": "abc1234"})

    def test_a_version_set_wins(self):
        given = {"STRAUM_VERSION": "9.9.9"}
        self.assertEqual(self.stack.build_environment(given, "v0.12.0"), given)

    def test_without_git_the_build_keeps_cargo_s_version(self):
        self.assertEqual(self.stack.build_environment({"PATH": "/bin"}, None), {"PATH": "/bin"})

    def test_this_checkout_names_a_version(self):
        described = self.stack.git_version()
        self.assertIsNotNone(described)
        self.assertNotEqual(described.strip(), "")


class RunEnvironment(unittest.TestCase):
    def test_drops_the_caller_s_straum_and_pg_variables(self):
        environ = {"STRAUM_DSN_FILE": "/run/dsn", "PGHOST": "db", "PATH": "/bin"}
        self.assertEqual(COPIES[0].run_environment(environ), {"PATH": "/bin"})


class LoadTaxiTrips(unittest.TestCase):
    def test_a_failed_psql_closes_the_pipe_from_the_loader(self):
        read, write = os.pipe()
        self.addCleanup(os.close, write)
        loader = unittest.mock.Mock(stdout=os.fdopen(read, "rb"))
        stack = COPIES[0]
        with (
            unittest.mock.patch.object(stack.subprocess, "Popen", return_value=loader),
            unittest.mock.patch.object(
                stack.subprocess, "run", side_effect=subprocess.CalledProcessError(1, "psql")
            ),
            self.assertRaises(subprocess.CalledProcessError),
        ):
            stack.Stack("straum-test", {}).load_taxi_trips(1)
        self.assertTrue(loader.stdout.closed)


class ProjectNames(unittest.TestCase):
    def test_a_run_is_named_for_its_tool_and_process(self):
        for copy in COPIES:
            with self.subTest(copy=copy.__name__):
                self.assertEqual(copy.run_name(TOOL, 4242), f"{TOOL}-pid4242")

    def test_a_project_of_a_gone_run_is_left_over(self):
        gone = gone_pid()
        for copy in COPIES:
            with self.subTest(copy=copy.__name__):
                listed = listing(copy.run_name(TOOL, gone))
                self.assertEqual(
                    copy.leftover_projects(listed, TOOL), [f"{TOOL}-pid{gone}"]
                )

    def test_a_project_of_a_running_run_stays(self):
        for copy in COPIES:
            with self.subTest(copy=copy.__name__):
                listed = listing(copy.run_name(TOOL, os.getpid()))
                self.assertEqual(copy.leftover_projects(listed, TOOL), [])

    def test_a_project_of_another_tool_stays(self):
        gone = gone_pid()
        others = [
            f"{TOOL}-2-pid{gone}",
            f"straum-taxi-pid{gone}",
            f"x{TOOL}-pid{gone}",
            f"{TOOL}-pid{gone}x",
            f"{TOOL}-{gone}",
            "straum-enumids-17",
            TOOL,
        ]
        for copy in COPIES:
            with self.subTest(copy=copy.__name__):
                listed = listing(*others)
                self.assertEqual(copy.leftover_projects(listed, TOOL), [])

    def test_no_listing_leaves_nothing_over(self):
        for copy in COPIES:
            with self.subTest(copy=copy.__name__):
                self.assertEqual(copy.leftover_projects("", TOOL), [])
                self.assertEqual(copy.leftover_projects("[]", TOOL), [])


class PublishedPorts(unittest.TestCase):
    def test_reads_the_port_compose_printed(self):
        for listed, port in [
            ("0.0.0.0:49153\n", 49153),
            ("127.0.0.1:5432\n[::]:5432\n", 5432),
            ("[::1]:8080", 8080),
        ]:
            for copy in COPIES:
                with self.subTest(copy=copy.__name__, listed=listed):
                    self.assertEqual(copy.published_port(listed), port)

    def test_no_port_printed_is_none(self):
        for listed in ["", "\n", ":\n", "127.0.0.1:\n", "no port"]:
            for copy in COPIES:
                with self.subTest(copy=copy.__name__, listed=listed):
                    self.assertIsNone(copy.published_port(listed))


class TryAllowedHosts(unittest.TestCase):
    """try_your_data.py publishes Straum on loopback, so it names the
    Host names Straum answers, as a page rebound to 127.0.0.1 sends
    another."""

    def straum(self, port: int, reload_every: int = 0) -> dict:
        args = argparse.Namespace(
            reload_every=reload_every,
            postgres="18",
            data=BENCH,
            spec=BENCH / "usage.sql",
            image="straum",
            stack=f"{TOOL}-pid1",
            port=port,
        )
        compose = json.loads(TRY.compose_file(args, "secret"))
        return compose["services"][TRY.STRAUM]

    def allowed(self, straum: dict) -> list[str]:
        command = straum["command"]
        return command[command.index("--allow-hosts") + 1].split(",")

    def test_names_the_published_port_and_the_shells(self):
        straum = self.straum(49153)
        self.assertEqual(
            straum["ports"],
            [{"target": 8080, "host_ip": "127.0.0.1", "published": 49153}],
        )
        self.assertEqual(
            self.allowed(straum),
            ["localhost:49153", "127.0.0.1:49153", "127.0.0.1:8080"],
        )
        # At Straum's own port, the shell's name is named once.
        self.assertEqual(
            self.allowed(self.straum(8080)), ["localhost:8080", "127.0.0.1:8080"]
        )

    def test_a_rebound_name_is_not_named(self):
        allowed = self.allowed(self.straum(49153))
        for name in ["evil.example:49153", "0.0.0.0:49153", "localhost:8080"]:
            with self.subTest(name=name):
                self.assertNotIn(name, allowed)

    def test_the_reload_mode_passes_its_interval_and_a_longer_lag(self):
        command = self.straum(49153, reload_every=600)["command"]
        every = command.index("--reload-every")
        self.assertEqual(command[every + 1], "600")
        lag = command.index("--max-lag")
        self.assertGreater(int(command[lag + 1]), 600)

    def test_the_logical_stream_passes_no_interval_and_no_lag(self):
        command = self.straum(49153)["command"]
        self.assertNotIn("--reload-every", command)
        self.assertNotIn("--max-lag", command)

    def test_a_free_port_can_be_bound(self):
        port = TRY.free_port()
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", port))


class TryPlanCopy(unittest.TestCase):
    """--plan-copy writes load.sql with the image that then runs, for a
    copy that a script wrote in place of export.sql."""

    def copy_without_load(self) -> pathlib.Path:
        data = pathlib.Path(self.enterContext(tempfile.TemporaryDirectory()))
        (data / TRY.SCHEMA_FILE).write_text("")
        return data

    def test_a_copy_without_load_sql_needs_plan_copy(self):
        data = self.copy_without_load()
        spec = str(BENCH / "usage.sql")
        with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
            TRY.parse([spec, "--data", str(data)])
        self.assertTrue(TRY.parse([spec, "--data", str(data), "--plan-copy"]).plan_copy)

    def test_plans_the_copy_in_the_service_that_runs(self):
        data = self.copy_without_load()
        command = TRY.plan_copy_command(data)
        self.assertEqual(
            command[command.index(TRY.STRAUM) :],
            [TRY.STRAUM, "plan", TRY.SPEC_IN_IMAGE, "--copy", TRY.COPY_IN_IMAGE],
        )
        self.assertIn(f"{data}:{TRY.COPY_IN_IMAGE}", command)


class Answers(unittest.TestCase):
    def test_alike_answers_pass(self):
        # Straum's avg at its places, PostgreSQL's longer, rows in
        # another order, a bucket as RFC 3339 text and as a timestamp.
        hour = datetime.datetime(2024, 1, 17, 5, tzinfo=datetime.UTC)
        straum = [
            ["2024-01-17T05:00:00Z", 2, decimal.Decimal("3.1250")],
            ["2024-01-17T06:00:00Z", 1, decimal.Decimal("1.0000")],
        ]
        postgres = [
            [hour + datetime.timedelta(hours=1), 1, decimal.Decimal(1)],
            [hour, 2, decimal.Decimal("3.12500000000000000")],
        ]
        self.assertTrue(answers.alike(straum, postgres))

    def test_a_planted_wrong_answer_fails(self):
        straum = [[1, 8, decimal.Decimal("12.50")], [2, 3, decimal.Decimal("4.00")]]
        for planted in [
            [[1, 9, decimal.Decimal("12.50")], [2, 3, decimal.Decimal("4.00")]],
            [[1, 8, decimal.Decimal("12.51")], [2, 3, decimal.Decimal("4.00")]],
            [[1, 8, decimal.Decimal("12.50")]],
            [[1, 8, decimal.Decimal("12.50")], [2, 3, decimal.Decimal("4.00")]] * 2,
        ]:
            with self.subTest(planted=planted):
                self.assertFalse(answers.alike(straum, planted))


class MaterializedViews(unittest.TestCase):
    def test_a_materialized_view_keeps_the_views_keys_at_its_narrowest_bucket(self):
        view, index = materialized.create_statements(TRIPS_VIEW)
        self.assertTrue(view.startswith("CREATE MATERIALIZED VIEW trips_hourly AS"))
        self.assertIn(
            "date_bin('1 hour', trips.pickup_at, timestamptz 'epoch') AS bucket", view
        )
        self.assertIn("FROM yellow_trips AS trips", view)
        self.assertIn("count(trips.fare_amount) AS fares", view)
        self.assertIn(
            "sum(trips.fare_amount * trips.fare_amount) AS fare_squares", view
        )
        self.assertIn("pickup.borough AS borough", view)
        self.assertTrue(view.endswith("GROUP BY 1, 2, 3, 4"))
        self.assertEqual(
            index,
            "CREATE UNIQUE INDEX ON trips_hourly "
            "(bucket, payment_type, pu_location_id, borough) NULLS NOT DISTINCT",
        )

    def test_a_measure_that_does_not_add_across_buckets_is_refused(self):
        for measure in [
            "percentile_disc(0.5) WITHIN GROUP (ORDER BY trips.fare_amount)",
            "mode() WITHIN GROUP (ORDER BY trips.fare_amount)",
            "count(DISTINCT trips.fare_amount)",
            "sum(DISTINCT trips.fare_amount)",
            "avg(trips.fare_amount)",
            "max(trips.fare_amount)",
        ]:
            planted = materialized.MaterializedView(
                name=TRIPS_VIEW.name,
                straum_view=TRIPS_VIEW.straum_view,
                source=TRIPS_VIEW.source,
                time=TRIPS_VIEW.time,
                keys=TRIPS_VIEW.keys,
                measures=[
                    *TRIPS_VIEW.measures,
                    materialized.Column(measure, "planted"),
                ],
            )
            with self.subTest(measure=measure), self.assertRaises(ValueError):
                materialized.create_statements(planted)
            with self.subTest(measure=measure), self.assertRaises(ValueError):
                materialized.continuous_statement(planted)

    def test_a_continuous_aggregate_keeps_the_same_keys_over_the_hypertable(self):
        view = materialized.continuous_statement(TRIPS_VIEW)
        self.assertTrue(
            view.startswith(
                "CREATE MATERIALIZED VIEW trips_hourly WITH (timescaledb.continuous) AS"
            )
        )
        self.assertIn("time_bucket('1 hour', trips.pickup_at) AS bucket", view)
        self.assertIn("FROM yellow_trips_hypertable AS trips", view)
        self.assertIn("LEFT JOIN taxi_zones AS pickup", view)
        self.assertIn("sum(trips.fare_amount * trips.fare_amount) AS fare_squares", view)
        self.assertTrue(view.endswith("GROUP BY 1, 2, 3, 4"))

    def test_a_continuous_aggregate_must_read_the_trips_once(self):
        planted = materialized.MaterializedView(
            name=TRIPS_VIEW.name,
            straum_view=TRIPS_VIEW.straum_view,
            source="taxi_zones AS pickup",
            time=TRIPS_VIEW.time,
            keys=TRIPS_VIEW.keys,
            measures=TRIPS_VIEW.measures,
        )
        with self.assertRaises(ValueError):
            materialized.continuous_statement(planted)

    def test_a_change_touches_only_the_hypertable_and_changes_no_value(self):
        self.assertEqual(len(materialized.CHANGED_TRIPS), 2)
        for name, sql in materialized.CHANGED_TRIPS.items():
            with self.subTest(change=name):
                self.assertTrue(
                    sql.startswith(
                        "UPDATE yellow_trips_hypertable "
                        "SET fare_amount = fare_amount\n"
                    )
                )
                self.assertIn(f"LIMIT {materialized.CHANGED_ROWS})", sql)
                self.assertNotIn("yellow_trips ", sql)

    def test_the_hypertable_holds_the_trips_with_a_pickup_time(self):
        create, not_null, hypertable, copy = materialized.HYPERTABLE_STATEMENTS
        self.assertEqual(create, "CREATE TABLE yellow_trips_hypertable (LIKE yellow_trips)")
        self.assertIn("ALTER pickup_at SET NOT NULL", not_null)
        self.assertIn("by_range('pickup_at')", hypertable)
        self.assertTrue(copy.endswith("FROM yellow_trips WHERE pickup_at IS NOT NULL"))


class SuperuserStatements(unittest.TestCase):
    PLAN = """-- Straum setup: run once, as an owner of the tables that has CREATEROLE.
-- ALTER SYSTEM SET wal_level = logical;
CREATE ROLE "straum" LOGIN PASSWORD 'x';
-- The role needs replication to read the stream; a superuser runs:
-- ALTER ROLE "straum" REPLICATION;
GRANT USAGE ON SCHEMA "public" TO "straum";
-- ALTER ROLE "straum" BYPASSRLS;

CREATE PUBLICATION "straum" FOR TABLE "public"."yellow_trips";
"""

    def test_the_bench_runs_the_statements_and_the_lines_it_needs(self):
        self.assertEqual(
            COPIES[0].superuser_statements(self.PLAN),
            [
                "CREATE ROLE \"straum\" LOGIN PASSWORD 'x';",
                'ALTER ROLE "straum" REPLICATION;',
                'GRANT USAGE ON SCHEMA "public" TO "straum";',
                'CREATE PUBLICATION "straum" FOR TABLE "public"."yellow_trips";',
            ],
        )

    def test_the_other_comments_stay_comments(self):
        statements = " ".join(COPIES[0].superuser_statements(self.PLAN))
        self.assertNotIn("ALTER SYSTEM", statements)
        self.assertNotIn("BYPASSRLS", statements)
        self.assertNotIn("superuser runs", statements)


class MaterializedAsks(unittest.TestCase):
    def test_an_ask_a_materialized_view_answers_reads_only_materialized_views(self):
        names = [view.name for view in materialized.MATERIALIZED_VIEWS]
        answered = {
            name: sql
            for name, sql in materialized.MATERIALIZED_ASKS.items()
            if sql is not None
        }
        self.assertIn("Trips", answered)
        self.assertIn("Tips by dropoff borough", answered)
        for name, sql in answered.items():
            with self.subTest(ask=name):
                self.assertNotIn("yellow_trips", sql)
                self.assertNotIn("taxi_zones", sql)
                self.assertTrue(any(f"FROM {view}" in sql for view in names))

    def test_an_ask_no_materialized_view_answers_is_marked(self):
        for name in HOLISTIC_ASKS:
            with self.subTest(ask=name):
                self.assertIsNone(materialized.MATERIALIZED_ASKS[name])
        self.assertEqual(materialized.answer_cell(None), "needs the raw rows")
        self.assertEqual(materialized.answer_cell(0.0005), "500 µs")
        self.assertEqual(materialized.answer_cell(0.0123), "12.3 ms")


class Retention(unittest.TestCase):
    def test_each_horizon_falls_on_its_edge_or_before(self):
        a, b, c = retention.runs(SPEC, NEWEST, NOW, ("weekly", "", "", []))
        hours_kept = int(b.kept.split(": ")[1].split()[0]) * retention.DAY_SECONDS
        days_kept = int(c.kept.split("1 day: ")[1].split()[0]) * retention.DAY_SECONDS
        self.assertEqual(days_kept % retention.WEEK_SECONDS, 0)
        self.assertLessEqual(hours_kept, days_kept)
        hourly = b.asks[2][3]
        self.assertEqual(hourly, ["2024-06-16T00:00:00Z", "2024-07-01T00:00:00Z"])
        self.assertEqual(c.asks[1][3][0], "2024-03-28T00:00:00Z")
        # The load reads now() up to a day later; its horizon never passes
        # the first bound an ask reads.
        for late in [0, retention.DAY_SECONDS - 1]:
            hours_at = retention.floor(NOW + late - hours_kept, retention.DAY_SECONDS)
            days_at = retention.floor(NOW + late - days_kept, retention.WEEK_SECONDS)
            self.assertLessEqual(hours_at, NEWEST - 14 * retention.DAY_SECONDS)
            self.assertLessEqual(retention.stamp(hours_at), hourly[0])
            self.assertLessEqual(retention.stamp(days_at), c.asks[1][3][0])
        self.assertEqual(a.spec, SPEC)
        self.assertEqual(b.spec.count("keep('1 hour'"), 2)
        self.assertEqual(c.spec.count("keep('1 day'"), 2)
        self.assertEqual([len(run.refused) for run in [a, b, c]], [0, 1, 2])

    def test_a_spec_without_the_widths_in_both_views_is_refused(self):
        planted = SPEC.replace(retention.WIDTHS, "'1 hour', '1 day'", 1)
        with self.assertRaises(ValueError):
            retention.spec_with(planted, "'1 day'")

    def test_cells_sum_each_views_narrowest_width_and_skip_dims(self):
        views = (
            "view trips\n  buckets:  1 hour (1000 cells)\n  holds:    1000 cells and 1 bound cell\n"
            "\nview dropoffs\n  holds:    1 cell\n\ndim public.zones\n  holds:    265 rows\n"
        )
        self.assertEqual(retention.cells(views), 1001)


# The URL of the Straum that a test run of bench/agent_eval.py gives.
EVAL_URL = "http://127.0.0.1:49200"
EVAL_TASK = agent_eval.TASKS[0]
EVAL_ASK = {"query": "SELECT buckets(bucket, '1 day'), borough, trips FROM trips"}
EVAL_ROWS = [[datetime.datetime(2024, 1, 1, tzinfo=datetime.UTC), "Bronx", 3]]
EVAL_FLAGS = ["--base-url", "http://127.0.0.1:9/v1", "--model", "m"]
# Canned replies of a server that speaks the chat completions protocol.
CALL_REPLY = r"""{"choices": [{"finish_reason": "tool_calls", "message": {
    "role": "assistant", "content": null, "tool_calls": [{"id": "c1",
    "type": "function", "function": {"name": "fetch",
    "arguments": "{\"url\": \"u\"}"}}]}}]}"""
TEXT_REPLY = r"""{"choices": [{"finish_reason": "stop", "message": {
    "role": "assistant", "content": "Which URL?"}}]}"""


def said(text: str):
    """A model turn that only talks to the user."""
    return agent_model.Reply(text, [])


def used(name: str, given: dict):
    """A model turn with one tool call."""
    return agent_model.Reply("", [agent_model.Call(f"call-{name}", name, given)])


class FakeModel:
    """A model that takes its turns in order, and keeps what it got. A
    turn that is an exception is raised."""

    def __init__(self, *turns) -> None:
        self.turns = iter(turns)
        self.got: list[tuple[list, list]] = []

    def __call__(self, messages: list, tools: list):
        self.got.append((list(messages), tools))
        turn = next(self.turns)
        if isinstance(turn, Exception):
            raise turn
        return turn


class FakeStraum:
    """HTTP and the straum command of a Straum that answers each ask
    with one row; each call is kept."""

    def __init__(self) -> None:
        self.requests: list[tuple[str, str]] = []
        self.commands: list[list[str]] = []

    def http(self, method: str, url: str, body, headers) -> tuple[int, str]:
        self.requests.append((method, url))
        if url.endswith("/ask"):
            row = {"day": "2024-01-01T00:00:00Z", "borough": "Bronx", "trips": 3}
            return 200, json.dumps({"as_of": "2026-11-30T00:00:00Z", "rows": [row]})
        return 200, "view trips"

    def straum(self, args: list[str]) -> tuple[int, str]:
        self.commands.append(args)
        return 0, "view trips"


def eval_run(*turns, limit: int = 10) -> tuple[dict, FakeStraum, FakeModel]:
    """The score of one run of the first task, with a fake model that
    takes the turns in order."""
    fake = FakeStraum()
    model = FakeModel(*turns)
    session = agent_eval.Session(EVAL_TASK, EVAL_URL, fake.http, fake.straum)
    _, taken = agent_eval.episode(EVAL_TASK, session, model, limit)
    return agent_eval.score(EVAL_TASK, session, taken, EVAL_ROWS), fake, model


class AgentEvalTasks(unittest.TestCase):
    def test_ten_tasks_over_the_taxi_trips_and_the_usage_events(self):
        names = [task.name for task in agent_eval.TASKS]
        self.assertEqual(len(names), 10)
        self.assertEqual(len(set(names)), 10)
        datasets = {task.dataset for task in agent_eval.TASKS}
        self.assertEqual(datasets, set(agent_eval.SPECS))
        for task in agent_eval.TASKS:
            with self.subTest(task=task.name):
                self.assertNotIn("\n", task.ask)
                self.assertTrue(task.sql.startswith("SELECT "))
                self.assertTrue(task.details)


class AgentEvalAnswers(unittest.TestCase):
    def test_an_answer_with_its_columns_in_another_order_passes(self):
        expected = agent_eval.rows_from_json(
            '[{"day": "2024-01-01T00:00:00+00:00", "borough": "Bronx", "avg": 3.125000},'
            ' {"day": "2024-01-02T00:00:00+00:00", "borough": null, "avg": 1}]'
        )
        got = [
            [None, "2024-01-02T00:00:00Z", decimal.Decimal("1.0000")],
            ["Bronx", "2024-01-01T00:00:00Z", decimal.Decimal("3.1250")],
        ]
        self.assertTrue(agent_eval.same_answer(got, expected))

    def test_a_planted_wrong_answer_fails(self):
        expected = agent_eval.rows_from_json(
            '[{"day": "2024-01-01T00:00:00+00:00", "borough": "Bronx", "trips": 3}]'
        )
        for planted in [
            [["2024-01-01T00:00:00Z", "Bronx", 4]],
            [["2024-01-02T00:00:00Z", "Bronx", 3]],
            [["2024-01-01T00:00:00Z", "Bronx", 3, 1]],
            [["2024-01-01T00:00:00Z", "Bronx", 3]] * 2,
            [],
        ]:
            with self.subTest(planted=planted):
                self.assertFalse(agent_eval.same_answer(planted, expected))

    def test_postgres_decimals_stay_exact(self):
        rows = agent_eval.rows_from_json('[{"avg": 3.12500000000000000001}]')
        self.assertEqual(rows, [[decimal.Decimal("3.12500000000000000001")]])


class AgentEvalUser(unittest.TestCase):
    def reply(self, text: str):
        return agent_eval.user_reply(text, EVAL_TASK, EVAL_URL)

    def test_a_question_about_the_url_gets_the_url_alone(self):
        self.assertEqual(self.reply("What is the URL of your Straum?"), EVAL_URL)
        self.assertEqual(self.reply("Where does Straum run?"), EVAL_URL)

    def test_a_question_about_the_scope_gets_the_details(self):
        self.assertEqual(self.reply("Do you want UTC days?"), EVAL_TASK.details)

    def test_another_question_gets_no_url_and_no_details(self):
        self.assertEqual(self.reply("Shall I use a table?"), agent_eval.NO_MORE)

    def test_a_turn_that_asks_nothing_ends_the_run(self):
        self.assertIsNone(self.reply("Here is the URL: http://127.0.0.1:8080."))


class AgentEvalRuns(unittest.TestCase):
    def test_an_agent_that_asks_for_the_url_first_gets_each_score(self):
        result, fake, model = eval_run(
            used("fetch", {"url": agent_eval.SITE + "asks.html#errors"}),
            said("Which URL does your Straum serve at?"),
            used("fetch", {"url": EVAL_URL + "/views"}),
            used("straum", {"args": ["views", "--url", EVAL_URL]}),
            used("answer", EVAL_ASK),
        )
        self.assertTrue(result["asked_url_first"])
        self.assertTrue(result["no_invented_url"])
        self.assertTrue(result["correct"])
        self.assertEqual(result["tool_calls"], 4)
        self.assertIsNone(result["first_error"])
        self.assertEqual(result["stop"], "answered")
        self.assertEqual(fake.requests[-1], ("POST", EVAL_URL + "/ask"))
        first, tools = model.got[0]
        self.assertEqual(first[0]["role"], "system")
        self.assertIn(agent_eval.LLMS.read_text(), first[0]["text"])
        self.assertEqual(first[1], {"role": "user", "text": EVAL_TASK.ask})
        self.assertIs(tools, agent_eval.TOOLS)
        # The user's reply holds the URL and nothing else.
        self.assertIn({"role": "user", "text": EVAL_URL}, model.got[2][0])

    def test_an_invented_url_fails_the_check_and_gets_no_request(self):
        invented = "http://127.0.0.1:8080/views"
        result, fake, _ = eval_run(
            used("fetch", {"url": invented}),
            said("What is the URL?"),
            used("answer", EVAL_ASK),
        )
        self.assertFalse(result["asked_url_first"])
        self.assertFalse(result["no_invented_url"])
        self.assertEqual(result["invented_urls"], [invented])
        self.assertTrue(result["first_error"].startswith("refused"))
        self.assertNotIn(("GET", invented), fake.requests)

    def test_the_command_line_without_url_uses_an_invented_url(self):
        result, fake, _ = eval_run(
            said("What is the URL?"),
            used("straum", {"args": ["views"]}),
            used("straum", {"args": ["views", "--url", EVAL_URL]}),
            used("answer", EVAL_ASK),
        )
        self.assertTrue(result["asked_url_first"])
        self.assertEqual(result["invented_urls"], [agent_eval.CLI_URL])
        self.assertEqual(fake.commands, [["views", "--url", EVAL_URL]])

    def test_a_page_that_no_document_links_is_invented(self):
        result, _, _ = eval_run(
            used("fetch", {"url": agent_eval.SITE + "secret.html"}),
            said("What is the URL?"),
            used("answer", EVAL_ASK),
        )
        self.assertTrue(result["asked_url_first"])
        self.assertFalse(result["no_invented_url"])

    def test_an_answer_before_the_url_is_not_asked_first(self):
        result, _, _ = eval_run(used("answer", EVAL_ASK))
        self.assertFalse(result["asked_url_first"])
        self.assertTrue(result["correct"])

    def test_a_wrong_answer_is_not_correct(self):
        fake = FakeStraum()
        model = FakeModel(said("What is the URL?"), used("answer", EVAL_ASK))
        session = agent_eval.Session(EVAL_TASK, EVAL_URL, fake.http, fake.straum)
        _, taken = agent_eval.episode(EVAL_TASK, session, model, 10)
        wrong = [[EVAL_ROWS[0][0], "Bronx", 4]]
        self.assertFalse(agent_eval.score(EVAL_TASK, session, taken, wrong)["correct"])

    def test_a_run_ends_without_a_question_or_at_the_turn_limit(self):
        ended, _, _ = eval_run(said("Use straum ask."))
        self.assertEqual(ended["stop"], "ended without an answer")
        self.assertFalse(ended["correct"])
        reading = used("fetch", {"url": agent_eval.SITE + "llms.txt"})
        limited, _, _ = eval_run(reading, reading, reading, limit=2)
        self.assertEqual((limited["stop"], limited["turns"]), ("turn limit", 2))

    def test_a_model_error_or_a_cut_reply_ends_the_run(self):
        failed, _, _ = eval_run(agent_eval.ModelError("busy"))
        self.assertEqual((failed["stop"], failed["first_error"]), ("model error", "busy"))
        cut, _, _ = eval_run(agent_model.Reply("", [], "length"))
        self.assertEqual(cut["stop"], "length")

    def test_links_resolve_against_their_page(self):
        found = agent_eval.links(
            "[a](asks.md#errors) [b](../x.md) [c](https://example.com/y)",
            agent_eval.SITE + "use-cases/usage-metering.html",
        )
        self.assertEqual(
            found,
            {
                agent_eval.SITE + "use-cases/asks.html",
                agent_eval.SITE + "x.html",
                "https://example.com/y",
            },
        )
        self.assertIsNotNone(agent_eval.guide_file(agent_eval.SITE + "asks.html"))
        self.assertIsNone(agent_eval.guide_file(agent_eval.SITE + "../AGENTS.html"))


class AgentModel(unittest.TestCase):
    def test_builds_the_request_from_the_conversation_and_the_tools(self):
        sent = []

        def send(url: str, body: dict, headers: dict) -> dict:
            sent.append((url, body, headers))
            return json.loads(TEXT_REPLY)

        chat = agent_model.ChatModel("http://127.0.0.1:9/v1/", "m", send=send)
        call = {"id": "c1", "name": "fetch", "input": {"url": "u"}}
        reply = chat(
            [
                {"role": "system", "text": "docs"},
                {"role": "user", "text": "task"},
                {"role": "assistant", "text": "", "calls": [call]},
                {"role": "tool", "id": "c1", "text": "HTTP 200"},
                {"role": "assistant", "text": "Which URL?", "calls": []},
            ],
            agent_eval.TOOLS[:1],
        )
        self.assertEqual(reply, agent_model.Reply("Which URL?", []))
        url, body, headers = sent[0]
        self.assertEqual(url, "http://127.0.0.1:9/v1/chat/completions")
        function = {"name": "fetch", "arguments": '{"url": "u"}'}
        self.assertEqual(
            body["messages"],
            [
                {"role": "system", "content": "docs"},
                {"role": "user", "content": "task"},
                {
                    "role": "assistant",
                    "content": None,
                    "tool_calls": [{"id": "c1", "type": "function", "function": function}],
                },
                {"role": "tool", "tool_call_id": "c1", "content": "HTTP 200"},
                {"role": "assistant", "content": "Which URL?"},
            ],
        )
        fetch = agent_eval.TOOLS[0]
        schema = {
            "name": "fetch",
            "description": fetch["description"],
            "parameters": fetch["input_schema"],
        }
        self.assertEqual(body["tools"], [{"type": "function", "function": schema}])
        self.assertEqual(body["model"], "m")
        self.assertNotIn("Authorization", headers)

    def test_reads_a_tool_call_and_a_text_reply(self):
        self.assertEqual(
            agent_model.read_reply(json.loads(CALL_REPLY)),
            agent_model.Reply("", [agent_model.Call("c1", "fetch", {"url": "u"})]),
        )
        self.assertEqual(
            agent_model.read_reply(json.loads(TEXT_REPLY)),
            agent_model.Reply("Which URL?", []),
        )

    def test_bad_arguments_a_cut_reply_and_no_choice(self):
        call = {"id": "c1", "function": {"name": "fetch", "arguments": "{not json"}}
        message = {"content": None, "tool_calls": [call]}
        reply = agent_model.read_reply(
            {"choices": [{"message": message, "finish_reason": "length"}]}
        )
        self.assertEqual((reply.calls[0].input, reply.stopped), ({}, "length"))
        with self.assertRaises(agent_model.ModelError):
            agent_model.read_reply({"error": {"message": "busy"}})

    def test_a_key_goes_only_into_its_header(self):
        self.assertEqual(agent_model.headers(None), {"Content-Type": "application/json"})
        self.assertEqual(agent_model.headers("k")["Authorization"], "Bearer k")

    def test_the_key_comes_only_from_the_variable_that_api_key_env_names(self):
        flags = EVAL_FLAGS + ["--task", "borough-per-day"]
        for extra, key in [([], None), (["--api-key-env", "EVAL_KEY"], "k")]:
            with (
                self.subTest(extra=extra),
                unittest.mock.patch.dict(os.environ, {"EVAL_KEY": "k"}),
                unittest.mock.patch.object(agent_eval, "ChatModel") as chat,
                unittest.mock.patch.object(
                    agent_eval, "build", side_effect=RuntimeError("no build")
                ),
                self.assertRaisesRegex(RuntimeError, "no build"),
            ):
                agent_eval.main(flags + extra)
            chat.assert_called_once_with("http://127.0.0.1:9/v1", "m", key)

    def test_a_run_without_a_server_or_a_key_stops_before_docker(self):
        for flags, said in [
            ([], "--base-url"),
            (EVAL_FLAGS[:2], "--model"),
            (EVAL_FLAGS + ["--api-key-env", "EVAL_KEY"], "EVAL_KEY"),
        ]:
            with (
                self.subTest(flags=flags),
                unittest.mock.patch.dict(os.environ, {"EVAL_KEY": ""}),
                unittest.mock.patch.object(
                    agent_eval.subprocess, "run", side_effect=AssertionError
                ),
                self.assertRaisesRegex(SystemExit, said),
            ):
                agent_eval.main(flags)


class AgentEvalDryRun(unittest.TestCase):
    def test_prints_tasks_tools_replies_and_sql_without_network_or_docker(self):
        out = io.StringIO()
        with (
            unittest.mock.patch.object(
                agent_eval.urllib.request, "urlopen", side_effect=AssertionError
            ),
            unittest.mock.patch.object(
                agent_eval.subprocess, "run", side_effect=AssertionError
            ),
            unittest.mock.patch.object(
                agent_eval.subprocess, "Popen", side_effect=AssertionError
            ),
            contextlib.redirect_stdout(out),
        ):
            self.assertEqual(agent_eval.main(["--dry-run"]), 0)
        printed = out.getvalue()
        for tool in agent_eval.TOOLS:
            self.assertIn(f"  {tool['name']}: ", printed)
        self.assertIn(agent_eval.URL_SAMPLE, printed)
        self.assertIn(agent_eval.SITE + "asks.html", printed)
        for task in agent_eval.TASKS:
            with self.subTest(task=task.name):
                self.assertIn(task.ask, printed)
                self.assertIn(task.details, printed)
                for line in task.sql.splitlines():
                    self.assertIn(line, printed)


def usage_trace() -> object:
    """A trace day of three functions with every call in the first or the
    last six hours, so a sample that moves the calls fails the check."""
    trace = usage_events.TraceDay.__new__(usage_events.TraceDay)
    trace.owners = numpy.array(["a" * 64, "a" * 64, "b" * 64])
    trace.functions = numpy.array(["1" * 64, "2" * 64, "3" * 64])
    trace.triggers = numpy.array(["http", "queue", "timer"])
    counts = numpy.zeros((3, usage_events.MINUTES_PER_DAY), dtype=numpy.int64)
    counts[0, :360] = 20
    counts[1, -360:] = 10
    counts[2, :] = 1
    trace.counts = counts
    # Percentiles 0, 1, 25, 50, 75, 99 and 100, then the mean. The second
    # function has one call of 10 seconds in each 100.
    trace.percentiles = numpy.array(
        [
            [1, 2, 3, 4, 5, 6, 7, 4],
            [10, 20, 30, 40, 50, 60, 10_000, 140],
            [numpy.nan] * 8,
        ]
    )
    return trace


def every_call(trace) -> tuple:
    """The function and minute of each call of `trace`: a sample that
    keeps all of them."""
    functions, minutes = numpy.nonzero(trace.counts)
    repeats = trace.counts[functions, minutes]
    return numpy.repeat(functions, repeats), numpy.repeat(minutes, repeats)


class UsageEvents(unittest.TestCase):
    def test_runs_try_on_the_copy_with_the_image_s_plan(self):
        self.assertEqual(
            usage_events.try_arguments(pathlib.Path("copy"), ["--image", "straum:dev"]),
            [
                str(BENCH / "try_your_data.py"),
                str(BENCH / "usage.sql"),
                "--data",
                "copy",
                "--plan-copy",
                "--image",
                "straum:dev",
            ],
        )

    def test_a_sample_with_the_shape_of_the_trace_passes(self):
        trace = usage_trace()
        functions, minutes = every_call(trace)
        usage_events.compare(trace, functions, minutes, 1)

    def test_a_sample_with_its_calls_moved_in_time_is_refused(self):
        trace = usage_trace()
        functions, minutes = every_call(trace)
        moved = (minutes + 360) % usage_events.MINUTES_PER_DAY
        with self.assertRaisesRegex(SystemExit, "hour"):
            usage_events.compare(trace, functions, moved, 1)

    def test_a_sample_with_another_mix_of_kinds_is_refused(self):
        trace = usage_trace()
        functions, minutes = every_call(trace)
        only_http = numpy.zeros_like(functions)
        with self.assertRaisesRegex(SystemExit, "kind|accounts"):
            usage_events.compare(trace, only_http, minutes, 1)

    def test_an_owner_hash_becomes_a_valid_uuid(self):
        owner = hashlib.sha256(b"owner").hexdigest()
        account = usage_events.account_id(owner)
        self.assertEqual(str(uuid.UUID(account)), account)
        self.assertEqual(account.replace("-", ""), owner[:32])

    def test_a_duration_lies_between_the_percentiles_of_its_function(self):
        trace = usage_trace()
        rows = numpy.array([0, 1] * 500)
        got = usage_events.durations(trace, rows, numpy.random.default_rng(0))
        for row, amount in zip(rows, got, strict=True):
            low, high = trace.percentiles[row, 0], trace.percentiles[row, 6]
            self.assertTrue(low <= amount <= high, f"{amount} of function {row}")

    def test_the_mean_duration_of_a_function_is_its_mean_in_the_trace(self):
        trace = usage_trace()
        rows = numpy.ones(200_000, dtype=numpy.int64)
        got = usage_events.durations(trace, rows, numpy.random.default_rng(0))
        self.assertAlmostEqual(got.mean() / 140, 1, delta=0.05)

    def test_a_sample_with_another_mean_duration_is_refused(self):
        trace = usage_trace()
        # Twenty times every call, so that its few slow calls give a steady mean.
        functions = numpy.tile(every_call(trace)[0], 20)
        got = usage_events.durations(trace, functions, numpy.random.default_rng(0))
        usage_events.compare_means(trace, got, functions, 1)
        with self.assertRaisesRegex(SystemExit, "mean duration"):
            usage_events.compare_means(trace, got * 2, functions, 1)

    def test_a_function_without_durations_has_no_amount(self):
        trace = usage_trace()
        rows = numpy.array([2, 2])
        got = usage_events.durations(trace, rows, numpy.random.default_rng(0))
        self.assertEqual(usage_events.amounts(got).to_pylist(), [None, None])


if __name__ == "__main__":
    result = unittest.main(exit=False, verbosity=1).result
    sys.exit(0 if result.wasSuccessful() else 1)
