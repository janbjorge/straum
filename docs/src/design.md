# Design

A commit lands in PostgreSQL. How does it reach an answer in Straum? This
page follows the code on that path. [How Straum works](how-it-works.md)
says what happens. The [glossary](glossary.md) names each term as the code
does. [Reading the code](reading-the-code.md) gives the order to read the
crates in.

Four parties meet. PostgreSQL is the source of truth and stays passive:
it serves the snapshot loads and publishes the stream. `straum run` acts
toward PostgreSQL and reacts toward its clients. One writer thread loads
the tables and applies each commit. Tokio threads answer asks.

Clients `POST /ask` or `POST /subscribe` and see only the names of a view,
never a table or a row. A table owner runs the setup SQL of `straum plan`
once. An operator, or the chart, runs the binary and reads `/readyz`,
`/status`, `/views` and the log.

## Architecture

The code is eight crates. Each dependency points inward (ADR-0002), and
`scripts/check-layers.py` fails the build when one points out.

![The eight crates and their dependencies, inward only](diagrams/crates.svg)

*The binary depends on every crate but `straum-libpq`. The adapters
`straum-pg` and `straum-http` depend on the use cases in `straum-app`;
the adapter `straum-notation` needs only the domain. `straum-pg`
reaches PostgreSQL through `straum-libpq`, which needs no crate of
Straum's. `straum-disk` writes and reads the save file, and also needs
no crate of Straum's.*

| Crate | Role |
| --- | --- |
| `straum-domain` | What a view is and how its cells add up. Plain types, no dependency, no I/O. Errors are data. |
| `straum-app` | The use cases: `App` answers asks, `Writer` keeps the store in step. It declares the ports `Source` (PostgreSQL) and `Saved` (the save file). It does no I/O except to read the clock. |
| `straum-notation` | Reads and words Straum SQL: `describe_ask_error` words the errors of the domain. `scripts/check-domain-syntax.py` keeps its words out of the domain. |
| `straum-pg` | Implements `Source` on libpq through `straum-libpq`. |
| `straum-libpq` | The driver. It holds every `unsafe` block of the client and no rule of Straum's. |
| `straum-http` | Serves the endpoints. It is the only crate that runs tokio. The binary hands it `AskSyntax`: a reader and the words for `AskError`. |
| `straum-disk` | Writes the save file in checked sections and makes each save durable (ADR-0026). The binary implements `Saved` on it. |

At run time data flows against the arrows. PostgreSQL feeds `straum-pg`,
which hands commits to the writer, which applies them to the store. Apps
post asks to `straum-http`, which reads the store through the app.

## Start and run

`run` reads the spec and the data source name (DSN), binds the listener
and sets a panic hook that aborts the process. After a panic the store
can be half written. The hook spares a panic on an HTTP thread, which
only reads (ADR-0002). `run` then starts the memory watch and builds a
`Writer` over a `Postgres` source. It spawns the writer thread and serves
HTTP until SIGTERM, SIGINT or SIGHUP. The watch reads the resident memory
every second and exits 1 past `--max-memory`
([Deploying Straum](deploy.md)).

`Writer::start` fills a store that is exactly current at one point in the
log, and hands over to the stream at that point. The first connection of
a start picks the server from the DSN, and each later connection of that
that start goes to the same server. So a list of hosts cannot split a start
between two servers (ADR-0007).

`Source::open` creates a temporary logical slot with `pgoutput` and an
exported snapshot. The slot starts at the log sequence number (LSN) L.
The snapshot sees every commit up to L, and the slot sends every commit
after it.

