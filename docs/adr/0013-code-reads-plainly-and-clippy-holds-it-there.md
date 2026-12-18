# ADR-0013: Code reads plainly, and clippy holds it there

Status: Accepted 2026-11-10; revised 2026-12-01

## Context

Agents write most of Straum's code, and people read it. The code leaned on
one-letter names, closures bound to `let`, long `Option` chains and
100-line functions. A written rule did not hold: 721 one-letter names came
in after AGENTS.md asked for whole words.

Every crate forbids `unsafe`. A test that an ask allocates per group and
never per cell needs a counting allocator. A test that the physical stream
allocates a fixed few times per row needs one too. `GlobalAlloc` is an
unsafe trait. libpq, the PostgreSQL client (ADR-0007), is a C library, and
each call into it is `unsafe`.

## Decision

Code is written for a reader who knows programming but not Rust. The
rules live in `docs/src/reading-the-code.md`: whole words,
`let ... else` early returns, a `for` loop over a closure chain, named
functions over closures bound to `let`, enums over `bool` parameters,
named structs over tuples, named constants, named index types
(`FactIndex`) over `usize`. A lifetime, generic or `impl Trait` stays
only where a plain type does not work, saying why. Dense code stays only
where a benchmark (`tests/cost/main.rs`, `bench/`, the WAL benchmark)
shows a gain, naming it. Functions stay under 70 lines, files under
1000.

Every file opens with a plain-English header saying what it holds and
how data moves through it; every public type gets one line. Other
comments say only why. `docs/src/reading-the-code.md` gives the order
to read the crates in and the patterns the code keeps and refuses; it
does not teach Rust.

Clippy enforces what it can. `[workspace.lints]` turns on `pedantic`
and `min_ident_chars`, every crate takes it, and `clippy.toml` caps
functions at 70 lines. `missing_errors_doc`, `missing_panics_doc` and
`must_use_candidate` stay off, against the why-only comment rule;
`shadow_unrelated` stays off, as it flags test steps like `let (code,
out) = run(..)`. A lint is silenced with `#[expect]` and a reason.

`unsafe` is in three places. Two are counting global allocators:
`crates/straum-domain/tests/cost/main.rs`, and
`crates/straum-pg/src/wal/test_support.rs`, whose WAL internals only
the crate's own test build reaches. The third is
`crates/straum-libpq/src/lib.rs`, the calls into libpq, where a
one-line `SAFETY` comment says why each `unsafe` block is sound. Every
other library and binary crate keeps `#![forbid(unsafe_code)]`;
`straum-pg`'s test build has `deny` instead, so that one allocator can
carry an `#[expect]`. Until 2026-12-01 this record said "Don't
revisit". Then the maintainer chose libpq, and with it the third place.

## Consequences

- An agent that breaks a rule that clippy checks gets a build error, so
  it cannot skip the rule. Long chains still pass clippy, so that rule
  rests on review.
- A reader can start at any file. The code grows: a loop takes more
  lines than a chain.
- Headers say what, so they change in the same commit as the code.
- A hot path keeps its dense form and says which measurement keeps it.
- A per-cell allocation, or one more per WAL row, fails a test instead
  of hiding in timing noise.
- `PQgetCopyData` allocates in C for each `CopyData` message. The
  counting allocators see only the allocations of Rust, so the tests of
  allocations per row do not cover the client.
- A wrong `SAFETY` reason in `straum-libpq` can corrupt memory, and no
  check of Rust's finds it. The crate stays one file, small enough to
  read whole.
