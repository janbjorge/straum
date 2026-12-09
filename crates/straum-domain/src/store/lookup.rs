//! How the cell loop reads a cell: where a key's values come from (a part
//! of the cell key, or a dim column reached through a join), whether a
//! cell passes a condition, and whether an inner, semi or anti join keeps
//! it. Each is worked out once per code or per tuple of join codes and
//! remembered, so a cell costs a lookup in a table, not in a dim.

use std::slice;
use std::sync::Arc;

use crate::date::parse_date;
use crate::hash::{FastMap, FastSet};
use crate::projection::{AttributeIndex, NULL, Projection};
use crate::rollup::{Cells, PartIndex, Rollup};
use crate::spec::{Literal, RefIndex, RefKind};
use crate::uuid::parse_uuid;
use crate::value::{ColumnType, Datum};

use super::bound::JoinRow;

/// A via code not looked up yet.
pub(super) const UNKNOWN: u32 = u32::MAX;

/// Where a key's values come from.
// The `'s` in this file borrows the store's projections for the length
// of an ask: copying a dim to answer one ask would cost more than the ask.
pub(super) enum Lookup<'s> {
    /// A part of the cell key: a by key, or a dim column in bound cells.
    KeyPart(PartIndex),
    /// A dim column, read through a join.
    Attribute(AttributeLookup<'s>),
}

/// A dim value read through a ref.
pub(super) struct AttributeLookup<'s> {
    pub(super) reference: RefIndex,
    pub(super) attribute: AttributeIndex,
    pub(super) joined: Joined<'s>,
}

/// A ref's dim rows as a cell's key finds them, in a view that counts
/// each cell once: what is read of them is worked out once per tuple of
/// the cell's via codes.
pub(super) struct Joined<'s> {
    pub(super) projection: &'s Projection,
    /// The rollup-key parts of the ref's fact-side via columns, in the
    /// dim's key order.
    pub(super) via: Vec<PartIndex>,
    /// The key of one lookup, kept to spare an allocation per lookup.
    pub(super) key: Vec<Datum>,
    /// The via codes of one lookup, kept likewise.
    pub(super) tuple: Vec<u32>,
    pub(super) memo: Memo,
}

/// What was read per via code tuple: by the one code when the ref joins
/// on one column, else by the tuple.
pub(super) enum Memo {
    Dense(Vec<u32>),
    Sparse(FastMap<Box<[u32]>, u32>),
}

/// Which cells a join keeps: those whose key finds a dim row (an inner
/// or semi join), or those whose key finds none (an anti join).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum JoinKeeps {
    Found,
    NotFound,
}

impl JoinKeeps {
    /// What a join of `kind` keeps.
    pub(super) fn of(kind: RefKind) -> JoinKeeps {
        match kind {
            RefKind::Anti => JoinKeeps::NotFound,
            RefKind::Left | RefKind::Inner | RefKind::Semi => JoinKeeps::Found,
        }
    }
}

/// What [`Joined::read`] makes of the dim rows under a cell's key.
#[derive(Debug, Clone, Copy)]
enum JoinRead {
    /// 1 when the join keeps the cell, 0 when it drops it.
    Kept(JoinKeeps),
    /// The code of an attribute of the first row, or [`NULL`].
    Attribute(AttributeIndex),
}

fn read_rows(read: JoinRead, rows: &[Box<[u32]>]) -> u32 {
    match read {
        JoinRead::Kept(JoinKeeps::Found) => u32::from(!rows.is_empty()),
        JoinRead::Kept(JoinKeeps::NotFound) => u32::from(rows.is_empty()),
        JoinRead::Attribute(attribute) => match rows.first() {
            Some(row) => row[attribute.0],
            None => NULL,
        },
    }
}

fn resolve_rows(
    via: &[PartIndex],
    projection: &Projection,
    values: &mut Vec<Datum>,
    rollup: &Rollup,
    key: &[u32],
    read: JoinRead,
) -> u32 {
    values.clear();
    for &part in via {
        values.push(rollup.value(part, key[part.0]).clone());
    }
    read_rows(read, projection.matches(values))
}

