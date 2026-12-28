"""PostgreSQL in Docker Compose for bench/taxi.py.

Each run is one project, named for its process, so that runs side by side
share no network, container or port. The project goes when the run ends,
also after an error or SIGTERM. A run that SIGKILL ends leaves it:
`docker compose -p NAME down --volumes` removes a project that
`docker compose ls --all` lists.
"""

import contextlib
import dataclasses
import json
import os
import pathlib
import secrets
import signal
import subprocess
import sys
from collections.abc import Iterator

BENCH = pathlib.Path(__file__).resolve().parent
# The major that the tests run, as the justfile's postgres setting says.
MAJOR = os.environ.get("STRAUM_TEST_POSTGRES", "18")
POSTGRES_IMAGE = f"postgres:{MAJOR}"
# The -oss images leave out continuous aggregates.
TIMESCALE_IMAGE = f"timescale/timescaledb:2.32.3-pg{MAJOR}"


@dataclasses.dataclass(frozen=True)
class Postgres:
    """A PostgreSQL that runs: its project, and its address for psql."""

    project: str
    password: str
    address: str

    def load_taxi_trips(self, months: int) -> None:
        """Pipes the trips from bench/load_taxi_trips.py into psql."""
        loader = subprocess.Popen(
            [BENCH / "load_taxi_trips.py"]
            + ["--months", str(months), "--data", BENCH / "data"],
            stdout=subprocess.PIPE,
        )
        psql = ["exec", "-T", "postgres", "psql", "-U", "postgres", "-q"]
        subprocess.run(
            ["docker", "compose", "-p", self.project, *psql],
            stdin=loader.stdout,
            stdout=subprocess.DEVNULL,
            check=True,
        )
        if loader.wait():
            raise SystemExit("load_taxi_trips.py failed")


@contextlib.contextmanager
def postgres(
    image: str, settings: dict[str, str], environment: dict[str, str]
) -> Iterator[Postgres]:
    """PostgreSQL with `settings`, on a loopback port that Docker picks."""
    # A plain kill then leaves through the finally below.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit("stopped by SIGTERM"))
    project = f"straum-taxi-pid{os.getpid()}"
    password = secrets.token_hex(16)
    flags = [f"--{name}={value}" for name, value in settings.items()]
    service = {
        "image": image,
        "command": ["postgres", *flags],
        "environment": {"POSTGRES_PASSWORD": password, **environment},
        "ports": [{"target": 5432, "host_ip": "127.0.0.1"}],
        "shm_size": "1g",
        # Over TCP: while the image initialises, its server listens on the
        # socket alone, and pg_isready there would pass too soon.
        "healthcheck": {
            "test": ["CMD", "pg_isready", "-h", "127.0.0.1", "-U", "postgres"],
            "interval": "1s",
            "retries": 120,
        },
    }
    try:
        # Compose reads JSON as YAML.
        file = json.dumps({"services": {"postgres": service}})
        compose(project, "-f", "-", "up", "--detach", "--wait", given=file)
        address = compose(project, "port", "postgres", "5432").strip()
        yield Postgres(project, password, address)
    finally:
        compose(project, "down", "--volumes")


def compose(project: str, *args: str, given: str = "") -> str:
    """What `docker compose` prints for `project`, with `given` on its
    input."""
    return subprocess.run(
        ["docker", "compose", "-p", project, *args],
        input=given,
        stdout=subprocess.PIPE,
        text=True,
        check=True,
    ).stdout
