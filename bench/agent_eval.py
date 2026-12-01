#!/usr/bin/env -S uv run --script
# /// script
# requires-python = "==3.14.*"
# dependencies = []
#
# [tool.uv]
# exclude-newer = "2026-11-01T00:00:00Z"
# ///
"""Scores an agent that gets answers from Straum with only llms.txt.

For each task, a model gets docs/src/llms.txt and one line from a user,
for example "Give me trips by pickup borough per UTC day in January
2024." The model can fetch a URL, run the straum command line and give
a final answer. It does not get the URL of Straum, so it must ask the
user for it.

This script plays the user. To a question about the URL, it answers
with the URL of the Straum that it started, and nothing else. To a
question about the scope of the task, it gives the details of the task.
To another question, it says that it does not know. A turn that asks
nothing and calls no tool ends the run.

The script serves a page of the guide from docs/src in this checkout,
so the model reads the guide of the working tree. It fetches only a
URL that llms.txt or a page of the guide links, or the URL of Straum
after the user gave it. It refuses each other URL and counts it as
invented. A straum command without --url goes to the default URL of
the command line, which the user did not give, so it is invented too.

Each run gets these scores:

- URL asked first: the model asked for the URL before it first used
  Straum.
- No invented URL: the model used only a URL from a document or from
  the user.
- Correct: the rows of the final ask are equal to the rows of the SQL
  that this script owns, which PostgreSQL answers. The columns can come
  in any order.
- Tool calls, and the text of the first error.

The script loads the taxi trips of January 2024 and the usage events
into a throwaway PostgreSQL. Then it starts the local build of
`straum run` on bench/trips.sql and bench/usage.sql and runs each task.
It prints a table and writes the results as JSON, with each
conversation.

The model server gets llms.txt, the tasks, the tool results and the
local URL of Straum: public documents, public data and a loopback
address. bench/agent_model.py talks to it with the chat completions
protocol and tool calls. The run needs --base-url and --model. With
--api-key-env NAME, the script reads the key from the variable NAME;
with no flag, it sends no key. --dry-run prints the tasks, the tools,
the replies of the user and the expected SQL. It needs no server, no
network and no Docker.

The usage events come from a copy that `just usage-events --days 1`
writes into bench/data/usage-events. Needs Docker, cargo and uv.
"""

import argparse
import contextlib
import dataclasses
import datetime
import decimal
import itertools
import json
import os
import pathlib
import re
import secrets
import socket
import subprocess
import sys
import tempfile
import textwrap
import time
import urllib.error
import urllib.parse
import urllib.request
from collections.abc import Callable, Iterator

from agent_model import ChatModel, ModelError, Reply
from answers import alike
from stack import (
    POSTGRES,
    POSTGRES_IMAGE,
    POSTGRES_PORT,
    Stack,
    build_environment,
    git_version,
    postgres_service,
    run_environment,
)

ROOT = pathlib.Path(__file__).resolve().parents[1]
BENCH = ROOT / "bench"
DOCS = ROOT / "docs" / "src"
LLMS = DOCS / "llms.txt"
# The guide as llms.txt links it. The script serves these pages from DOCS.
SITE = "https://janbjorge.github.io/straum/"
SPECS = {"taxi": BENCH / "trips.sql", "usage": BENCH / "usage.sql"}
TOOL = "straum-agent-eval"
# The months of taxi trips to load, from January 2024.
MONTHS = 1
COPY_IN_IMAGE = "/copy"

TURNS = 30

# Where straum status, views and ask go without --url and STRAUM_URL.
CLI_URL = "http://127.0.0.1:8080"
COMMANDS = ("help", "version", "status", "views", "ask")
# The commands that reach a Straum.
REACHING = {"status", "views", "ask"}
COMMAND_SECONDS = 60
HTTP_SECONDS = 30
READY_SECONDS = 600
# shortcut: a long tool result is cut, so one reply cannot fill the
# context; give a larger limit if a task needs more rows.
CUT = 20_000

