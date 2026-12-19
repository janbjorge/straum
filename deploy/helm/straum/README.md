# straum chart

Runs straum on Kubernetes: a Deployment, the spec in a ConfigMap, a
ClusterIP Service and a ServiceAccount. straum keeps everything in
memory. With `wal: physical` or `reloadEvery` it keeps a save file
too, so that a restart of the container skips the full load.
The [user guide](https://janbjorge.github.io/straum/deploy.html#kubernetes)
says what that means. `values.yaml` documents every value, and
`values.schema.json` refuses what straum can't take. It takes the
`global` values that Helm gives a subchart, so another chart can
depend on this one.

Each release publishes the chart at that version, pulling
`ghcr.io/janbjorge/straum:X.Y.Z`. The copy in this repository has
`appVersion` 0.0.0, which no release publishes, so installing it from
a checkout needs `image.tag`. `image.repository` names a mirror or an
image you built.

The DSN is a Secret named by `dsn.existingSecret`. The chart never
holds it. For a CA that is not in the image's CA bundle, such as
Amazon RDS or Cloud SQL, name the Secret in `rootCert.existingSecret`.
The chart mounts it at `/etc/straum-tls/ca.pem`, and the DSN names
that path with `sslrootcert`, with `sslmode=verify-full`. For a CA in
the image's bundle, the DSN gives `sslrootcert=system`.

Needs Kubernetes 1.30 or newer. The pod's pause before SIGTERM is a
sleep action, on by default from then. The pod is ready once every
table is loaded and straum is within `maxLag` of PostgreSQL. `maxLag`
is 2 seconds or more. A new spec rolls the pod, and the new one loads
before the old one stops.
`progressDeadlineSeconds`, an hour, is how long that load may take
before the rollout is called failed.

`reloadEvery`, 0 by default, selects the reload mode when it is above
0: the chart passes `--reload-every` and no `--wal`, and the role
needs only `SELECT`. Leave `wal` empty with it. Without it, `wal` is
required. `maxLag` must be longer than `reloadEvery`: set it above
the interval plus the time of a round. A round holds two stores in
memory, so size `maxMemory` and `resources` above two times the
store, with a margin
([Memory](https://janbjorge.github.io/straum/performance.html#memory)).
`save` applies in the reload mode too.

On an IPv6-only cluster set `listenAddress` to `[::]`. The chart
always passes `--listen`: on its own straum listens on `127.0.0.1`,
which no probe or Service reaches. straum has no authentication or
TLS, so any pod that reaches the Service can ask.

The probes read `/livez` and `/readyz` on `healthPort`, 8081 by
default, which the chart passes as `--health-listen`. That port has
connections of its own, so idle connections that fill port 8080 cannot
fail a probe and restart the pod. The Service does not expose it.

Any pod that reaches port 8081 can hold its 16 connections and fail
the probes. Set `networkPolicy.enabled: true` to admit port 8080 and
no pod to port 8081, so only the kubelet probes reach it. It is off
by default. Set `networkPolicy.from` to the peers that may reach
port 8080; empty admits every source. Most CNIs let kubelet probes
through a NetworkPolicy. Check that yours does.

With `wal: physical`, set `maxPageMemory` well under
`resources.limits.memory`. The rows it bounds come on top of the
cells, and so do up to three times `maxStreamMemory`. At the defaults,
`256Mi` and three times `256Mi` fill `1Gi` of the `4Gi` limit, and
leave `3Gi` for the cells. A bigger spec needs a bigger
`resources.limits.memory`.

`maxStreamMemory`, `256Mi` by default, bounds the commits straum holds
ahead of the writer, and the rows of one transaction. Past it while the
tables load, or in one transaction, straum exits 1; after the load, a
full queue waits for the writer. The queue and a transaction can each
hold this much. Without `maxMemory`, the ask bodies that straum reads,
the answers that it has not sent yet and the subscriptions can hold
this much too. So up to three times `maxStreamMemory`
comes on top of the cells: keep that under `resources.limits.memory`.

`maxMemory`, unset by default, bounds straum's resident memory: past
it straum exits 1 with a line naming the limit, rather than the kernel
killing the pod without one. The ask bodies that straum reads, the
answers that it has not sent yet and the subscriptions may hold a
quarter of it. Set it a little under
`resources.limits.memory`. Keep three quarters of it above twice
`maxStreamMemory` plus the cells, and `maxPageMemory` too with
`wal: physical`.

`allowHosts`, empty by default, lists the only `Host` names that straum
answers, each with the port the client writes. The chart passes them
as `--allow-hosts`. Set it when a `kubectl port-forward` reaches the
pod: `["localhost:8080", "127.0.0.1:8080"]`. Without it, a page that
rebinds its name to `127.0.0.1` can read straum through the forward.

With `wal: physical` or `reloadEvery`, the chart passes `--save-dir
/var/lib/straum` on an `emptyDir` of at most `save.size`, `8Gi` by
default. A restart of the container starts from the save file there,
but a deploy loads in full. `save.enabled: false` saves nothing. Each
start checks the file against PostgreSQL, and loads in full when a
check fails. With `wal: physical`, `save.every` passes
`--save-every`: the seconds from the end of a save, or from the start,
to the next save, `300` by default. The reload mode saves after each
swap, so the chart passes no `--save-every` with `reloadEvery`.

`save.persistent: true` puts the save file on a PersistentVolumeClaim
of `save.size`, so that a deploy resumes too. The claim is
ReadWriteOnce, so the Deployment uses the `Recreate` strategy, and
asks get no answer until the new pod is ready. `replicaCount` is 1 at
most. The pod gets `fsGroup` 65532, so the image's user can write the
claim. On OpenShift, set `save.fsGroup` to null. Helm deletes the
claim with the release.

## Checks

`just chart` runs `helm lint --strict`, the
[helm-unittest](https://github.com/helm-unittest/helm-unittest) suites in
`tests/`, and [kubeconform](https://github.com/yannh/kubeconform) on what
the chart renders with `ci/values.yaml` and the files in `docs/k8s/`. It
also checks that the helm command in the release notes sets each required
value that `values.yaml` leaves empty, and that the release job shows the
error of a failed `helm push`. CI runs it too.