impl Joined<'_> {
    /// What `read` makes of the rows under the key of the cell with
    /// `key`, below [`UNKNOWN`].
    // Benchmark: see `Lookup::code`.
    #[inline]
    fn read(&mut self, rollup: &Rollup, key: &[u32], read: JoinRead) -> u32 {
        match &mut self.memo {
            Memo::Dense(codes) => {
                let known = &mut codes[key[self.via[0].0] as usize];
                if *known == UNKNOWN {
                    *known =
                        resolve_rows(&self.via, self.projection, &mut self.key, rollup, key, read);
                }
                *known
            }
            Memo::Sparse(map) => {
                self.tuple.clear();
                for part in &self.via {
                    self.tuple.push(key[part.0]);
                }
                if let Some(&known) = map.get(self.tuple.as_slice()) {
                    return known;
                }
                let value =
                    resolve_rows(&self.via, self.projection, &mut self.key, rollup, key, read);
                map.insert(self.tuple.as_slice().into(), value);
                value
            }
        }
    }
}

/// A join that keeps or drops a whole cell, in a view that counts each
/// cell once.
pub(super) struct JoinCheck<'s> {
    pub(super) joined: Joined<'s>,
    pub(super) keeps: JoinKeeps,
}

impl JoinCheck<'_> {
    /// Zeroes the group of each cell the join drops; returns whether any
    /// cell stays kept.
    pub(super) fn pass(&mut self, rollup: &Rollup, cells: &Cells, groups: &mut [u32]) -> bool {
        let read = JoinRead::Kept(self.keeps);
        let mut any_kept = false;
        for (cell, group) in groups.iter_mut().enumerate() {
            if *group == 0 {
                continue;
            }
            if self.joined.read(rollup, cells.key(cell), read) == 1 {
                any_kept = true;
            } else {
                *group = 0;
            }
        }
        any_kept
    }

    /// Whether `cell` passes this join check.
    pub(super) fn holds_cell(&mut self, rollup: &Rollup, cells: &Cells, cell: usize) -> bool {
        let read = JoinRead::Kept(self.keeps);
        self.joined.read(rollup, cells.key(cell), read) == 1
    }
}

impl AttributeLookup<'_> {
    /// The attribute's code for the cell with `key`: the one row under the
    /// key, or [`NULL`].
    // Benchmark: see `Lookup::code`.
    #[inline]
    fn code(&mut self, rollup: &Rollup, key: &[u32]) -> u32 {
        let read = JoinRead::Attribute(self.attribute);
        self.joined.read(rollup, key, read)
    }

    /// The attribute's code under one join row.
    fn code_in(&self, row: &JoinRow<'_>) -> u32 {
        match row[self.reference.0] {
            Some(found) => found[self.attribute.0],
            None => NULL,
        }
    }
}

impl<'s> Lookup<'s> {
    /// The code of the key's value for `cell`, in a view that counts each
    /// cell once.
    // Benchmark: tests/cost/main.rs an_ask_stays_within_its_time_per_cell, by
    // borough, least of 6 runs: 10.0 ns a cell without `#[inline]` on
    // this, `AttributeLookup::code`, `Joined::read` and
    // `Grouping::offsets`, 9.0 ns with it, as before the store was split
    // into files. Each runs once per cell.
    #[inline]
    pub(super) fn code(&mut self, rollup: &Rollup, cells: &Cells, cell: usize) -> u32 {
        match self {
            Lookup::KeyPart(part) => cells.code(cell, *part),
            Lookup::Attribute(lookup) => lookup.code(rollup, cells.key(cell)),
        }
    }

    /// The code of the key's value for `cell` under one join row.
    pub(super) fn code_in(&self, cells: &Cells, cell: usize, row: &JoinRow<'_>) -> u32 {
        match self {
            Lookup::KeyPart(part) => cells.code(cell, *part),
            Lookup::Attribute(lookup) => lookup.code_in(row),
        }
    }

    /// Borrowed from the rollup or the projection, which outlive the ask.
    // `'r` is the shorter of the two borrows, the rollup's and the
    // projection's, so the value may come from either.
    pub(super) fn value<'r>(&self, rollup: &'r Rollup, code: u32) -> &'r Datum
    where
        's: 'r,
    {
        match self {
            Lookup::KeyPart(part) => rollup.value(*part, code),
            Lookup::Attribute(lookup) => {
                (lookup.joined.projection).attribute_value(lookup.attribute, code)
            }
        }
    }

    /// Codes the key's values have.
    pub(super) fn bound(&self, rollup: &Rollup) -> usize {
        match self {
            Lookup::KeyPart(part) => rollup.codes(*part),
            Lookup::Attribute(lookup) => lookup.joined.projection.attribute_codes(lookup.attribute),
        }
    }

    /// The type of the key's values, as the load set it.
    pub(super) fn column_type(&self, rollup: &Rollup) -> ColumnType {
        match self {
            Lookup::KeyPart(part) => rollup.key_type(*part),
            Lookup::Attribute(lookup) => lookup.joined.projection.attribute_type(lookup.attribute),
        }
    }
}

