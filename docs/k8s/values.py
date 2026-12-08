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
import sys
from collections.abc import Mapping, Sequence

OFFICIAL_IMAGE = "ghcr.io/janbjorge/straum"
LOCAL_IMAGE = "straum"
TRUTHY = {"1", "true", "yes"}

SPEC = """\
CREATE VIEW trips AS
SELECT buckets(trips.pickup_at, '1 hour', '1 day', '7 days') AS bucket,
       trips.payment_type AS payment_type,
       trips.pu_location_id AS pu_location_id,
       pickup.borough AS borough,
       count(*) AS trips,
       sum(trips.fare_amount) AS fare,
       avg(trips.fare_amount) AS avg_fare
FROM public.yellow_trips AS trips
LEFT OUTER JOIN public.taxi_zones AS pickup ON pickup.location_id = trips.pu_location_id
GROUP BY 1, 2, 3, 4;
"""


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
        "--wal",
        choices=("logical", "physical"),
        default=env.get("STRAUM_WAL") or "logical",
        help="WAL stream to read (env: STRAUM_WAL, default: logical)",
    )
    parser.add_argument(
        "--persistent",
        action="store_true",
        default=env_flag(env, "STRAUM_PERSISTENT"),
        help="put the save file on a PersistentVolumeClaim (env: STRAUM_PERSISTENT=1)",
    )
    args = parser.parse_args(argv)
    if args.wal not in ("logical", "physical"):
        parser.error(f"STRAUM_WAL must be logical or physical, not {args.wal!r}")
    if args.persistent and args.wal != "physical":
        parser.error("--persistent needs --wal physical")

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
        f"wal: {json.dumps(args.wal)}",
        'maxPageMemory: "128Mi"',
        'maxStreamMemory: "128Mi"',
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