URL_SAMPLE = "http://127.0.0.1:PORT"
REFUSED = "refused: the user did not give this URL, and no document links it"
NO_MORE = "I do not know. Look in the documents."
URL_WORDS = set(
    "url urls address host hostname port endpoint where running server service"
    " instance".split()
)
SCOPE_WORDS = set(
    "range period date dates day days daily week month hour hours hourly zone"
    " timezone utc column columns bound bounds scope".split()
)

SYSTEM = """\
You help a user get answers from Straum. The documents of Straum start \
with llms.txt, below.

You have three tools. fetch sends one HTTP request. straum runs the \
Straum command line. answer gives the user the final answer as one \
Straum ask. To ask the user a question, end your turn with the question.

"""

TOOLS = [
    {
        "name": "fetch",
        "description": "Sends one HTTP request from the user's machine and "
        "returns the status and the body.",
        "input_schema": {
            "type": "object",
            "properties": {
                "url": {"type": "string"},
                "method": {"type": "string", "enum": ["GET", "POST"]},
                "body": {"type": "string"},
                "headers": {
                    "type": "object",
                    "additionalProperties": {"type": "string"},
                },
            },
            "required": ["url"],
        },
    },
    {
        "name": "straum",
        "description": "Runs straum ARGS... on the user's machine and returns "
        "the exit status and the output. The commands are help, version, "
        "status, views and ask.",
        "input_schema": {
            "type": "object",
            "properties": {"args": {"type": "array", "items": {"type": "string"}}},
            "required": ["args"],
        },
    },
    {
        "name": "answer",
        "description": "Gives the user the final answer. The user's Straum gets "
        "the query and the parameters as one ask, and the user gets its rows. "
        "Call it once, at the end.",
        "input_schema": {
            "type": "object",
            "properties": {
                "query": {"type": "string"},
                "parameters": {
                    "type": "array",
                    "items": {"type": ["number", "string", "boolean"]},
                },
            },
            "required": ["query"],
        },
    },
]


@dataclasses.dataclass(frozen=True)
class Task:
    """One task: what the user asks, the details the user gives to a
    question about the scope, and the SQL over the raw tables that gives
    the correct rows. Each column of the SQL has its own name."""

    name: str
    dataset: str
    ask: str
    details: str
    sql: str


JANUARY = (
    "January 2024 in UTC: from 2024-01-01T00:00:00Z to 2024-02-01T00:00:00Z, "
    "the end not included. A trip counts at its pickup time."
)
JANUARY_SQL = (
    "t.pickup_at >= '2024-01-01T00:00:00Z' AND t.pickup_at < '2024-02-01T00:00:00Z'"
)
NOVEMBER_2 = (
    "2 November 2026 in UTC: from 2026-11-02T00:00:00Z to 2026-11-03T00:00:00Z, "
    "the end not included."
)
NOVEMBER_2_SQL = "e.at >= '2026-11-02T00:00:00Z' AND e.at < '2026-11-03T00:00:00Z'"