/// Largest number of pre-resolved codes kept without a memo.
const PRE_RESOLVE_LIMIT: usize = 16;

/// Largest number of pre-resolved codes stored inline without a heap buffer.
const FEW_LIMIT: usize = 4;

/// A condition of a filter, either pre-resolved to rollup-key codes or
/// worked out once per code of its key as the ask meets the code.
pub(super) enum ConditionCheck<'s> {
    /// No code in the rollup matches: no cell can pass.
    Impossible,
    /// Exactly one code of a rollup-key part matches.
    Single { part: PartIndex, code: u32 },
    /// Two to four codes of a rollup-key part match, kept inline.
    Few {
        part: PartIndex,
        codes: [u32; FEW_LIMIT],
        len: usize,
    },
    /// Five to [`PRE_RESOLVE_LIMIT`] codes of a rollup-key part match.
    Many { part: PartIndex, codes: Vec<u32> },
    /// Checked lazily per encountered code through a memo.
    Memo(Box<MemoCheck<'s>>),
}

/// Lazy per-code filter state boxed inside [`ConditionCheck::Memo`].
pub(super) struct MemoCheck<'s> {
    lookup: Lookup<'s>,
    /// The values the key may have; copied from the condition, so the
    /// check borrows nothing but the store.
    wanted: Wanted,
    memo: KnownMemo,
}

/// Whether the condition holds, per code of its key: in a list of every
/// code when the ask reads as many cells as there are codes, else in a
/// map of the codes met.
pub(super) enum KnownMemo {
    Dense(Vec<Known>),
    Sparse(FastMap<u32, Known>),
}

impl KnownMemo {
    /// A memo of `codes` codes for an ask of `cells` cells.
    pub(super) fn new(codes: usize, cells: usize) -> KnownMemo {
        // A list of every code costs per value ever seen: only an ask
        // that reads as many cells as there are codes pays for one.
        if codes <= cells {
            KnownMemo::Dense(vec![Known::Unknown; codes])
        } else {
            KnownMemo::Sparse(FastMap::default())
        }
    }

    fn get(&self, code: u32) -> Known {
        match self {
            KnownMemo::Dense(codes) => codes[code as usize],
            KnownMemo::Sparse(map) => match map.get(&code) {
                Some(known) => *known,
                None => Known::Unknown,
            },
        }
    }

    fn set(&mut self, code: u32, known: Known) {
        match self {
            KnownMemo::Dense(codes) => codes[code as usize] = known,
            KnownMemo::Sparse(map) => {
                map.insert(code, known);
            }
        }
    }
}

/// Whether a condition holds for a code, once worked out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Known {
    Unknown,
    Holds,
    Fails,
}

fn known_of(holds: bool) -> Known {
    if holds { Known::Holds } else { Known::Fails }
}

