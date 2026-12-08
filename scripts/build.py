#!/usr/bin/env -S uv run --script
# /// script
# requires-python = "==3.14.*"
# dependencies = []
# ///
"""Build the release binary with a local version from the last git tag.

Sets STRAUM_VERSION from `git describe --tags --match 'v[0-9]*' --always
--dirty`, drops the leading `v`, and adds `-local` before `-dirty` (or
at the end). A `--version` flag wins over the environment, and an
existing STRAUM_VERSION wins over git. Any other flag goes to `cargo
build`.
"""

import argparse
import collections.abc
import os
import pathlib
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]


def git_describe(root: pathlib.Path = ROOT) -> str | None:
    """Return the commit description from git, or None without git."""
    try:
        described = subprocess.run(
            ["git", "describe", "--tags", "--match", "v[0-9]*", "--always", "--dirty"],
            cwd=root,
            capture_output=True,
            text=True,
            check=True,
        )
    except (OSError, subprocess.CalledProcessError):
        return None
    return described.stdout.strip() or None


def local_version(described: str) -> str:
    """Turn a git description into a local version string."""
    stripped = described.removeprefix("v")
    if stripped.endswith("-dirty"):
        return f"{stripped.removesuffix('-dirty')}-local-dirty"
    return f"{stripped}-local"


def build_environment(
    environ: collections.abc.Mapping[str, str],
    described: str | None,
    version: str | None = None,
) -> dict[str, str]:
    """Return the environment for `cargo build` with STRAUM_VERSION set."""
    built = dict(environ)
    if version is not None:
        built["STRAUM_VERSION"] = version
        return built
    if built.get("STRAUM_VERSION") or described is None:
        return built
    built["STRAUM_VERSION"] = local_version(described)
    return built


def parse_args(argv: collections.abc.Sequence[str]) -> tuple[str | None, list[str]]:
    """Parse script flags and return `(version, cargo_args)`."""
    parser = argparse.ArgumentParser(
        description="Build the release binary at target/release/straum.",
    )
    parser.add_argument(
        "--version",
        default=None,
        help="set STRAUM_VERSION instead of the last git tag with -local",
    )
    parsed, extra = parser.parse_known_args(argv)
    if extra and extra[0] == "--":
        extra = extra[1:]
    return parsed.version, extra


def cargo_command(extra: collections.abc.Sequence[str]) -> list[str]:
    """Return the `cargo build` command with any extra flags."""
    return ["cargo", "build", "--release", "--locked", "-p", "straum", *extra]


def main(argv: collections.abc.Sequence[str] | None = None) -> int:
    version, extra = parse_args(sys.argv[1:] if argv is None else argv)
    env = build_environment(os.environ, git_describe(), version)
    if "STRAUM_VERSION" in env:
        print(f"STRAUM_VERSION={env['STRAUM_VERSION']}", file=sys.stderr)
    done = subprocess.run(cargo_command(extra), cwd=ROOT, env=env, check=False)
    return done.returncode


if __name__ == "__main__":
    sys.exit(main())
