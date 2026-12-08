//! A store against its encoding over random workloads. Two stores take
//! the same random changes: one is never encoded, and the other is
//! encoded and decoded again at each check. At each check the decoded
//! store gives the same bytes and the same answers, and the two stores
//! give the same bytes. So a decoded store also takes changes as the
//! store before it does.

use std::convert::Infallible;

use crate::common::{Rng, id};
use crate::random::{change_dim, load_dims, near, random_ask, random_dims, trip};
use crate::retention::retaining;
use crate::retention_random::random_retention;
use crate::views::typed;
use crate::{ASKS_PER_CHECK, CHECK_EVERY, START};
use straum_domain::{Datum, Spec, Store};

const SAVE_SEEDS: u64 = 8;
const SAVE_STEPS: u32 = 1_000;

/// Seconds in a day.
const DAY_SECONDS: i64 = 86_400;

/// The pieces of the encoding of `store`.
fn pieces(store: &Store, piece_max: usize) -> Vec<Vec<u8>> {
    let mut pieces = Vec::new();
    let encoded = store.encode(piece_max, |piece: &[u8]| {
        pieces.push(piece.to_vec());
        Ok::<(), Infallible>(())
    });
    encoded.unwrap();
    pieces
}

/// Two stores of the same changes, the trips that are live and a clock.
struct Workload {
    seed: u64,
    spec: Spec,
    kept: Store,
    saved: Store,
    rng: Rng,
    rows: Vec<Vec<Datum>>,
    dims: crate::Dims,
    clock: i64,
}

impl Workload {
    fn new(seed: u64) -> Workload {
        let mut rng = Rng(seed);
        let spec = retaining(random_retention(&mut rng)).unwrap();
        let dims = random_dims(&mut rng);
        let mut kept = typed(&spec);
        load_dims(&mut kept, &dims);
        let saved = Store::decode(
            spec.clone(),
            pieces(&kept, usize::MAX)
                .into_iter()
                .map(Ok::<_, Infallible>),
        )
        .unwrap();
        Workload {
            seed,
            spec,
            kept,
            saved,
            rng,
            rows: Vec::new(),
            dims,
            clock: START + DAY_SECONDS,
        }
    }

    /// The stores, the kept one first.
    fn stores(&mut self) -> [&mut Store; 2] {
        [&mut self.kept, &mut self.saved]
    }

    fn change_one(&mut self) {
        match self.rng.below(100) {
            0..=4 => {
                self.clock += self.rng.int(0, 2 * DAY_SECONDS);
                let at = self.clock;
                for store in self.stores() {
                    store.advance(at);
                }
            }
            5..=9 => {
                // The dims of the kept store move as the random change says;
                // the saved store takes the same rows after.
                let mut dims = self.dims.clone();
                change_dim(&mut Rng(self.rng.0), &mut self.saved, &mut dims);
                change_dim(&mut self.rng, &mut self.kept, &mut self.dims);
                assert_eq!(dims, self.dims);
            }
            10..=19 if !self.rows.is_empty() => {
                let row = self.rows.swap_remove(self.rng.below(self.rows.len()));
                for store in self.stores() {
                    store.remove_row("trips", &row).unwrap();
                }
            }
            _ => {
                let mut row = trip(&mut self.rng);
                if !self.rows.is_empty() && self.rng.chance(40) {
                    let other = self.rng.below(self.rows.len());
                    near(&mut self.rng, &mut row, &self.rows[other]);
                }
                for store in self.stores() {
                    store.add_row("trips", &row).unwrap();
                }
                self.rows.push(row);
            }
        }
    }

    /// The two stores give the same bytes; the saved one is decoded from
    /// pieces of a random size, gives the same bytes again and answers
    /// random asks as the kept one does.
    fn check(&mut self, step: u32) {
        let context = format!("seed {}, step {step}", self.seed);
        let piece_max = if self.rng.chance(20) {
            usize::MAX
        } else {
            4_096 + self.rng.below(60_000)
        };
        let kept = pieces(&self.kept, piece_max);
        assert_eq!(pieces(&self.saved, piece_max), kept, "{context}");
        for piece in &kept {
            assert!(!piece.is_empty() && piece.len() <= piece_max, "{context}");
        }
        let decoded = Store::decode(
            self.spec.clone(),
            kept.clone().into_iter().map(Ok::<_, Infallible>),
        );
        self.saved = decoded.unwrap();
        assert_eq!(pieces(&self.saved, piece_max), kept, "{context}");
        {
            let view = "trips";
            assert_eq!(
                self.saved.width_cells(view),
                self.kept.width_cells(view),
                "{context}"
            );
            assert_eq!(
                self.saved.bound_cells(view),
                self.kept.bound_cells(view),
                "{context}"
            );
            assert_eq!(self.saved.range(view), self.kept.range(view), "{context}");
            assert_eq!(
                self.saved.horizons(view),
                self.kept.horizons(view),
                "{context}"
            );
        }
        for dim in ["zones", "combos", "vendors"] {
            assert_eq!(
                self.saved.dim_rows(dim),
                self.kept.dim_rows(dim),
                "{context}"
            );
        }
        for _ in 0..ASKS_PER_CHECK {
            let ask = random_ask(&mut self.rng, &self.spec);
            assert_eq!(
                self.saved.ask(&ask),
                self.kept.ask(&ask),
                "{context}, {ask:?}"
            );
            let mut by_view = ask.clone();
            by_view.view = id("trips");
            assert_eq!(
                self.saved.cells_read(&by_view),
                self.kept.cells_read(&by_view),
                "{context}"
            );
        }
    }
}

#[test]
fn a_decoded_store_answers_and_changes_as_the_store_it_was() {
    for seed in 0..SAVE_SEEDS {
        let mut workload = Workload::new(seed);
        for step in 0..SAVE_STEPS {
            workload.change_one();
            if step % CHECK_EVERY == CHECK_EVERY - 1 {
                workload.check(step);
            }
        }
    }
}
