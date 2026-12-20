# ADR-0022: A subscription pushes the changes of an answer

Status: Accepted 2026-11-30; revised 2026-12-20

## Context

An ask gives one answer. A client that wants a new answer must ask again. It
cannot know when the answer changes.

Only the writer changes the store, in `State::apply`. This includes dim
changes and the move of a horizon. So the rows of an answer change only when
the writer applies a commit.

A view can have 100,000 rows. A client must not receive all of them at each
change.

The clients of Straum are a few services. Each service signs in its own
clients and sends the events to them. So Straum serves a few subscriptions,
not one for each user.

Straum holds cells and has no log of changes (ADR-0003). Other systems push
changes in three ways, as their documentation of 2026-11-30 describes.
Materialize `SUBSCRIBE` sends rows with a diff over the PostgreSQL protocol
(https://materialize.com/docs/sql/subscribe/). ElectricSQL sends a log with an
offset over HTTP (https://electric.ax/docs/api/http). Hasura runs the query
again and sends the result when it changes
(https://hasura.io/docs/2.0/subscriptions/postgres/livequery/execution/).

## Decision

A subscription is an ask that stays open. A client sends the body of
`POST /ask` to `POST /subscribe`. The reply has the type `text/event-stream`
(Server-Sent Events, SSE) and does not end. `EventSource` cannot send a POST,
so a client uses `fetch`. There is no GET route.

The route runs the first ask before it sends the 200. An error at that point
has the status that `POST /ask` gives. Later errors are `error` events. The
route refuses a range that jiff cannot write before it takes a turn of the
subscriptions, as `POST /ask` does. The spec check is part of the ask, so it
cannot come before that turn. While all of these turns are in use, an ask
that the spec refuses receives 503 `busy`, and not 400.

A feed in `straum-http` serves all subscriptions with an equal ask. Its task
keeps the subscription state of each client. It repeats these steps:

1. Wait for the gap or the stop.
2. Read the applied LSN. Go to step 1 if each client has its rows.
3. Take an ask turn with `try_acquire`. Go to step 1 if none is free.
4. Run the ask once, as `POST /ask` does. Compare its rows with the
   subscription state of each client. Skip the run when no commit after the
   oldest state touched what the ask reads. Then no row changed. Read only
   the touched buckets of an ask by the time with both ends (ADR-0024).
5. Send a `patch` event to each client. Then change the state of that client.

The row key is the `GROUP BY` columns of the ask. The rows of an answer are
unique and sorted by row key. So one pass over two sorted lists finds each
change.

The subscription state is the row key and a 128-bit hash of the JSON of each
row. It does not hold the rows. The hash is two lanes of 64 bits from std
`RandomState`, each with its own random keys. All states of one process use
the same keys, so nobody can find a collision without them. A collision stays
possible, at odds of about 2.9e-39 for each changed row. It hides one change
until the row changes again, and the client cannot find it.

The comparison has these assumptions and limits:

- The client keeps the rows in a map by row key, and sorts them as an
  answer is sorted. The order of the rows in a patch is not fixed.
- A run of only the touched buckets compares no hash. Its patch upserts
  each row of these buckets, also a row that did not change (ADR-0024).
- The rows of an answer are unique by row key.
- A hash is valid only in its process. Straum does not send it or write it
  to disk.
- The hash is of the JSON. A change of a value that keeps its JSON sends
  no row. A new form of the JSON comes only with a new process, and thus
  with a `rows` event.

This record does not decide an exact comparison of the rows, a digest of the
rows on the `as_of` event, or a hash of the typed values.

Two asks are equal when the syntax reads the same `Ask` from their query and
parameters. The events do not depend on `Accept`. Only the writer changes the
store, so equal asks at one applied LSN give equal rows. Thus clients at one
LSN share one state. The feed writes one patch for each state, and sends
clones of the same bytes. The feed ends when its last client leaves.

A new subscription runs its own first ask, with the ask turn of its body. It
takes no turn of the subscriptions when a feed runs its ask. Only an ask gives
the status of `POST /ask` before the 200. The feed keeps no rows, so it cannot
write a `rows` event without a run.

Each state holds a reservation of the answer byte budget while a client has
it. So the bytes of equal asks count once. Subscriptions share at most half of
the ask turns and half of that budget. A request past a limit receives 503
`busy`. One event holds at most that half of the budget. A first answer
receives 400 when its event and its state pass that half. It also receives 400
when two of its states pass it, because a run holds the old and the new state.
No retry fits such an answer, so it does not receive 503. A later patch past
the half ends only the clients of that patch, with an `error` event. Each
client has its own patch, so the other clients receive their patches.

A bench on 2026-12-01 kept the gap of 250 ms: with 100 subscriptions and 10
commits a second, the median time from a commit to its event was 173.3 ms.
The halves stay, because a few subscriptions do not reach them.

A run holds the state of the rows that the client has and the state of the
new rows at the same time. A run that cannot hold these bytes and its event
ends each subscription of the feed with an `error` event with the `busy`
text. The client then opens a new subscription. If the task skipped that
run, each later run could find the bytes full again. Then the client would
receive no event, and each run would still use an ask turn.

The events are `rows`, `patch`, `as_of`, `error` and `end`. The `id` of
each is the applied LSN of the rows that the client has after it. An event
shows the store at one LSN, so it never shows half of a transaction.

A `rows` event can come at any time and replaces all rows. A client skips each
event name and field that it does not know. With these rules, Straum can add
events later.

A slow client receives fewer events. The task sends through a channel of one
event. If the client did not read the last event, it receives no event from
the run, and it keeps its state. Its next patch starts from that state. After
a reconnect, the client receives a `rows` event. Straum does not use
`Last-Event-ID`, because it has no log.

A client that does not read holds the feed at its old state: each run reads
from the oldest state of a client. So Straum ends a client that has had no
room in its channel for 30 s in a row, and read no part of an event in that
time. The task sends it an `error` event and drops it. Room again resets the
time, and so does each part that the client reads. The body gives hyper an
event in parts of 64 KiB. So a client that reads a long event slowly is not
ended. The next run then reads from the oldest state of a client that reads.
Until 2026-12-20 no limit ended such a client before its connection deadline.

The deadline of the connection and a stop both end a subscription. The service
function gives the feed the stop signal and the deadline of each connection.
The task sends `end` at the stop, and at the first gap after a deadline.
ADR-0019 gives the drain rule. The client opens a new subscription at
each deadline.

The body is a small `Body` over a tokio channel, in `straum-http`. If the
channel closes with no `end` or `error`, the body fails. So a panic never
looks like a normal end (ADR-0002). `Reply` becomes
`Response<Either<Full<Bytes>, Events>>`.

Straum does not take these alternatives:

- WebSocket: the handshake requires SHA-1 (RFC 6455), which `std` does not
  have.
- A log of changes with offsets, as ElectricSQL has: it requires storage that
  ADR-0003 does not allow.
- The whole answer at each change: it sends 100,000 rows for a view of that
  size.
- `Accept: text/event-stream` on `POST /ask`: a reply that does not end
  requires its own route in `openapi.json`.
- The `channel` feature of `http-body-util`: it ends the body cleanly when a
  panic drops the sender.
- Arrow Flight SQL: it requires HTTP/2 and gRPC. Straum builds hyper with
  HTTP/1 only.

This record does not decide these later changes. Each works behind the same
events:

- A resume from an LSN, as a new field of the body.
- Admission by the measured time of each run, so that a heavy ask counts
  more than a light one.

## Consequences

- A client does not poll. It sees a change within the gap after the writer
  applies the commit.
- One feed runs its ask at each gap while commits that touch its ask
  come. An ask by the time with both ends reads only the touched buckets
  (ADR-0024). Equal asks share the cost of a run, and different asks do
  not. In the bench at 10 commits a second, 100 subscriptions to one ask
  used 1.4% of a core, and 100 to different asks used 14.1%
  (`just taxi subscribe`, `docs/src/performance.md`).
- On a host with one core, the one turn of the subscriptions is also the only
  ask turn. While a run holds it, `POST /ask` receives 503 `busy`. With many
  subscriptions, this can occur often.
- The subscription state is outside the cells. A reconnect costs a `rows`
  event.
- `App::applied` is one new line in `straum-app`. It takes no store lock.
- The commit that adds the route also changes `openapi.json` and the glossary.
  It also changes ADR-0002, 0003, 0005, 0011, 0019 and 0021, and the ADR
  README. `docs/src/asks.md` holds the fields of each event.
- A browser opens six HTTP/1 connections to one origin. A proxy must not
  buffer the reply. The guide says so.
- A property test holds this rule. The `rows` event and all patches up to LSN
  L give the rows of a new ask at L. Its clients join one feed at random
  steps, one client is slow, and runs read the whole ask or a part. A
  planted bug, such as a lost delete, makes it fail.
