#!/usr/bin/env -S uv run --script
# /// script
# requires-python = "==3.14.*"
# dependencies = []
# ///
"""Show each tool that the recipes need, with its version, and each one
that is missing or not at the version that CI pins.

The pins come from ci.yml, so this script moves with CI. A tool that CI
installs at its newest version has no pin, so only its absence counts.
A version that ci.yml writes outside a comment or a `uses:` line must be
the pin of a tool here, so a tool that CI starts to pin needs a line
here too. Exits with 1 when a tool is missing, at another version, or
has no pin in ci.yml that this script can read, or when ci.yml pins a
tool that this script misses."""

import collections.abc
import dataclasses
import os
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]
WORKFLOW = ROOT / ".github" / "workflows" / "ci.yml"
VERSION = r"v?(\d+\.\d+\.\d+)"
# A version anywhere on a line, not part of a longer number.
VERSION_ON_LINE = r"(?<![\d.])v?(\d+\.\d+\.\d+)(?![\d.])"
LLVM_VARIABLES = ("LLVM_COV", "LLVM_PROFDATA")


@dataclasses.dataclass(frozen=True)
class Tool:
    name: str
    command: list[str]
    # Finds the version in what the command prints.
    found: str
    # Finds the version in ci.yml; None when CI pins none.
    pinned: str | None
    # What needs the tool, for the line that names it.
    needed_for: str


TOOLS = [
    Tool(
        "rustc",
        ["rustc", "--version"],
        VERSION,
        r"^\s*RUST:\s*" + VERSION,
        "just fmt, lint, test and cov",
    ),
    Tool(
        "cargo-llvm-cov",
        ["cargo", "llvm-cov", "--version"],
        VERSION,
        r"cargo-llvm-cov@" + VERSION,
        "just cov",
    ),
    Tool(
        "cargo-audit",
        ["cargo", "audit", "--version"],
        VERSION,
        r"cargo-audit@" + VERSION,
        "just audit",
    ),
    Tool("mdbook", ["mdbook", "--version"], VERSION, r"mdbook-" + VERSION, "just docs"),
    Tool(
        "helm",
        ["helm", "version", "--short"],
        VERSION,
        r"setup-helm@.*\n\s*with:\n\s*version:\s*" + VERSION,
        "just chart",
    ),
    Tool(
        "helm-unittest",
        ["helm", "plugin", "list"],
        r"^unittest\s+" + VERSION,
        r"unittest-" + VERSION + r"\.tgz",
        "just chart",
    ),
    Tool(
        "kubeconform",
        ["kubeconform", "-v"],
        VERSION,
        r"kubeconform/releases/download/" + VERSION,
        "just chart",
    ),
    Tool(
        "just",
        ["just", "--version"],
        VERSION,
        r"just@" + VERSION,
        "every recipe",
    ),
    Tool(
        "uv",
        ["uv", "--version"],
        VERSION,
        r"uv@" + VERSION,
        "the scripts and the crate recipes",
    ),
    Tool(
        "docker compose",
        ["docker", "compose", "version"],
        VERSION,
        None,
        "the PostgreSQL tests and just image",
    ),
    # libpq and OpenSSL build from C source in each crate recipe.
    Tool(
        "cc",
        ["cc", "--version"],
        VERSION,
        None,
        "libpq and OpenSSL in the crate recipes",
    ),
    Tool(
        "perl",
        ["perl", "-e", "print $^V"],
        VERSION,
        None,
        "OpenSSL in the crate recipes",
    ),
    Tool(
        "make",
        ["make", "--version"],
        r"(\d+\.\d+(?:\.\d+)?)",
        None,
        "OpenSSL in the crate recipes",
    ),
]


def pin(tool: Tool, workflow: str) -> str | None:
    """The version of `tool` that `workflow` pins, or None."""
    if tool.pinned is None:
        return None
    match = re.search(tool.pinned, workflow, re.MULTILINE)
    return None if match is None else match.group(1)


def installed(tool: Tool) -> str | None:
    """The version of `tool` on this computer, or None when it does not run."""
    try:
        done = subprocess.run(tool.command, cwd=ROOT, capture_output=True, text=True)
    except OSError:
        return None
    if done.returncode != 0:
        return None
    match = re.search(tool.found, done.stdout, re.MULTILINE)
    return None if match is None else match.group(1)


def lines(
    workflow: str, versions: collections.abc.Mapping[str, str | None]
) -> list[tuple[bool, str]]:
    """A line for each tool at the version in `versions`, and whether it
    is as CI has it."""
    result = []
    for tool in TOOLS:
        pinned = pin(tool, workflow)
        version = versions[tool.name]
        pins = "" if pinned is None else f"; CI pins {pinned}"
        if tool.pinned is not None and pinned is None:
            result.append((False, f"no pin   {tool.name}: ci.yml names no version"))
        elif version is None:
            result.append((False, f"missing  {tool.name}, for {tool.needed_for}{pins}"))
        elif pinned is not None and version != pinned:
            line = f"differs  {tool.name} {version}, for {tool.needed_for}{pins}"
            result.append((False, line))
        else:
            result.append((True, f"ok       {tool.name} {version}"))
    read = {pin(tool, workflow) for tool in TOOLS}
    for number, text in enumerate(workflow.splitlines(), 1):
        if re.match(r"\s*(#|(-\s*)?uses:)", text):
            continue
        for version in re.findall(VERSION_ON_LINE, text):
            if version not in read:
                line = (
                    f"unread   ci.yml:{number} pins {version}, which no tool here reads"
                )
                result.append((False, line))
    return result


def llvm_tools(environ: collections.abc.Mapping[str, str]) -> str | None:
    """Why `cargo llvm-cov` finds no llvm-cov or llvm-profdata, or None.
    It takes the two variables when either is set, and does not check
    them; else it takes llvm-tools-preview from the Rust toolchain."""
    if any(environ.get(variable) for variable in LLVM_VARIABLES):
        for variable in LLVM_VARIABLES:
            path = environ.get(variable, "")
            if not os.access(path, os.X_OK) or os.path.isdir(path):
                return f"{variable} names no program: {path!r}"
        return None
    try:
        done = subprocess.run(
            ["cargo", "llvm-cov", "show-env"], cwd=ROOT, capture_output=True
        )
    except OSError:
        return "no cargo"
    if done.returncode == 0:
        return None
    return (
        "no llvm-tools-preview; without rustup, set LLVM_COV and LLVM_PROFDATA "
        "to the tools in $(brew --prefix llvm)/bin"
    )


def main() -> int:
    versions = {tool.name: installed(tool) for tool in TOOLS}
    result = lines(WORKFLOW.read_text(), versions)
    why = llvm_tools(os.environ)
    if why is None:
        result.append((True, "ok       llvm-cov and llvm-profdata"))
    else:
        result.append((False, f"missing  llvm-cov, for just cov: {why}"))
    for _, line in result:
        print(line)
    return 0 if all(ok for ok, _ in result) else 1


if __name__ == "__main__":
    sys.exit(main())