impl<'s> ConditionCheck<'s> {
    /// Builds a check for `lookup` and `wanted`, pre-resolving small
    /// rollup-key filters directly to codes.
    pub(super) fn new(
        lookup: Lookup<'s>,
        wanted: Wanted,
        rollup: &Rollup,
        cells: usize,
    ) -> ConditionCheck<'s> {
        let codes = lookup.bound(rollup);
        if let Lookup::KeyPart(part) = lookup {
            let candidates = wanted.candidate_count();
            if (candidates <= PRE_RESOLVE_LIMIT || (candidates <= codes && candidates <= cells))
                && let Some(matched) = resolve_key_part(part, &wanted, rollup)
            {
                return from_resolved(part, matched);
            }
        }
        ConditionCheck::Memo(Box::new(MemoCheck {
            memo: KnownMemo::new(codes, cells),
            lookup,
            wanted,
        }))
    }

    /// Whether no cell in the rollup can pass this condition.
    pub(super) fn is_impossible(&self) -> bool {
        matches!(self, ConditionCheck::Impossible)
    }

    /// The rollup-key part and sorted matching codes when this check is
    /// pre-resolved to one or more codes.
    pub(super) fn pinned_codes(&self) -> Option<(PartIndex, &[u32])> {
        match self {
            ConditionCheck::Single { part, code } => Some((*part, slice::from_ref(code))),
            ConditionCheck::Few { part, codes, len } => Some((*part, &codes[..*len])),
            ConditionCheck::Many { part, codes } => Some((*part, codes.as_slice())),
            ConditionCheck::Impossible | ConditionCheck::Memo(_) => None,
        }
    }

    /// Zeroes the group of each cell that fails; returns whether any cell
    /// stays kept.
    pub(super) fn pass(&mut self, rollup: &Rollup, cells: &Cells, groups: &mut [u32]) -> bool {
        match self {
            ConditionCheck::Impossible => {
                groups.fill(0);
                false
            }
            ConditionCheck::Single { part, code } => pass_single(cells, *part, *code, groups),
            ConditionCheck::Few { part, codes, len } => {
                pass_codes(cells, *part, &codes[..*len], groups)
            }
            ConditionCheck::Many { part, codes } => pass_codes(cells, *part, codes, groups),
            ConditionCheck::Memo(state) => pass_memo(
                &mut state.lookup,
                &state.wanted,
                &mut state.memo,
                rollup,
                cells,
                groups,
            ),
        }
    }

    /// Whether `cell` passes if this check is pre-resolved.
    fn holds_resolved(&self, cells: &Cells, cell: usize) -> bool {
        match self.pinned_codes() {
            Some((part, codes)) => codes.contains(&cells.code(cell, part)),
            None => false,
        }
    }

    /// Whether `cell` passes in a view that counts each cell once.
    pub(super) fn holds_cell(&mut self, rollup: &Rollup, cells: &Cells, cell: usize) -> bool {
        match self {
            ConditionCheck::Memo(state) => {
                let code = state.lookup.code(rollup, cells, cell);
                memo_holds(&state.lookup, &state.wanted, &mut state.memo, rollup, code)
            }
            resolved => resolved.holds_resolved(cells, cell),
        }
    }

    /// Whether `cell` passes under one join row.
    pub(super) fn holds(
        &mut self,
        rollup: &Rollup,
        cells: &Cells,
        cell: usize,
        row: &JoinRow<'_>,
    ) -> bool {
        match self {
            ConditionCheck::Memo(state) => {
                let code = state.lookup.code_in(cells, cell, row);
                memo_holds(&state.lookup, &state.wanted, &mut state.memo, rollup, code)
            }
            resolved => resolved.holds_resolved(cells, cell),
        }
    }
}

fn memo_holds(
    lookup: &Lookup<'_>,
    wanted: &Wanted,
    memo: &mut KnownMemo,
    rollup: &Rollup,
    code: u32,
) -> bool {
    let mut known = memo.get(code);
    if known == Known::Unknown {
        known = known_of(wanted.holds(lookup.value(rollup, code)));
        memo.set(code, known);
    }
    known == Known::Holds
}

fn pass_single(cells: &Cells, part: PartIndex, target: u32, groups: &mut [u32]) -> bool {
    let mut any_kept = false;
    for (cell, group) in groups.iter_mut().enumerate() {
        if *group == 0 {
            continue;
        }
        if cells.code(cell, part) == target {
            any_kept = true;
        } else {
            *group = 0;
        }
    }
    any_kept
}

fn pass_codes(cells: &Cells, part: PartIndex, targets: &[u32], groups: &mut [u32]) -> bool {
    let mut any_kept = false;
    for (cell, group) in groups.iter_mut().enumerate() {
        if *group == 0 {
            continue;
        }
        if targets.contains(&cells.code(cell, part)) {
            any_kept = true;
        } else {
            *group = 0;
        }
    }
    any_kept
}

fn pass_memo(
    lookup: &mut Lookup<'_>,
    wanted: &Wanted,
    memo: &mut KnownMemo,
    rollup: &Rollup,
    cells: &Cells,
    groups: &mut [u32],
) -> bool {
    let mut any_kept = false;
    for (cell, group) in groups.iter_mut().enumerate() {
        if *group == 0 {
            continue;
        }
        let code = lookup.code(rollup, cells, cell);
        if memo_holds(lookup, wanted, memo, rollup, code) {
            any_kept = true;
        } else {
            *group = 0;
        }
    }
    any_kept
}

