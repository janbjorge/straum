# ADR-0024: A feed skips the run when no commit touched its ask

Status: Accepted 2026-12-01; revised 2026-12-01

## Context

A feed runs its ask after each commit (ADR-0022). A commit often changes
the rows of one view, and then often only its newest buckets. A feed of
another view, or of a range in the past, then runs a full ask that gives
the same rows. Each of these runs reads each cell of the range and holds
an ask turn.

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
view, or a bucket in the range of the ask. Else it runs the ask as
`App::ask_window` does. An open end reads to the buckets held, which any
change can move. So any mark of its view runs such an ask in full. An LSN
before the ring, or after the applied LSN, also runs the ask in full.

The feed asks since the LSN of the oldest state of its clients. On `Same`,
it sends each client with room a `patch` with no rows at the applied LSN.
A run with the same rows sends this event too, so the events and their
rules (ADR-0022) do not change. The new state shares the rows of the oldest
state.

The decision has these assumptions and limits:

- Commit LSNs increase in one stream. A new stream is a new process with a
  new ring.
- Straum records a touch for each view and each `date_bin` bucket, not for
  each key value.
- A dim change, a truncate, a load, a horizon that moves, a change that
  fails, or a commit past 256 buckets touches the whole view. An ask with an
  open end runs in full after any touch of its view.
- A row with a null time changes no answer.
- The ring keeps the last 1024 commits. An LSN before them runs the ask in
  full.
- A feed whose view is touched runs the full ask, as before.

This record does not decide a run of only the touched buckets.

Straum does not take these alternatives:

- The last LSN that touched each bucket, with no ring: it grows with each
  bucket that a commit ever touched.
- A mark when the open range of a view moves: then each new bucket runs
  each ask of the view in full, also an ask with no open end.

## Consequences

- A feed of a view that no commit touched reads no cell. A feed of a past
  range reads no cell while commits change newer buckets.
- A run that skips still takes an ask turn and the read lock of the store.
- A feed whose range holds the newest buckets gains nothing. In the bench
  of ADR-0022, each commit changes the answer of each ask.
- `App::applied` still takes no lock of the store.
- Property tests hold the rule in the domain
  (`an_ask_that_no_commit_touched_answers_as_before`), in the app
  (`follows_the_database`) and in the feed
  (`events_give_the_rows_of_a_new_ask_at_each_id`). Planted bugs make them
  fail: a mark that a dim change, a truncate, a horizon or a load skips, and
  an oldest state that is not the oldest.
