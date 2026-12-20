//! What changes touched of each view since the writer last took it: the
//! `date_bin` buckets of the fact rows that came or went, or the whole
//! view. Each `&mut` method of the store marks what it changed, so an ask
//! that no change touched still has the answer it had, and an ask by the
//! time has it outside the spans of the touched buckets (ADR-0024).

use std::collections::BTreeSet;
use std::mem;
use std::ops::Range;

use crate::ask::Ask;
use crate::rollup::RowError;
use crate::value::Datum;

use super::{DimIndex, FactIndex, Store};

/// More buckets than this in one take touch the whole view, so what the
/// writer keeps of each commit stays small.
const MOST_BUCKETS: usize = 256;

/// More spans than this run the whole ask: each span is an ask of its own.
const MOST_SPANS: usize = 16;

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

    /// The spans of the range of `ask` whose rows `commits` can change,
    /// each commit as [`Store::take_touched`] gave it: the bucket of the
    /// ask's time key around each touched bucket, merged where they meet.
    /// Empty when no commit touched what the ask reads. `None` when a
    /// commit can change any row: it touched the whole view, or a bucket
    /// that an ask with an open end or with no time key reads. More than
    /// [`MOST_SPANS`] spans also give `None`. A touched bucket outside the
    /// range of the ask counts for nothing.
    pub fn spans(&self, commits: &[&[Touched]], ask: &Ask) -> Option<Vec<Range<i64>>> {
        // An ask of no view, or of an empty range, runs, so that the spec
        // refuses it.
        let fact = self.fact_index(ask.view.as_str())?;
        let bounds = ask.from.zip(ask.to);
        if bounds.is_some_and(|(from, to)| from >= to) {
            return None;
        }
        // A bucket outside the range joins no span, so it is not kept.
        let mut starts = BTreeSet::new();
        for touched in commits {
            let Some(Touched::Buckets(touched)) = touched.get(fact.0) else {
                return None;
            };
            match bounds {
                Some((from, to)) => starts.extend(touched.range(from..to)),
                // An open end reads to the buckets held, and any change
                // can move them.
                None if touched.is_empty() => {}
                None => return None,
            }
        }
        let Some((from, to)) = bounds else {
            return Some(Vec::new());
        };
        let mut width = None;
        for key in &ask.keys {
            width = width.or(self.fact(fact).time_width(key));
        }
        let mut spans: Vec<Range<i64>> = Vec::new();
        for &start in &starts {
            // Each row of an ask with no time key adds up the whole range.
            let width = width?;
            let row = width.bucket_start(start)?;
            let end = row.saturating_add(i64::from(width.seconds)).min(to);
            match spans.last_mut() {
                Some(last) if last.end >= row => last.end = end,
                _ => spans.push(row.max(from)..end),
            }
            // The count of spans only grows from here.
            if spans.len() > MOST_SPANS {
                return None;
            }
        }
        Some(spans)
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