fn push_if_found(
    rollup: &Rollup,
    part: PartIndex,
    datum: &Datum,
    matched: &mut Vec<u32>,
) -> Option<()> {
    if let Some(code) = rollup.code_of(part, datum) {
        if matched.len() == PRE_RESOLVE_LIMIT {
            return None;
        }
        matched.push(code);
    }
    Some(())
}

/// Resolves every candidate value in `wanted` against `part`'s codes in
/// `rollup`; returns `None` when more than [`PRE_RESOLVE_LIMIT`] match.
fn resolve_key_part(part: PartIndex, wanted: &Wanted, rollup: &Rollup) -> Option<Vec<u32>> {
    let mut matched = Vec::new();
    for &number in &wanted.ints {
        push_if_found(rollup, part, &Datum::Int(number), &mut matched)?;
    }
    for text in &wanted.texts {
        let datum = Datum::Text(Arc::from(text.as_str()));
        push_if_found(rollup, part, &datum, &mut matched)?;
    }
    for &days in &wanted.dates {
        push_if_found(rollup, part, &Datum::Date(days), &mut matched)?;
    }
    for &uuid in &wanted.uuids {
        push_if_found(rollup, part, &Datum::Uuid(uuid), &mut matched)?;
    }
    for (index, &flag) in wanted.bools.iter().enumerate() {
        if flag {
            push_if_found(rollup, part, &Datum::Bool(index == 1), &mut matched)?;
        }
    }
    // Sort so probe order stays identical across windowed passes.
    matched.sort_unstable();
    Some(matched)
}

fn from_resolved(part: PartIndex, matched: Vec<u32>) -> ConditionCheck<'static> {
    match matched.len() {
        0 => ConditionCheck::Impossible,
        1 => ConditionCheck::Single {
            part,
            code: matched[0],
        },
        2..=FEW_LIMIT => {
            let mut codes = [0; FEW_LIMIT];
            codes[..matched.len()].copy_from_slice(&matched);
            ConditionCheck::Few {
                part,
                codes,
                len: matched.len(),
            }
        }
        _ => ConditionCheck::Many {
            part,
            codes: matched,
        },
    }
}

/// A condition's values, by kind, each found in one hash: matching a key
/// value against a list of 340,000 one by one took 45 s under the read
/// lock. As SQL's `=`: a value matches a literal of its own kind, and a
/// null matches nothing.
/// A text literal is wanted as text, and as the date or uuid it spells,
/// if any: the column's type, checked before, says which a value is.
#[derive(Default)]
pub(super) struct Wanted {
    ints: FastSet<i64>,
    texts: FastSet<String>,
    dates: FastSet<i32>,
    uuids: FastSet<[u8; 16]>,
    bools: [bool; 2],
}

impl Wanted {
    /// The values `values` lists, each once.
    pub(super) fn new(values: &[Literal]) -> Wanted {
        let mut wanted = Wanted::default();
        for value in values {
            match value {
                Literal::Int(number) => {
                    wanted.ints.insert(*number);
                }
                Literal::Text(text) => {
                    if let Some(days) = parse_date(text) {
                        wanted.dates.insert(days);
                    }
                    if let Some(uuid) = parse_uuid(text) {
                        wanted.uuids.insert(uuid);
                    }
                    wanted.texts.insert(text.clone());
                }
                Literal::Bool(flag) => wanted.bools[usize::from(*flag)] = true,
                // No key Straum filters on holds one; the ask was refused.
                Literal::Decimal { .. } => {}
            }
        }
        wanted
    }

    /// Keeps only the values `other` wants too: two conditions on one key
    /// both hold for those alone.
    pub(super) fn keep_shared(&mut self, other: &Wanted) {
        self.ints.retain(|number| other.ints.contains(number));
        self.texts.retain(|text| other.texts.contains(text));
        self.dates.retain(|days| other.dates.contains(days));
        self.uuids.retain(|uuid| other.uuids.contains(uuid));
        for (kept, also) in self.bools.iter_mut().zip(other.bools) {
            *kept &= also;
        }
    }

    /// How many distinct candidate values `self` may match.
    fn candidate_count(&self) -> usize {
        self.ints.len()
            + self.texts.len()
            + self.dates.len()
            + self.uuids.len()
            + usize::from(self.bools[0])
            + usize::from(self.bools[1])
    }

