//! Bound cells: a second rollup of a fact, kept when a join column is a
//! rollup-key part that no `by` key is. Their keys are the dim columns'
//! values and not the join columns, so an ask reads no projection
//! (ADR-0006). A fact row reaches them through its join row: per join,
//! the dim row its key finds now. A keyed bucket is poured in whole when a
//! dim is replaced.

use std::slice;

use crate::direction::Direction;
use crate::identifier::Identifier;
use crate::projection::{AttributeIndex, Projection};
use crate::rollup::{Cells, ColumnIndex, LevelBucket, PartIndex, Rollup};
use crate::spec::{Fact, Ref, RefKind, Spec};
use crate::value::Datum;

use super::{CHECKED, DimIndex, dim_index, position_of};

/// A fact's bound cells and how a row of the fact reaches them: each
/// ref's dim, where in the row its key is, and which of the dim's
/// attributes it reads.
#[derive(Debug)]
pub(super) struct Bound {
    pub(super) rollup: Rollup,
    pub(super) refs: Vec<BoundRef>,
    /// Leading parts of the bound key: the `by` keys, before the attributes.
    by_parts: usize,
    /// The bound row of one streamed row, kept between rows to spare
    /// an allocation a row; `Store::bind` takes it for the length of a row.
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

/// A join row: how a cell's joins resolve, per ref the dim row found, or
/// none.
// Borrows the projections' rows: a pour makes a join row for each cell, and
// needs no copy of a dim row.
type JoinRow<'s> = Vec<Option<&'s [u32]>>;

/// The attribute row one dim key held, used in place of the projection.
// Borrows the key and the row of the change at hand, for that change only.
#[derive(Clone, Copy)]
pub(super) struct Overlay<'a> {
    pub(super) dim: DimIndex,
    pub(super) key: &'a [Datum],
    pub(super) row: Option<&'a [u32]>,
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

    /// The row of this ref's dim under `via`, or the overlay's row when it
    /// stands in for that key.
    // The row borrows the projections or the overlay, so both share `'a`.
    fn matched<'a>(
        &self,
        projections: &'a [Projection],
        via: &[Datum],
        overlay: Option<Overlay<'a>>,
    ) -> Option<&'a [u32]> {
        if let Some(overlay) = overlay
            && overlay.dim == self.dim
            && overlay.key == via
        {
            return overlay.row;
        }
        projections[self.dim.0].find(via)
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
        if fact.refs.is_empty() || !fact.vias_add_parts() {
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
            by_parts: fact.by_parts().len(),
            scratch: Vec::new(),
        })
    }

    /// Appends to `out` the bound row of `row` through the projections as
    /// they are now: the row, then the attributes read, null where a left
    /// join finds no dim row. Appends nothing when a join drops the row.
    pub(super) fn push_row(&self, projections: &[Projection], row: &[Datum], out: &mut Vec<Datum>) {
        let start = out.len();
        out.extend_from_slice(row);
        let mut via_key = Vec::new();
        for reference in &self.refs {
            let projection = &projections[reference.dim.0];
            // Benchmark: a row with one join takes 255 ns when a lone column
            // is read in place, against 290 ns through `via_key`.
            let found = if let [column] = reference.via.as_slice() {
                projection.find(slice::from_ref(&row[column.0]))
            } else {
                via_key.clear();
                for column in &reference.via {
                    via_key.push(row[column.0].clone());
                }
                projection.find(&via_key)
            };
            if !reference.kind.keeps(found.is_some()) {
                out.truncate(start);
                return;
            }
            for &attribute in &reference.attributes {
                out.push(projection.value_in(attribute, found).clone());
            }
        }
    }

    /// The join row of `cell`, or none when a join drops the cell.
    /// `overlay` stands in for one dim key, so a change can find the row
    /// that the key held before the projection moved.
    // The join row borrows from the projections or the overlay, whichever
    // each dim row came from, so both share one lifetime.
    fn join_row<'a>(
        &self,
        keyed: &Rollup,
        cell: KeyedCell<'_>,
        projections: &'a [Projection],
        overlay: Option<Overlay<'a>>,
    ) -> Option<JoinRow<'a>> {
        let mut join_row = Vec::with_capacity(self.refs.len());
        let mut via_key = Vec::new();
        for reference in &self.refs {
            via_key.clear();
            for &part in &reference.via_parts {
                via_key.push(keyed.value(part, cell.cells.code(cell.cell, part)).clone());
            }
            let found = reference.matched(projections, &via_key, overlay);
            if !reference.kind.keeps(found.is_some()) {
                return None;
            }
            join_row.push(found);
        }
        Some(join_row)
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
    ) {
        for cell in 0..cells.len() {
            let keyed_cell = KeyedCell { cells, cell };
            if let Some(key) = self.key(keyed, keyed_cell, projections, None) {
                (self.rollup).adjust(at, &key, cells, cell, Direction::Add);
            }
        }
    }

    /// The bound-key codes of `cell`: its `by` key values, then the
    /// attributes its join row found. None when a join drops the cell.
    /// `overlay` supplies one key's row; `None` reads the projections as
    /// they are.
    pub(super) fn key(
        &mut self,
        keyed: &Rollup,
        cell: KeyedCell<'_>,
        projections: &[Projection],
        overlay: Option<Overlay<'_>>,
    ) -> Option<Vec<u32>> {
        let join_row = self.join_row(keyed, cell, projections, overlay)?;
        let mut key = Vec::with_capacity(self.by_parts + join_row.len());
        for part in 0..self.by_parts {
            let part = PartIndex(part);
            let datum = keyed.value(part, cell.cells.code(cell.cell, part));
            key.push(self.rollup.code_part(part, datum));
        }
        let mut part = self.by_parts;
        for (reference, found) in self.refs.iter().zip(join_row) {
            for &attribute in &reference.attributes {
                let datum = projections[reference.dim.0].value_in(attribute, found);
                key.push(self.rollup.code_part(PartIndex(part), datum));
                part += 1;
            }
        }
        Some(key)
    }
}
