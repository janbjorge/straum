#!/usr/bin/env -S uv run --script
# /// script
# requires-python = "==3.14.*"
# dependencies = []
# ///
"""Lint the Helm chart, run its unit tests, and check what it renders
and docs/k8s/ against the schemas of the oldest and newest Kubernetes
the chart targets. The oldest is the `kubeVersion` of Chart.yaml."""

import pathlib
import re
import subprocess

ROOT = pathlib.Path(__file__).resolve().parents[1]
CHART = ROOT / "deploy" / "helm" / "straum"
K8S = ROOT / "docs" / "k8s"
VALUES = [
    ["--values", CHART / "ci" / "values.yaml"],
    ["--values", K8S / "values.yaml", "--set-file", f"spec={K8S / 'trips.sql'}"],
]
NEWEST_KUBERNETES = "1.36.0"


def run(*command: str | pathlib.Path) -> None:
    """Run `command`. A failure ends the check."""
    subprocess.run(command, check=True)


def conform(manifest: bytes) -> None:
    """Check `manifest` against the schemas of each Kubernetes."""
    chart = (CHART / "Chart.yaml").read_text()
    [oldest] = re.findall(r'^kubeVersion: ">=([\d.]+)', chart, re.MULTILINE)
    command = ["kubeconform", "-strict", "-summary", "-kubernetes-version"]
    for version in [oldest, NEWEST_KUBERNETES]:
        subprocess.run([*command, version], input=manifest, check=True)


def main() -> None:
    for values in VALUES:
        run("helm", "lint", "--strict", CHART, *values)
        template = ["helm", "template", "straum", CHART, *values]
        conform(subprocess.run(template, check=True, stdout=subprocess.PIPE).stdout)
    run("helm", "unittest", CHART)
    conform((K8S / "postgres.yaml").read_bytes())


if __name__ == "__main__":
    main()
