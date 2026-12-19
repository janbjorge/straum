#!/usr/bin/env -S uv run --script
# /// script
# requires-python = "==3.14.*"
# dependencies = []
# ///
"""Start PostgreSQL 18, load January's taxi trips, and install the Straum
Helm chart on a local Kubernetes cluster.

Refuses a current kubectl context that does not look like a local cluster
unless --context names it explicitly.
"""

import argparse
import os
import pathlib
import subprocess
import sys
import time
from collections.abc import Mapping, Sequence

DIR = pathlib.Path(__file__).resolve().parent
ROOT = DIR.parents[1]
CHART = ROOT / "deploy" / "helm" / "straum"
MANIFEST = DIR / "postgres.yaml"
LOADER = ROOT / "bench" / "load_taxi_trips.py"
# The ConfigMap that holds LOADER; postgres.yaml mounts it by this name.
LOADER_CONFIGMAP = "straum-taxi-loader"
DEFAULT_NAMESPACE = "straum"
LOCAL_EXACT = frozenset(
    {"docker-desktop", "minikube", "colima", "orbstack", "rancher-desktop"}
)
LOCAL_PREFIXES = ("kind-", "k3d-", "lima-")

sys.path.insert(0, str(DIR))
import values as k8s_values  # noqa: E402


def is_local_context(context: str) -> bool:
    """Return True when `context` names a known local Kubernetes cluster."""
    return context in LOCAL_EXACT or context.startswith(LOCAL_PREFIXES)


def kind_cluster_name(context: str) -> str | None:
    """Return the kind cluster name for a `kind-<name>` context, or None."""
    if context.startswith("kind-") and len(context) > len("kind-"):
        return context.removeprefix("kind-")
    return None


def resolve_context(explicit: str | None, current: str) -> str:
    """Use `explicit`, or `current` if it looks local; else exit with an error."""
    if explicit:
        return explicit
    if is_local_context(current):
        return current
    raise SystemExit(
        f"k8s: current context {current!r} does not look like a local cluster; "
        "pass --context NAME (for example --context docker-desktop)"
    )


def current_context() -> str:
    """Return kubectl's current context name."""
    done = subprocess.run(
        ["kubectl", "config", "current-context"],
        check=False,
        capture_output=True,
        text=True,
    )
    if done.returncode != 0 or not done.stdout.strip():
        raise SystemExit("k8s: no current kubectl context; pass --context NAME")
    return done.stdout.strip()


def loader_command(kubectl: Sequence[str], namespace: str) -> list[str]:
    """The kubectl command that prints the ConfigMap of the loader."""
    return [
        *kubectl,
        "-n",
        namespace,
        "create",
        "configmap",
        LOADER_CONFIGMAP,
        f"--from-file={LOADER.name}={LOADER}",
        "--dry-run=client",
        "-o",
        "yaml",
    ]


def parse_args(
    argv: Sequence[str] | None = None,
    environ: Mapping[str, str] | None = None,
) -> argparse.Namespace:
    """Parse CLI flags and STRAUM_* environment variables."""
    env = os.environ if environ is None else environ
    parser = argparse.ArgumentParser(
        description="Start PostgreSQL, load taxi trips, and install Straum on Kubernetes.",
    )
    parser.add_argument(
        "--context",
        default=env.get("STRAUM_K8S_CONTEXT") or None,
        help="kubectl context to target (env: STRAUM_K8S_CONTEXT)",
    )
    parser.add_argument(
        "--namespace",
        default=env.get("STRAUM_K8S_NAMESPACE") or DEFAULT_NAMESPACE,
        help=f"Kubernetes namespace (env: STRAUM_K8S_NAMESPACE, default: {DEFAULT_NAMESPACE})",
    )
    parser.add_argument(
        "--local",
        action="store_true",
        default=k8s_values.env_flag(env, "STRAUM_LOCAL"),
        help="build and deploy the local image (env: STRAUM_LOCAL=1)",
    )
    parser.add_argument(
        "--image",
        default=env.get("STRAUM_IMAGE") or None,
        help="image repository (env: STRAUM_IMAGE)",
    )
    parser.add_argument(
        "--tag",
        default=env.get("STRAUM_TAG") or "latest",
        help="image tag (env: STRAUM_TAG, default: latest)",
    )
    parser.add_argument(
        "--reload-every",
        type=int,
        default=env.get("STRAUM_RELOAD_EVERY") or "0",
        metavar="SECONDS",
        help="read every table again on this interval; 0 follows the logical"
        " stream (env: STRAUM_RELOAD_EVERY, default: 0)",
    )
    parser.add_argument(
        "--persistent",
        action="store_true",
        default=k8s_values.env_flag(env, "STRAUM_PERSISTENT"),
        help="put the save file on a PersistentVolumeClaim (env: STRAUM_PERSISTENT=1)",
    )
    parser.add_argument(
        "--shell",
        action="store_true",
        help="open `straum shell` inside the pod once Straum is ready",
    )
    parser.add_argument(
        "--down",
        action="store_true",
        help="delete the namespace and everything in it",
    )
    args = parser.parse_args(argv)
    if args.reload_every < 0:
        parser.error("--reload-every takes whole seconds of 0 or more")
    if args.persistent and args.reload_every == 0:
        parser.error("--persistent needs --reload-every")
    return args


