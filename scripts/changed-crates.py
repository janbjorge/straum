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

ROOT = pathlib.Path(__file__).resolve().parents[1]
CRATES = "crates"
# A crate whose code the tests of another crate run as well. straum-pg's
# tests reach straum-libpq through servers, real and fake; straum-libpq's
# own tests have none. Without them just cov reports too low a coverage
# for it.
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
    command = ["git", "status", "--porcelain", "--no-renames", "--untracked-files=all"]
    # Outside a git checkout nothing counts as changed, so a recipe asks for
    # a crate by name rather than failing here.
    listed = subprocess.run(
        [*command, "--", CRATES, *ROOT_FILES],
        cwd=ROOT,
        check=False,
        text=True,
        capture_output=True,
    )
    # Each line is two letters of state, a space and the path.
    return [line[3:] for line in listed.stdout.splitlines()]


if __name__ == "__main__":
    print(" ".join(crate_names(changed_paths())))
