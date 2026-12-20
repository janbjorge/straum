#!/usr/bin/env -S uv run --script
# /// script
# requires-python = "==3.14.*"
# dependencies = []
# ///
"""Reject a Rust version that the Dockerfile, ci.yml and
rust-toolchain.toml do not pin to the same number.

Dependabot bumps the Dockerfile alone, so the image can build with
another Rust than CI tests. Exits with 1 when a file pins no version
that this script can read, or when the three pins differ."""

import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]
VERSION = r"(\d+\.\d+\.\d+)"
# The file, and the pattern that finds its Rust version.
PINS = {
    "Dockerfile": r"^FROM rust:" + VERSION + r"-",
    ".github/workflows/ci.yml": r"^\s*RUST:\s*" + VERSION + r"\s*$",
    "rust-toolchain.toml": r'^channel\s*=\s*"' + VERSION + r'"',
}


def errors(texts: dict[str, str]) -> list[str]:
    """Each way the pins in `texts`, a text for each path of PINS, break
    the rule, a line each."""
    found = []
    versions = {}
    for path, pattern in PINS.items():
        match = re.search(pattern, texts[path], re.MULTILINE)
        if match is None:
            found.append(f"{path} pins no Rust version that this check reads")
        else:
            versions[path] = match.group(1)
    if len(set(versions.values())) > 1:
        listed = ", ".join(f"{path} {version}" for path, version in versions.items())
        found.append(f"the Rust versions differ: {listed}")
    return found


def main() -> int:
    found = errors({path: (ROOT / path).read_text() for path in PINS})
    for line in found:
        print(f"check-rust-pin: {line}", file=sys.stderr)
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