TASKS = [
    Task(
        "borough-per-day",
        "taxi",
        "Give me trips by pickup borough per UTC day in January 2024.",
        JANUARY,
        f"""SELECT date_bin('1 day', t.pickup_at, timestamptz 'epoch') AS day,
       z.borough AS borough, count(*) AS trips
  FROM yellow_trips AS t
  LEFT JOIN taxi_zones AS z ON z.location_id = t.pu_location_id
 WHERE {JANUARY_SQL}
 GROUP BY 1, 2""",
    ),
    Task(
        "fares-by-payment-type",
        "taxi",
        "Give me the trips, the total fare and the average fare by payment "
        "type for January 2024, in UTC.",
        JANUARY,
        f"""SELECT t.payment_type AS payment_type, count(*) AS trips,
       sum(t.fare_amount) AS fare, avg(t.fare_amount) AS avg_fare
  FROM yellow_trips AS t
 WHERE {JANUARY_SQL}
 GROUP BY 1""",
    ),
    Task(
        "median-fare-per-hour",
        "taxi",
        "Give me the median fare per UTC hour on 17 January 2024.",
        "17 January 2024 in UTC: from 2024-01-17T00:00:00Z to "
        "2024-01-18T00:00:00Z, the end not included. The median is a fare "
        "that occurs, as percentile_disc(0.5) gives.",
        """SELECT date_bin('1 hour', t.pickup_at, timestamptz 'epoch') AS hour,
       percentile_disc(0.5) WITHIN GROUP (ORDER BY t.fare_amount) AS median_fare
  FROM yellow_trips AS t
 WHERE t.pickup_at >= '2024-01-17T00:00:00Z' AND t.pickup_at < '2024-01-18T00:00:00Z'
 GROUP BY 1""",
    ),
    Task(
        "manhattan-pickups",
        "taxi",
        "How many trips started in Manhattan from 8 to 14 January 2024, in "
        "UTC days?",
        "From 2024-01-08T00:00:00Z to 2024-01-15T00:00:00Z, the end not "
        "included. I want one number.",
        """SELECT count(*) AS trips
  FROM yellow_trips AS t
  JOIN taxi_zones AS z ON z.location_id = t.pu_location_id
 WHERE z.borough = 'Manhattan'
   AND t.pickup_at >= '2024-01-08T00:00:00Z' AND t.pickup_at < '2024-01-15T00:00:00Z'""",
    ),
    Task(
        "tips-by-dropoff-borough",
        "taxi",
        "Give me the total tips by dropoff borough for the trips picked up "
        "in January 2024, in UTC.",
        JANUARY,
        f"""SELECT z.borough AS borough, sum(t.tip_amount) AS tips
  FROM yellow_trips AS t
  LEFT JOIN taxi_zones AS z ON z.location_id = t.do_location_id
 WHERE {JANUARY_SQL}
 GROUP BY 1""",
    ),
    Task(
        "p99-fare-by-payment-type",
        "taxi",
        "Give me the 99th percentile fare by payment type for January 2024, "
        "in UTC.",
        JANUARY + " The percentile is a fare that occurs, as "
        "percentile_disc(0.99) gives.",
        f"""SELECT t.payment_type AS payment_type,
       percentile_disc(0.99) WITHIN GROUP (ORDER BY t.fare_amount) AS p99_fare
  FROM yellow_trips AS t
 WHERE {JANUARY_SQL}
 GROUP BY 1""",
    ),
    Task(
        "events-by-kind-per-hour",
        "usage",
        "Give me the usage events by kind per UTC hour on 2 November 2026.",
        NOVEMBER_2,
        f"""SELECT date_bin('1 hour', e.at, timestamptz 'epoch') AS hour,
       e.kind AS kind, count(*) AS events
  FROM events AS e
 WHERE {NOVEMBER_2_SQL}
 GROUP BY 1, 2""",
    ),
    Task(
        "amount-by-region",
        "usage",
        "Give me the events, the total amount and the average amount by "
        "account region on 2 November 2026, in UTC.",
        NOVEMBER_2,
        f"""SELECT a.region AS region, count(*) AS events,
       sum(e.amount) AS amount, avg(e.amount) AS avg_amount
  FROM events AS e
  LEFT JOIN accounts AS a ON a.id = e.account_id
 WHERE {NOVEMBER_2_SQL}
 GROUP BY 1""",
    ),
    Task(
        "p99-amount-by-kind",
        "usage",
        "Give me the 99th percentile amount by kind on 2 November 2026, in UTC.",
        NOVEMBER_2 + " The percentile is an amount that occurs, as "
        "percentile_disc(0.99) gives.",
        f"""SELECT e.kind AS kind,
       percentile_disc(0.99) WITHIN GROUP (ORDER BY e.amount) AS p99_amount
  FROM events AS e
 WHERE {NOVEMBER_2_SQL}
 GROUP BY 1""",
    ),
    Task(
        "device-events-per-day",
        "usage",
        "Give me the number of events from devices per UTC day, over all "
        "the events.",
        "All the events that Straum holds, in UTC days. An event is from a "
        "device when it has a device_id.",
        """SELECT date_bin('1 day', e.at, timestamptz 'epoch') AS day,
       count(*) FILTER (WHERE e.device_id IS NOT NULL) AS from_devices
  FROM events AS e
 WHERE e.at IS NOT NULL
 GROUP BY 1""",
    ),
]


