# Straum: optimization plans

Eleven performance optimizations across `straum-domain`, `straum-pg`, and
`straum-http`. The list is ranked from highest to lowest effect-to-effort
ratio.

Each plan names the files to change, the steps to implement, the edge cases
to guard, the tests to add, and the `just` recipes that measure and verify
the result. Make one optimization per commit on `main`, and measure before
and after each change.

## Summary

| Rank | Optimization | Crate | Effort | Effect | Benchmark |
| --- | --- | --- | --- | --- | --- |
| 1 | Zero-alloc join resolution for bound rows ✅ done (e593f2ec) | `straum-domain` | Small | Very High | `just taxi` |
| 2 | Hash typed `AnswerRow` directly in `/subscribe` | `straum-http` | Small | High | `just taxi subscribe` |
| 3 | Specialize `Sparse1` and `Sparse2` in `Groups` ✅ done (0f2f2c6) | `straum-domain` | Small | High | `just cost-bench` |
| 4 | Dense histogram and sharing for `percentile_disc` and `mode` ✅ done (4222eaff) | `straum-domain` | Medium | Very High | `just cost-bench` |
| 5 | Zero-copy and scratch-buffer FPI restore | `straum-pg` | Small | Medium-High | `just wal-bench` |
| 6 | Visitor dispatch for `Squares` ✅ done (aa430f5b) | `straum-domain` | Small | Medium | `just cost-bench` |
| 7 | Export and use `push_date` in JSON output | `straum-domain`, `straum-http` | Trivial | Low-Medium | `just taxi` |
| 8 | LSD radix sort for packed group keys ↩️ reverted (f9bda0c0) | `straum-domain` | Small-Medium | Medium-High | `just cost-bench` |
| 9 | Linear merge for `ValueCounts::add_counts` and `covers` ✅ done (f1fbb0d3) | `straum-domain` | Small | Medium | `just cost-bench` |
| 10 | Scratch buffer for WAL `updated()` | `straum-pg` | Trivial | Low-Medium | `just wal-bench` |
| 11 | Stop `tuple::values_into` after the last read column ✅ done (549b242a) | `straum-pg` | Small | Medium | `just wal-bench` |

---

## 1. Zero-alloc join resolution for bound rows

**Status:** done in e593f2ec. Before/after: `just taxi asks` load of 20.3M rows 27.4 s (743k rows/s) to 19.8 s (1.03M rows/s); the after run also holds other lanes' changes. Tests: `store::bound::tests::bound_rows_match_the_expanded_join_rows`, `a_left_join_with_no_match_gives_null`, `an_unmatched_inner_join_drops_the_row`.

- **Files:** `crates/straum-domain/src/store/bound.rs`,
  `crates/straum-domain/src/store/change.rs`
- **Problem:** `Bound::rows` (`bound.rs:193-204`) calls `via_keys` and
  `join_rows` on every fact row during load (`add_rows`) and streaming
  (`add_row`, `remove_row`). Each call allocates `Vec<Vec<Datum>>`, clones
  every join key `Datum`, allocates `Vec<JoinRow>` per ref, and clones
  `JoinRow` per match. That is 5 to 8+ heap allocations per fact row.
  `Store::bind` (`change.rs:265`) also allocates a fresh `Vec<Datum>` on
  every streaming row.

### Steps

1. Add a reusable `scratch: Vec<Datum>` (or pass a reusable `via_key` buffer)
   so `Bound::rows` does not allocate a `Vec<Datum>` per ref.
2. When `reference.via.len() == 1`, pass `std::slice::from_ref(&row[col.0])`
   directly to `projections[reference.dim.0].matches(...)` without cloning
   the `Datum`.
3. Add a fast path in `Bound::rows`: loop over `self.refs` once and collect
   at most one `Option<&[u32]>` per ref into a small stack array or reusable
   `Vec` on `Bound`.
   - For `RefKind::Inner` with 0 matches, return at once.
   - For `RefKind::Semi` with 0 matches, or `RefKind::Anti` with >=1 match,
     return at once.
   - For `RefKind::Left` with 0 matches, record `None`.
   - For `RefKind::Left` or `RefKind::Inner` with 1 match, record
     `Some(&matches[0])`.
   - If any ref has more than 1 match, fall back to the existing `join_rows`
     expansion.
4. On the fast path, write `row` and the resolved attributes straight into
   `out`.
