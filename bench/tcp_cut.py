#!/usr/bin/env -S uv run --script
# /// script
# requires-python = "==3.14.*"
# dependencies = []
#
# [tool.uv]
# exclude-newer = "2026-11-01T00:00:00Z"
# ///
"""The time that PostgreSQL keeps a session after a network cut.

The script starts PostgreSQL, a client and a cutter in one Compose
project. The cutter shares the network of PostgreSQL and runs iptables.
The client opens four sessions with psql. Two use the TCP times of
`TCP_TIMES` in crates/straum-pg/src/wire.rs, and two use the defaults
of the server. Of each pair, one session is idle and one sends a large
`COPY`. Then the cutter drops each packet to and from the client. The
script reads `pg_stat_activity` each second and prints when each
session ends. It stops with an error if a session with Straum's times
is still open at the end.
"""

import argparse
import pathlib
import re
import time

from stack import POSTGRES, POSTGRES_IMAGE, Stack, compose, postgres_service

WIRE = pathlib.Path(__file__).resolve().parent.parent / "crates/straum-pg/src/wire.rs"
PASSWORD = "cut"
# Each session is a psql that sends one SQL text, or none for an idle one.
COPY = "COPY (SELECT repeat('x', 1000) FROM generate_series(1, 100000000)) TO STDOUT"
SESSIONS = {
    "straum_idle": (True, None),
    "straum_send": (True, COPY),
    "default_idle": (False, None),
    "default_send": (False, COPY),
}


def tcp_times(source: str) -> str:
    """The startup options of `TCP_TIMES` in the Rust `source`."""
    found = re.search(r'TCP_TIMES: &str = "(.*?)";', source, re.DOTALL)
    if found is None:
        raise SystemExit(f"{WIRE} has no TCP_TIMES")
    # A backslash at the end of a Rust line removes the line break and the
    # spaces after it.
    return re.sub(r"\\\n\s*", "", found.group(1))


def psql(stack: Stack, sql: str) -> str:
    """The rows of `sql` in PostgreSQL, over its local socket."""
    command = ("exec", "-T", POSTGRES, "psql", "-U", "postgres", "-tAc", sql)
    ran = compose(stack.name, *command)
    if ran.returncode:
        raise SystemExit(f"psql failed\n{ran.stderr}")
    return ran.stdout.strip()


def open_sessions(stack: Stack, options: str) -> list[str]:
    """Starts each session in the client, and returns the names that are
    open in PostgreSQL."""
    for name, (straums, sql) in SESSIONS.items():
        environment = f"PGOPTIONS='{options}' " if straums else ""
        dsn = f"host={POSTGRES} user=postgres password={PASSWORD} application_name={name}"
        command = f"{environment}psql '{dsn}'"
        command = f'{command} -c "{sql}"' if sql else f"sleep infinity | {command}"
        compose(stack.name, "exec", "-d", "client", "sh", "-c", f"{command} > /dev/null")
    time.sleep(3)
    return open_now(stack)


def open_now(stack: Stack) -> list[str]:
    names = ", ".join(f"'{name}'" for name in SESSIONS)
    sql = f"SELECT application_name FROM pg_stat_activity WHERE application_name IN ({names})"
    return psql(stack, sql).split()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--watch", type=int, default=300, help="seconds to watch after the cut")
    watch = parser.parse_args().watch
    options = tcp_times(WIRE.read_text())
    services = {
        POSTGRES: postgres_service(POSTGRES_IMAGE, PASSWORD, {}),
        "cutter": {
            "image": "alpine:3.22",
            "network_mode": f"service:{POSTGRES}",
            "cap_add": ["NET_ADMIN"],
            "command": ["sh", "-c", "apk add --no-cache iptables && sleep infinity"],
            "healthcheck": {
                "test": ["CMD", "iptables", "--version"],
                "interval": "1s",
                "retries": 120,
            },
        },
        "client": {"image": POSTGRES_IMAGE, "entrypoint": ["sleep", "infinity"]},
    }
    with Stack("tcp-cut", services) as stack:
        for service in services:
            stack.up(service)
        if sorted(open_sessions(stack, options)) != sorted(SESSIONS):
            raise SystemExit(f"not every session opened\n{stack.logs(POSTGRES)}")
        client = compose(stack.name, "exec", "-T", "client", "hostname", "-i").stdout.split()[0]
        cut = f"iptables -I INPUT -s {client} -j DROP && iptables -I OUTPUT -d {client} -j DROP"
        if compose(stack.name, "exec", "-T", "cutter", "sh", "-c", cut).returncode:
            raise SystemExit("the cutter did not cut the client off")
        print(f"cut {client} off; Straum's TCP times: {options}")
        start = time.monotonic()
        ended: dict[str, float] = {}
        while time.monotonic() - start < watch:
            now = time.monotonic() - start
            for name in set(SESSIONS) - set(open_now(stack)) - set(ended):
                ended[name] = now
                print(f"{name} ended after {now:.0f} s")
            time.sleep(1)
        for name in SESSIONS.keys() - ended.keys():
            print(f"{name} is open after {watch} s")
        if any(SESSIONS[name][0] for name in SESSIONS.keys() - ended.keys()):
            raise SystemExit("a session with Straum's TCP times outlived the watch")


if __name__ == "__main__":
    main()
