#!/usr/bin/env -S uv run --script
# /// script
# requires-python = "==3.14.*"
# dependencies = []
# ///
"""Start PostgreSQL 18 with January's taxi trips, and install the Straum
Helm chart, on a local Kubernetes cluster.

It does not use the current context of kubectl, which can be a cluster
with real work. Each flag that is not below goes to helm, as in:

  just k8s --set reloadEvery=60 --set maxLag=120

For the image of this checkout, run `just image` first. Then add
`--set image.repository=straum --set image.pullPolicy=Never`. On kind, also
run `kind load docker-image straum`. After a new build, start with --down.
"""

import argparse
import pathlib
import subprocess
import sys

K8S = pathlib.Path(__file__).resolve().parent
CHART = K8S.parents[1] / "deploy" / "helm" / "straum"


def main() -> None:
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
        allow_abbrev=False,
    )
    parser.add_argument(
        "--context",
        default="docker-desktop",
        help="the context of the cluster, such as kind-kind (default: %(default)s)",
    )
    parser.add_argument(
        "--down",
        action="store_true",
        help="delete the namespace straum and everything in it",
    )
    args, helm_flags = parser.parse_known_args()
    kubectl = ["kubectl", "--context", args.context, "--namespace", "straum"]
    if args.down:
        run(*kubectl, "delete", "namespace", "straum", "--ignore-not-found")
        return
    run(*kubectl, "apply", "--filename", K8S / "postgres.yaml")
    run(*kubectl, "rollout", "status", "deployment/postgres")
    helm = ["helm", "--kube-context", args.context, "--namespace", "straum"]
    helm += ["upgrade", "--install", "straum", CHART, "--wait"]
    helm += ["--values", K8S / "values.yaml"]
    helm += ["--set-file", f"spec={K8S / 'trips.sql'}"]
    run(*helm, *helm_flags)
    prefix = " ".join(kubectl)
    print(f"shell: {prefix} exec -it deployment/straum -- /straum shell")
    print(f"HTTP:  {prefix} port-forward service/straum 8080:8080")


def run(*command: str | pathlib.Path) -> None:
    done = subprocess.run(command)
    if done.returncode != 0:
        sys.exit(done.returncode)


if __name__ == "__main__":
    main()