5. Keep a reusable `bound_rows: Vec<Datum>` buffer on `Bound` (or `Store`)
   and clear it in `Store::bind` instead of allocating a new `Vec` per row.

### Edge cases

- Multi-column composite join keys (`reference.via.len() > 1`) must fill the
  reusable `via_key` buffer and clear it between refs.
- A `Left` join with 0 matches must emit `Datum::Null` for each attribute of
  that ref.
- A `Semi` or `Anti` join carries no attributes and must never repeat a row,
  even when the dim holds multiple rows for the key.

### Verification

- **Tests:** Add unit tests in `straum-domain` covering 1-column and
  multi-column `via`, 0/1/many dim matches, and `Left`, `Inner`, `Semi`, and
  `Anti` joins, comparing fast path and fallback against a reference.
- **Check:** `just check straum-domain`
- **Measure:** `just taxi` (load throughput) and `just cost-bench`.

---

## 2. Hash typed `AnswerRow` directly in `/subscribe`

**Status:** skipped: no measurable gain. Implemented and tested (hash_row over the typed row, `send_part` in `subscribe.rs` also needed it so the two hashes stay comparable), but `just taxi subscribe` shows the same numbers: commit to event median 133.7 ms before, 130.4 ms after (noise); Straum CPU of the subscriptions 1.0% of a core both times. Not committed.

- **Files:** `crates/straum-http/src/routes/subscribe/patch.rs`,
  `crates/straum-http/src/answer.rs`
- **Problem:** `BuiltRows::of` (`patch.rs:209-227`) formats every row of an
  answer into a JSON `String` only to compute `hash_of(&json)` (two SipHash
  passes). Then `patch()` (`patch.rs:302-358`) formats each changed row to
  JSON a second time. When 5 rows change out of 10,000, Straum formats
  10,005 rows instead of 5.

### Steps

1. Make `answer::avg(sum: i128, count: u64) -> i128` `pub(crate)`.
2. Add `hash_row(row: &AnswerRow) -> [u64; 2]` in `patch.rs` that feeds
   `row.keys` and `row.values` directly into the two `LANES` hashers using
   `Hasher`:
   - Hash discriminant tags for `Datum` and `Value` so variants never
     collide.
   - For `Value::Avg { sum, count }`, hash `answer::avg(*sum, *count)` so
     equal rounded averages (such as `1/2` and `2/4`) produce the same hash.
   - For `Value::Wide(units)`, hash its raw limbs.
3. Update `BuiltRows::of` and `first()` to call `hash_row(row)` instead of
   `hash_of(json)`. Remove the unused `RowWriter` and `String` buffer from
   `BuiltRows::of`.
4. Remove `hash_of(&str)` if no caller remains.

### Edge cases

- Two `Value::Avg` values with different `(sum, count)` that round to the
  same decimal at `scale + AVG_PLACES` must produce the same hash, and two
  that round differently must produce different hashes.
- A `Datum::Int(1)` and a `Datum::Text("1")` must hash differently
  (discriminant tag guards this).
- `first()` still writes JSON for the initial `rows` event, so only the hash
  computation changes there.

### Verification

- **Tests:** Add unit tests in `straum-http` checking `hash_row` equality
  for equivalent `Avg` pairs (`(1, 2)` vs `(2, 4)`), inequality across all
  `Datum` and `Value` variants, and end-to-end `patch()` output parity.
- **Check:** `just check straum-http`
- **Measure:** `just taxi subscribe`.

---

## 3. Specialize `Sparse1` and `Sparse2` in `Groups`

**Status:** done in 0f2f2c6. Before/after: ad hoc A/B of 3M group lookups over 400k groups in one process (`just cost-bench` has no high-cardinality sparse ask): one key 89.0 ms (boxed slice) to 49.4 ms (`u32` map); two keys 198.4 ms to 134.9 ms. Tests: `store::groups::tests::sparse_groups_match_a_map_reference`, `two_keys_packed_in_one_integer_stay_apart`, and the updated `dense_cap_gates_small_range_asks_on_high_cardinality`.

- **Files:** `crates/straum-domain/src/store/groups.rs`
- **Problem:** When a grouped ask exceeds `dense_cap` (common for short-range
  asks over high-cardinality keys such as `account_id`), `Groups` uses
  `GroupIndex::Sparse(FastMap<Box<[u32]>, u32>)`. Every new group allocates a
  `Box<[u32]>` on the heap, every lookup dereferences a pointer, and
  `Groups::assign` (`groups.rs:320-344`) makes two passes over `groups`.

