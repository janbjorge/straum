#!/usr/bin/env -S uv run --script
# /// script
# requires-python = "==3.14.*"
# dependencies = []
# ///
"""Reject what breaks the layers of Straum's crates (ADR-0002).

Cargo's metadata gives the dependencies. A crate:

- depends on exactly the workspace crates that ALLOWED lists;
- takes no dev-dependency on a crate that depends on it;
- takes no outside crate if it is in PURE;
- reaches an async runtime only through RUNTIME_HOME, in its tests too.

The source gives the rest, without its comments and its test modules:

- a crate in PURE names no `std` module that does I/O;
- only PORTS defines a trait;
- no string of the domain holds Straum SQL. straum-notation has the words
  of the syntax, those of the errors too.

The check finds a mistake. It does not find a break that someone hides,
as behind a new name for `std` or in a macro.
"""

import json
import pathlib
import re
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]
ALLOWED = {
    "straum-domain": set(),
    "straum-app": {"straum-domain"},
    "straum-notation": {"straum-domain"},
    "straum-libpq": set(),
    "straum-disk": set(),
    "straum-pg": {"straum-app", "straum-domain", "straum-libpq"},
    "straum-http": {"straum-app", "straum-domain"},
    "straum": {
        "straum-app",
        "straum-disk",
        "straum-domain",
        "straum-http",
        "straum-notation",
        "straum-pg",
    },
}
# Crates with no outside dependency and no I/O: the domain and the use
# cases. The world reaches them through a port.
PURE = {"straum-domain", "straum-app"}
# Only straum-http runs an async runtime; every other crate reaches one
# through straum-http or not at all. mio is tokio's own I/O.
RUNTIMES = {"tokio", "mio", "async-std", "smol", "async-io", "async-executor"}
RUNTIME_HOME = "straum-http"
# Traits exist only at the ports, which the use cases define.
PORTS = "straum-app"
DOMAIN = "straum-domain"

# The `std` modules that reach outside the process. `path` is one of
# them: `Path::exists` reads the disk.
IO = re.compile(r"\bstd::(?:\{[^;]*?)?\b(?:fs|net|process|env|io|os|path)\b")
TRAIT = re.compile(r"\btrait \w+")
STRING = re.compile(r'"((?:[^"\\]|\\.)*)"', re.DOTALL)
# A keyword in capitals, a call, a cast, a parameter or a comparison.
SQL = re.compile(
    r"\b(?:SELECT|FROM|WHERE|GROUP|ORDER|BY|HAVING|FILTER|WITHIN|JOIN|EXISTS"
    r"|DISTINCT|CREATE|VIEW|WITH|LIMIT|CAST|NULL|AND|OR|NOT|IN|AS|ON)\b"
    r"|\w\(|\b[a-z_.]+::[a-z]|\$\d| (?:[<>=]|<=|>=|<>) "
)
COMMENT = re.compile(r"(?<!:)//.*")
# A test module at the end of a file, and one in a file of its own.
TEST_MODULE = re.compile(r"#\[cfg\(test\)\]\s*(?:pub\S* )?mod \w+ \{.*", re.DOTALL)
TEST_FILE = re.compile(r"#\[cfg\(test\)\]\s*(?:pub\S* )?mod (\w+);")


def metadata() -> dict:
    """Cargo's metadata for the workspace and each crate it resolves. Each
    feature is on, so an optional dependency shows."""
    command = ["cargo", "metadata", "--format-version=1", "--locked", "--all-features"]
    return json.loads(subprocess.check_output(command, cwd=ROOT))


def depends_on(name: str, target: str) -> bool:
    """Whether workspace crate `name` depends on `target`, by ALLOWED."""
    return any(each == target or depends_on(each, target) for each in ALLOWED[name])


def dependency_errors(package: dict) -> list[str]:
    """The rules on the dependencies that one crate names."""
    name = package["name"]
    errors = []
    built = set()
    for dependency in package["dependencies"]:
        other = dependency["name"]
        if dependency["kind"] == "dev":
            if other in ALLOWED and depends_on(other, name):
                errors.append(f"{name}: dev-dependency {other} depends on {name}")
        elif other in ALLOWED:
            built.add(other)
        elif name in PURE:
            errors.append(f"{name}: depends on outside crate {other}")
    if built != ALLOWED[name]:
        errors.append(
            f"{name}: expected {sorted(ALLOWED[name])}, found {sorted(built)}"
        )
    return errors


def runtimes(
    start: str, names: dict[str, str], edges: dict[str, list[str]]
) -> set[str]:
    """The runtimes that package `start` reaches, not through
    RUNTIME_HOME."""
    seen = {start}
    left = [start]
    while left:
        for each in edges[left.pop()]:
            if each not in seen and names[each] != RUNTIME_HOME:
                seen.add(each)
                left.append(each)
    return RUNTIMES & {names[each] for each in seen}


def source_errors(name: str, folder: pathlib.Path) -> list[str]:
    """The rules on the source of the crate `name` in `folder`."""
    errors = []
    texts = {path: path.read_text() for path in sorted(folder.rglob("src/**/*.rs"))}
    tests = {module for text in texts.values() for module in TEST_FILE.findall(text)}
    for path, text in texts.items():
        shown = path.relative_to(folder)
        if tests & {*shown.parts, path.stem}:
            continue
        code = COMMENT.sub("", TEST_MODULE.sub("", text)).replace("'\"'", "' '")
        found = []
        if name in PURE:
            found += [(m, "I/O in a pure crate") for m in IO.finditer(code)]
        if name != PORTS:
            found += [(m, "a trait outside the ports") for m in TRAIT.finditer(code)]
        if name == DOMAIN:
            strings = STRING.finditer(code)
            found += [
                (m, "Straum SQL in a string") for m in strings if SQL.search(m[1])
            ]
        for match, what in found:
            line = code.count("\n", 0, match.start()) + 1
            errors.append(f"{name}/{shown}:{line}: {what}: {match[0]}")
    return errors


def check(data: dict) -> list[str]:
    """Each broken rule in Cargo's metadata `data` and in the source of the
    workspace that it names."""
    names = {package["id"]: package["name"] for package in data["packages"]}
    edges = {node["id"]: node["dependencies"] for node in data["resolve"]["nodes"]}
    errors = []
    for package in data["packages"]:
        name = package["name"]
        if package["id"] not in data["workspace_members"]:
            continue
        if name not in ALLOWED:
            errors.append(f"{name}: not in ALLOWED; add it with what it may use")
            continue
        errors += dependency_errors(package)
        if name != RUNTIME_HOME:
            for runtime in sorted(runtimes(package["id"], names, edges)):
                errors.append(f"{name}: reaches {runtime} not through {RUNTIME_HOME}")
        errors += source_errors(name, pathlib.Path(package["manifest_path"]).parent)
    return errors


def main() -> int:
    errors = check(metadata())
    for line in errors:
        print(f"check-layers: {line}", file=sys.stderr)
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
