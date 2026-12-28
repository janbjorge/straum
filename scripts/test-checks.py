#!/usr/bin/env -S uv run --script
# /// script
# requires-python = "==3.14.*"
# dependencies = []
# ///
"""Tests of the check scripts: each rule catches a planted break and lets
a correct form pass. No test needs cargo or the network."""

import importlib.util
import pathlib
import re
import subprocess
import sys
import tempfile
import unittest

SCRIPTS = pathlib.Path(__file__).resolve().parent


def load(name: str):
    """The script `scripts/<name>.py` as a module."""
    spec = importlib.util.spec_from_file_location(
        name.replace("-", "_"), SCRIPTS / f"{name}.py"
    )
    if spec is None or spec.loader is None:
        raise ImportError(f"no script {name}")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


layers = load("check-layers")
changed = load("changed-crates")
rust_pin = load("check-rust-pin")


class LayerCheck(unittest.TestCase):
    """The check over a workspace of files in a temporary folder, with the
    metadata that Cargo would give for it."""

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = pathlib.Path(folder.name)
        self.members = [*layers.ALLOWED]
        self.taken = {
            name: [(other, None) for other in allowed]
            for name, allowed in layers.ALLOWED.items()
        }
        self.depend("straum-http", "tokio")

    def depend(self, name: str, other: str, kind: str | None = None):
        self.taken.setdefault(name, []).append((other, kind))
        self.taken.setdefault(other, [])

    def write(self, relative: str, text: str):
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def errors(self) -> list[str]:
        packages = [
            {
                "id": name,
                "name": name,
                "manifest_path": str(self.root / name / "Cargo.toml"),
                "dependencies": [{"name": o, "kind": kind} for o, kind in taken],
            }
            for name, taken in self.taken.items()
        ]
        nodes = [
            {"id": name, "dependencies": [other for other, _ in taken]}
            for name, taken in self.taken.items()
        ]
        return layers.check(
            {
                "packages": packages,
                "workspace_members": self.members,
                "resolve": {"nodes": nodes},
            }
        )

    def assert_refused(self, words: str):
        self.assertIn(words, "\n".join(self.errors()))

    def test_a_correct_workspace_passes(self):
        self.depend("straum-pg", "straum-notation", "dev")
        self.depend("straum-domain", "proptest", "dev")
        self.assertEqual(self.errors(), [])

    def test_a_dependency_against_the_layers_fails(self):
        for name, other, kind, words in [
            ("straum-domain", "straum-app", None, "expected [], found ['straum-app']"),
            (
                "straum-app",
                "straum-pg",
                "build",
                "found ['straum-domain', 'straum-pg']",
            ),
            (
                "straum-domain",
                "straum-app",
                "dev",
                "straum-app depends on straum-domain",
            ),
            ("straum-domain", "straum", "dev", "straum depends on straum-domain"),
            ("straum-domain", "serde", None, "depends on outside crate serde"),
            ("straum-app", "serde", None, "depends on outside crate serde"),
            ("straum-pg", "tokio", None, "straum-pg: reaches tokio not through"),
            ("straum-pg", "smol", "dev", "straum-pg: reaches smol not through"),
        ]:
            with self.subTest(name=name, other=other, kind=kind):
                self.setUp()
                self.depend(name, other, kind)
                self.assert_refused(words)

    def test_a_dependency_that_is_gone_fails(self):
        self.taken["straum-app"] = []
        self.assert_refused("straum-app: expected ['straum-domain'], found []")

    def test_a_crate_not_in_the_table_fails(self):
        self.members.append("straum-new")
        self.depend("straum-new", "straum-domain")
        self.assert_refused("straum-new: not in ALLOWED")

    def test_a_runtime_below_an_outside_crate_fails(self):
        self.depend("straum-disk", "client")
        self.depend("client", "mio")
        self.assert_refused("straum-disk: reaches mio not through straum-http")

    def test_source_against_the_layers_fails(self):
        for path, text, words in [
            ("straum-domain/src/a.rs", "\nuse std::fs::File;", "a.rs:2: I/O"),
            ("straum-domain/src/a.rs", "use std::{fmt, net::Ipv4Addr};", "I/O"),
            ("straum-app/src/a/b.rs", "std::env::var(name)", "a/b.rs:1: I/O"),
            ("straum-pg/src/a.rs", "pub trait Source {}", "a trait outside"),
            ("straum-domain/src/a.rs", "trait Reads {}", "a trait outside"),
            ("straum-domain/src/a.rs", 'f("add GROUP BY")', "Straum SQL"),
        ]:
            with self.subTest(text=text):
                self.setUp()
                self.write(path, text)
                self.assert_refused(words)

    def test_correct_source_passes(self):
        for path, text in {
            "straum-app/src/source.rs": "pub trait Source {}",
            "straum-app/src/clock.rs": "use std::{sync::Arc, time::Instant};",
            "straum-pg/src/file.rs": "use std::fs;",
            "straum-pg/src/sql.rs": 'const READ: &str = "SELECT a FROM b";',
            "straum-domain/src/a.rs": "// std::fs and trait X\n"
            "#[cfg(test)]\nmod tests {\n    use std::fs;\n    trait X {}\n}\n",
            "straum-domain/src/lib.rs": "#[cfg(test)]\npub(crate) mod fixture;\n",
            "straum-domain/src/fixture.rs": 'const ASK: &str = "SELECT 1";',
            "straum-domain/src/fixture/deep.rs": "use std::fs;",
        }.items():
            self.write(path, text)
        self.assertEqual(self.errors(), [])

    def test_straum_sql_is_known_from_english(self):
        for text in [
            "GROUP BY is missing",
            "write sum(fare)",
            "pickup_at::date",
            "$1 has no value",
            "fare > 10",
        ]:
            with self.subTest(text=text):
                self.assertRegex(text, layers.SQL)
        for text in [
            "the view {name} has no measure (see its spec)",
            "a year BC, not in the form YYYY-MM-DD",
            "Aggregate::state_kind and Spec::new",
            "0..=total",
            "a sum, a count and an order by hand",
        ]:
            with self.subTest(text=text):
                self.assertNotRegex(text, layers.SQL)