### Steps

1. Expand `GroupIndex` to four variants:
   - `Dense(Vec<u32>)`
   - `Sparse1(FastMap<u32, u32>)` when `non_time.len() == 1`
   - `Sparse2(FastMap<u64, u32>)` when `non_time.len() == 2` (pack
     `u64::from(a) | (u64::from(b) << 32)`)
   - `Sparse(FastMap<Box<[u32]>, u32>)` for 3+ non-time keys
2. Update `Groups::enter` to clear the map on `NewTimeKey` for all three
   sparse variants.
3. Update `Groups::insert` to look up and insert directly with `u32` or `u64`
   without copying into `self.sparse_key` or allocating `Box<[u32]>`.
4. In `Groups::assign`, handle `Sparse1`, `Sparse2`, and `Sparse` in one pass
   over `groups.iter_mut().enumerate()` instead of marking every nonzero
   entry `NEW` and looping a second time. For `Sparse1` and `Sparse2`, read
   the non-time key codes directly and look them up before touching
   `self.numbers`.

### Edge cases

- Time-only grouping (`non_time.is_empty()`) has `size == Some(1)`, so it
  always uses `Dense`.
- Clearing on `NewTimeKey` must keep identical non-time keys in different
  time buckets in distinct groups.
- Filtered-out cells (`*group == 0`) must stay `0` and must not create
  groups.

### Verification

- **Tests:** Extend `groups.rs` unit tests to cover `Sparse1`, `Sparse2`, and
  `Sparse` (3 keys) across multiple time buckets and filtered cells, plus a
  property test against a `HashMap<Vec<u32>, u32>` reference.
- **Check:** `just check straum-domain`
- **Measure:** `just cost-bench` (add or run a high-cardinality short-range
  ask).

---

## 4. Dense histogram and sharing for `percentile_disc` and `mode`

**Status:** done in 4222eaff. Before/after: `just cost-bench` median case (100 rows a group, one cell each) about 33 ms to 32 ms an ask, flat; the six-month taxi case is not in the recipe, so the 32 ms quickselect gain is unmeasured. Tests: `several_cells_answer_as_their_entries_do`, `an_empty_cell_adds_nothing_and_a_late_cell_counts`, `percentiles_and_modes_of_one_column_give_what_each_gives_alone` (planted bugs in the mode tie and the filter match fail them).

- **Files:** `crates/straum-domain/src/gathered.rs`,
  `crates/straum-domain/src/aggregate.rs`,
  `crates/straum-domain/src/store/cell_loop.rs`
- **Problem:** `Gathered::meet` (`gathered.rs:38-51`) copies every
  `ValueCount` from every cell into a flat `Vec<ValueCount>` (35 MB for 2.2M
  entries on six months of taxi fares) and runs QuickSelect over all
  duplicates (32 ms). Multiple percentiles or modes on one column under one
  `FILTER` repeat this work for each measure.

### Steps

1. Change `Gathered<'s>` from `Cells(Vec<ValueCount>)` to
   `Cells(Vec<&'s ValueCounts>)`, matching `tally.rs`'s `Numbers`. Skip empty
   `ValueCounts` in `meet()`.
2. In `Gathered::answer`, when `Cells(cells)` is non-empty:
   - Scan `cells` once using `counts.ends()` and `counts.len()` to find
     `least`, `greatest`, and total `entries`.
   - Compute `span = u128::from(greatest.abs_diff(least)) + 1`.
   - If `span <= HISTOGRAM_MAX` (for example `1 << 18`, 2 MiB of `u64`) and
     `span <= entries as u128 * 4`, allocate `vec![0_u64; span as usize]`,
     accumulate each cell's `(value, count)` into
     `hist[(value.wrapping_sub(least)) as usize] += count`, and sum `total`.
   - For `Pick::Rank(fraction)`, scan `hist` until the running sum reaches
     `rank_of(fraction, total)` and return `least.wrapping_add(index as i64)`.
   - For `Pick::Mode`, scan `hist` tracking the first index with the highest
     count (ties go to the least value) and return
     `least.wrapping_add(best_index as i64)`.
   - Otherwise, unpack `cells` into `Vec<ValueCount>` and run the existing
     `percentile()` or `mode_by_map()` / sort fallback.