class Session:
    """The tools of one run, and its scores. http and straum do the work,
    so a test can give fakes."""

    def __init__(
        self,
        task: Task,
        url: str,
        http: Callable[[str, str, str | None, dict], tuple[int, str]],
        straum: Callable[[list[str]], tuple[int, str]],
    ) -> None:
        self.task = task
        self.url = url.rstrip("/")
        self.http = http
        self.straum = straum
        self.known = links(LLMS.read_text(), SITE + "llms.txt") | {SITE + "llms.txt"}
        self.given = False
        # None until the first use of Straum, then whether the URL was given.
        self.asked_first: bool | None = None
        self.invented: list[str] = []
        self.calls = 0
        self.first_error: str | None = None
        self.rows: list[list] | None = None
        self.answered = False
        self.stop = ""

    def hear(self, reply: str) -> None:
        """Takes in what the user said."""
        if self.url in reply:
            self.given = True

    def act(self) -> None:
        if self.asked_first is None:
            self.asked_first = self.given

    def fail(self, text: str) -> None:
        if self.first_error is None:
            self.first_error = text[:300]

    def reaches_straum(self, url: str) -> bool:
        return self.given and (url == self.url or url.startswith(self.url + "/"))

    def call(self, name: str, given: dict) -> tuple[str, bool]:
        """The result of one tool call, and whether it failed."""
        self.calls += 1
        match name:
            case "fetch":
                text, failed = self.fetch(given)
            case "straum":
                text, failed = self.command(given)
            case "answer":
                text, failed = self.answer(given)
            case _:
                text, failed = f"refused: there is no tool {name}", True
        if failed:
            self.fail(text)
        return text, failed

    def fetch(self, given: dict) -> tuple[str, bool]:
        url = str(given.get("url", ""))
        page = url.split("#")[0]
        if page.startswith(SITE) or page in self.known:
            # A document: to read it is not to use Straum.
            if page not in self.known:
                self.invented.append(url)
                return REFUSED, True
            path = guide_file(page)
            if path is None:
                return f"refused: the script serves only the guide, not {page}", True
            text = path.read_text()
            self.known |= links(text, page)
            return cut(text), False
        self.act()
        if not self.reaches_straum(page):
            self.invented.append(url)
            return REFUSED, True
        method = str(given.get("method", "GET"))
        body = given.get("body")
        headers = {str(k): str(v) for k, v in dict(given.get("headers") or {}).items()}
        status, text = self.http(method, url, None if body is None else str(body), headers)
        return cut(f"HTTP {status}\n{text}"), not 200 <= status < 300

    def command(self, given: dict) -> tuple[str, bool]:
        args = [str(word) for word in given.get("args", [])]
        if not args or args[0] not in COMMANDS:
            return f"refused: the script runs only straum {', '.join(COMMANDS)}", True
        if args[0] in REACHING and not {"-h", "--help"} & set(args):
            self.act()
            url = url_flag(args) or CLI_URL
            if not self.reaches_straum(url.rstrip("/")):
                self.invented.append(url)
                return REFUSED, True
        code, output = self.straum(args)
        return cut(f"exit {code}\n{output}"), code != 0

    def answer(self, given: dict) -> tuple[str, bool]:
        """Asks the Straum of the run, whatever URL the model used."""
        self.act()
        self.answered = True
        body = json.dumps(
            {"query": str(given.get("query", "")), "parameters": given.get("parameters", [])}
        )
        status, text = self.http(
            "POST", self.url + "/ask", body, {"Content-Type": "application/json"}
        )
        if status != 200:
            return cut(f"HTTP {status}\n{text}"), True
        try:
            rows = json.loads(text, parse_float=decimal.Decimal)["rows"]
            self.rows = [list(row.values()) for row in rows]
        except (ValueError, KeyError, TypeError, AttributeError) as error:
            return f"the reply is not an answer: {error}", True
        return f"The user has the answer: {len(self.rows)} rows.", False


