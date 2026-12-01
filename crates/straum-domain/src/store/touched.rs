//! What changes touched of each view since the writer last took it: the
//! `date_bin` buckets of the fact rows that came or went, or the whole
//! view. Each `&mut` method of the store marks what it changed, so an ask
//! that no change touched still has the answer it had (ADR-0024).

use std::collections::BTreeSet;
use std::mem;

use crate::ask::Ask;
use crate::rollup::RowError;
use crate::value::Datum;

use super::{DimIndex, FactIndex, Store};

/// More buckets than this in one take touch the whole view, so what the
/// writer keeps of each commit stays small.
const MOST_BUCKETS: usize = 256;

/// What changes touched of one view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Touched {
    /// The start of the `date_bin` bucket of each fact row that came or
    /// went. Empty when nothing changed.
    Buckets(BTreeSet<i64>),
    /// Anything that an ask of the view reads: after a change of a dim
    /// that it joins, a truncate, a load, a horizon that moved, a change
    /// that failed, or more than [`MOST_BUCKETS`] buckets.
    All,
}

/// Nothing touched of `facts` views.
pub(super) fn untouched(facts: usize) -> Vec<Touched> {
    vec![Touched::Buckets(BTreeSet::new()); facts]
}

impl Store {
    /// What changes touched of each view since the last take, in the
    /// spec's order of the facts. After the take, nothing is touched.
    pub fn take_touched(&mut self) -> Vec<Touched> {
        let none = untouched(self.touched.len());
        mem::replace(&mut self.touched, none)
    }

    /// Whether `touched`, as [`Store::take_touched`] gave it, can change
    /// the answer to `ask`. An ask reads only the buckets of its range.
    /// An open end reads to the buckets held, and any change can move
    /// them.
    pub fn touches(&self, touched: &[Touched], ask: &Ask) -> bool {
        // An ask of no view runs, so that the spec refuses it.
        let Some(fact) = self.fact_index(ask.view.as_str()) else {
            return true;
        };
        let Some(Touched::Buckets(starts)) = touched.get(fact.0) else {
            return true;
        };
        let (Some(from), Some(to)) = (ask.from, ask.to) else {
            return !starts.is_empty();
        };
        from < to && starts.range(from..to).next().is_some()
    }

    /// Marks the `date_bin` bucket of `row`, a row of `fact`. No ask
    /// reads the bucket of a null time. A time that is no integer fails
    /// the check of the row, and the error touches every view.
    pub(super) fn touch_row(&mut self, fact: FactIndex, row: &[Datum]) {
        let Some(&Datum::Int(seconds)) = row.first() else {
            return;
        };
        let start = self.fact(fact).time.width.bucket_start(seconds);
        let touched = &mut self.touched[fact.0];
        if let (Touched::Buckets(starts), Some(start)) = (&mut *touched, start) {
            starts.insert(start);
            if starts.len() <= MOST_BUCKETS {
                return;
            }
        }
        *touched = Touched::All;
    }

    /// Marks each view that joins `dim` wholly touched.
    pub(super) fn touch_dim(&mut self, dim: DimIndex) {
        let name = &self.spec.dims()[dim.0].name;
        for (fact, touched) in self.spec.facts().iter().zip(&mut self.touched) {
            for reference in &fact.refs {
                if reference.dim == *name {
                    *touched = Touched::All;
                }
            }
        }
    }

    /// Marks every view wholly touched.
    pub(super) fn touch_all(&mut self) {
        self.touched.fill(Touched::All);
    }

    /// `changed`, which marks every view touched when it is an error: a
    /// change that failed can leave part of it in the store.
    pub(super) fn touch_if_failed(
        &mut self,
        changed: Result<(), RowError>,
    ) -> Result<(), RowError> {
        if changed.is_err() {
            self.touch_all();
        }
        changed
    }
}