class ChangedCrates(unittest.TestCase):
    def test_a_file_in_a_crate_names_the_crate_once(self):
        paths = [
            "crates/straum-pg/src/lib.rs",
            "crates/straum-domain/Cargo.toml",
            "crates/straum-pg/tests/a.rs",
        ]
        self.assertEqual(changed.crate_names(paths), ["straum-domain", "straum-pg"])

    def test_a_file_outside_a_crate_names_none(self):
        paths = ["crates", "crates/README.md", "docs/crates/x/y.md", "justfile", ""]
        self.assertEqual(changed.crate_names(paths), [])

    def test_a_crate_brings_the_crate_whose_tests_run_its_code(self):
        libpq = ["crates/straum-libpq/src/lib.rs"]
        self.assertEqual(changed.crate_names(libpq), ["straum-libpq", "straum-pg"])
        # The other way round brings nothing: straum-pg's tests are its own.
        pg = ["crates/straum-pg/src/wire.rs"]
        self.assertEqual(changed.crate_names(pg), ["straum-pg"])

    def test_a_root_build_file_names_all(self):
        for path in ["Cargo.toml", "Cargo.lock", "rust-toolchain.toml"]:
            with self.subTest(path=path):
                self.assertEqual(changed.crate_names([path]), ["all"])
        # A crate file beside it does not hide it.
        both = ["crates/straum-pg/src/lib.rs", "Cargo.lock"]
        self.assertEqual(changed.crate_names(both), ["all"])

    def test_a_file_that_only_looks_like_a_root_file_names_none(self):
        paths = ["docs/Cargo.toml", "crates/Cargo.lock", "Cargo.toml.bak"]
        self.assertEqual(changed.crate_names(paths), [])


class DependabotImages(unittest.TestCase):
    def test_each_dockerfile_and_manifest_with_an_image_is_watched(self):
        root = pathlib.Path(__file__).resolve().parents[1]
        listed = subprocess.run(
            ["git", "ls-files", "*Dockerfile", "docs/k8s/postgres.yaml"],
            cwd=root,
            check=True,
            text=True,
            capture_output=True,
        ).stdout.split()
        text = (root / ".github" / "dependabot.yml").read_text()
        for path in listed:
            folder = "/" + str(pathlib.PurePosixPath(path).parent).removeprefix(".")
            with self.subTest(path=path):
                self.assertIn(f"      - {folder}\n", text)


class RustPin(unittest.TestCase):
    def texts(self) -> dict[str, str]:
        return {path: (rust_pin.ROOT / path).read_text() for path in rust_pin.PINS}

    def test_the_three_files_agree(self):
        self.assertEqual(rust_pin.errors(self.texts()), [])

    def test_a_file_at_another_version_fails(self):
        for path in rust_pin.PINS:
            texts = self.texts()
            texts[path] = re.sub(r"1\.100\.0", "1.99.9", texts[path])
            with self.subTest(path=path):
                [line] = rust_pin.errors(texts)
                self.assertIn("differ", line)
                self.assertIn(f"{path} 1.99.9", line)

    def test_a_file_with_no_readable_pin_fails(self):
        for path in rust_pin.PINS:
            texts = self.texts()
            texts[path] = "nothing\n"
            with self.subTest(path=path):
                self.assertEqual(
                    rust_pin.errors(texts),
                    [f"{path} pins no Rust version that this check reads"],
                )


class RecipeTests(unittest.TestCase):
    def test_each_test_that_a_recipe_names_exists(self):
        # cargo test passes when its filter finds no test. It fails itself
        # when no file has the name after --test.
        justfile = (SCRIPTS.parent / "justfile").read_text()
        calls = re.findall(r'\(test "([\w-]+)" (.*)\)', justfile)
        self.assertTrue(calls)
        for crate, arguments in calls:
            files = (SCRIPTS.parent / "crates" / crate).rglob("*.rs")
            source = "\n".join(path.read_text() for path in files)
            for name in re.findall(r'(?<!"--test" )"([\w:]+)"', arguments):
                with self.subTest(crate=crate, name=name):
                    self.assertRegex(source, rf"\b(fn|mod) {name}\b")


class CrateRecipes(unittest.TestCase):
    def test_no_crate_named_fails_and_says_how(self):
        ran = subprocess.run(
            ["just", "--justfile", str(SCRIPTS.parent / "justfile"), "-n", "lint", ""],
            check=False,
            text=True,
            capture_output=True,
        )
        self.assertNotEqual(ran.returncode, 0)
        self.assertIn("name one, as in just test straum-pg", ran.stderr)


if __name__ == "__main__":
    result = unittest.main(exit=False, verbosity=1).result
    sys.exit(0 if result.wasSuccessful() else 1)