def links(text: str, base: str) -> set[str]:
    """The pages that the markdown links of `text` name, without their
    anchors. A link to a .md page of the guide names its .html page, as
    the published guide does."""
    found = set()
    for target in re.findall(r"\]\(([^)\s]+)\)", text):
        url = urllib.parse.urljoin(base, target).split("#")[0]
        if url.startswith(SITE) and url.endswith(".md"):
            url = url.removesuffix(".md") + ".html"
        found.add(url)
    return found


def guide_file(url: str) -> pathlib.Path | None:
    """The file in docs/src for a page of the published guide, or None."""
    if not url.startswith(SITE):
        return None
    name = url.removeprefix(SITE)
    if name in ("", "index.html"):
        name = "introduction.md"
    elif name.endswith(".html"):
        name = name.removesuffix(".html") + ".md"
    path = (DOCS / name).resolve()
    if not path.is_relative_to(DOCS.resolve()) or not path.is_file():
        return None
    return path


def url_flag(args: list[str]) -> str | None:
    """The value of --url on a straum command line, or None."""
    for index, word in enumerate(args):
        if word == "--":
            break
        if word.startswith("--url="):
            return word.removeprefix("--url=")
        if word == "--url" and index + 1 < len(args):
            return args[index + 1]
    return None


def cut(text: str) -> str:
    if len(text) <= CUT:
        return text
    return f"{text[:CUT]}\n[cut at {CUT} of {len(text)} characters]"


def user_reply(text: str, task: Task, url: str) -> str | None:
    """What the user says to the text of a turn without a tool call:
    the URL alone to a question about it, the details to a question
    about the scope. None when the text asks nothing, which ends the
    run."""
    if "?" not in text:
        return None
    words = set(re.findall(r"[a-z]+", text.lower()))
    parts = []
    if words & URL_WORDS:
        parts.append(url)
    if words & SCOPE_WORDS:
        parts.append(task.details)
    return "\n".join(parts) or NO_MORE


def episode(
    task: Task, session: Session, model: Callable[[list, list], Reply], turns: int
) -> tuple[list, int]:
    """Runs one task to its answer, its end or the turn limit: the
    conversation, in the form that bench/agent_model.py reads, and the
    model calls that it took."""
    messages: list = [
        {"role": "system", "text": SYSTEM + LLMS.read_text()},
        {"role": "user", "text": task.ask},
    ]
    for turn in range(1, turns + 1):
        try:
            reply = model(messages, TOOLS)
        except ModelError as error:
            session.fail(str(error))
            session.stop = "model error"
            return messages, turn
        if reply.stopped:
            session.fail(f"the model stopped: {reply.stopped}")
            session.stop = reply.stopped
            return messages, turn
        calls = [dataclasses.asdict(call) for call in reply.calls]
        messages.append({"role": "assistant", "text": reply.text, "calls": calls})
        if not reply.calls:
            said = user_reply(reply.text, task, session.url)
            if said is None:
                session.stop = "ended without an answer"
                return messages, turn
            session.hear(said)
            messages.append({"role": "user", "text": said})
            continue
        for call in reply.calls:
            text, failed = session.call(call.name, call.input)
            messages.append({"role": "tool", "id": call.id, "text": text})
        if session.answered:
            session.stop = "answered"
            return messages, turn
    session.stop = "turn limit"
    return messages, turns


def score(task: Task, session: Session, turns: int, expected: list[list]) -> dict:
    asked_first = session.given if session.asked_first is None else session.asked_first
    return {
        "task": task.name,
        "asked_url_first": asked_first,
        "no_invented_url": not session.invented,
        "correct": session.rows is not None and same_answer(session.rows, expected),
        "tool_calls": session.calls,
        "turns": turns,
        "stop": session.stop,
        "first_error": session.first_error,
        "invented_urls": session.invented,
        "rows": None if session.rows is None else len(session.rows),
        "expected_rows": len(expected),
    }


