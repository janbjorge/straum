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
LOCAL_K8S = ROOT / "docs" / "k8s"
LOCAL_CASES = [
    [],
    ["--local"],
    ["--reload-every", "60", "--persistent"],
]
NEWEST_KUBERNETES = "1.36.0"


def run(*command: str | pathlib.Path, given: bytes = b"") -> None:
    """Run `command` with `given` on its input. A failure ends the check."""
    subprocess.run(command, input=given, check=True)


def output(*command: str | pathlib.Path, given: bytes = b"") -> bytes:
    """What `command` prints with `given` on its input."""
    return subprocess.run(
        command, input=given, check=True, stdout=subprocess.PIPE
    ).stdout


def conform(manifest: bytes, versions: list[str]) -> None:
    """Check `manifest` against the schemas of each Kubernetes."""
    options = ["-strict", "-summary", "-kubernetes-version"]
    for version in versions:
        run("kubeconform", *options, version, given=manifest)


def main() -> None:
    chart = (CHART / "Chart.yaml").read_text()
    [oldest] = re.findall(r'^kubeVersion: ">=([\d.]+)', chart, re.MULTILINE)
    versions = [oldest, NEWEST_KUBERNETES]
    local = [output(LOCAL_K8S / "values.py", *args) for args in LOCAL_CASES]
    for values in [(CHART / "ci" / "values.yaml").read_bytes(), *local]:
        run("helm", "lint", "--strict", CHART, "--values", "-", given=values)
        rendered = output(
            "helm", "template", "straum", CHART, "--values", "-", given=values
        )
        conform(rendered, versions)
    run("helm", "unittest", CHART)
    conform((LOCAL_K8S / "postgres.yaml").read_bytes(), versions)


if __name__ == "__main__":
    main()
