#!/usr/bin/env -S uv run --script
# /// script
# requires-python = "==3.14.*"
# dependencies = []
# ///
"""Lint the Helm chart, run its unit tests, and check what it renders
and docs/k8s/ against the schemas of the oldest and newest Kubernetes
the chart targets.

The oldest is the floor of the chart's `kubeVersion` in Chart.yaml, so
the check moves with the chart; the newest is NEWEST_KUBERNETES. First
it checks that the helm command in the release notes of ci.yml sets each
value that a template marks required and values.yaml leaves empty, and
that each line of ci.yml that keeps the error output of a command shows
it when the command fails."""

import pathlib
import re
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[1]
CHART = ROOT / "deploy" / "helm" / "straum"
VALUES = CHART / "ci" / "values.yaml"
LOCAL_K8S = ROOT / "docs" / "k8s"
LOCAL_MANIFEST = LOCAL_K8S / "postgres.yaml"
LOCAL_VALUES_SCRIPT = LOCAL_K8S / "values.py"
LOCAL_CASES = [
    [],
    ["--local"],
    ["--reload-every", "60", "--persistent"],
]
WORKFLOW = ROOT / ".github" / "workflows" / "ci.yml"
NEWEST_KUBERNETES = "1.36.0"
# kubeVersion: ">=1.30.0-0"; the "-0" lets pre-releases of the floor pass.
KUBE_VERSION_FLOOR = re.compile(
    r'^kubeVersion:\s*["\']?>=\s*v?(\d+\.\d+\.\d+)(?:-0)?["\']?\s*$',
    re.MULTILINE,
)


def oldest_kubernetes(chart_yaml: str) -> str | None:
    """Return the floor of a `kubeVersion: ">=X.Y.Z-0"` line, or None."""
    match = KUBE_VERSION_FLOOR.search(chart_yaml)
    if match is None:
        return None
    return match.group(1)


def release_command(workflow: str) -> str | None:
    """The helm command of the release notes in `workflow`, its
    continued lines too, or None."""
    match = re.search(r"helm upgrade --install(?:[^\n]*\\\n)*[^\n]*", workflow)
    return None if match is None else match.group(0)


def unset_in_release(command: str, templates: str, values: str) -> list[str]:
    """Each value that a template marks required and values.yaml leaves
    empty, but that `command` does not set."""
    given = {
        pair.split("=", 1)[0]
        for flag in re.findall(r"--set(?:-file|-string)?[= ](\S+)", command)
        for pair in flag.split(",")
    }
    required = re.findall(r'required\s+"[^"]*"\s+\.Values\.([\w.]+)', templates)
    unset = []
    for name in sorted(set(required)):
        leaf = name.rsplit(".", 1)[-1]
        empty = re.search(rf'^\s*{leaf}:\s*""\s*$', values, re.MULTILINE)
        if empty and name not in given:
            unset.append(name)
    return unset


def hidden_failures(workflow: str) -> list[int]:
    """The lines of `workflow` that keep the error output of a command in
    a variable with no `||`: bash -e stops there, and nothing shows it."""
    return [
        number
        for number, line in enumerate(workflow.splitlines(), 1)
        if re.search(r"=\$\(.*2>&1\)\s*$", line)
    ]


def release_errors() -> list[str]:
    """What the release job in ci.yml gets wrong: a value that the helm
    command of its notes leaves unset, or an error output that it hides."""
    workflow = WORKFLOW.read_text()
    name = WORKFLOW.relative_to(ROOT)
    errors = [
        f"{name}:{number}: a failure hides the output that the line keeps"
        for number in hidden_failures(workflow)
    ]
    command = release_command(workflow)
    if command is None:
        return [*errors, f"{name} has no helm upgrade --install"]
    templates = "".join(p.read_text() for p in (CHART / "templates").iterdir())
    unset = unset_in_release(command, templates, (CHART / "values.yaml").read_text())
    errors += [f"the release notes' helm command does not set {n}" for n in unset]
    return errors


def check_values(values_file: pathlib.Path, versions: list[str]) -> None:
    """Lint the chart with `values_file` and check the output with kubeconform."""
    subprocess.run(
        ["helm", "lint", "--strict", str(CHART), "--values", str(values_file)],
        check=True,
    )
    rendered = subprocess.run(
        ["helm", "template", "straum", str(CHART), "--values", str(values_file)],
        check=True,
        capture_output=True,
    ).stdout
    for version in versions:
        subprocess.run(
            [
                "kubeconform",
                "-strict",
                "-summary",
                "-kubernetes-version",
                version,
            ],
            input=rendered,
            check=True,
        )


def main() -> int:
    errors = release_errors()
    for error in errors:
        print(f"check-chart: {error}", file=sys.stderr)
    if errors:
        return 1
    oldest = oldest_kubernetes((CHART / "Chart.yaml").read_text())
    if oldest is None:
        print(
            'check-chart: Chart.yaml has no kubeVersion of the form ">=X.Y.Z-0"',
            file=sys.stderr,
        )
        return 1
    versions = [oldest, NEWEST_KUBERNETES]
    try:
        check_values(VALUES, versions)
        with tempfile.TemporaryDirectory() as directory:
            for index, args in enumerate(LOCAL_CASES):
                generated = subprocess.run(
                    [str(LOCAL_VALUES_SCRIPT), *args],
                    check=True,
                    capture_output=True,
                ).stdout
                path = pathlib.Path(directory) / f"values-{index}.yaml"
                path.write_bytes(generated)
                check_values(path, versions)
        subprocess.run(["helm", "unittest", str(CHART)], check=True)
        for version in versions:
            subprocess.run(
                [
                    "kubeconform",
                    "-strict",
                    "-summary",
                    "-kubernetes-version",
                    version,
                    str(LOCAL_MANIFEST),
                ],
                check=True,
            )
    except subprocess.CalledProcessError as e:
        print(f"check-chart: {' '.join(e.cmd)} failed", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