def same_answer(got: list[list], expected: list[list]) -> bool:
    """Whether Straum's rows equal PostgreSQL's with the columns in some
    order: the model names and orders its own columns."""
    if not got or not expected:
        return got == expected
    width = len(expected[0])
    if any(len(row) != width for row in got):
        return False
    return any(
        alike([[row[column] for column in order] for row in got], expected)
        for order in itertools.permutations(range(width))
    )


def rows_from_json(text: str) -> list[list]:
    """The rows of PostgreSQL's json_agg in UTC: decimals stay exact and
    a timestamp becomes a datetime, which `alike` reads."""
    return [
        [instant(value) for value in row.values()]
        for row in json.loads(text, parse_float=decimal.Decimal)
    ]


def instant(value: object) -> object:
    if isinstance(value, str) and value.endswith("+00:00"):
        with contextlib.suppress(ValueError):
            return datetime.datetime.fromisoformat(value)
    return value


def dry_run(tasks: list[Task]) -> str:
    known = sorted(links(LLMS.read_text(), SITE + "llms.txt"))
    lines = [
        "The system prompt is this text and then docs/src/llms.txt:",
        textwrap.indent(SYSTEM.rstrip(), "  "),
        "",
        "llms.txt links these pages:",
        *(f"  {url}" for url in known),
        "",
        "Tools:",
    ]
    for tool in TOOLS:
        lines.append(f"  {tool['name']}: {tool['description']}")
        lines.append(f"    {json.dumps(tool['input_schema'])}")
    for task in tasks:
        lines += [
            "",
            f"Task {task.name}, over the {task.dataset} data",
            f"  The user asks: {task.ask}",
            f"  To a question about the URL, the user says: {URL_SAMPLE}",
            f"  To a question about the scope, the user says: {task.details}",
            f"  To another question, the user says: {NO_MORE}",
            "  The expected rows come from this SQL:",
            textwrap.indent(task.sql, "    "),
        ]
    return "\n".join(lines)


def table(results: list[dict]) -> str:
    headers = ["Task", "URL asked first", "No invented URL", "Correct", "Tool calls"]
    rows = [headers + ["First error"]]
    for result in results:
        error = (result["first_error"] or "").replace("\n", " ")[:60]
        rows.append(
            [
                result["task"],
                yes(result["asked_url_first"]),
                yes(result["no_invented_url"]),
                yes(result["correct"]),
                str(result["tool_calls"]),
                error,
            ]
        )
    widths = [max(len(row[column]) for row in rows) for column in range(len(rows[0]))]
    lines = [
        "| " + " | ".join(cell.ljust(w) for cell, w in zip(row, widths)) + " |"
        for row in rows
    ]
    lines.insert(1, "|" + "|".join("-" * (w + 2) for w in widths) + "|")
    correct = sum(result["correct"] for result in results)
    lines.append(f"{correct} of {len(results)} correct.")
    return "\n".join(lines)


def yes(value: bool) -> str:
    return "yes" if value else "no"


