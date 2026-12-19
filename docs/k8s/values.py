#!/usr/bin/env -S uv run --script
# /// script
# requires-python = "==3.14.*"
# dependencies = []
# ///
"""Print Helm values for a local Kubernetes cluster (docs/k8s/postgres.yaml).

Pass the output to Helm with process substitution:

  helm -n straum upgrade --install straum deploy/helm/straum \
    -f <(docs/k8s/values.py) --wait

Use --local (or STRAUM_LOCAL=1) for the image that `just image` builds,
or --tag (or STRAUM_TAG) for a release of the official image.
"""

import argparse
import json
import os
import pathlib
import sys
from collections.abc import Mapping, Sequence

OFFICIAL_IMAGE = "ghcr.io/janbjorge/straum"
LOCAL_IMAGE = "straum"
TRUTHY = {"1", "true", "yes"}

# The view of the quick start, as docs/compose/quick-start.yaml holds it.
TRIPS_SQL = pathlib.Path(__file__).resolve().parent / "trips.sql"
SPEC = TRIPS_SQL.read_text()

# The time that the chart's maxLag gives a round of the reload mode, on
# top of the interval: maxLag must be longer than both (values.yaml).
ROUND_SECONDS = 60


def env_flag(environ: Mapping[str, str], name: str) -> bool:
    """Return True when `name` is set to 1, true or yes (case-insensitive)."""
    return environ.get(name, "").strip().lower() in TRUTHY


def render(
    argv: Sequence[str] | None = None,
    environ: Mapping[str, str] | None = None,
) -> str:
    """Build the Helm values YAML from CLI flags and STRAUM_* variables."""
    env = os.environ if environ is None else environ
    parser = argparse.ArgumentParser(
        description="Print Helm values for a local Kubernetes cluster.",
    )
    parser.add_argument(
        "--local",
        action="store_true",
        default=env_flag(env, "STRAUM_LOCAL"),
        help="use the local image from `just image` (env: STRAUM_LOCAL=1)",
    )
    parser.add_argument(
        "--image",
        default=env.get("STRAUM_IMAGE") or None,
        help="image repository (env: STRAUM_IMAGE)",
    )
    parser.add_argument(
        "--tag",
        default=env.get("STRAUM_TAG") or "latest",
        help="image tag (env: STRAUM_TAG, default: latest)",
    )
    parser.add_argument(
        "--reload-every",
        type=int,
        default=env.get("STRAUM_RELOAD_EVERY") or "0",
        metavar="SECONDS",
        help="read every table again on this interval; 0 follows the logical"
        " stream (env: STRAUM_RELOAD_EVERY, default: 0)",
    )
    parser.add_argument(
        "--persistent",
        action="store_true",
        default=env_flag(env, "STRAUM_PERSISTENT"),
        help="put the save file on a PersistentVolumeClaim (env: STRAUM_PERSISTENT=1)",
    )
    args = parser.parse_args(argv)
    if args.reload_every < 0:
        parser.error("--reload-every takes whole seconds of 0 or more")
    if args.persistent and args.reload_every == 0:
        parser.error("--persistent needs --reload-every")

    repository = args.image or (LOCAL_IMAGE if args.local else OFFICIAL_IMAGE)
    pull_policy = "Never" if args.local else "IfNotPresent"
    spec_lines = "\n".join(f"  {line}" for line in SPEC.splitlines())
    lines = [
        "image:",
        f"  repository: {json.dumps(repository)}",
        f"  tag: {json.dumps(args.tag)}",
        f"  pullPolicy: {json.dumps(pull_policy)}",
        "dsn:",
        '  existingSecret: "straum-dsn"',
        'maxStreamMemory: "128Mi"',
    ]
    if args.reload_every:
        lines += [
            f"reloadEvery: {args.reload_every}",
            f"maxLag: {args.reload_every + ROUND_SECONDS}",
        ]
    if args.persistent:
        lines += [
            "save:",
            "  persistent: true",
        ]
    lines += [
        "resources:",
        "  requests:",
        '    cpu: "100m"',
        '    memory: "512Mi"',
        "  limits:",
        '    memory: "1Gi"',
        "spec: |",
        spec_lines,
        "",
    ]
    return "\n".join(lines)


def main() -> int:
    sys.stdout.write(render())
    return 0


if __name__ == "__main__":
    sys.exit(main())