3. Add measure sharing for `Partials::Percentile` in `cell_loop.rs` (parallel
   to `Asked::share_tally` for `Distinct`):
   - Two percentile or mode measures on the same column (`state`) under the
     same `FILTER` share one `Partials::Percentile`.
   - Keep the built histogram or unpacked entries per group on first
     `finish_as(group, pick)` so p50, p90, and p99 read one histogram or
     one vector per group instead of rebuilding it.

### Edge cases

- `least == i64::MIN` and `greatest == i64::MAX`: compute `span` in `u128`
  with `abs_diff` so subtraction never overflows.
- All-empty cells must return `Value::Null`.
- Single-cell groups stay on the `OneCell(&'s ValueCounts)` fast path.
- Mode ties must always pick the smallest value, matching PostgreSQL.
- Shared measures with `HAVING` on one percentile (for example `p90 > 20`)
  must still finish `p50` and `p99` accurately for surviving groups.

### Verification

- **Tests:** Property tests in `gathered.rs` comparing histogram and fallback
  paths against sorted references across dense, sparse, negative, skewed,
  and extreme (`i64::MIN`/`i64::MAX`) inputs; store tests for shared
  `percentile_disc` and `mode` measures with and without `HAVING` and
  `FILTER`.
- **Check:** `just check straum-domain`
- **Measure:** `just cost-bench` (which includes median/percentile timings).

---

## 5. Zero-copy and scratch-buffer FPI restore

**Status:** skipped: no measurable gain. `just wal-bench` update phase 1101734 rows/s before, 1093353 after (all: 363 to 360 MiB/s). Full-page images are about 0.4% of the records read, so two 8 KiB buffers per image do not show. Not committed.

- **Files:** `crates/straum-pg/src/wal/heap/page.rs`,
  `crates/straum-pg/src/wal/heap.rs`,
  `crates/straum-pg/src/wal/compress.rs`
- **Problem:** `page::restore` (`page.rs:140-164`) allocates two 8 KiB
  `Vec<u8>`s on every full-page image (FPI) and copies uncompressed images
  twice, even when `hole_length == 0`. `page_from_image` immediately reads
  and drops the returned `Vec<u8>`.

### Steps

1. Add two scratch buffers to `Heap`: `fpi_raw: Vec<u8>` and
   `fpi_page: [u8; BLOCK_SIZE]` (or `Vec<u8>`).
2. Add `compress::pglz_into(source: &[u8], size: usize, out: &mut Vec<u8>) -> bool`
   and `compress::lz4_into(source: &[u8], size: usize, out: &mut Vec<u8>) -> bool`
   that clear `out`, reserve `size`, and decompress into `out`. Keep `pglz`
   and `lz4` as thin wrappers for `tuple.rs` and tests.
3. Change `page::restore` to return `Result<&'a [u8], WalError>` borrowing
   either `stored` directly or `fpi_page`:
   - If `image.compression.is_none() && image.hole_length == 0`, check
     `stored.len() == BLOCK_SIZE` and return `Ok(stored)` with zero copies
     and zero allocations.
   - If `image.compression.is_none()` with a hole, copy `stored[..hole]`,
     zero `hole..hole + hole_length`, and copy `stored[hole..]` into
     `fpi_page`.
   - If compressed, decompress into `fpi_raw`, then reassemble into
     `fpi_page` (or return `&fpi_raw` directly when `hole_length == 0`).
4. Call `page_from_image` on the returned slice in `Heap::take_images`.

### Edge cases

- Validate `raw.len() == size && hole <= size` before slicing.
- Clear `fpi_raw` at the start of every decompression so bytes from a
  previous FPI never leak into the next.
- Preserve exact `Problem::ImageInZstd` and `Problem::ImageNotDecompressing`
  error variants.

### Verification

- **Tests:** Existing `page.rs` and `compress.rs` tests plus tests verifying
  uncompressed whole-page, uncompressed holed, pglz, and lz4 FPIs across
  repeated calls reusing the same `Heap` scratch buffers.
- **Check:** `just check straum-pg`
- **Measure:** `just wal-bench`.

---

## 6. Visitor dispatch for `Squares`

**Status:** done in aa430f5b. Before/after: `just cost-bench` has no squares case and the host was noisy (other lanes compiling), so no clean number. Tests: `squares_total_and_each_match_get` (planted bugs in `each` and `total` fail it).