A plain connection takes the snapshot up in a read-only
repeatable-read transaction. In it Straum reads the catalog and [checks
it](postgresql.md#what-straum-checks-at-start) against the spec. Then it
holds each spec table in `ACCESS SHARE` mode, so no rewrite can follow.
Only then does the slot's connection send `START_REPLICATION` from L. The
stream thread starts there and reads beside the loads.

`Source::load` reads each dim, then each fact table once for all the views
that read it. It runs one binary `COPY` of the columns the views name and
hands each view its columns in batches (`Store::add_rows`). While a table
loads, `/readyz` shows its place and its share of estimated rows.

The load fills a new store outside any lock, so asks answer 503 meanwhile.
At the end the writer takes the write lock, swaps the loaded store in and
sets `Following` at L. Straum is ready.

The stream thread has run since
`open`. It queues commits for the writer, answers keepalives and confirms
what it read, so the server can recycle write-ahead log (WAL). Its queue
has a bound in commits, changes and bytes (`--max-stream-memory`). While
the queue is full, the thread still confirms every second, so the server
does not end the stream.

Any error on the way is a `Failure`, and Straum
exits. Whatever runs Straum starts it again, and the new process loads
afresh or serves the save file ([States](deploy.md#states)). Only a
[reload round](#a-reload-round) retries inside the process.

`straum plan --copy` writes psql scripts and reads no database
(ADR-0015). So `copy_scripts.rs` sits beside `plan.rs`, outside the
`Source` port.

## The store

The load puts rows into the store: one per process, mutable, owned by
`App`.

![What the store holds](diagrams/store.svg)

*One rollup per fact, a bound rollup for a fact whose joins all read
fact columns, one projection per dim.*

A `Rollup` is every cell of one fact. It keeps one `Level` per width and
one `Codes` per key column. A level maps each bucket start to that
bucket's `Cells`, every bucket in memory (ADR-0010). A row with no time
goes under `None`. A level that keeps its buckets for a limited time holds
only the buckets from its horizon on, and `Store::advance` drops the older
ones.

`Cells` are columnar: key codes, row counts and one `State` per input sit
side by side, so an ask reads a column in one pass. Counts and sums widen
only as their values need (ADR-0003). An `Index` finds a cell by its key
codes. A cell goes away with its last row, and a bucket gives back the room
of the cells that went. Measures that read one column share a `State`. A
count distinct moves to a hash map per cell at its first value that is
not a number (ADR-0003).

A `Projection` maps a dim's key values to the codes of the dim columns of
every row under them. `Null` is code 0 in every dim column.

`Bound` cells are the one place a cell keeps a dim value instead of the
join column ([Dims](how-it-works.md#dims)). Some facts have joins that all
read fact columns. If one join reads a column that no key reads, the fact
gets a second rollup. This rollup is keyed by the keys and the dim values.
Its cells are fewer, and an ask
reads no projection (ADR-0006). The cost falls on writes: a fact row goes
into both rollups, and a dim change moves the bound cells that name its
key (`Store::retarget`).

Each `&mut` method of the store marks what it changed of each view
(`Touched`). After each commit the writer keeps the marks in a ring of the
last 1024 commits, beside the applied LSN. A feed reads the ring to skip a
run that no commit touched, or to read only the touched buckets (ADR-0024).

![How a row finds its cell](diagrams/cells.svg)

*The key values become codes, the time picks a bucket per level, and
the bucket's index finds the cell, which adds the row.*

`Rollup::add` puts one row in its cells, as [Cells](how-it-works.md#cells)
shows. Each key value becomes its column's code (`Codes::code`), so a cell
key is a few integers. At every level, `Level::bucket` floors the time to
the width of the level. The `Index` of that bucket then finds the cell or
appends one (`Cells::entry`). A column that holds more than 4,096
codes, most of them dead, numbers its codes again (`Store::reclaim_codes`).

`Store::encode` gives the store as bytes for a save, and `Store::decode`
makes it again from the bytes and the spec. The bytes hold no bound cells
and no `Touched` marks, so Straum treats a decoded store as touched whole.
[The encoding of the store](save-file.md#the-encoding-of-the-store) gives
the layout.

## Applying a commit

Once ready, the writer loops on `Writer::apply_next`. Each second it reads
the server's WAL position on the plain connection and feeds the `Lag`. It
fails past `--max-retained-wal`. It also checks that each spec table is
still the one it follows (`catalog::still_followed`). A setup problem
stops Straum at once. On any other failure the reading tries once more on
a new connection (ADR-0009).

Then `Source::next_commit` gives a commit. The writer takes the write lock
and applies it whole (`State::apply`) and skips tables that the spec does
not name. First the store advances to the time of the commit, which moves each
horizon on. `Following` then moves to the LSN and time of the commit. Under
the same lock the writer applies each commit already queued. So a long ask
delays a batch, and not each commit.

A stuck writer must not keep a slot that holds WAL back. So the watchdog
(`watchdog.rs`) runs two threads from the start of the slot until its end. Its
reader reads what the slot holds every second, on a connection of its own.
Past `--max-retained-wal` it shuts the sockets of the stream and the load,
and has PostgreSQL end the slot's session. Its clock shuts the same sockets
after 10 seconds without a reading.

## A reload round

A writer in the reload mode (`straum run --reload-every`) follows no stream
(ADR-0028). Each round loads every table into a new store beside the
served store, as `Writer::start` does, then swaps it in (`Writer::round`).
Asks answer the served store until the swap.

`Source::open` makes no slot. On one plain connection it reads
`pg_current_wal_insert_lsn()`. Then it begins a read-only repeatable-read
transaction, reads and checks the catalog, and locks each spec table
against a rewrite. The position of a swap is the larger of that LSN and
the last position plus 1. It is a label of the store: a commit below it
can be absent until the next round. So a client must not use it to read
its own write.

The next round falls due one interval after the last round started, or
after it ended when a round ran longer. Between rounds the lag grows. A
failed round keeps the served store, and the next round tries again
(ADR-0009). A failed first load still ends Straum. Until one round
succeeds, Straum skips a round when twice the last resident memory is more
than `--max-memory` (ADR-0010).

## Answering an ask

An ask enters through `routes.rs` in `straum-http`. It reads at most 1 MiB
of body, then takes a turn, one per core, or is 503 busy when none is
free. It holds the turn until it writes its answer. So asks cannot queue
on the read lock without end and keep the writer from it. `GET /views`,
`GET /llms.txt` and `GET /` take one of 2 other turns. Subscriptions hold
at most half of the turns ([A subscription](#a-subscription)).

On a blocking thread the handler parses the query with its parameters.
`App::ask_window_within` takes the read lock and checks the ask against
the spec. An invalid ask is 400, also while loading. With no applied LSN
yet, the answer is 503 not ready.

`Store::ask_window` does the rest. It refuses a filter value of another
type than its column. It reads the cells of the buckets in the range
(`Rollup::cover`). A dim column comes from the bound cells when the fact
keeps them, and else from the projection through the join column
(`Joined`). The cells are then added up, filtered and sorted as
[Answering an ask](how-it-works.md#answering-an-ask) says.

Straum builds an answer whole in memory, so two limits keep it inside the
process. An answer of more than `--max-answer-rows` rows, 100,000 by
default, is 400. An ask with `HAVING` must merge every group first, and
`hold` charges the bytes of those groups to the reservation of the ask.

The reservation is a semaphore of one permit for each byte. It holds a
quarter of `--max-memory`, or `--max-stream-memory` without it. The
functions of `answer.rs` take permits as the body grows. The answer is
503 busy at the first row for which too few permits are free. It is 400
when it needs more than all of the permits.

The permits go in the body's `Bytes`. So a client that does not read holds
the bytes of its answer until hyper sends the last byte or drops the
connection. The body of an ask takes its permits from the same semaphore
(ADR-0010).

The answer carries `as_of` from the `Lag`, the applied LSN in the
`Straum-LSN` header, `Cache-Control: no-store` and
`X-Content-Type-Options: nosniff`. It is JSON, or plain text for an ask
sent with `Accept: text/plain`.

The other endpoints reuse these paths. `GET /views` and `GET /llms.txt`
read what the store holds (`App::held`). `GET /views/NAME` answers an ask
of its own for at most 1000 rows of the window the view holds.
`GET /views/NAME/spec` replies with the `CREATE VIEW` statement that
`straum run` cut from the spec's text at start.

On the other side, `main.rs` reads the command line and wires the crates
together. `straum views`, `ask`, `status` and `shell` talk to a running
Straum through `client.rs`. `shell.rs` is the prompt and the only code that
touches the terminal. It knows no Straum SQL. `complete.rs` completes
names from the views as JSON.

## A subscription

`POST /subscribe` (`routes/subscribe.rs`) reads its body as `POST /ask`
does, runs the ask, and only then sends the 200 (ADR-0022). The body of
the 200 is `Events` (`events.rs`), which a task fills through a channel of
one chunk.

One feed (`Feed`) serves all subscriptions with an equal ask. `Shares` holds
the feeds. A client that joins takes a turn of the subscriptions only when
no feed runs its ask. The feed keeps a state for each client: the row key
and a 128-bit hash of the JSON of each row the client has. Clients at one
LSN share one state, so the bytes of equal asks count once.

Each gap of 250 ms the task reads `App::applied`, which takes no store lock.
When a client lacks the rows at that LSN, the task takes a turn of the
subscriptions and an ask turn with `try_acquire`. It gives up for this
gap if either turn is busy. On a blocking thread it calls
`App::ask_since_within` with the LSN of the oldest state.

That call answers the whole ask, or the
touched buckets only (`Since::Part`), or nothing when no commit touched the
ask (`Since::Same`; ADR-0024). The task compares the rows with each state
and sends each client a `patch`. The rows are unique and sorted by row key,
so one pass over two lists finds each change.

A client that did not read the last event keeps its state, and its next
patch starts from there. A client may have no room for 30 s in a row
(`STALL_LIMIT`) and read no part of an event in that time. Then it gets an
`error` event and leaves. The body gives hyper each event in parts of
64 KiB, so a
slow reader of a long event stays. Every 15 s with no new commit the task
sends an `as_of` event. An error of a later run ends each client with an
`error` event.

Subscriptions may hold half of the turns, rounded down and at least one,
and half of the bytes that answers may hold. Each state holds its bytes in
that half (`Budget`). A first answer that passes the half is 400, since no
retry fits it. A later run that lacks the bytes ends the feed with an
`error` event with the busy text. If the task skipped the run, no client
would receive an event.

The feed ends when its last client leaves, under the lock of the list of
feeds (`Listed`), so no client joins a feed that ended. At a stop, and at
the first gap after the deadline of a connection, the task sends `end`. If
the channel closes with no `end` or `error`, the body fails and hyper
closes the connection. So a panic in the task never looks like a normal
end (ADR-0002).

## The save file

With `--save-dir`, the binary gives the `Writer` a `Saved` port. In the
reload mode the writer saves the store and serves it at a start
(ADR-0027). `saved.rs` implements `Saved` on `straum-disk`. In a start and
in each round, `Source::origin` and `serve` in `straum-app` choose a serve or
a full load. [The save file](save-file.md) gives the layout and each step.

## Model

A few types pass between these steps.

![What a spec declares](diagrams/spec.svg)

*A spec is dims and facts. A fact is one view: its table, one time,
by keys, refs in join order, measures and the view's WHERE. A ref
joins through one `Via` per dim key column and reads dim columns.*

A spec never changes once `Spec::new` checks it. It holds dims and
facts in one namespace. There is one `Dim` per table however many views
join it. A `Fact` keeps its refs in join order, so a ref joined through
another dim comes after it.

Within a view the time, keys, dim columns and
measures share one namespace (`SpecError::Duplicate`), so an ask reaches
each by name alone. The narrowest width divides a day, and each wider one
is a whole multiple of the one before (`SpecError::BadWidth`,
`SpecError::BadBucket`). A few shapes derive from a fact:

| Derived | What | Where |
| --- | --- | --- |
| Rollup key | by parts, each join column once, bucket | `Fact::rollup_key` |
| Row layout | time, by columns, join columns, inputs, each once | `Fact::columns` |
| Dim row layout | dim key columns, then dim columns | `Dim::columns` |
| Direct | every `Via` is a join column, no chain | `Fact::is_direct` |

An `Ask` names one fact and, by name, its measures, keys, conditions and
`HAVING`. `Spec::check_ask` resolves the names and refuses what the view
cannot answer exactly. The store adds the type checks once a load sets
the types (`AskError::WrongType`, `AskError::OffsetOnWallClock`). An
`Answer` is one column per key and measure and one row per group.

![The running system](diagrams/runtime.svg)

*A writer owns the source port and an app. The app holds the limits,
a state behind a read-write lock, the store, and a progress behind a
mutex. The progress holds a following while every table is loaded.*

`App` is cheap to clone, and clones share everything. The store and the
applied LSN sit in an `Arc<RwLock<State>>`, and `Following` sits in an
`Arc<Mutex<Progress>>`. Asks take the read lock. The writer takes the write
lock only to apply a commit it has already read or to swap a loaded store
in. The status and the WAL readings take only the lock of the progress,
so they never wait on an ask. When a thread takes both locks, it takes the
lock of the store first.

`Following` exists only while every table is loaded, and its absence means
"not ready". A writer whose step failed is done. If it takes another step,
it panics, and Straum exits instead (ADR-0009). The `Lag` keeps the WAL
readings that Straum did not apply yet, at most an hour of them. `as_of`
and readiness derive from it.

## Invariants

The code holds these true, and a bug planted against any of them fails a
property test.

| Invariant | Held by |
| --- | --- |
| A commit applies whole. | The decoder holds a transaction until its Commit message, and the store takes it under one write lock (`State::apply`). |
| No commit is missed or applied twice. | The snapshot is at the consistent point L of the slot, and the stream starts at L (`Source::open`). |
| Only the writer writes. | Asks reach the store through `App::read`, the writer alone through `App::write`. |
| A row removed was added. | `RowError::Missing` ends the step, and Straum exits (`Rollup::remove`). |
| A row turned away changes nothing. | Each row is checked before a cell changes (`Rollup::check`, `Store::update_row`). |
| Types come from the catalog only. | The load sets them (`Store::set_types`), and a Relation message that changes them is `Unfit`. |
| Null joins nothing. | A dim row with a null key is never held (`Projection::add`). |
| A row with no time is kept, never answered. | `Level::bucket` puts it under `None`, which no ask reads. |
| An ask never reads part of a bucket. | Widths nest (`SpecError::BadWidth`), and every bound is on an edge of a kept width (`AskError::RangeUnaligned`). |
| Levels agree. | Every row goes into one cell per width (`Rollup::add`), and `Rollup::cover` reads each instant from one level. |
| A dropped bucket is never read. | A horizon never moves back, and an ask before it is refused (`AskError::PastRetention`). |
| Bound cells are the keyed cells, bound as the dims are now. | `Bound::new`, `Store::retarget`, `Store::rebuild_dim`. |
| Lag never understates. | Readings merge only toward older (`Lag::read`), checked by `matches_every_reading_kept`. |
| A process loads once. | A step after a failed one panics (`Writer::step`), so two loaded stores never take memory at once. |
| A skipped or partial run misses no change. | `Touched` marks and the ring of 1024 commits (ADR-0024). Property tests such as `follows_the_database` hold it. |
| The events of a subscription give its answer. | The `rows` event and each `patch` give the rows of a new ask at that LSN (ADR-0022). |
| One name, one thing, per view. | `Spec::new`, `Spec::check_ask`. |

## State machines

The running states are drawn under [States](deploy.md#states), and they
have no enum of their own. The writer's `Phase` (Loading, Following,
Failed) says only what its next step does. The one machine with a state of
its own is the source connection:

![The source's state machine](diagrams/machines.svg)

*`Postgres` in `straum-pg` moves Closed to Loading on `open`, and
Loading to Streaming on the first `next_commit`. A failed `load` or
`next_commit` goes back to Closed, and so does the next `open`, which
closes the stream first.*

A `load` outside Loading, and a `next_commit` or `wal` while Closed, are
`Error::Stopped`.

## Records

The [ADRs](https://github.com/janbjorge/straum/tree/main/docs/adr) hold
the reasons, one per subject (ADR-0001). The PostgreSQL mechanics behind
the load, the apply and the slot are in
[research/POSTGRESQL.md](https://github.com/janbjorge/straum/blob/main/research/POSTGRESQL.md).
What joins replaced is in
[research/JOINS.md](https://github.com/janbjorge/straum/blob/main/research/JOINS.md).
The open names are in the glossary's [Clashes](glossary.md#clashes) table.
