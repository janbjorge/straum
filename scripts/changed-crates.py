#!/usr/bin/env -S uv run --script
# /// script
# requires-python = "==3.14.*"
# dependencies = []
# ///
"""The workspace crates changed since HEAD, for the justfile's crate
recipes when no crate is named.

It prints their names on one line, space separated: every crate with a
file git sees changed against HEAD, staged or not, or untracked and not
ignored, and each crate whose tests run its code (TESTED_BY). A change
to Cargo.toml, Cargo.lock or rust-toolchain.toml prints "all". Nothing
changed prints an empty line, which the justfile refuses.
"""

import pathlib
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]
CRATES = "crates"
# A crate whose code the tests of another crate run as well. straum-pg's
# tests reach straum-libpq through servers, real and fake; straum-libpq's
# own tests have none. Without them its coverage stays under the 98% that
# just cov asks for.
TESTED_BY = {"straum-libpq": "straum-pg"}
# A change to one of these files can change every crate.
ROOT_FILES = {"Cargo.toml", "Cargo.lock", "rust-toolchain.toml"}


def crate_names(paths: list[str]) -> list[str]:
    """The sorted crates that `paths`, relative to the root, fall in, and
    the crates whose tests run their code. A root build file in "paths"
    gives "all", as the justfile reads it."""
    if ROOT_FILES.intersection(paths):
        return ["all"]
    names = set()
    for path in paths:
        parts = path.split("/")
        if len(parts) >= 3 and parts[0] == CRATES and parts[1]:
            names.add(parts[1])
    for name in list(names):
        if name in TESTED_BY:
            names.add(TESTED_BY[name])
    return sorted(names)


def changed_paths() -> list[str]:
    """The paths under crates/ and the root build files that differ from
    HEAD or are untracked."""
    commands = [
        ["git", "diff", "--name-only", "HEAD", "--", CRATES, *ROOT_FILES],
        [
            *["git", "ls-files", "--others", "--exclude-standard"],
            *["--", CRATES, *ROOT_FILES],
        ],
    ]
    paths = []
    for command in commands:
        # Outside a git checkout nothing counts as changed, so a recipe
        # asks for a crate by name rather than failing here.
        listed = subprocess.run(
            command, cwd=ROOT, check=False, text=True, capture_output=True
        )
        paths.extend(listed.stdout.splitlines())
    return paths


def main(arguments: list[str]) -> int:
    match arguments:
        case []:
            print(" ".join(crate_names(changed_paths())))
            return 0
        case _:
            print("usage: changed-crates.py", file=sys.stderr)
            return 2


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