- **Files:** `crates/straum-domain/src/column.rs`,
  `crates/straum-domain/src/aggregate.rs`
- **Problem:** `Partials::merge` (`aggregate.rs:581-588`) and `merge_squares`
  (`aggregate.rs:321-331`) call `cell_squares.get(cell)` inside the cell
  loop, executing nested `Squares` -> `Sums` -> `I32`/`I64`/`I128` enum
  dispatches and `wrapped()` per cell. `Counts` and `Sums` already use
  visitor methods (measured 33% faster in `aggregate.rs:282`).

### Steps

1. Add `Squares::total(&self) -> U256` in `column.rs`:
   - For `Squares::Narrow(sums)`, compute `wrapped(sums.total())` for
     `Sums::I32` and `Sums::I64` (the sum of up to `2^64` values fits in
     `i128` without overflow). For `Sums::I128`, fold with
     `U256::wrapping_add(wrapped(v))`.
   - For `Squares::Wide(column)`, fold `U256::wrapping_add` in a tight loop.
2. Add `Squares::each<Beside: Copy>(&self, beside: &[Beside], visit: impl FnMut(usize, Beside, U256))`
   in `column.rs`, hoisting the `Squares` and `Sums` matches outside the
   cell loop.
   - For `Sums::I32`/`I64`/`I128`, convert non-negative values directly via
     `U256::from(entry as u128)` when `entry >= 0` (or `wrapped(i128::from(entry))`).
3. Update `merge_squares` in `aggregate.rs` to call
   `squares[at] = squares[at].wrapping_add(cell_squares.total())`.
4. Update `Partials::merge` for `Partials::Sum` to use `cell_squares.each`.

### Edge cases

- Negative narrow sums of squares (from out-of-order removes in tests) must
  still wrap modulo `2^256` via `wrapped()`.
- `Sums::I128` entries can exceed `i128::MAX` when summed across cells, so
  `Squares::total` must use `U256::wrapping_add` on the `Sums::I128` arm.

### Verification

- **Tests:** Add unit and property tests in `column.rs` checking
  `Squares::total()` and `Squares::each()` against `Squares::get()` across
  `I32`, `I64`, `I128` (including values whose sum wraps `i128`), negative
  values, and `Wide`.
- **Check:** `just check straum-domain`
- **Measure:** `just cost-bench`.

---

## 7. Export and use `push_date` in JSON output

**Status:** skipped: the benchmark cannot show it. `just taxi` has no date-typed key (it groups by timestamp), so the `Datum::Date` path never runs. Not committed.

- **Files:** `crates/straum-domain/src/lib.rs`,
  `crates/straum-http/src/answer.rs`
- **Problem:** `push_datum_json` (`answer.rs:528-531`) calls
  `format_date(*days)`, allocating a `String` per row for every date key,
  even though `straum_domain::date::push_date` already writes directly into
  `&mut String`.

### Steps

1. Export `push_date` from `crates/straum-domain/src/lib.rs` alongside
   `format_date`.
2. Import `push_date` in `crates/straum-http/src/answer.rs`.
3. Replace `out.push_str(&format_date(*days));` in `push_datum_json` with
   `push_date(out, *days);`.

### Edge cases

- None: `format_date` already delegates directly to `push_date`.

### Verification

- **Tests:** Existing `push_key_json_writes_all_datum_variants` test in
  `answer.rs` covers normal, BC, `infinity`, and `-infinity` dates.
- **Check:** `just check "straum-domain straum-http"`
- **Measure:** `just taxi`.

---

## 8. LSD radix sort for packed group keys

**Status:** reverted in f9bda0c0. The radix scratch vector raised the peak of the sort by 8 bytes a group, so `a_windowed_ask_holds_partials_for_its_rows_not_its_groups` failed (1820 bytes, not 368). The gain was 7.2 ms for a 16-bit key and 2.3 ms for a 32-bit key over 500000 groups. A window shows few rows. Next plan: select the rows of the window, not a sort of all groups. Before/after: ad hoc timing of `order_groups` over 500000 groups (`just cost-bench` has no such ask): 16-bit key 11.3 ms to 4.1 ms; 32-bit key 10.0 ms to 7.7 ms; 44-bit key (u128 path, 6 passes) 14.0 ms to 13.9 ms, so no gain there. Tests: `store::groups::tests::many_groups_are_ordered_as_the_reference_orders_them` (key widths 0 to 96 bits, 4095 to 10000 groups).

