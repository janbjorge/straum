//! Bound cells: a second rollup of a fact whose joins all read fact
//! columns, keyed by the dim columns' values instead of the join
//! columns, so an ask reads no projection (ADR-0006). A fact
//! row reaches them through its join rows: per join, the dim row its key
//! finds now. A keyed bucket is poured in whole when a dim is replaced.

use crate::identifier::Identifier;
use crate::projection::{AttributeIndex, Projection};
use crate::rollup::{Cells, ColumnIndex, Direction, LevelBucket, PartIndex, Rollup, RowError};
use crate::spec::{Fact, Ref, RefKind, Spec, Via};
use crate::value::Datum;

use super::{CHECKED, DimIndex, dim_index, position_of};

/// A fact's bound cells and how a row of the fact reaches them: each
/// ref's dim, where in the row its key is, and which of the dim's
/// attributes it reads.
#[derive(Debug)]
pub(super) struct Bound {
    pub(super) rollup: Rollup,
    pub(super) refs: Vec<BoundRef>,
    /// Columns of a bound row: the fact's, then the attributes.
    pub(super) width: usize,
    /// Leading parts of the bound key: the `by` keys, before the attributes.
    by_parts: usize,
    /// The bound rows of one streamed row, kept between rows so that a
    /// row allocates none; `Store::bind` takes it for the length of a row.
    pub(super) scratch: Vec<Datum>,
}

/// One ref of a fact with bound cells, as positions into the fact row,
/// the keyed rollup key and the dim.
#[derive(Debug)]
pub(super) struct BoundRef {
    pub(super) dim: DimIndex,
    kind: RefKind,
    /// Positions in a fact row, in the dim's key order.
    via: Vec<ColumnIndex>,
    /// The keyed rollup-key part of each of `via`.
    via_parts: Vec<PartIndex>,
    /// The dim's attributes, in the order the ref reads them.
    pub(super) attributes: Vec<AttributeIndex>,
}

/// A join row: one way a cell's joins resolve, per ref the dim row
/// matched, or none for a left join with no match and for a semi or anti
/// join, which keep no row.
// Borrows the projections' rows: an ask makes many join rows, and a copy
// of each dim row would cost more than the ask.
pub(super) type JoinRow<'s> = Vec<Option<&'s [u32]>>;

/// The attribute rows one dim key held, used in place of the projection.
// Borrows the key and the rows of the change at hand, for that change only.
#[derive(Clone, Copy)]
pub(super) struct Overlay<'a> {
    pub(super) dim: DimIndex,
    pub(super) key: &'a [Datum],
    pub(super) rows: &'a [Box<[u32]>],
}

/// Where a ref's via key is read: a fact row, or the codes of a keyed
/// cell.
// Borrows the row or the cell for one read of its via keys.
#[derive(Clone, Copy)]
enum ViaSource<'a> {
    Row(&'a [Datum]),
    Cell {
        keyed: &'a Rollup,
        cell: KeyedCell<'a>,
    },
}

/// One dim key as the codes a keyed cell holds it by, through one ref:
/// comparing codes spares looking each cell's values up.
pub(super) struct KeyCodes(Vec<PartCode>);

/// The code a dim key's value goes by in one rollup-key part.
struct PartCode {
    part: PartIndex,
    code: u32,
}

/// Whether `cell` joins the key through any ref of `codes`.
pub(super) fn cell_holds(cell: KeyedCell<'_>, codes: &[KeyCodes]) -> bool {
    for key in codes {
        if key.held_by(cell) {
            return true;
        }
    }
    false
}

/// A cell of a keyed bucket: where it lies among the bucket's cells.
#[derive(Clone, Copy)]
pub(super) struct KeyedCell<'c> {
    // Borrows the bucket's cells, which are the bulk of the store.
    pub(super) cells: &'c Cells,
    pub(super) cell: usize,
}

