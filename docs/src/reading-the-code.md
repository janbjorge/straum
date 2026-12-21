# Reading the code

Which file do you open first, and which style does it follow? Read the
crates from the inside out: each one uses only the crates above it.
Every file opens with a few lines that say what it holds.
[Design](design.md) is the model behind the code, and the
[glossary](glossary.md) names each thing.

## Where to start

| Crate | What it holds | Read first |
| --- | --- | --- |
| `straum-domain` | What a view is and how its cells add up. No I/O. | `spec.rs`, `ask.rs`, `store/mod.rs`, `store/ask.rs`, `store/cell_loop.rs`. `lib.rs` places the rest. |
| `straum-notation` | Reads Straum SQL into the domain types. | `sql/` (the walker), `ask_error.rs` |
| `straum-app` | The use cases. | `app.rs` (`App` answers asks), `writer.rs` (`Writer` loads the tables and applies the stream), `serve.rs` |
| `straum-libpq` | libpq, the PostgreSQL client, behind a safe API. | `lib.rs` |
| `straum-disk` | The save file, with no rule of Straum's (ADR-0026). | `format.rs`, `write.rs`, `read.rs`, `save.rs` |
| `straum-pg` | The talk with PostgreSQL. | `wire.rs`, `source.rs`, `load.rs`, `stream.rs` |
| `straum-http` | Asks, subscriptions and status over HTTP. | `lib.rs`, `routes.rs`, `routes/subscribe.rs` |
| `straum` | The binary. | `main.rs` |

## What the code looks like

Write code for a reader who knows programming but not Rust
(architecture decision record ADR-0013). Clippy enforces what it can.
Review holds the rest.

| Write | Not |
| --- | --- |
| Whole words, units last: `timeout_ms` | One-letter names, abbreviations |
| `let ... else` to return early | Nested `if let` and `match` |
| A `for` loop, or a named function | A chain of closures |
| An enum: `Direction::Add` | A `bool` parameter |
| A named struct, constant (`RECORD_XID`) or index type (`FactIndex`) | A tuple, a bare number, a bare `usize` |
| A plain type | A lifetime, generic or `impl Trait` where one type would do |
| A trait only at a port: `Source` | A trait anywhere else |
| A `&mut` method of `Store` that marks what it changed (`Touched`, ADR-0024) | A change of the store that no mark shows |
| A hand-written error enum with `Display` and `From` | `thiserror`, `anyhow`, a panic on input |
| A walk's errors pushed onto a list, then `Err(Reported)` | Returning the first error of a spec |
| Dense code only where a benchmark measured the plain form slower, naming it | Dense code no measurement asks for |
| A `//!` header per file, a `///` line per public type, other comments saying why | Comments that restate the code, `TODO`, commented-out code |
| `#[expect(.., reason = ..)]` and `[lints] workspace = true` | `#[allow]`, except `dead_code` on a helper module that several test binaries share; lint settings of one crate |
| [Rust API Guidelines](https://rust-lang.github.io/api-guidelines/) names; functions under 70 lines, files under 1000 | |
| `unsafe` only in `straum-libpq` and the counting allocator of the cost tests, each block with a `SAFETY` line | `unsafe` anywhere else, macros of our own |