def values_argv(args: argparse.Namespace) -> list[str]:
    """Forward the chart value flags from `args` to docs/k8s/values.py."""
    forwarded = ["--tag", args.tag, "--reload-every", str(args.reload_every)]
    if args.local:
        forwarded.append("--local")
    if args.image:
        forwarded.extend(["--image", args.image])
    if args.persistent:
        forwarded.append("--persistent")
    return forwarded


def run(
    command: Sequence[str],
    *,
    input_text: str | None = None,
    env: Mapping[str, str] | None = None,
) -> None:
    """Run `command` in the repository root and stop on failure."""
    subprocess.run(
        command,
        cwd=ROOT,
        input=input_text,
        text=input_text is not None,
        env=env,
        check=True,
    )


def log(message: str) -> None:
    print(f"k8s: {message}", file=sys.stderr, flush=True)


def main() -> int:
    args = parse_args()
    context = resolve_context(
        args.context, "" if args.context else current_context()
    )
    ns = args.namespace
    kubectl = ["kubectl", "--context", context]

    if args.down:
        log(f"deleting namespace {ns} on {context}")
        run([*kubectl, "delete", "namespace", ns, "--ignore-not-found"])
        return 0

    rendered_values = k8s_values.render(values_argv(args), {})

    if args.local:
        image_ref = f"{args.image or k8s_values.LOCAL_IMAGE}:{args.tag}"
        log(f"building local image {image_ref}")
        run(
            ["docker", "compose", "build", "straum"],
            env={**os.environ, "STRAUM_IMAGE": image_ref},
        )
        cluster = kind_cluster_name(context)
        if cluster is not None:
            log(f"loading {image_ref} into kind cluster {cluster}")
            run(["kind", "load", "docker-image", image_ref, "--name", cluster])

    log(f"creating namespace {ns} on {context}")
    ns_yaml = subprocess.run(
        [*kubectl, "create", "namespace", ns, "--dry-run=client", "-o", "yaml"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    run([*kubectl, "apply", "-f", "-"], input_text=ns_yaml)

    log("starting PostgreSQL 18 and loading January's taxi trips")
    loader_yaml = subprocess.run(
        loader_command(kubectl, ns), check=True, capture_output=True, text=True
    ).stdout
    run([*kubectl, "-n", ns, "apply", "-f", "-"], input_text=loader_yaml)
    run([*kubectl, "-n", ns, "apply", "-f", str(MANIFEST)])
    run(
        [
            *kubectl,
            "-n",
            ns,
            "wait",
            "--for=condition=complete",
            "job/load-taxi-trips",
            "--timeout=300s",
        ]
    )

    log("installing the Straum Helm chart")
    helm = [
        "helm",
        "--kube-context",
        context,
        "-n",
        ns,
        "upgrade",
        "--install",
        "straum",
        str(CHART),
        "-f",
        "-",
        "--wait",
    ]
    if args.local:
        helm.extend(["--set-string", f"podAnnotations.localBuild={int(time.time())}"])
    run(helm, input_text=rendered_values)

    log(f"ready on {context} in namespace {ns}")
    if args.shell:
        run([*kubectl, "-n", ns, "exec", "-it", "deploy/straum", "--", "/straum", "shell"])
        return 0

    print(
        f"Shell:   kubectl --context {context} -n {ns} exec -it deploy/straum -- /straum shell\n"
        f"HTTP:    kubectl --context {context} -n {ns} port-forward svc/straum 8080:8080\n"
        f"Clean:   just k8s --context {context} --namespace {ns} --down"
    )
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except subprocess.CalledProcessError as error:
        print(f"k8s: {' '.join(error.cmd)} failed", file=sys.stderr)
        sys.exit(error.returncode or 1)