impl BoundRef {
    fn new(spec: &Spec, keyed: &Rollup, columns: &[Identifier], reference: &Ref) -> BoundRef {
        let dim = dim_index(spec, reference.dim.as_str()).expect(CHECKED);
        let mut via = Vec::with_capacity(reference.via.len());
        for column in &reference.via {
            let Via::Fact(column) = column else {
                unreachable!("every ref is direct");
            };
            via.push(ColumnIndex(position_of(columns, column)));
        }
        let mut via_parts = Vec::with_capacity(via.len());
        for column in &via {
            via_parts.push(keyed.part_of_column(*column).expect(CHECKED));
        }
        let dim_attributes = &spec.dims()[dim.0].attributes;
        let mut attributes = Vec::with_capacity(reference.reads.len());
        for read in &reference.reads {
            attributes.push(AttributeIndex(position_of(dim_attributes, &read.column)));
        }
        BoundRef {
            dim,
            kind: reference.kind,
            via,
            via_parts,
            attributes,
        }
    }

    /// The rows of this ref's dim under `via`, or the overlay's rows when
    /// it stands in for that key.
    // The rows borrow the projections or the overlay, so both share `'a`.
    fn matched<'a>(
        &self,
        projections: &'a [Projection],
        via: &[Datum],
        overlay: Option<Overlay<'a>>,
    ) -> &'a [Box<[u32]>] {
        if let Some(overlay) = overlay
            && overlay.dim == self.dim
            && overlay.key == via
        {
            return overlay.rows;
        }
        projections[self.dim.0].matches(via)
    }

    /// The codes `key` goes by in this ref's via parts, or `None` if a
    /// part never met its value: then no cell joins `key` through it.
    fn key_codes(&self, keyed: &Rollup, key: &[Datum]) -> Option<KeyCodes> {
        if self.via.len() != key.len() {
            return None;
        }
        let mut codes = Vec::with_capacity(key.len());
        for (&part, datum) in self.via_parts.iter().zip(key) {
            let code = keyed.code_of(part, datum)?;
            codes.push(PartCode { part, code });
        }
        Some(KeyCodes(codes))
    }
}

impl KeyCodes {
    /// Whether `cell` holds these codes.
    fn held_by(&self, cell: KeyedCell<'_>) -> bool {
        for part_code in &self.0 {
            if cell.cells.code(cell.cell, part_code.part) != part_code.code {
                return false;
            }
        }
        true
    }
}

impl Bound {
    /// A fact's bound cells, when it should keep them.
    pub(super) fn new(spec: &Spec, fact: &Fact, keyed: &Rollup) -> Option<Bound> {
        if fact.refs.is_empty() || !fact.is_direct() || !fact.vias_add_parts() {
            return None;
        }
        let columns = fact.columns();
        let mut refs = Vec::with_capacity(fact.refs.len());
        for reference in &fact.refs {
            refs.push(BoundRef::new(spec, keyed, &columns, reference));
        }
        Some(Bound {
            rollup: Rollup::bound(fact),
            refs,
            width: columns.len() + fact.attributes().len(),
            by_parts: fact.by_parts().len(),
            scratch: Vec::new(),
        })
    }

    /// Appends to `out` one bound row per join row the refs resolve `row` to
    /// through the projections as they are now: the row, then the
    /// attributes read, null where a left join finds none.
    pub(super) fn rows(&self, projections: &[Projection], row: &[Datum], out: &mut Vec<Datum>) {
        let mark = out.len();
        if !self.rows_direct(projections, row, out) {
            out.truncate(mark);
            self.rows_expanded(projections, row, out);
        }
    }

    /// [`rows`] for a row whose refs each find at most one dim row: it makes
    /// at most one bound row, and allocates no join rows. Returns `false` at
    /// the first ref that finds more, with `out` part written.
    fn rows_direct(&self, projections: &[Projection], row: &[Datum], out: &mut Vec<Datum>) -> bool {
        let mark = out.len();
        out.extend_from_slice(row);
        // Only a composite via key needs a buffer; a lone column is read in place.
        let mut composite: Vec<Datum> = Vec::new();
        for reference in &self.refs {
            let projection = &projections[reference.dim.0];
            let matches = if let [column] = reference.via.as_slice() {
                projection.matches(std::slice::from_ref(&row[column.0]))
            } else {
                composite.clear();
                for column in &reference.via {
                    composite.push(row[column.0].clone());
                }
                projection.matches(&composite)
            };
            let found = match (reference.kind, matches) {
                (_, [_, _, ..]) => return false,
                // A join that keeps no row for this key: the row has no bound row.
                (RefKind::Inner | RefKind::Semi, []) | (RefKind::Anti, [_]) => {
                    out.truncate(mark);
                    return true;
                }
                (RefKind::Left | RefKind::Inner, [one]) => Some(&**one),
                (RefKind::Left, []) | (RefKind::Semi | RefKind::Anti, _) => None,
            };
            for &attribute in &reference.attributes {
                out.push(projection.value_in(attribute, found).clone());
            }
        }
        true
    }

