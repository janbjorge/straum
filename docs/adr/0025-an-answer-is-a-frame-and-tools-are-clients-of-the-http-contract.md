# ADR-0025: An answer is a frame, and tools are clients of the HTTP contract

Status: Accepted 2026-12-07

## Context

Users want to show the views of Straum in dashboard tools, such as
Grafana or Metabase. An answer is `{"as_of", "rows"}` (ADR-0005). A row
is a JSON object with no type and no role. So a tool must guess which
column is the time, which columns are keys and which are measures. A
code path for each tool would repeat this work, and would put the
protocol and the dependencies of each tool into the binary.

The domain already knows each column of an answer. `AnswerColumn` has
the name, the scale and whether it is the time. `straum-http` drops
these facts when it writes the JSON.

## Decision

An answer is a frame: the columns, then the rows. Each column has its
name, its role and its type. The role is `time`, `key` or `measure`.
The type is the column type that PostgreSQL gives the same column of
the view. The domain sets the role and the type, and each adapter
writes the frame in its own format. `/ask` and the `rows` event of
`/subscribe` send `columns` before `rows`. `GET /views` gives the
type of each key and each measure, so a client can show a view before
it asks.

A tool connects as a client of the HTTP contract, `openapi.json`.
A client reads `/views` and the frame. It does not read the spec or
Straum SQL. A client lives outside this repository and is not a Cargo
dependency. No crate names a tool.

A protocol that Straum must serve itself, such as the PostgreSQL wire
protocol, is a new adapter crate beside `straum-http`. It calls the
same use cases and writes the same frame. This crate changes
`ALLOWED` in `scripts/check-layers.py`, and ADR-0005 must allow it.

Straum does not take these alternatives:

- An adapter crate for each tool: it puts the protocol and the
  dependencies of the tool into the binary.
- A trait for the asks in `straum-app`: `straum-http` is the only
  caller of the use cases, and ADR-0002 keeps traits at `Source`.
- The PostgreSQL wire protocol now: tools write SQL with literals, and
  ADR-0005 refuses a literal.

## Consequences

- A tool needs one client, and the client needs no change when a view
  changes.
- A new format of the frame, such as CSV, is a writer in `straum-http`
  only.
- A row stays an object keyed by its `SELECT` names, so a client that
  reads only `rows` does not change.
- Each answer is larger by its columns, once for each answer.
- A client in another repository can drift from the contract. Its own
  tests must read `openapi.json`.
