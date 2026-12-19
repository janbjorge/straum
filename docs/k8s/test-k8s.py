#!/usr/bin/env -S uv run --script
# /// script
# requires-python = "==3.14.*"
# dependencies = []
# ///
"""Tests of docs/k8s/values.py and docs/k8s/k8s.py: the values that the
scripts print for a local cluster, and the contexts that they accept.
"""

import contextlib
import importlib.util
import io
import pathlib
import unittest

K8S = pathlib.Path(__file__).resolve().parent


TRIPS_SQL = K8S / "trips.sql"


class LocalK8sValues(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        spec = importlib.util.spec_from_file_location("k8s_values", K8S / "values.py")
        assert spec is not None and spec.loader is not None
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        cls.values = module

    def test_defaults_to_official_image_and_logical_stream(self):
        out = self.values.render([], {})
        self.assertIn('repository: "ghcr.io/janbjorge/straum"', out)
        self.assertIn('tag: "latest"', out)
        self.assertIn('pullPolicy: "IfNotPresent"', out)
        self.assertNotIn("reloadEvery", out)
        self.assertNotIn("persistent: true", out)

    def test_spec_is_the_view_of_trips_sql(self):
        view = TRIPS_SQL.read_text()
        spec = self.values.render([], {}).split("spec: |\n", 1)[1]
        self.assertEqual(spec, "".join(f"  {line}\n" for line in view.splitlines()))

    def test_local_flag_and_env_select_local_image(self):
        for argv, env in [
            (["--local"], {}),
            ([], {"STRAUM_LOCAL": "1"}),
            ([], {"STRAUM_LOCAL": "true"}),
        ]:
            with self.subTest(argv=argv, env=env):
                out = self.values.render(argv, env)
                self.assertIn('repository: "straum"', out)
                self.assertIn('tag: "latest"', out)
                self.assertIn('pullPolicy: "Never"', out)

    def test_env_and_flags_override_image_tag_reload_and_persistent(self):
        out = self.values.render(
            [],
            {
                "STRAUM_IMAGE": "registry.example/straum",
                "STRAUM_TAG": "1.2.3",
                "STRAUM_RELOAD_EVERY": "600",
                "STRAUM_PERSISTENT": "yes",
            },
        )
        self.assertIn('repository: "registry.example/straum"', out)
        self.assertIn('tag: "1.2.3"', out)
        self.assertIn("reloadEvery: 600", out)
        self.assertIn("maxLag: 660", out)
        self.assertIn("persistent: true", out)

        override = self.values.render(
            ["--tag", "2.0.0"], {"STRAUM_TAG": "1.2.3"}
        )
        self.assertIn('tag: "2.0.0"', override)

    def test_refuses_persistent_on_the_logical_stream_and_a_bad_interval(self):
        for argv, env, expected in [
            (["--persistent"], {}, "--persistent needs --reload-every"),
            ([], {"STRAUM_PERSISTENT": "1"}, "--persistent needs --reload-every"),
            ([], {"STRAUM_RELOAD_EVERY": "invalid"}, "--reload-every"),
            (["--reload-every", "-1"], {}, "--reload-every takes whole seconds"),
        ]:
            with self.subTest(argv=argv, env=env):
                stderr = io.StringIO()
                with (
                    contextlib.redirect_stderr(stderr),
                    self.assertRaises(SystemExit) as raised,
                ):
                    self.values.render(argv, env)
                self.assertEqual(raised.exception.code, 2)
                self.assertIn(expected, stderr.getvalue())


class LocalK8sRunner(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        spec = importlib.util.spec_from_file_location("k8s_runner", K8S / "k8s.py")
        assert spec is not None and spec.loader is not None
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        cls.runner = module

    def test_accepts_known_local_contexts_and_refuses_remote_by_default(self):
        for name in ["docker-desktop", "kind-straum-test", "minikube", "k3d-dev"]:
            with self.subTest(name=name):
                self.assertEqual(self.runner.resolve_context(None, name), name)
        self.assertEqual(
            self.runner.resolve_context("prod-aks", "prod-aks"), "prod-aks"
        )
        with self.assertRaises(SystemExit) as raised:
            self.runner.resolve_context(None, "p-pio-we-aks-1-admin")
        self.assertIn("--context", str(raised.exception))

    def test_extracts_kind_cluster_name(self):
        self.assertEqual(
            self.runner.kind_cluster_name("kind-straum-test"), "straum-test"
        )
        self.assertIsNone(self.runner.kind_cluster_name("docker-desktop"))
        self.assertIsNone(self.runner.kind_cluster_name("kind-"))

    def test_forwards_chart_flags_to_values_script(self):
        args = self.runner.parse_args(
            ["--local", "--reload-every", "60", "--persistent", "--tag", "dev"], {}
        )
        forwarded = self.runner.values_argv(args)
        rendered = self.runner.k8s_values.render(forwarded, {})
        self.assertIn('repository: "straum"', rendered)
        self.assertIn('tag: "dev"', rendered)
        self.assertIn('pullPolicy: "Never"', rendered)
        self.assertIn("reloadEvery: 60", rendered)
        self.assertIn("persistent: true", rendered)

    def test_refuses_persistent_without_reload_every(self):
        stderr = io.StringIO()
        with (
            contextlib.redirect_stderr(stderr),
            self.assertRaises(SystemExit) as raised,
        ):
            self.runner.parse_args(["--persistent"], {})
        self.assertEqual(raised.exception.code, 2)
        self.assertIn("--persistent needs --reload-every", stderr.getvalue())


class LocalK8sLoader(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        spec = importlib.util.spec_from_file_location("k8s_runner", K8S / "k8s.py")
        assert spec is not None and spec.loader is not None
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        cls.runner = module

    def test_the_manifest_fetches_no_code_from_the_network(self):
        manifest = (K8S / "postgres.yaml").read_text()
        self.assertNotIn("raw.githubusercontent", manifest)

    def test_the_job_runs_the_loader_of_this_checkout_from_a_config_map(self):
        manifest = (K8S / "postgres.yaml").read_text()
        name = self.runner.LOADER_CONFIGMAP
        self.assertIn(f"name: {name}", manifest)
        self.assertIn("/loader/load_taxi_trips.py", manifest)
        command = self.runner.loader_command(["kubectl"], "straum")
        self.assertIn(name, command)
        self.assertIn(
            f"--from-file=load_taxi_trips.py={self.runner.LOADER}", command
        )
        self.assertTrue(self.runner.LOADER.is_file())


if __name__ == "__main__":
    unittest.main()