    /// [`rows`] by expanding the join rows, as many as the refs find.
    fn rows_expanded(&self, projections: &[Projection], row: &[Datum], out: &mut Vec<Datum>) {
        let via_keys = self.via_keys(ViaSource::Row(row));
        for join_row in self.join_rows(projections, &via_keys, None) {
            out.extend_from_slice(row);
            for (reference, found) in self.refs.iter().zip(&join_row) {
                let projection = &projections[reference.dim.0];
                for &attribute in &reference.attributes {
                    out.push(projection.value_in(attribute, *found).clone());
                }
            }
        }
    }

    /// Each ref's via key, read from `source`.
    fn via_keys(&self, source: ViaSource<'_>) -> Vec<Vec<Datum>> {
        let mut via_keys = Vec::with_capacity(self.refs.len());
        for reference in &self.refs {
            let mut via_key = Vec::with_capacity(reference.via.len());
            for (column, &part) in reference.via.iter().zip(&reference.via_parts) {
                let value = match source {
                    ViaSource::Row(row) => &row[column.0],
                    ViaSource::Cell { keyed, cell } => {
                        keyed.value(part, cell.cells.code(cell.cell, part))
                    }
                };
                via_key.push(value.clone());
            }
            via_keys.push(via_key);
        }
        via_keys
    }

    /// The join rows the refs resolve `via_keys` to. `overlay` stands in
    /// for one dim key, so a change can expand the rows it held before the
    /// projection moved.
    // The join rows borrow from the projections or the overlay, whichever
    // they came from, so both share one lifetime.
    fn join_rows<'a>(
        &self,
        projections: &'a [Projection],
        via_keys: &[Vec<Datum>],
        overlay: Option<Overlay<'a>>,
    ) -> Vec<JoinRow<'a>> {
        let mut joined: Vec<JoinRow<'a>> = vec![Vec::new()];
        for (reference, via) in self.refs.iter().zip(via_keys) {
            let matches = reference.matched(projections, via, overlay);
            let mut next = Vec::new();
            for join_row in &joined {
                keep(reference.kind, matches, join_row, &mut next);
            }
            joined = next;
        }
        joined
    }

    /// Whether a ref reads `dim`.
    pub(super) fn reads(&self, dim: DimIndex) -> bool {
        for reference in &self.refs {
            if reference.dim == dim {
                return true;
            }
        }
        false
    }

    /// The codes `key` of `dim` goes by in a cell, one per ref of `dim`
    /// whose via parts met it. Empty when no cell can join `key`.
    pub(super) fn key_codes(&self, keyed: &Rollup, dim: DimIndex, key: &[Datum]) -> Vec<KeyCodes> {
        let mut found = Vec::new();
        for reference in &self.refs {
            if reference.dim != dim {
                continue;
            }
            if let Some(codes) = reference.key_codes(keyed, key) {
                found.push(codes);
            }
        }
        found
    }

    /// Moves every cell of a keyed bucket into the bound cells its
    /// joins resolve to now, at the same level.
    pub(super) fn pour(
        &mut self,
        keyed: &Rollup,
        projections: &[Projection],
        at: LevelBucket,
        cells: &Cells,
    ) -> Result<(), RowError> {
        for cell in 0..cells.len() {
            let count = cells.rows().get(cell);
            let keyed_cell = KeyedCell { cells, cell };
            for key in &self.keys(keyed, keyed_cell, projections, None) {
                (self.rollup).adjust(at, key, count, cells.states(), cell, Direction::Add)?;
            }
        }
        Ok(())
    }

    /// The bound-key codes of each join row `cell` resolves to. `overlay`
    /// supplies one key's rows; `None` reads the projections as they are.
    pub(super) fn keys(
        &mut self,
        keyed: &Rollup,
        cell: KeyedCell<'_>,
        projections: &[Projection],
        overlay: Option<Overlay<'_>>,
    ) -> Vec<Vec<u32>> {
        let via_keys = self.via_keys(ViaSource::Cell { keyed, cell });
        let join_rows = self.join_rows(projections, &via_keys, overlay);
        let mut keys = Vec::with_capacity(join_rows.len());
        for join_row in &join_rows {
            keys.push(self.key(keyed, cell, projections, join_row));
        }
        keys
    }

    /// The bound-key codes of one join row of `cell`: its `by` key
    /// values, then the attributes the join row found.
    fn key(
        &mut self,
        keyed: &Rollup,
        cell: KeyedCell<'_>,
        projections: &[Projection],
        join_row: &JoinRow<'_>,
    ) -> Vec<u32> {
        let mut key = Vec::with_capacity(self.by_parts + join_row.len());
        for part in 0..self.by_parts {
            let part = PartIndex(part);
            let datum = keyed.value(part, cell.cells.code(cell.cell, part));
            key.push(self.rollup.code_part(part, datum));
        }
        let mut part = self.by_parts;
        for (reference, found) in self.refs.iter().zip(join_row) {
            for &attribute in &reference.attributes {
                let datum = projections[reference.dim.0].value_in(attribute, *found);
                key.push(self.rollup.code_part(PartIndex(part), datum));
                part += 1;
            }
        }
        key
    }
}