    /// Whether `value` is one of the values wanted.
    fn holds(&self, value: &Datum) -> bool {
        match value {
            Datum::Null => false,
            Datum::Bool(flag) => self.bools[usize::from(*flag)],
            Datum::Int(number) => self.ints.contains(number),
            Datum::Text(text) => self.texts.contains(&**text),
            Datum::Date(days) => self.dates.contains(days),
            Datum::Uuid(uuid) => self.uuids.contains(uuid),
        }
    }
}

/// Whether any check in `checks` is unsatisfiable.
pub(super) fn has_impossible(checks: &[ConditionCheck<'_>]) -> bool {
    for check in checks {
        if check.is_impossible() {
            return true;
        }
    }
    false
}

/// Whether `cell` passes every check in a view that counts each cell once.
pub(super) fn all_hold_cell(
    checks: &mut [ConditionCheck<'_>],
    rollup: &Rollup,
    cells: &Cells,
    cell: usize,
) -> bool {
    for check in checks {
        if !check.holds_cell(rollup, cells, cell) {
            return false;
        }
    }
    true
}

/// Whether `cell` passes every check under one join row.
pub(super) fn all_hold(
    checks: &mut [ConditionCheck<'_>],
    rollup: &Rollup,
    cells: &Cells,
    cell: usize,
    row: &JoinRow<'_>,
) -> bool {
    for check in checks {
        if !check.holds(rollup, cells, cell, row) {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// Each value matches a literal of its own kind, a null nothing, and a
    /// list of any length is one hash away.
    #[test]
    fn a_value_is_wanted_as_sql_equals_says() {
        let mut values = Vec::new();
        for number in 0..340_000 {
            values.push(Literal::Int(number * 2));
        }
        values.extend([
            Literal::Text("cab".into()),
            Literal::Text("cab".into()),
            Literal::Bool(false),
            Literal::Decimal { units: 7, scale: 0 },
        ]);
        let wanted = Wanted::new(&values);
        for (value, holds) in [
            (Datum::Int(0), true),
            (Datum::Int(679_998), true),
            (Datum::Int(7), false),
            (Datum::Int(680_000), false),
            (Datum::Text(Arc::from("cab")), true),
            (Datum::Text(Arc::from("Cab")), false),
            (Datum::Bool(false), true),
            (Datum::Bool(true), false),
            (Datum::Null, false),
        ] {
            assert_eq!(wanted.holds(&value), holds, "{value:?}");
        }
        let none = Wanted::new(&[]);
        assert!(!none.holds(&Datum::Int(0)) && !none.holds(&Datum::Bool(false)));
    }

    /// A text literal finds the date or uuid it spells, and only that.
    #[test]
    fn a_date_or_uuid_is_wanted_by_its_text() {
        let uuid = "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11";
        let mut wanted = Wanted::new(&[
            Literal::Text("2000-01-02".into()),
            Literal::Text(uuid.into()),
            Literal::Text("infinity".into()),
        ]);
        let mut bytes = [0; 16];
        bytes[0] = 0xa0;
        let found = parse_uuid(uuid).unwrap();
        for (value, holds) in [
            (Datum::Date(1), true),
            (Datum::Date(i32::MAX), true),
            (Datum::Date(0), false),
            (Datum::Date(i32::MIN), false),
            (Datum::Uuid(found), true),
            (Datum::Uuid(bytes), false),
            (Datum::Text(Arc::from("2000-01-02")), true),
        ] {
            assert_eq!(wanted.holds(&value), holds, "{value:?}");
        }
        wanted.keep_shared(&Wanted::new(&[Literal::Text("2000-01-02".into())]));
        assert!(wanted.holds(&Datum::Date(1)));
        assert!(!wanted.holds(&Datum::Date(i32::MAX)));
        assert!(!wanted.holds(&Datum::Uuid(found)));
    }

    fn single_key_rollup() -> Rollup {
        use crate::aggregate::Aggregate;
        use crate::identifier::Identifier;
        use crate::spec::{ByKey, Fact, Measure, Table, Time};
        use crate::width::Width;

        let name = |text: &str| Identifier::new(text).expect("valid identifier");
        let fact = Fact {
            as_text: Vec::new(),
            name: name("trips"),
            table: Table {
                schema: name("public"),
                name: name("trips"),
            },
            time: Time {
                column: name("at"),
                width: Width { seconds: 900 },
                wider: Vec::new(),
                retained: Vec::new(),
                name: name("bucket"),
            },
            refs: Vec::new(),
            by_keys: vec![ByKey::Column {
                column: name("pay"),
                name: name("pay"),
            }],
            filter: Vec::new(),
            measures: vec![Measure {
                name: name("trips"),
                aggregate: Aggregate::Count,
                filter: Vec::new(),
            }],
        };
        Rollup::new(&fact)
    }

    #[test]
    fn condition_check_covers_impossible_resolved_and_memo_paths() {
        let mut rollup = single_key_rollup();
        for pay in 0..20_i64 {
            rollup.add(&[Datum::Int(0), Datum::Int(pay)]).unwrap();
        }
        let cells = rollup
            .buckets(crate::rollup::LevelIndex(0))
            .get(&Some(0))
            .unwrap();
        let part = PartIndex(0);
        let empty_row: JoinRow<'_> = Vec::new();

        // Impossible check clears all groups and rejects every cell.
        let mut impossible = ConditionCheck::new(
            Lookup::KeyPart(part),
            Wanted::new(&[Literal::Int(999)]),
            &rollup,
            cells.len(),
        );
        assert!(impossible.is_impossible());
        assert!(impossible.pinned_codes().is_none());
        let mut groups = vec![1; cells.len()];
        assert!(!impossible.pass(&rollup, cells, &mut groups));
        assert!(groups.iter().all(|&group| group == 0));
        assert!(!impossible.holds_cell(&rollup, cells, 0));
        assert!(!impossible.holds(&rollup, cells, 0, &empty_row));

        // Single, Few, Many, and Memo checks all agree across holds_cell and holds.
        let cases = [
            vec![Literal::Int(3)],
            vec![Literal::Int(1), Literal::Int(5), Literal::Int(9)],
            (0..8_i64).map(Literal::Int).collect(),
            (0..18_i64).map(Literal::Int).collect(),
        ];
        for literals in cases {
            let mut check = ConditionCheck::new(
                Lookup::KeyPart(part),
                Wanted::new(&literals),
                &rollup,
                cells.len(),
            );
            let mut matched = 0;
            for cell in 0..cells.len() {
                let once = check.holds_cell(&rollup, cells, cell);
                let joined = check.holds(&rollup, cells, cell, &empty_row);
                assert_eq!(once, joined);
                matched += usize::from(once);
            }
            assert_eq!(matched, literals.len());
        }
    }

    #[test]
    fn resolve_key_part_bails_past_limit_across_value_kinds() {
        let mut rollup = single_key_rollup();
        let mut text_lits = Vec::new();
        let mut date_lits = Vec::new();
        let mut uuid_lits = Vec::new();
        for index in 0..=PRE_RESOLVE_LIMIT {
            let label = format!("k{index}");
            rollup
                .add(&[Datum::Int(0), Datum::Text(Arc::from(label.as_str()))])
                .unwrap();
            text_lits.push(Literal::Text(label));

            let day = i32::try_from(index + 1).unwrap();
            let date_text = format!("2000-01-{:02}", index + 2);
            rollup.add(&[Datum::Int(0), Datum::Date(day)]).unwrap();
            date_lits.push(Literal::Text(date_text));

            let uuid_text = format!("a0eebc99-9c0b-4ef8-bb6d-{index:012x}");
            let uuid = parse_uuid(&uuid_text).unwrap();
            rollup.add(&[Datum::Int(0), Datum::Uuid(uuid)]).unwrap();
            uuid_lits.push(Literal::Text(uuid_text));
        }
        rollup.add(&[Datum::Int(0), Datum::Bool(true)]).unwrap();

        let part = PartIndex(0);
        assert!(resolve_key_part(part, &Wanted::new(&text_lits), &rollup).is_none());
        assert!(resolve_key_part(part, &Wanted::new(&date_lits), &rollup).is_none());
        assert!(resolve_key_part(part, &Wanted::new(&uuid_lits), &rollup).is_none());
        let bool_codes = resolve_key_part(part, &Wanted::new(&[Literal::Bool(true)]), &rollup);
        assert_eq!(bool_codes.map(|codes| codes.len()), Some(1));
    }
}
