# ADR-0012: Straum ships as one image, from a release

Status: Accepted 2026-11-10; revised 2026-12-17

## Context

Managed PostgreSQL requires TLS, and libpq's `sslmode` has modes that
silently skip verification. A chart usually brings an HPA, a PDB and an
Ingress. But each Straum replica makes its own slot and loads the whole
spec, sharing nothing. Image and binary must be what CI built and
checked, traceable to one commit. An image per commit to `main` was an
unversioned stream that users pulled by default.

## Decision

TLS is libpq's, on an OpenSSL that the build compiles from source and
links static (`openssl-sys` with `vendored`). Straum adds no rule to
`sslmode` or to the roots. The DSN's `sslmode` and each `ssl` key go to
libpq as they are, so a DSN means to Straum what it means to psql.
Without `sslmode`, libpq uses `prefer`, which checks no certificate.
`sslrootcert=system` trusts the roots of OpenSSL. The OpenSSL that is
built in looks for them only in a folder of the build machine, or where
`SSL_CERT_FILE` or `SSL_CERT_DIR` says. The image sets `SSL_CERT_FILE`
to its CA bundle. On 2026-12-01 Straum stopped giving every `sslmode`
but `disable` the checks of `verify-full`. It also stopped refusing
`allow` and `prefer`, and stopped looking for a CA bundle of the host.
Those rules made a DSN mean one thing to psql and another to Straum.
Until 2026-12-01 TLS was `rustls` on `rustls-graviola`, pure Rust,
under Straum's own client (ADR-0007).

The image is the static musl binary from `rust:1.100.0-alpine` in
`gcr.io/distroless/static-debian13:nonroot`, both pinned by digest,
running as user 65532 on a read-only root. The chart,
`deploy/helm/straum` (Helm 4, API v2), is a Deployment, spec ConfigMap,
ClusterIP Service and ServiceAccount under the Restricted Pod Security
Standard, pinning no user so OpenShift's `restricted-v2` admits it; no
PDB, HPA, Ingress or NetworkPolicy. It reads the DSN, and an optional CA
bundle, from existing Secrets. `scripts/check-chart.py` runs
`helm lint --strict`, helm-unittest and kubeconform on the oldest
Kubernetes the chart takes, read from its `kubeVersion`, and on 1.36.
The chart requires 1.30 or newer: its preStop pause is a sleep action,
on by default from 1.30 and stable from 1.34.
With `wal: physical`, the save file lives on an `emptyDir` by default
(ADR-0027). The opt-in value `save.persistent` puts it on a claim that
survives a deploy, and the Deployment then uses the Recreate strategy.
The surge rollout of the Deployment stays the default, and the root
stays read-only.

Besides the chart, `deploy/` holds two more ways to run the same
image, chosen to cover where long-running services run: Docker
Compose on one host, and an Amazon ECS Fargate task definition with
an image on top of the release's for the spec and CA roots. They are
files to copy, like the chart, and Straum runs no tool over them.
Cloud Run and Azure Container Apps get none: they throttle or stop
an instance between requests, which stalls the stream.

The name is Straum, Nynorsk for a stream, everywhere: crates, binary,
`STRAUM_DSN`, default role and publication, slot prefix,
`application_name`, chart.

The maintainer publishes a release on the release page with a new tag
`vX.Y.Z` on `main`, a pre-release exactly when it has a suffix such as
`-rc.1`. A draft or a push to `main` publishes nothing. The tag is the
version: `Cargo.toml` and the chart's `version` and `appVersion` stay
`0.0.0`, and `straum version` prints what CI passes. CI checks the
tagged commit, fails unless the tag is well formed, on `main`, its
notes have a `## Breaking changes` heading and its release has no assets, then publishes the image as `X.Y.Z`, `X.Y` and,
for the highest unsuffixed tag, `latest`. It copies the amd64 and arm64
binaries out of that image, checks the amd64 one prints the version,
attests both and attaches them with `SHA256SUMS`. It pushes the chart,
both versions `X.Y.Z`, to `oci://ghcr.io/janbjorge/charts/straum` and
attests it. The chart's image defaults to `ghcr.io/janbjorge/straum`;
installed from the repository, with `appVersion` 0.0.0, it refuses to
render without a tag.

## Consequences

- The build compiles libpq (`pq-src`) and OpenSSL (`openssl-src`) from
  C, which needs a C compiler, perl and make. `cargo audit` and
  Dependabot see both crates. A fix in libpq comes only with a release
  of `pq-src`. `cargo audit` reads the RustSec advisories, which are
  about crates, not about the CVEs of libpq. Watch the security
  releases of PostgreSQL, and update `pq-src` when one fixes libpq.
- Outside the image, `sslrootcert=system` has no roots until
  `SSL_CERT_FILE` or `SSL_CERT_DIR` names them, so `verify-full`
  fails there. A DSN can name a file of roots instead.
- A DSN without `sslmode`, or with `allow`, `prefer` or `require`,
  checks no certificate, as for psql. The guide warns about it, and its
  examples give `sslmode=verify-full` with `sslrootcert`. The chart
  mounts a CA bundle from a Secret for a chain needing `sslrootcert`,
  as Amazon RDS's and Cloud SQL's do.
- One replica: more throughput is a bigger pod. The binary is its own
  client in the pod (ADR-0011). The AKS test cluster never runs it.
- `rg -i straum` finds every rename site. Trademarks are unchecked, so
  no crate is published.
- `latest` is the newest stable release; `main` reaches an image only
  through one. A binary is the bytes its image runs, checked with
  `sha256sum -c` and `gh attestation verify`.
- GHCR makes a new package private, so the maintainer makes
  `charts/straum` public once, after the first release that pushes it.
- Immutable releases can't be on (they refuse assets, and drafts start
  no workflow); a ruleset on `v*` tags stops a tag moving. A release
  publishes once; a re-run with assets fails.
- Binaries are Linux musl only. Agents don't make releases.
- `bench/demo.py` runs the image tagged `latest`, the newest release,
  which the README's demo runs; `just demo --tag X.Y.Z` runs another.
  No CI job runs it, so each release runs `just demo` once.
