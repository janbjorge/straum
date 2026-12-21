# Deploying Straum

How do you run Straum next to the apps that ask it? It runs as one
static binary, as an image, or from the Helm chart: on
[Kubernetes](#kubernetes), with [Docker Compose](#docker-compose) or on
[Amazon ECS](#amazon-ecs). Set up [PostgreSQL](postgresql.md) first.
Every flag is under [Command line](cli.md).

## Get straum

Each [release](https://github.com/janbjorge/straum/releases) is an
image, `ghcr.io/janbjorge/straum:X.Y.Z`, and a statically linked
binary for Linux, `straum-x86_64-unknown-linux-musl` or
`straum-aarch64-unknown-linux-musl`. The image also has the tag `X.Y`,
the newest release of that line, and `latest`, the newest stable
release. To install the newest binary on x86-64:

```sh
base=https://github.com/janbjorge/straum/releases/latest/download
curl -fL -O "$base/straum-x86_64-unknown-linux-musl" -O "$base/SHA256SUMS"
sha256sum -c --ignore-missing SHA256SUMS
sudo install -m 755 straum-x86_64-unknown-linux-musl /usr/local/bin/straum
```

`gh attestation verify straum-x86_64-unknown-linux-musl --repo
janbjorge/straum` checks that the CI of this repository built the binary.
`gh attestation verify oci://ghcr.io/janbjorge/straum:X.Y.Z --repo
janbjorge/straum` does the same for an image. Outside the image, set
`SSL_CERT_FILE` to the CA bundle of the host for
`sslrootcert=system` ([TLS](postgresql.md#tls)).

Straum is before 1.0, so read the `## Breaking changes` of the notes of
each release before an upgrade.

A release has no binary for macOS or another system. Build one with
Rust 1.100 or newer, a C compiler, perl and make:
`STRAUM_VERSION=X.Y.Z cargo install --locked straum --git
https://github.com/janbjorge/straum --tag vX.Y.Z`. The variable sets
the version that it prints.

The image is the binary at `/straum`, its entrypoint, on a distroless
base with no shell. It runs as user 65532.

## Run it

```sh
# Type the DSN, then press Ctrl-D. Only you can read the file.
(umask 077; cat > straum.dsn)
straum run usage.sql --dsn-file straum.dsn
```

The DSN has the password ([Connect](postgresql.md#2-connect)). A file
keeps it out of the shell history and the environment of each child
process.

Straum loads every table, then follows the stream. `GET /readyz` says whether
Straum has loaded every table and is within `--max-lag` of PostgreSQL.
`GET /livez` says whether the process serves ([endpoints](asks.md#endpoints)).
A Straum that lags still answers asks, each with its `as_of`
([States](#states)).

An orchestrator can set each flag of `straum run` as a variable, as
`STRAUM_MAX_MEMORY` for `--max-memory` ([Flags](cli.md#flags)). The spec
stays an argument. `straum plan usage.sql --tables` checks a spec and
reads no database, so CI can run it before a deploy
([straum plan](cli.md#straum-plan)). `straum check usage.sql` also
checks it against the database and loads nothing
([straum check](cli.md#straum-check)).

## Who can ask

Straum has no authentication and no TLS: anyone who reaches its port can ask,
read its status and read every row of every view. So `straum run` listens on
`127.0.0.1:8080` unless you set another address. In a container, give
`--listen 0.0.0.0:8080`, as the [quick start](quick-start.md) and the chart
do. Then limit access in front of Straum with a Kubernetes NetworkPolicy, a
[proxy](#a-proxy-in-front) that authenticates and ends TLS, or a service mesh.

`POST /ask` and `POST /subscribe` refuse a request without
`Content-Type: application/json` ([errors](asks.md#errors)), so a page on
another site cannot make a visitor's browser run asks. A page can still reach
a Straum on a laptop by DNS rebinding. So Straum checks the `Host` header. A
request with a `Host` that Straum does not answer gets 421 Misdirected Request
on every endpoint.

| Setting | Names that Straum answers |
| --- | --- |
| `--allow-hosts` | Only the names it lists, each with the port the client writes: `localhost:8080,127.0.0.1:8080` |
| None, on loopback | `localhost`, `127.0.0.1`, `[::1]` or the address it listens on, with its port |
| None, on any other address, `0.0.0.0` too | Every `Host`, since whoever reaches the port can ask by any name that points at it |

If you publish or forward a port to the host's loopback, it looks like
loopback. But Straum listens on `0.0.0.0` behind it and cannot tell. So give
`--allow-hosts` there, as the Compose files do. The chart gives none unless
you set `allowHosts`. Set `allowHosts` for a `kubectl port-forward`. Pods
reach Straum by the name of the Service, so list that name too.

### A proxy in front

Straum does not end TLS on its HTTP port, and it will not. A proxy gives
sign-in, TLS and a limit on slow clients. Straum cuts a connection that sends
no request head, and an ask body that does not come whole in 10 s. A proxy
that buffers each request body sends Straum only whole asks. A proxy that
buffers each answer reads it at once. Then a client that does not read keeps
its answer in the proxy and not in Straum.

A proxy must not buffer the reply of a subscription, because that reply
does not end ([Subscriptions](asks.md#subscriptions)). Straum sends
`X-Accel-Buffering: no` with it, so nginx sends each event when it
comes. Turn off the response buffer of another proxy for `/subscribe`.
Keep the read timeout of the proxy above 15 s, because Straum sends an
`as_of` event every 15 s while no commit comes.

This nginx server block signs in each client, ends TLS, cuts slow
clients and refuses a body of more than 1 MiB.

```nginx
server {
    listen 443 ssl;
    server_name straum.example.com;
    ssl_certificate     /etc/nginx/tls/tls.crt;
    ssl_certificate_key /etc/nginx/tls/tls.key;

    client_header_timeout 5s;
    client_body_timeout   10s;
    client_max_body_size  1m;

    auth_basic           "straum";
    auth_basic_user_file /etc/nginx/htpasswd;

    location / {
        proxy_pass http://straum:8080;
    }
}
```

Point the proxy at the main port only. Keep the health port inside the
pod, where the probes reach it.

## Connections

Straum serves at most 981 connections at once, the room that 1024 open files
leave. A connection past the limit waits in the listen backlog. Straum cuts a
connection that sends no request head for 5 s.

5 minutes after a connection opens, Straum takes no more requests on it.
Straum finishes the request in flight and closes the connection. A client that
keeps a connection for many asks must then open a new one. Straum cuts a
connection that is still open 1 minute later.

A client that opens more than about 197 idle connections each second still
holds the limit. Then a health check on that port gets no answer. So give
`--health-listen ADDRESS`. It serves `/livez`, `/readyz` and `/status` on a
second port, with 16 connections of its own. It gives 404 to every other path.

`--health-listen` is off by default. The chart, the Compose file and the ECS
task give it and point their health checks at it. Keep clients away from the
health port. The chart value `networkPolicy.enabled` admits no pod to it. Its
own address decides the `Host` names that it answers. `--allow-hosts` does not
apply to it.

Straum keeps each answer in memory until it sends the last byte, so a client
that does not read keeps its answer in Straum. The answers, the ask bodies
that Straum reads and the subscriptions share one budget. The budget is a
quarter of `--max-memory`, or `--max-stream-memory` without `--max-memory`
([straum run](cli.md#straum-run)). An ask gets 503 busy when too few bytes of
the budget are free. It gets 400 when it needs more than the whole budget, or
when its answer reaches 4 GiB ([Errors](asks.md#errors)). The bytes come back
when the client reads its answer or its connection closes.

Straum serves a few subscriptions. Open them from a service that signs in its
own clients and sends the events to them. Do not open one for each user.
Subscriptions with an equal ask share one run
([Subscriptions](performance.md#subscriptions) gives the CPU time).

Subscription runs share two limits. At most half as many runs as Straum has
cores, and at least one, run at once. Together they hold at most half of the
budget. A new subscription past a limit gets 503 busy. A run without enough
bytes ends its subscriptions with an `error` event. A first answer larger than
half of the budget gets 400 ([Subscriptions](asks.md#subscriptions)).

With one core, the turn of the subscriptions is the only ask turn. So give
Straum two cores for many subscriptions.

A subscription gets its `end` event when its connection reaches the deadline,
and when Straum stops. A client must then open a new one. A browser opens at
most six HTTP/1 connections to one origin. So a page with six open
subscriptions makes its next request wait. A proxy that speaks HTTP/2 to the
browser removes this limit.

## States

![The states of a running Straum](diagrams/lifecycle.svg)

*Loading turns Ready once every table is in. Ready turns Lagging past
`--max-lag` and back when it catches up. Any failure, except a failed
round of the [reload mode](#reload-mode), ends the process with exit 1.
SIGTERM, SIGINT or SIGHUP leads to Stopping.*

| State | `/readyz` | Asks |
| --- | --- | --- |
| Loading | 503 `not ready: loading public.trips, table 2 of 4, 41% of rows; commits held 3.0 MiB of 1024.0 MiB` | 503 |
| Ready | 200 `ready` | Answered |
| Lagging | 503 `not ready: 45.6 s behind PostgreSQL` | Answered, each with its `as_of` |
| Exited | No answer: the port is closed | Refused |
| Stopping | No answer: the port is closed | Those in flight finish, for at most 10 s or until a second signal; new ones refused |

Stopping ends with exit 0 ([straum run](cli.md#straum-run)).

While Straum loads, `/readyz` names the table that Straum reads and the share
of its estimated rows that Straum has read. It also shows the commits that the
stream holds against `--max-stream-memory`.

On a stream, Straum reads the server's write-ahead log (WAL) position every
second. Lag is the time since Straum last caught up with a position that the
server had reached. Lag can be up to one second more than the true delay. It
is never less.

Straum ends the process with exit 1 in these cases. It loses a connection, or
a setup is missing. It cannot apply a change, or someone alters a table under
it. PostgreSQL retains too much WAL for its slot, or Straum holds too many
commits while the tables load. An accept fails for a reason of Straum.

The last lines of the log say why. Whatever runs Straum starts it again, and
it loads from a new slot. Apart from a [save file](save-file.md), Straum keeps
no state across a failure.

```text
straum: PostgreSQL held 5120.0 MiB of WAL for Straum's slot, past the --max-retained-wal limit of 4096.0 MiB; the watchdog ended the slot's session
```

With `--max-memory` set, Straum also stops when resident memory goes past the
limit, and loads count too. The log says why, and the kernel does not kill the
process. A spec too big for the limit fails each start. Straum also stops when
it can no longer read the figure. Without `--max-memory`, Straum stops only
the memory watch and runs on.

```text
straum: Straum holds 1843.2 MiB of resident memory, past the --max-memory limit of 1800.0 MiB
```

`straum status` says which state Straum is in and why. It shows resident
memory against the limit, so you see a rise before the limit stops Straum
([Command line](cli.md#straum-status)). Straum serves no metrics. To watch it,
read the JSON of `GET /status`. It gives the lag, the WAL retained and the
memory with their limits ([endpoints](asks.md#endpoints)).

### Large transactions

A large transaction stops Straum. It changes more rows of the spec's tables
than `--max-transaction-rows`, or its rows hold more bytes than
`--max-stream-memory` ([straum run](cli.md#straum-run)). The next start loads
those rows through the bulk `COPY`. Straum can hold up to twice
`--max-stream-memory` ahead of the writer. Every replica reads the same
transaction, so every one stops and loads again at once. Batch a backfill or
bulk update into transactions under the limit, or raise the limit and pay what
[Transactions](performance.md#transactions) measures.

### Reload mode

With `--reload-every` ([Reload mode](postgresql.md#reload-mode)), Straum reads
no WAL between rounds. The lag is the time since the start of the round that
made the served store. It runs from about one round to about the interval plus
one round. Set `--max-lag` above the interval plus the time of a round, or
`/readyz` turns off before each swap. A round that takes longer than the
interval makes the lag reach the interval plus two rounds. A shorter interval
puts more load on the server ([What Straum costs the
server](postgresql.md#what-straum-costs-the-server)).

Asks answer the served store during a round. A failed round logs the
error, keeps the served store and runs again at the next interval. A
failed first load ends the process.

Two stores are in memory during a round ([Memory](performance.md#memory)).
Until one round succeeds, Straum skips a round when twice the last reading of
resident memory is more than `--max-memory`. After that, a round that goes
past it stops Straum. If the store needs more than half of `--max-memory`,
Straum logs `skipped a reload` at each interval. It serves the first load, so
`/readyz` turns off past `--max-lag`. Raise `--max-memory` and the memory
limit of the container.

With `--save-dir`, a restart inside the interval serves the saved
store and is ready at once
([A start in the reload mode](save-file.md#a-start-in-the-reload-mode)).
Without `--save-dir`, each start loads in full. The chart takes the reload
mode through the value `reloadEvery` (its
[README](https://github.com/janbjorge/straum/blob/main/deploy/helm/straum/README.md)).

## Kubernetes

The chart is [`deploy/helm/straum`](https://github.com/janbjorge/straum/tree/main/deploy/helm/straum)
and needs Kubernetes 1.30 or newer. Each release publishes it at
`oci://ghcr.io/janbjorge/charts/straum`, with that release's image. A
checkout names no release, so an install from it needs `image.tag`. The
[README](https://github.com/janbjorge/straum/blob/main/deploy/helm/straum/README.md)
says what the chart requires, and
[`values.yaml`](https://github.com/janbjorge/straum/blob/main/deploy/helm/straum/values.yaml)
documents every value. [`docs/k8s/`](https://github.com/janbjorge/straum/tree/main/docs/k8s) tries it
on a local cluster with the taxi trips.

It runs one pod. The spec is a ConfigMap. The data source name (DSN) comes
from a Secret that the chart never holds. The probes read `/readyz` and
`/livez` on port 8081 (`healthPort`, [Connections](#connections)). A load or a
lag takes the pod out of the Service, but does not restart it.

Each replica holds its own slot and loads every table. In the reload mode, no
replica holds a slot.

A new spec rolls the pod. Without `save.persistent`, the new pod loads every
table before the old one stops. So asks keep answering, and PostgreSQL holds
two slots until the old pod is gone. In the reload mode, Kubernetes gives that
load an hour before it marks the rollout as failed.

A stopping pod leaves the Service and pauses 5 seconds. Then it takes SIGTERM,
finishes the asks in flight and saves once if it has a save file. All of this
fits in its 30 second grace period.

The chart passes `--listen 0.0.0.0:8080`, or `[::]:8080` on an IPv6-only
cluster. So any pod that reaches the Service can ask ([Who can
ask](#who-can-ask)). For a release named `straum`, the address is
`http://straum:8080/ask`. The pod pins no user, so the user of the image,
65532, applies. OpenShift's `restricted-v2` assigns a user from the range of
the project. It refuses a user that the pod pins outside the range.

Size `resources` by the cells that the spec keeps
([Memory](performance.md#memory)). Set the request equal to the limit. Set
`maxMemory` (`--max-memory`, unset by default) a little under the memory
limit. Then Straum stops with a line that names the limit before the kernel
kills the pod. Without `maxMemory`, the answers, bodies and subscriptions may
hold `maxStreamMemory` on top of the cells ([Connections](#connections)).

A certificate authority (CA) can be outside the CA bundle of the image, as the
CAs of Amazon RDS and Cloud SQL are ([TLS](postgresql.md#tls)). For such a CA,
use a Secret. Name it in `rootCert.existingSecret`. The chart mounts it at
`/etc/straum-tls/ca.pem`. The DSN names that path:

```text
postgres://straum:PASSWORD@HOST:5432/DATABASE?sslmode=verify-full&sslrootcert=/etc/straum-tls/ca.pem
```

For a CA in the CA bundle of the image, give `sslrootcert=system` in the DSN.

With `--reload-every`, `--save-dir` lets a restart start from a
[save file](save-file.md). With `reloadEvery`, the chart saves to an
`emptyDir`. It survives a restart of the container but goes with the
pod, so a deploy still loads in full. `save.enabled: false` turns the
save off.

Set `save.persistent` for a PersistentVolumeClaim, so that a deploy serves the
save too. The claim is ReadWriteOnce, so the chart uses the `Recreate`
strategy. The old pod stops first, and asks get no answer until the new pod is
ready. `replicaCount` is 1 at most. A lost claim or a new spec costs one full
load. Each start checks the file against the server.

To examine a save file in the pod, run
`kubectl exec POD -- /straum inspect PATH` ([straum
inspect](cli.md#straum-inspect)).

## Docker Compose

[`deploy/compose/compose.yaml`](https://github.com/janbjorge/straum/blob/main/deploy/compose/compose.yaml)
runs a release's image, named by `STRAUM_VERSION`. The spec is `spec.sql`
beside the file. The DSN is the file `dsn`, which Compose passes as a secret,
so it never sits in the environment. User 65532 must be able to read both. The
file gives `--max-stream-memory 256Mi`, so the memory on top of the cells
stays under its 1 GiB `mem_limit` ([straum run](cli.md#straum-run)).

Compose publishes port 8080 on the `127.0.0.1` of the host only, so
`--allow-hosts` names `localhost:8080` and `127.0.0.1:8080` ([Who can
ask](#who-can-ask)). Compose restarts Straum unless you stop it. The health
check is `straum status --url http://127.0.0.1:8081`. It reads the
`--health-listen` port ([Connections](#connections)). A failed check does not
restart Straum, because a load or a lag must not.

## Amazon ECS

[`deploy/ecs/`](https://github.com/janbjorge/straum/tree/main/deploy/ecs) is a
Fargate task. A task mounts no file, so you build the spec and the CA roots
into an image on top of the image of the release. The build needs `spec.sql`
and the Amazon RDS
[`global-bundle.pem`](https://truststore.pki.rds.amazonaws.com/global/global-bundle.pem)
beside the Dockerfile. The DSN arrives as `STRAUM_DSN`, and names the roots
with `sslmode=verify-full&sslrootcert=/etc/straum-tls/ca.pem`.

For a server that the CA bundle of the image checks, remove the last `COPY`
line of the Dockerfile, and give `sslrootcert=system`. The task gives
`--max-stream-memory 256Mi`, so the memory on top of the cells stays well
under its 2 GiB. Run one task, and let the new one become ready before the old
one stops.

ECS has one health check, `straum status --url http://127.0.0.1:8081`, on the
`--health-listen` port ([Connections](#connections)). It replaces a task that
fails it. A load has about 15 minutes, and a lag about 10, before that
happens. So a spec whose tables take longer to load cannot run there. The
task's security group decides who can ask ([Who can ask](#who-can-ask)).

Next: [Performance](performance.md), what to expect from a deployment.
