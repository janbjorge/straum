# ADR-0024: A feed skips the run when no commit touched its ask

Status: Accepted 2026-12-01; revised 2026-12-02

## Context

A feed runs its ask after each commit (ADR-0022). A commit often changes
the rows of one view, and then often only its newest buckets. A feed of
another view, or of a range in the past, then runs a full ask that gives
the same rows. Each of these runs reads each cell of the range and holds
an ask turn.

A feed whose range holds the touched buckets also reads each cell of its
range, and writes the JSON of each row, to find the few rows that
changed. On 2026-12-02, 100 feeds of different asks of 4,454 rows used
118.9% of a core at 10 commits a second (`just subscribe`).

A client must get the exact answer from the `rows` event and the patches.
So a feed can skip a run only when it knows that the answer is the same. A
change that the feed does not see is an error that nobody finds.

## Decision

The store records what changes touched of each view (`Touched`). Each
`&mut` method of `Store` marks what it changed:

- A fact row that comes or goes marks the start of its `date_bin` bucket.
  A row with a null time marks nothing, because no ask reads its bucket.
- The whole view is touched by a dim change that it joins, a truncate, a
  load, the types of a load, a horizon that moves, a change that fails, or
  more than 256 buckets in one commit. A dim update that gives the same
  rows marks nothing.

After each commit, the writer takes the marks (`State::remember`). Under
the lock of the store, beside the applied LSN, a ring keeps them for the
last 1024 commits. The ring holds no rows and no values (ADR-0003). A start
empties the ring.

`App::ask_since` reads the ring, the applied LSN and the store under one
read lock. It gives `Since::Same` when no commit after the LSN touched the
view, or a bucket in the range of the ask. An open end reads to the
buckets held, which any change can move. So any mark of its view runs such
an ask in full, as `App::ask_window` does (`Since::Whole`). An LSN before
the ring, or after the applied LSN, also runs the ask in full.

An ask by the time, `bucket` or `buckets()`, with both ends gives
`Since::Part`. A span is the bucket of the rows of the ask around a
touched bucket, in the range. `Store::spans` merges the spans that meet.
`Store::ask_spans` runs the ask on each span, as `ask_window` does, and
sorts the rows by row key. An error, a window that cuts the rows, or more
than 16 spans run the ask in full.

The feed asks since the LSN of the oldest state of its clients. On `Same`,
it sends each client with room a `patch` with no rows at the applied LSN.
A run with the same rows sends this event too, so the events and their
rules (ADR-0022) do not change. The new state shares the rows of the oldest
state.

On `Part`, the feed writes the rows of the part once, and each patch
upserts all of them. The patch from each state deletes each row of that
state in the spans that the part lacks. The new state is the rows of the
oldest state outside the spans, and the rows of the part. No commit after
a state touched a row outside the spans, so each client gets the exact
answer. The keys of a state are `Arc<[Datum]>`, so a new state copies no
key.

The decision has these assumptions and limits:

- Commit LSNs increase in one stream. A new stream is a new process with a
  new ring.
- Straum records a touch for each view and each `date_bin` bucket, not for
  each key value.
- A dim change, a truncate, a load, a horizon that moves, a change that
  fails, or a commit past 256 buckets touches the whole view. Then the
  ask runs in full.
- An ask with no time key, or with an open end, runs in full after any
  touch of its range.
- A row with a null time changes no answer.
- The ring keeps the last 1024 commits. An LSN before them runs the ask in
  full.
- A patch after a part upserts each row of the spans, also a row that did
  not change. So a patch is as large as the rows of the touched buckets.
- A run in full compares the hashes of the rows, with the limits of
  ADR-0022.
- A part copies the pointer of each row that the new state keeps. For an
  answer of 77,376 rows, the feed took 0.5 ms for a part and 9.5 ms for
  a run in full, without the time of the ask.

This record does not decide a touch for each key value, a part after a dim
change, a part of an ask with an open end, or states that share their rows
in pieces.

Straum does not take these alternatives:

- The last LSN that touched each bucket, with no ring: it grows with each
  bucket that a commit ever touched.
- A mark when the open range of a view moves: then each new bucket runs
  each ask of the view in full, also an ask with no open end.
- A part that compares the hash of each row in the spans: each state then
  needs a patch text of its own, to save the bytes of the rows that did
  not change.

## Consequences

- A feed of a view that no commit touched reads no cell. A feed of a past
  range reads no cell while commits change newer buckets.
- A feed whose range holds the touched buckets reads only their cells. In
  the bench of ADR-0022, 100 feeds of different asks used 14.1% of a
  core, against 118.9% before.
- A run that skips still takes an ask turn and the read lock of the store.
- `App::applied` still takes no lock of the store.
- Property tests hold the rule in the domain
  (`an_ask_answers_as_before_outside_the_touched_spans`), in the app
  (`follows_the_database`), in the feed
  (`events_give_the_rows_of_a_new_ask_at_each_id`) and against PostgreSQL
  (`parts_merged_into_the_last_answer_follow_a_random_workload`). Planted
  bugs make them fail: a mark that a dim change, a truncate, a horizon or a
  load skips, an oldest state that is not the oldest, a part of an open
  end, a part that loses a span, and a delete from the oldest state only.
  `a_span_is_the_row_bucket_around_a_touched_bucket` holds the edges of a
  span, and `one_insert_reads_the_cells_of_one_bucket` the cost.