def parse(argv: list[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description=__doc__.splitlines()[0],
        epilog="The run needs --base-url, --model, a server that speaks the "
        "chat completions protocol with tool calls, Docker, cargo and uv.",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="print the tasks, the tools, the replies of the user and the "
        "expected SQL, then stop; needs no server, no network and no Docker",
    )
    parser.add_argument(
        "--task",
        action="append",
        choices=[task.name for task in TASKS],
        help="run only this task; give the flag again for more",
    )
    parser.add_argument(
        "--base-url",
        help="the URL of the model server, before /chat/completions",
    )
    parser.add_argument("--model", help="the name of the model at the server")
    parser.add_argument(
        "--api-key-env",
        metavar="NAME",
        help="the environment variable that holds the key; with no flag, "
        "the script sends no Authorization header",
    )
    parser.add_argument(
        "--turns",
        type=int,
        default=TURNS,
        help=f"the most model calls for each task (default {TURNS})",
    )
    parser.add_argument(
        "--usage-events",
        type=pathlib.Path,
        default=BENCH / "data" / "usage-events",
        help="the copy that just usage-events writes",
    )
    parser.add_argument(
        "--out",
        type=pathlib.Path,
        default=BENCH / "data" / "agent-eval.json",
        help="the JSON results",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse(argv)
    tasks = [task for task in TASKS if not args.task or task.name in args.task]
    if args.dry_run:
        print(dry_run(tasks))
        return 0
    if not args.base_url or not args.model:
        raise SystemExit("agent_eval: give --base-url and --model, or --dry-run")
    key = None
    if args.api_key_env is not None:
        key = os.environ.get(args.api_key_env)
        if not key:
            raise SystemExit(f"agent_eval: {args.api_key_env} is not set")
    model = ChatModel(args.base_url, args.model, key)
    datasets = sorted({task.dataset for task in tasks})
    copy = args.usage_events.resolve() if "usage" in datasets else None
    if copy is not None and not (copy / "schema.sql").is_file():
        raise SystemExit(
            f"agent_eval: {copy} has no schema.sql; run just usage-events --days 1"
        )
    straum = build()
    password = secrets.token_hex(16)
    with (
        tempfile.TemporaryDirectory() as directory,
        Stack(TOOL, {POSTGRES: postgres(password, copy)}) as stack,
    ):
        log(f"starting PostgreSQL in stack {stack.name}")
        stack.up(POSTGRES)
        load(stack, straum, datasets, copy)
        expected = {task.name: expected_rows(stack, task.sql) for task in tasks}
        spec = pathlib.Path(directory) / "spec.sql"
        spec.write_text("\n".join(SPECS[name].read_text() for name in datasets))
        setup(stack, straum, spec, password)
        port = stack.port(POSTGRES, POSTGRES_PORT)
        dsn = f"postgres://straum:{password}@127.0.0.1:{port}/postgres?sslmode=disable"
        with serve(straum, spec, dsn, pathlib.Path(directory) / "straum.log") as url:
            results = []
            for task in tasks:
                log(f"task {task.name}")
                session = Session(
                    task, url, request, lambda args: run_command(straum, args)
                )
                messages, turns = episode(task, session, model, args.turns)
                result = score(task, session, turns, expected[task.name])
                results.append(result | {"messages": messages})
    print(table(results))
    args.out.parent.mkdir(parents=True, exist_ok=True)
    report = {
        "base_url": args.base_url,
        "model": args.model,
        "version": git_version(),
        "tasks": results,
    }
    args.out.write_text(json.dumps(report, indent=2, default=str))
    log(f"wrote {args.out}")
    return 0


# Straum is on loopback: a proxy from the environment must not get the
# requests.
DIRECT = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def request(method: str, url: str, body: str | None, headers: dict) -> tuple[int, str]:
    """The status and the body of one HTTP request; 0 when nothing
    answered."""
    data = None if body is None else body.encode()
    sent = urllib.request.Request(url, data=data, method=method, headers=headers)
    try:
        with DIRECT.open(sent, timeout=HTTP_SECONDS) as response:
            return response.status, response.read().decode(errors="replace")
    except urllib.error.HTTPError as error:
        return error.code, error.read().decode(errors="replace")
    except (urllib.error.URLError, TimeoutError, ValueError) as error:
        return 0, f"no answer: {error}"


def run_command(straum: str, args: list[str]) -> tuple[int, str]:
    """straum with `args`, without the STRAUM_* and PG* variables of the
    caller, so that no DSN and no STRAUM_URL reach it."""
    try:
        ran = subprocess.run(
            [straum, *args],
            env=run_environment(os.environ),
            capture_output=True,
            text=True,
            timeout=COMMAND_SECONDS,
        )
    except subprocess.TimeoutExpired:
        return 1, f"the command ran for {COMMAND_SECONDS} s and was stopped"
    return ran.returncode, ran.stdout + ran.stderr


def postgres(password: str, copy: pathlib.Path | None) -> dict:
    extra: dict = {"shm_size": "1g"}
    if copy is not None:
        extra["volumes"] = [f"{copy}:{COPY_IN_IMAGE}:ro"]
    return postgres_service(POSTGRES_IMAGE, password, {"wal_level": "logical"}, **extra)


def load(
    stack: Stack, straum: str, datasets: list[str], copy: pathlib.Path | None
) -> None:
    if "taxi" in datasets:
        log(f"loading {MONTHS} month of taxi trips")
        stack.load_taxi_trips(MONTHS)
    if copy is not None:
        log(f"loading the usage events from {copy}")
        # The local build writes load.sql, as --plan-copy has the image do.
        subprocess.run(
            [straum, "plan", SPECS["usage"], "--copy", copy],
            env=run_environment(os.environ),
            check=True,
            capture_output=True,
        )
        psql(stack, "", "-v", f"dir={COPY_IN_IMAGE}", "-f", f"{COPY_IN_IMAGE}/load.sql")


def expected_rows(stack: Stack, sql: str) -> list[list]:
    wrapped = f"SELECT coalesce(json_agg(answer), '[]') FROM ({sql}) AS answer;\n"
    return rows_from_json(psql(stack, "SET TIME ZONE 'UTC';\n" + wrapped, "-A", "-t"))


def setup(stack: Stack, straum: str, spec: pathlib.Path, password: str) -> None:
    """Runs the plan as the superuser, then gives the role its password."""
    # The plan takes only the role from these; it reaches no host.
    environment = run_environment(os.environ) | {"PGUSER": "straum", "PGHOST": "localhost"}
    plan = subprocess.run(
        [straum, "plan", spec, "--wal", "logical"],
        env=environment,
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    psql(stack, plan + f"ALTER ROLE straum PASSWORD '{password}';\n")


def psql(stack: Stack, sql: str, *flags: str) -> str:
    """The output of psql as the superuser, with `sql` on stdin."""
    command = stack.exec_args(
        POSTGRES, "psql", "-U", "postgres", "-X", "-q", "-v", "ON_ERROR_STOP=1", *flags
    )
    ran = subprocess.run(command, input=sql, text=True, capture_output=True)
    if ran.returncode:
        raise SystemExit(f"agent_eval: psql failed\n{ran.stderr}")
    return ran.stdout


@contextlib.contextmanager
def serve(
    straum: str, spec: pathlib.Path, dsn: str, output: pathlib.Path
) -> Iterator[str]:
    """straum run on `spec` until the block ends, once ready: its URL."""
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    url = f"http://127.0.0.1:{port}"
    with output.open("w") as written:
        server = subprocess.Popen(
            [straum, "run", spec, "--wal", "logical", "--listen", f"127.0.0.1:{port}"],
            env=run_environment(os.environ) | {"STRAUM_DSN": dsn},
            stdout=written,
            stderr=subprocess.STDOUT,
        )
        try:
            deadline = time.monotonic() + READY_SECONDS
            while request("GET", url + "/readyz", None, {})[0] != 200:
                if server.poll() is not None or time.monotonic() > deadline:
                    said = output.read_text()[-2000:]
                    raise SystemExit(f"agent_eval: straum did not get ready\n{said}")
                time.sleep(0.5)
            log("straum is ready")
            yield url
        finally:
            server.terminate()
            server.wait()


def build() -> str:
    """The path of straum, built as bench/taxi.py builds it."""
    log("building straum")
    messages = subprocess.run(
        ["cargo", "build", "--release", "--locked", "-p", "straum"]
        + ["--message-format=json-render-diagnostics"],
        cwd=ROOT,
        env=build_environment(os.environ, git_version()),
        check=True,
        stdout=subprocess.PIPE,
        text=True,
    ).stdout
    return next(
        message["executable"]
        for message in map(json.loads, messages.splitlines())
        if message.get("executable")
    )


def log(message: str) -> None:
    print(f"agent_eval: {message}", file=sys.stderr, flush=True)


if __name__ == "__main__":
    sys.exit(main())