/// What a join of `kind` keeps of `row`, a join row the refs before it
/// resolved, given the dim rows `matches` under its key: pushed onto
/// `next` once per row kept, as SQL's join kinds repeat or drop a row.
// The rows kept borrow what `row` and `matches` borrow, hence one lifetime.
pub(super) fn keep<'s>(
    kind: RefKind,
    matches: &'s [Box<[u32]>],
    row: &JoinRow<'s>,
    next: &mut Vec<JoinRow<'s>>,
) {
    match kind {
        RefKind::Left if matches.is_empty() => next.push(extended(row, None)),
        RefKind::Left | RefKind::Inner => {
            for found in matches {
                next.push(extended(row, Some(found)));
            }
        }
        // A semi join keeps the row when the key finds one, an anti join
        // when it finds none.
        RefKind::Semi | RefKind::Anti => {
            if matches.is_empty() == (kind == RefKind::Anti) {
                next.push(extended(row, None));
            }
        }
    }
}

/// `row` with one more ref's dim row, or none.
// The new row borrows what `row` and `found` borrow, hence one lifetime.
fn extended<'s>(row: &JoinRow<'s>, found: Option<&'s [u32]>) -> JoinRow<'s> {
    let mut row = row.clone();
    row.push(found);
    row
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aggregate::Aggregate;
    use crate::spec::{Attribute, Dim, Measure, Table, Time};
    use crate::store::Store;
    use crate::value::ColumnType;
    use crate::width::Width;

    const KINDS: [RefKind; 4] = [RefKind::Left, RefKind::Inner, RefKind::Semi, RefKind::Anti];
    /// Dim keys run from 0 to 2; a fact row may name 3, which no dim has.
    const KEYS: i64 = 3;

    fn name(text: &str) -> Identifier {
        Identifier::new(text).expect("valid identifier")
    }

    fn table(text: &str) -> Table {
        Table {
            schema: name("public"),
            name: name(text),
        }
    }

    /// How many rows dim `dim` holds under the key fact row (a, b) joins
    /// it by: none, one, or two. The four refs join on a, on a and b
    /// together, on b, and on a again.
    fn rows_of(dim: usize, key_a: i64, key_b: i64) -> usize {
        // Only the columns a dim is joined on count.
        let (key_a, key_b) = match dim {
            0 | 3 => (key_a, 0),
            2 => (0, key_b),
            _ => (key_a, key_b),
        };
        if key_a >= KEYS || key_b >= KEYS {
            return 0;
        }
        let count = match dim {
            0 => key_a,
            1 => key_a + key_b,
            2 => key_b + 1,
            _ => key_a + 2,
        };
        usize::try_from(count % 3).unwrap()
    }

    /// The fact columns, of (at, a, b), that ref `dim` joins on.
    fn via_of(dim: usize) -> Vec<Via> {
        let fact = |column: &str| Via::Fact(name(column));
        match dim {
            0 | 3 => vec![fact("a")],
            1 => vec![fact("a"), fact("b")],
            _ => vec![fact("b")],
        }
    }

    fn reads(kind: RefKind) -> bool {
        matches!(kind, RefKind::Left | RefKind::Inner)
    }

    /// A store of four refs of the kinds given, over dims with none, one
    /// or two rows a key, one dim keyed by two columns.
    fn store_of(kinds: [RefKind; 4]) -> Store {
        let names = ["da", "db", "dc", "dd"];
        let mut dims = Vec::new();
        let mut refs = Vec::new();
        for (dim, kind) in kinds.into_iter().enumerate() {
            let key = match dim {
                1 => vec![name("a"), name("b")],
                _ => vec![name("k")],
            };
            dims.push(Dim {
                name: name(names[dim]),
                table: table(names[dim]),
                key,
                attributes: if reads(kind) { vec![name("v")] } else { vec![] },
                as_text: Vec::new(),
            });
            refs.push(Ref {
                alias: name(names[dim]),
                dim: name(names[dim]),
                kind,
                via: via_of(dim),
                reads: if reads(kind) {
                    let read = Attribute {
                        name: name(&format!("v{dim}")),
                        column: name("v"),
                    };
                    vec![read]
                } else {
                    vec![]
                },
            });
        }
        let fact = fact_of(refs);
        let mut store = Store::new(Spec::new(dims, vec![fact]).expect("a valid spec"));
        let int = ColumnType::Int;
        let time = ColumnType::Time { zoned: true };
        store.set_types("orders", &[time, int, int]).unwrap();
        fill(&mut store, kinds);
        store
    }

    /// The fact of four refs, counting rows by none of its keys.
    fn fact_of(refs: Vec<Ref>) -> Fact {
        Fact {
            as_text: Vec::new(),
            name: name("orders"),
            table: table("orders"),
            time: Time {
                column: name("at"),
                width: Width { seconds: 900 },
                wider: Vec::new(),
                retained: Vec::new(),
                name: name("bucket"),
            },
            refs,
            by_keys: Vec::new(),
            measures: vec![Measure {
                name: name("n"),
                aggregate: Aggregate::Count,
                filter: Vec::new(),
            }],
            filter: Vec::new(),
        }
    }

    /// Types the dims and loads their rows.
    fn fill(store: &mut Store, kinds: [RefKind; 4]) {
        let names = ["da", "db", "dc", "dd"];
        let int = ColumnType::Int;
        for (dim, kind) in kinds.into_iter().enumerate() {
            let mut types = vec![int; if dim == 1 { 2 } else { 1 }];
            types.extend(reads(kind).then_some(int));
            store.set_types(names[dim], &types).unwrap();
            for key_a in 0..KEYS {
                for key_b in 0..KEYS {
                    // Each dim key once: dims 0 and 3 read a, dim 2 reads b.
                    let (key, once) = match dim {
                        1 => (vec![Datum::Int(key_a), Datum::Int(key_b)], true),
                        2 => (vec![Datum::Int(key_b)], key_a == 0),
                        _ => (vec![Datum::Int(key_a)], key_b == 0),
                    };
                    if !once {
                        continue;
                    }
                    for copy in 0..rows_of(dim, key_a, key_b) {
                        let mut row = key.clone();
                        if reads(kind) {
                            row.push(Datum::Int(value_of(dim, key_a, key_b, copy)));
                        }
                        store.add_row(names[dim], &row).unwrap();
                    }
                }
            }
        }
    }

    /// The attribute of the `copy`th row of dim `dim` under key (a, b).
    fn value_of(dim: usize, key_a: i64, key_b: i64, copy: usize) -> i64 {
        1000 * i64::try_from(dim).unwrap() + 100 * key_b + 10 * key_a + i64::try_from(copy).unwrap()
    }

    /// How many bound rows fact row (a, b) makes, as SQL's join kinds
    /// repeat or drop it: the product, over the refs, of what each keeps.
    fn expected_rows(kinds: [RefKind; 4], key_a: i64, key_b: i64) -> usize {
        let mut count = 1;
        for (dim, kind) in kinds.into_iter().enumerate() {
            let matched = rows_of(dim, key_a, key_b);
            count *= match kind {
                RefKind::Left => matched.max(1),
                RefKind::Inner => matched,
                RefKind::Semi => usize::from(matched > 0),
                RefKind::Anti => usize::from(matched == 0),
            };
        }
        count
    }

    /// For each of the 256 kinds the four refs take, and each fact row, the
    /// bound rows equal those the expanded join rows make, as many as
    /// SQL makes, with the start of `out` left alone. Rows that expand and
    /// rows that do not both occur.
    #[test]
    fn bound_rows_match_the_expanded_join_rows() {
        let (mut direct, mut expanded) = (0, 0);
        for first in KINDS {
            for second in KINDS {
                for third in KINDS {
                    for fourth in KINDS {
                        let kinds = [first, second, third, fourth];
                        let store = store_of(kinds);
                        let bound = store.bound[0].as_ref().expect("bound cells");
                        for key_a in 0..=KEYS {
                            for key_b in 0..=KEYS {
                                let row = [Datum::Int(0), Datum::Int(key_a), Datum::Int(key_b)];
                                let mut want = vec![Datum::Bool(true)];
                                bound.rows_expanded(&store.projections, &row, &mut want);
                                let mut got = vec![Datum::Bool(true)];
                                bound.rows(&store.projections, &row, &mut got);
                                assert_eq!(got, want, "{kinds:?} key_a={key_a} key_b={key_b}");
                                let rows = (got.len() - 1) / bound.width;
                                assert_eq!(
                                    rows,
                                    expected_rows(kinds, key_a, key_b),
                                    "{kinds:?} {key_a} {key_b}"
                                );
                                if bound.rows_direct(&store.projections, &row, &mut Vec::new()) {
                                    direct += 1;
                                } else {
                                    expanded += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        assert!(direct > 0 && expanded > 0, "{direct} {expanded}");
    }

    /// A left join with no match gives null for its attribute, a semi
    /// join that matches twice keeps the row once and adds nothing, and
    /// the composite key of the second ref finds none.
    #[test]
    fn a_left_join_with_no_match_gives_null() {
        let kinds = [RefKind::Left, RefKind::Left, RefKind::Left, RefKind::Semi];
        let store = store_of(kinds);
        let bound = store.bound[0].as_ref().unwrap();
        // For a = 0, b = 0: da and db find none; dc finds one row; dd finds
        // two, which the semi join keeps once.
        let row = [Datum::Int(7), Datum::Int(0), Datum::Int(0)];
        let mut out = Vec::new();
        bound.rows(&store.projections, &row, &mut out);
        let expected = [
            Datum::Int(7),
            Datum::Int(0),
            Datum::Int(0),
            Datum::Null,
            Datum::Null,
            Datum::Int(value_of(2, 0, 0, 0)),
        ];
        assert_eq!(out, expected);
    }

    /// A key no dim row holds drops the row of an inner join, whatever
    /// the refs after it find, and `out` keeps what it held.
    #[test]
    fn an_unmatched_inner_join_drops_the_row() {
        let kinds = [RefKind::Inner, RefKind::Left, RefKind::Left, RefKind::Left];
        let store = store_of(kinds);
        let bound = store.bound[0].as_ref().unwrap();
        let row = [Datum::Int(0), Datum::Int(KEYS), Datum::Int(0)];
        let mut out = vec![Datum::Null];
        bound.rows(&store.projections, &row, &mut out);
        assert_eq!(out, vec![Datum::Null]);
    }
}
