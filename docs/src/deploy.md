# Deploying Straum

Straum runs as one static binary, its image, or the Helm chart, next to
the apps that ask it: on
[Kubernetes](#kubernetes), with [Docker Compose](#docker-compose) or on
[Amazon ECS](#amazon-ecs). Set up [PostgreSQL](postgresql.md) first;
every flag is under [Command line](cli.md).

## Get straum

Each [release](https://github.com/janbjorge/straum/releases) is an
image, `ghcr.io/janbjorge/straum:X.Y.Z`, and the same statically linked
binary for Linux, `straum-x86_64-unknown-linux-musl` and
`straum-aarch64-unknown-linux-musl`. The image is also tagged `X.Y`,
the newest release of that line, and `latest`, the newest stable
release. To install the newest binary on x86-64:

```sh
base=https://github.com/janbjorge/straum/releases/latest/download
curl -fL -O "$base/straum-x86_64-unknown-linux-musl" -O "$base/SHA256SUMS"
sha256sum -c --ignore-missing SHA256SUMS
sudo install -m 755 straum-x86_64-unknown-linux-musl /usr/local/bin/straum
```

`gh attestation verify straum-x86_64-unknown-linux-musl --repo
janbjorge/straum` checks it was built by this repository's CI;
`gh attestation verify oci://ghcr.io/janbjorge/straum:X.Y.Z --repo
janbjorge/straum` does the same for an image. Outside the image, set
`SSL_CERT_FILE` to the CA bundle of the host for
`sslrootcert=system` ([TLS](postgresql.md#tls)).

Straum is before 1.0, so a release can change the spec, the asks or the
flags. The notes of each release list each such change under
`## Breaking changes`, or say `None`. Read them before an upgrade.

A release has no binary for macOS or another system. Build one with
Rust 1.100 or newer, a C compiler, perl and make, which libpq and
OpenSSL need: `STRAUM_VERSION=X.Y.Z cargo install --locked straum
--git https://github.com/janbjorge/straum --tag vX.Y.Z`. The variable
sets the version that it prints.

The image is the binary at `/straum`, its entrypoint, on a distroless
base with no shell and no package manager. It runs as user 65532.

## Run it

```sh
# Type the DSN, then press Ctrl-D. Only you can read the file.
(umask 077; cat > straum.dsn)
straum run usage.sql --wal logical --dsn-file straum.dsn
```

The DSN has the password ([Connect](postgresql.md#2-connect)). A file
keeps it out of the shell history and the environment of each child
process.

Straum loads every table, then follows the stream. `GET /readyz` says
whether it is loaded and within `--max-lag` of PostgreSQL, `GET /livez`
whether the process serves ([endpoints](asks.md#endpoints)). A Straum
that lags still answers asks, each with its `as_of` ([States](#states)).

An orchestrator can set each flag of `straum run` as a variable
instead, as `STRAUM_MAX_MEMORY` for `--max-memory`
([Flags](cli.md#flags)). A Kubernetes ConfigMap with `envFrom`, a
Compose `environment` and an ECS `environment` can each hold them. The
spec stays an argument.

`straum plan usage.sql --tables` checks a spec and reads no database,
so CI can check a spec before a deploy ([straum plan](cli.md#straum-plan)).
`straum check usage.sql --wal logical` also checks it against the
database, as a start does, and loads nothing
([straum check](cli.md#straum-check)).

## Who can ask

Straum has no authentication and no TLS: anyone who reaches its port
can ask, read its status and read every view's rows. So `straum run`
listens on `127.0.0.1:8080` unless told otherwise. In a container,
give `--listen 0.0.0.0:8080`, as the [quick start](quick-start.md) and
the chart do. Then decide in front of Straum who reaches it: a
Kubernetes NetworkPolicy that admits only the apps that ask, a proxy
that authenticates and ends TLS ([example](#a-proxy-in-front)), or a
service mesh.

`POST /ask` and `POST /subscribe` refuse a request without
`Content-Type: application/json` ([errors](asks.md#errors)), so a page
on another site can't make a visitor's browser run asks.

A page can still reach a Straum on a laptop by DNS rebinding: its own
name, rebound to 127.0.0.1, makes the visitor's browser read and ask
as if the page were Straum's own. The `Host` the browser sends then
names the page's site, so Straum checks it. A request whose `Host` it
doesn't answer gets 421 Misdirected Request on every endpoint.

- With `--allow-hosts`, Straum answers only the names it lists, each
  with the port the client writes: `localhost:8080,127.0.0.1:8080`.
- Without it, on loopback, Straum answers `localhost`, `127.0.0.1`,
  `[::1]` or the address it listens on, with its port.
- Without it, on any other address, `0.0.0.0` too, every `Host` is
  answered, since whoever reaches the port can ask by any name that
  points at it.

A port published or forwarded to the host's loopback is reached as
loopback is, but Straum listens on `0.0.0.0` behind it and can't tell.
So give `--allow-hosts` there, as the Compose files do for their
`127.0.0.1:8080:8080`. The chart gives none unless you set the value
`allowHosts`. Set it when you run a `kubectl port-forward` to
Straum: while it runs, a rebound page in a browser on that machine
can read Straum. Pods reach Straum by whatever name the Service has,
so list that name too if you set `allowHosts`.

### A proxy in front

Straum does not end TLS on its HTTP port, and it will not. A proxy gives
sign-in, TLS and a limit on slow clients, which Straum does not give.
Straum cuts a connection that sends no request head. It also
cuts an ask body that does not come whole in 10 s. A proxy that buffers
each request body sends Straum only whole asks. A proxy that buffers
each answer reads it at once, so a client that does not read keeps its
answer in the proxy and not in Straum.

A proxy must not buffer the reply of a subscription, because that reply
does not end ([Subscriptions](asks.md#subscriptions)). Straum sends the
header `X-Accel-Buffering: no` with it, so nginx sends each event when
it comes. Turn off the response buffer of another proxy for
`/subscribe`.

A proxy can cut a reply that sends no bytes for its read timeout, as
nginx does with `proxy_read_timeout`. While Straum applies commits, a
subscription receives a `patch` after each run, also a `patch` with no
rows. While no commit comes, it receives an `as_of` event every 15 s.
So keep the read timeout of the proxy above 15 s. A subscription is
silent for longer only while Straum skips its runs
([Connections](#connections)).

This nginx server block signs in each client, ends TLS, cuts slow
clients and refuses a body of more than 1 MiB. nginx buffers requests
and answers by default, but not a subscription, because of its
`X-Accel-Buffering: no` header.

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

Straum serves at most 981 connections at once. Straum lives inside 1024
open files, the soft limit that a container gets by default, and does
not raise it. The health listener takes 16 of the 1024, and Straum
holds 27 for itself: its PostgreSQL connections, listeners and files.
Straum does not accept a connection past that limit. The connection
waits in the listen backlog until another connection closes. Straum
cuts a connection that sends no request head for 5 s, from when it
opens or from its last reply. An accept that fails for a reason of
Straum stops it ([States](#states)).

Straum writes each answer in memory. It keeps the answer until it sends
the last byte, so a client that does not read keeps its answer in
Straum. The answers that Straum builds or has not sent yet may hold a
quarter of `--max-memory`, or `--max-stream-memory` without
`--max-memory` ([straum run](cli.md#straum-run)). Straum takes these
bytes as it builds an answer. An answer gets 503 busy at the first row
for which too few of these bytes are free. An answer larger than all of
them, or of 4 GiB or more, gets 400 ([Errors](asks.md#errors)). Straum
stops the write at the first row past that size, so it does not build
the rest. The bytes come back when the client reads its answer, or when
its connection closes.

An ask with `HAVING` keeps a partial result for each group before it
checks the group. It takes the bytes of these results from the budget
as the groups grow, and keeps them until the answer is built. It
stops at the group for which too few bytes are free, and does not
build the rest. That is 503 busy. Results of more bytes than one
answer may hold are 400 ([Errors](asks.md#errors)).

An ask body of up to 1 MiB holds one byte of the same budget for each
byte that has come, while Straum reads it. A body holds nothing for the
length that its `Content-Length` declares and that has not come. An ask
gets 503 busy at the byte for which too few bytes are free, so slow
bodies cannot fill the memory and cannot lock out other asks. When
the body is whole, the ask also holds bytes for its parse, about 80
for each JSON value that the body can hold. Many small parameters
hold more than the length of the body. The ask gets 503 busy when
too few bytes are free, and gives these bytes back once it is parsed.

Straum serves a few subscriptions. Open them from a service that signs
in its own clients and sends the events to them. Do not open a
subscription for each user. Subscriptions with an equal ask share one
run of the ask at each gap while commits that touch the ask come. Each
other ask runs on its own. A run of an ask by the time with both ends
reads only the touched buckets ([What a run
reads](asks.md#what-a-run-reads)).
[Subscriptions](performance.md#subscriptions) gives the CPU time that a
bench measured.

Subscriptions may run at most half as many asks at once as Straum has
cores, at least one. They may also hold at most half of the bytes
above. The open subscriptions hold some of these bytes for the row key
and a 128-bit hash of each row of their answers, once for each ask. One
event may hold at most half of the bytes, so a first answer larger than
that gets 400 ([Subscriptions](asks.md#subscriptions)).

A new subscription past either limit gets 503 busy. A run of an open
subscription waits for the next gap while no turn is free. A run holds
the row key and hash of the old rows and of the new rows at the same
time. A run that has too few bytes for these and its event ends each
subscription to its ask with an `error` event with the busy text.

On a host with one core, the one turn of the subscriptions is also the
only ask turn. While a run holds it, `POST /ask` gets 503 busy. With
many subscriptions, this can occur often. Give Straum at least two
cores when it serves many subscriptions.

A client that opens more than about 197 idle connections each second
still holds the limit. Then a health check on that port gets no
answer, and Kubernetes restarts the pod. `--health-listen ADDRESS`
serves `/livez`, `/readyz` and `/status` on a second port, with 16
connections of its own and the same 5 s cut. That port gives 404 to
every other path.
A client that opens 3.2 connections each second holds all 16 of them
(16 connections, 5 s each). Keep clients away from this port. The
chart value `networkPolicy.enabled` admits no pod to it
([Kubernetes](#kubernetes)).
Its own address decides the `Host` names that it answers, as in
[Who can ask](#who-can-ask); `--allow-hosts` does not apply to it.

`--health-listen` is off by default, so `straum run` opens one port
unless told. The chart, the Compose file and the ECS task give it, and
point their health checks at that port. The main port serves `/livez`,
`/readyz` and `/status` too, so a check that reads them there keeps
its answer.

5 minutes after a connection opens, Straum takes no more requests on it.
The request in flight gets its whole reply, and then Straum closes the
connection. A client that keeps a connection open for many asks must
then open a new connection. If the connection is still open 1 minute
later, Straum cuts it. Thus a client that does not read its answer can
hold that answer in memory for 6 minutes at most.

A subscription receives its `end` event at that deadline, and when
Straum stops. Then open a new subscription. A client that does not read
its events can hold its connection at a stop, as a client that does not
read its answer can. Straum waits for it for at most 10 s, as for the
other requests in flight ([States](#states)).

Each open subscription holds
a connection. A browser opens at most six HTTP/1 connections to one
origin, and Straum serves only HTTP/1. So a page with six open
subscriptions makes its next request to Straum wait. A proxy that
speaks HTTP/2 to the browser removes this limit.

## States

![The states of a running Straum](diagrams/lifecycle.svg)

*Loading turns Ready once every table is in. Ready turns Lagging past
`--max-lag` and back when it catches up. Any failure, except a failed
round of the [reload mode](#reload-mode), ends the process
with exit 1, and the new process whatever runs Straum starts loads or
resumes from a new slot. In the reload mode, it loads with no slot.
SIGTERM, SIGINT or SIGHUP leads to Stopping.*

| State | `/readyz` | Asks |
| --- | --- | --- |
| Loading | 503 `not ready: loading public.trips, table 2 of 4, 41% of rows; commits held 3.0 MiB of 1024.0 MiB` | 503 |
| Ready | 200 `ready` | Answered |
| Lagging | 503 `not ready: 45.6 s behind PostgreSQL` | Answered, each with its `as_of` |
| Exited | No answer: the port is closed | Refused |
| Stopping | No answer: the port is closed | Those in flight finish, for at most 10 s or until a second signal; new ones refused |

Stopping ends with exit 0 ([straum run](cli.md#straum-run)).

A start that [resumes from the save
file](save-file.md#a-start-from-the-save-file) is in Loading too. It
stays there until it has applied the commits up to where the server
stood when the resume began. `/readyz` then says `not ready: loading`.

While loading, `/readyz` names the table being read, its place among
the tables, how much of PostgreSQL's estimate of its rows is read, and
the commits the stream holds against `--max-stream-memory`. The percent
is left out for a table never analysed, which has no estimate. Before
the first table it says only `not ready: loading`.

On a stream, Straum reads the server's write-ahead log (WAL) position
every second.
Lag is the time since Straum last caught up with a position the server
had reached, so it can overstate the true delay by up to one second but
never understate it. For the lag of the reload mode, see [Reload
mode](#reload-mode).

A lost connection, a missing setup, a change Straum can't apply, a
table altered under it, too much WAL retained for its slot, or more
commits held while the tables load than `--max-stream-memory` allows ends
the process with exit 1, and the last lines of its log say why. So does
an accept that fails for a reason of Straum, such as no free file
descriptor. An accept that fails for one client's connection does not
stop Straum. The connections close with it, and PostgreSQL drops the
temporary slot.
Apart from a [save file](save-file.md), Straum keeps no state across a
failure. It retries inside the process only a failed round of the
[reload mode](#reload-mode). Whatever runs it starts it again, with a
wait of its own.

```text
straum: PostgreSQL held 5120.0 MiB of WAL for Straum's slot, past the --max-retained-wal limit of 4096.0 MiB; the watchdog ended the slot's session
```

With `--max-memory` set, resident memory past it stops Straum the same
way, loads included, so the log says why instead of the kernel killing
the process without a word. A spec too big for the limit fails each
start. `straum status` shows resident memory against the limit, so
a rise shows before the limit stops Straum. With `--max-memory` set,
a figure that Straum can no longer read while it runs stops it too.
Without `--max-memory`, Straum stops only the memory watch and runs
on. `/status` then shows the last figure.

```text
straum: Straum holds 1843.2 MiB of resident memory, past the --max-memory limit of 1800.0 MiB
```

`straum status` says which state it is in and why
([Command line](cli.md#straum-status)).

Straum serves no metrics. To watch it, read the JSON of `GET /status`,
which gives the lag, WAL retained and memory with their limits
([endpoints](asks.md#endpoints)).

### Large transactions

A transaction that changes more rows of the spec's tables than
`--max-transaction-rows`, or whose rows hold more bytes than
`--max-stream-memory` ([straum run](cli.md#straum-run)), stops Straum.
The next start loads those rows through the bulk `COPY`. A transaction
of wide text rows can pass the bytes limit far under the rows limit.
The commits queued and the transaction the stream reads can each hold
`--max-stream-memory`, so Straum can hold up to twice that ahead of the
writer.
Every replica reads the same transaction, so every one stops and loads
again at once. Batch a backfill or bulk update into transactions under
the limit, or raise the limit and pay what
[Transactions](performance.md#transactions) measures.

### Reload mode

With `--reload-every` ([Reload mode](postgresql.md#reload-mode)),
Straum reads no WAL between rounds. The lag is the time since the
start of the round that made the served store. Just after a swap, the
lag is about the time of a round. Just before the next swap, it is
about the interval plus the time of a round. The log gives the time
of each table of a round ([straum run](cli.md#straum-run)).

Set `--max-lag` above the interval plus the time of a round, or
`/readyz` turns off before each swap. Straum refuses only a
`--max-lag` at or below the interval. Choose the interval by the age
of an answer that your clients accept. An answer can be as old as the
interval plus the time of a round. Each round reads every table
again, so a shorter interval puts more load on the server ([What
Straum costs the server](postgresql.md#what-straum-costs-the-server)).
A round that takes longer than the interval starts the next round at
once.

Asks answer the served store during a round. A failed round logs the
error and keeps the served store, and the next round runs at the next
interval. A failed first load ends the process, as on a stream.

Two stores are in memory during a round
([Memory](performance.md#memory)). Until one round succeeds, Straum
skips a round when twice the last reading of resident memory is more
than `--max-memory`. Then it tries again one interval later. After the
first round that succeeds, a round that goes past `--max-memory` stops
Straum, as at any time.

If the store needs more than half of `--max-memory`, Straum skips
each round. It logs the `skipped a reload` line at each interval and
serves the store of the first load. `/readyz` turns off past
`--max-lag`, and `/livez` stays on. To correct this, raise
`--max-memory` and the memory limit of the container.

With `--save-dir`, a restart inside the interval serves the saved
store and is ready at once
([A start in the reload mode](save-file.md#a-start-in-the-reload-mode)).
Else each start loads in full.
The chart takes the reload mode through the value `reloadEvery`
(its
[README](https://github.com/janbjorge/straum/blob/main/deploy/helm/straum/README.md)).

## Kubernetes

The chart is
[`deploy/helm/straum`](https://github.com/janbjorge/straum/tree/main/deploy/helm/straum),
and needs Kubernetes 1.30 or newer. Each release publishes it at
`oci://ghcr.io/janbjorge/charts/straum`, at that release's version,
pulling that release's image. The chart in the repository names no
release: its `appVersion` is 0.0.0, so an install from a checkout needs
`image.tag`. Its
[README](https://github.com/janbjorge/straum/blob/main/deploy/helm/straum/README.md)
says what it requires, and
[`values.yaml`](https://github.com/janbjorge/straum/blob/main/deploy/helm/straum/values.yaml)
documents every value. To try the chart on a local cluster with the
taxi trips, use the files in
[`docs/k8s/`](https://github.com/janbjorge/straum/tree/main/docs/k8s).

It runs one pod. The spec is a ConfigMap; the data source name (DSN)
comes from a Secret the chart never holds. Readiness is `/readyz` and
liveness `/livez`, so a load or a lag takes the pod out of the Service
and never restarts it. The probes read port 8081 (`healthPort`), which
`--health-listen` serves ([Connections](#connections)). The Service
does not expose that port. Each replica holds its own slot and loads every
table. In the reload mode, a replica holds no slot, and each replica
reads every table on each interval.

A new spec rolls the pod. Unless `save.persistent` is set, the new
pod loads every table before the old one stops, so asks keep answering, and PostgreSQL holds two slots until
the old pod is gone. In the reload mode, no pod holds a slot, and both
pods read every table on each interval. Kubernetes gives that load an
hour before it calls
the rollout failed. A stopping pod leaves the Service, pauses 5
seconds, then takes SIGTERM and finishes the asks in flight. With a save
file, it then saves once. All of this fits in its 30 second grace
period.

The chart passes `--listen 0.0.0.0:8080`, or `[::]:8080` on an
IPv6-only cluster, so any pod that reaches the Service can ask
([Who can ask](#who-can-ask)); for a release named `straum`, that is
`http://straum:8080/ask`. The pod pins no user, so the image's user,
65532, applies. OpenShift's `restricted-v2` assigns one from the
project's range, and refuses one pinned outside it. The pod mounts no
ServiceAccount token, since Straum never calls the Kubernetes API.

Size `resources` by the cells the spec keeps
([Memory](performance.md#memory)), request equal to limit. A spec that
[keeps its narrow widths for a
time](spec.md#keeping-a-width-for-a-time) holds cells for a recent
window, not the whole range. With
`--wal physical`, the page memory comes on top: keep `maxPageMemory`
well under the memory limit, or the pod is killed before Straum's own
limit stops it.

`maxMemory` (`--max-memory`, unset by default) bounds the whole
process, cells and page memory alike. Set it a little under the memory
limit, so Straum stops with a line naming it before the kernel kills
the pod, or, on a shared host, something else. With `--wal physical`
keep it above `maxPageMemory` plus the cells, or it stops Straum
before the page memory limit can. The ask bodies that Straum reads, the
answers that it has not sent yet and the subscriptions may hold a
quarter of `maxMemory` ([Connections](#connections)).
Without `maxMemory`, they may hold `maxStreamMemory`, on top of the
cells.

A certificate authority (CA) that is not in the image's CA bundle, such
as Amazon RDS's or Cloud SQL's ([TLS](postgresql.md#tls)), is a
Secret named by `rootCert.existingSecret`, mounted at
`/etc/straum-tls/ca.pem`. The DSN names that path:

```text
postgres://straum:PASSWORD@HOST:5432/DATABASE?sslmode=verify-full&sslrootcert=/etc/straum-tls/ca.pem
```

For a CA in the image's bundle, the DSN gives `sslrootcert=system`.

With `--wal physical` or `--reload-every`, `--save-dir` lets a restart
start from a save file instead of a full load
([straum run](cli.md#straum-run)). With `wal: physical` or
`reloadEvery`, the chart passes `--save-dir /var/lib/straum` on an
`emptyDir`. An `emptyDir` survives a restart of the container, but it
goes with the pod, so a deploy still loads in full. With
`save.enabled: false`, the chart saves nothing. With `wal: physical`,
the chart passes `save.every`, `300` seconds by default, as
`--save-every`.

Set `save.persistent` to put the save file on a PersistentVolumeClaim,
so that a deploy resumes too. The claim is ReadWriteOnce and attaches
to one node only. Thus the chart uses the `Recreate` strategy: the
old pod stops before the new one starts, and asks get no answer until
the new pod is ready. With `save.persistent`, `replicaCount` is 1 at
most.

PostgreSQL stays the source of truth. Each start checks the file
against the server and loads in full when a check fails, so a lost
claim costs only a full load. With `save.persistent`, a new spec gives a
gap in answers: the spec hash changes, so the new pod loads in full
after the old pod stops.

To examine a save file in the pod, run
`kubectl exec POD -- /straum inspect PATH`. The command only reads the
file, so the pod can keep it open
([straum inspect](cli.md#straum-inspect)).

## Docker Compose

[`deploy/compose/compose.yaml`](https://github.com/janbjorge/straum/blob/main/deploy/compose/compose.yaml)
runs a release's image, named by `STRAUM_VERSION`. The spec is
`spec.sql` beside the file. The DSN is the file `dsn`, passed as a
secret so it never sits in the environment. User 65532, the image's
user, must be able to read both. The file gives `--max-stream-memory
256Mi`, so the memory on top of the cells stays under its 1 GiB
`mem_limit` ([straum run](cli.md#straum-run)). Straum listens on
`0.0.0.0:8080` inside the container, and Compose publishes it on the host's
`127.0.0.1:8080` only, so `--allow-hosts` names `localhost:8080` and
`127.0.0.1:8080` ([Who can ask](#who-can-ask)). Compose restarts
it unless it was stopped. The health check is `straum status --url
http://127.0.0.1:8081`, which reads the `--health-listen` port inside
the container ([Connections](#connections)). A full port 8080 cannot
fail it. A failed check does not restart Straum, since a load or a lag
must not.

## Amazon ECS

[`deploy/ecs/`](https://github.com/janbjorge/straum/tree/main/deploy/ecs)
is a Fargate task. A task mounts no file, so the spec and the CA roots
are built into an image on top of the release's. The build needs
`spec.sql` and the Amazon RDS
[`global-bundle.pem`](https://truststore.pki.rds.amazonaws.com/global/global-bundle.pem)
beside the Dockerfile. The DSN names the roots with
`sslmode=verify-full&sslrootcert=/etc/straum-tls/ca.pem`. For a server
that the image's CA bundle checks, remove the last `COPY` line of the
Dockerfile, and give `sslrootcert=system`. The DSN arrives as
`STRAUM_DSN`. The task gives `--max-stream-memory 256Mi`,
so the memory on top of the cells stays well under its 2 GiB. Run one
task, and let the new one become ready before the old one stops:
PostgreSQL then holds two slots only while both are up.

ECS has one health check, `straum status --url
http://127.0.0.1:8081`, and replaces a task that fails it. The check
reads the `--health-listen` port inside the container, so a full port
8080 cannot fail it ([Connections](#connections)). A load has about
15 minutes, and a lag about 10, before that happens, so a spec whose
tables take longer to load cannot run there.
The task's security group decides who can ask ([Who can
ask](#who-can-ask)).

Next: [Performance](performance.md), what to expect from a deployment.