- **Files:** `crates/straum-domain/src/store/groups.rs`
- **Problem:** `packed_order_u64` and `packed_order_u128` (`groups.rs:547-584`)
  call `packed.sort_unstable()`, which is O(N log N) over 500k+ groups
  (~20 to 25 ms of the 80 ms six-month taxi ask).

### Steps

1. Compute `key_bits = bits - GROUP_BITS` in `order_groups`.
2. Add a threshold `RADIX_MIN: usize = 4_096`. Below it, keep
   `packed.sort_unstable()`.
3. For `packed_order_u64` above `RADIX_MIN`, implement stable 8-bit LSD radix
   sort over only the `key_bits` starting at bit `GROUP_BITS` (32):
   - Because groups are pushed in ascending `1..=made` order and LSD radix
     sort is stable, the low 32 group bits do not need any pass.
   - Number of passes is `key_bits.div_ceil(8)` (at most 4 passes for `u64`;
     often 2 passes for 16-bit keys).
   - Reuse one scratch `Vec<u64>` of length `made` and swap source and
     destination each pass.
   - Skip a pass if all entries share the same bucket byte (single-bucket
     check).
4. Apply the same LSD radix sort helper to `packed_order_u128` over
   `key_bits` starting at bit 32 (at most 12 passes).

### Edge cases

- `key_bits == 0` (all groups tie on all key ranks): 0 passes, already in
  ascending group order.
- Odd number of passes: copy or extract `order` from whichever buffer holds
  the final result.
- Exact tie order must match `packed.sort_unstable()` (ascending by group
  id).

### Verification

- **Tests:** Add tests in `groups.rs` with `made >= RADIX_MIN` (for example
  `made = 10_000`) covering `key_bits` of 0, 1, 8, 9, 16, 24, 32, 33, 64,
  and 96 against `reference()`.
- **Check:** `just check straum-domain`
- **Measure:** `just cost-bench` and `just taxi`.

---

## 9. Linear merge for `ValueCounts::add_counts` and `covers`

**Status:** done in f1fbb0d3. Before/after: `just cost-bench` zone change 69.7 to 26.5 ns a cell an update, but the host was noisy, so not a clean gain. Tests: `merge_and_scan_match_the_map` (planted bugs in `covers` and `add_counts` fail it).

- **Files:** `crates/straum-domain/src/value_counts/mod.rs`
- **Problem:** `ValueCounts::add_counts` (`value_counts/mod.rs:192-200`)
  inserts each entry of `other` one by one via `self.add()`. Each call runs a
  binary search, shifts up to 4 KiB (`RUN_MAX_BYTES`), and can re-encode and
  split runs repeatedly. `ValueCounts::covers` (`value_counts/mod.rs:211-218`)
  likewise runs a `BTreeMap` lookup and binary search per entry of `other`.
  Both run during dim `retarget` and `rebuild_fact` (`pour`).

### Steps

1. In `ValueCounts::add_counts`:
   - Keep the `self.is_empty()` fast path and the loop for small `other`
     (`other.len() <= 8`).
   - Otherwise, merge `self.iter()` and `other.iter()` with a standard
     two-pointer sorted merge into `Vec<ValueCount>` (summing counts on
     equal values), then set `*self = ValueCounts::from_ascending(&merged)`.
2. In `ValueCounts::covers`:
   - Keep the per-entry `self.has(...)` loop when `other.len() <= 8` or
     `other.len() * 8 < self.len()` (when binary search beats scanning
     `self`).
   - Otherwise, run a two-pointer walk over `self.iter()` and `other.iter()`:
     advance `self` until `self_entry.value >= other_entry.value`; return
     `false` if `self` ends, `self_entry.value > other_entry.value`, or
     `self_entry.count < other_entry.count`.

### Edge cases

- `other.is_empty()` must return early in `add_counts` and `true` in
  `covers`.
- `self.is_empty()` with non-empty `other` must return `false` in `covers`.
- Values spanning `i64::MIN` to `i64::MAX` and counts requiring wider widths
  must encode cleanly via `from_ascending`.

### Verification

- **Tests:** Property tests in `value_counts/tests.rs` comparing `add_counts`
  and `covers` across small (`<= 8`), medium, and multi-run (`> 4 KiB`)
  `ValueCounts` against a `BTreeMap<i64, u64>` reference.
- **Check:** `just check straum-domain`
- **Measure:** `just cost-bench` (zone change / dim retarget benchmark).

---

## 10. Scratch buffer for WAL `updated()`

**Status:** skipped: no measurable gain. `just wal-bench` update phase 1101734 rows/s before, 1113262 after (1%, noise). The code comment in `edit.rs` already says a `Vec` path was measured slower than collecting into the `Arc`. Not committed.

- **Files:** `crates/straum-pg/src/wal/heap/edit.rs`,
  `crates/straum-pg/src/wal/heap.rs`
- **Problem:** `edit::updated` (`edit.rs:573-579`) reconstructs a row with a
  shared prefix or suffix by chaining four byte iterators and calling
  `.copied().collect::<Arc<[u8]>>()`. That executes a branch per byte across
  the `Chain` adapters instead of four slice `memcpy` calls.

### Steps

1. Add a reusable `update_buf: Vec<u8>` field to `Heap` (or pass `&mut Vec<u8>`
   into `updated`).
2. In `updated`, when `prefix > 0 || suffix > 0`:
   - `buf.clear();`
   - `buf.reserve(logged_bitmap.len() + shared_prefix.len() + logged_rest.len() + shared_suffix.len());`
   - Call `buf.extend_from_slice(...)` for each of the four slices.
   - Return `Arc::from(buf.as_slice())`.

### Edge cases

- `prefix == 0 && suffix == 0` stays on the direct `Arc::from(logged)` path.
- Keep all bounds checks (`checked_sub`, `.get(..bitmap)`, `.get(..prefix)`)
  before touching `buf`.

### Verification

- **Tests:** Existing `updated_handles_plain_and_shared_prefix_suffix` test
  in `edit.rs` covers plain, prefix-only, suffix-only, both, and invalid
  inputs.
- **Check:** `just check straum-pg`
- **Measure:** `just wal-bench`.

---

## 11. Stop `tuple::values_into` after the last read column

**Status:** done in 549b242a. Before/after (`just wal-bench`): all 363 to 377 MiB/s, 1822623 to 1895769 rows/s (about 4%, near noise level). Tests: `stops_after_the_last_attribute_read`, `a_walk_to_a_limit_matches_the_whole_walk` (tuple.rs), `stops_at_the_last_attribute_read` (messages.rs). The read limit sits on `Table` in `messages.rs`, not on `Layout`.

- **Files:** `crates/straum-pg/src/wal/tuple.rs`,
  `crates/straum-pg/src/wal/messages.rs`,
  `crates/straum-pg/src/physical.rs`
- **Problem:** `tuple::values_into` (`tuple.rs:157-188`) walks every
  attribute of a table, including trailing `Kind::Other` columns that no
  view reads. On a wide table where Straum reads only early columns, it
  still computes alignments, decodes varlena headers, scans C-strings, and
  pushes `Value::Datum(Datum::Null)` for every trailing unread column.

### Steps

1. Precompute `read_limit: usize` on `Layout` in `messages.rs`: one past the
   highest index in `layout.attributes` whose `kind != Kind::Other` (0 if
   none).
2. Pass `read_limit` (or `&table.attributes[..table.read_limit]` plus total
   `table.attributes.len()`) into `tuple::values_into`.
3. Keep the `column_count > total_attributes` check (`Problem::TooManyColumns`).
4. Stop the attribute loop once `index == read_limit`.
5. In `messages::fields`, only index `values[attribute]` for attributes
   `< table.read_limit`; emit `Field::Null` for trailing `Kind::Other`
   columns (the decoder never reads them, and `Mapping::fits` only checks
   `tuple.len() == self.width`).

### Edge cases

- Check whether any existing test in `tuple.rs` or `messages.rs` expects
  `Problem::ShortRow` when a trailing `Kind::Other` column is truncated;
  update or keep full validation only if required by a test contract.
- `Layout::relayout` must recompute `read_limit` when columns are added or
  dropped.
- A table where every read column is `Missing` (added with `DEFAULT` after
  the row was written) must still push `Value::Missing` up to `read_limit`.

### Verification

- **Tests:** Add unit tests in `tuple.rs` and `messages.rs` for wide tables
  with trailing `Kind::Other` columns (including varlenas and C-strings),
  ensuring decoded rows match full-walk decoding and `TooManyColumns` still
  triggers.
- **Check:** `just check straum-pg`
- **Measure:** `just wal-bench`.
