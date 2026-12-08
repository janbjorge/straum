//! The choice at a start: resume from the save file, or load each table
//! in full (ADR-0027). PostgreSQL stays the source of truth, so each
//! doubt gives a full load. Only the physical stream can resume: a new
//! logical slot cannot decode older WAL.

use std::error;
use std::fmt;

use crate::source::Lsn;

/// What the cells come from. The save file holds one, and the start
/// reads one from this build, the spec and the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Origin {
    /// The system identifier of the PostgreSQL cluster.
    pub system: u64,
    pub timeline: u32,
    pub spec_hash: [u8; 32],
    /// The format fingerprint of the store encoding.
    pub format: u64,
    /// A hash of each spec table, column and type.
    pub schema: [u8; 32],
}

/// The parts of a whole save file that the choice reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Save {
    /// The LSN of the last commit in the cells.
    pub lsn: Lsn,
    /// A checkpoint redo point at or before `lsn`, and before each
    /// transaction open at `lsn`.
    pub redo: Lsn,
    pub origin: Origin,
}

/// What a start does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// Take the cells from the save file, stream from `from` and skip
    /// each commit at or below `skip_through`.
    Resume { from: Lsn, skip_through: Lsn },
    /// Delete the save file and load each table in full.
    Load { reason: Reason },
}

/// Why a start loads in full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    Logical,
    NoFile,
    Format,
    Spec,
    System,
    Timeline,
    Schema,
    Redo,
    Removed,
}

/// Chooses a resume only when each check of ADR-0027 passes. `saved`
/// is `None` when no save file reads whole. The server can refuse the
/// WAL only after the stream starts: [`refused`] gives that choice.
pub fn decide(saved: Option<&Save>, now: &Origin, physical: bool) -> Start {
    let reason = if !physical {
        Reason::Logical
    } else if let Some(save) = saved {
        let was = &save.origin;
        if was.format != now.format {
            Reason::Format
        } else if was.spec_hash != now.spec_hash {
            Reason::Spec
        } else if was.system != now.system {
            Reason::System
        } else if was.timeline != now.timeline {
            Reason::Timeline
        } else if was.schema != now.schema {
            Reason::Schema
        } else if save.redo > save.lsn {
            Reason::Redo
        } else {
            return Start::Resume {
                from: save.redo,
                skip_through: save.lsn,
            };
        }
    } else {
        Reason::NoFile
    };
    Start::Load { reason }
}

/// The server no longer holds WAL that a physical stream asks for. The
/// source gives this error, and [`refused`] chooses what follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalRemoved {
    /// The stream read each record before this LSN.
    pub reached: Lsn,
}

impl fmt::Display for WalRemoved {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "PostgreSQL removed WAL that the stream needs after {}",
            self.reached
        )
    }
}

impl error::Error for WalRemoved {}

/// The choice when the server refuses the WAL of a resume, after the
/// stream has read up to `reached`. Before the saved LSN the cells
/// lack commits, so the start loads in full. At or after it, the stream
/// fails as any stream does, and Straum stops (ADR-0009): `None`.
pub fn refused(skip_through: Lsn, reached: Lsn) -> Option<Reason> {
    if reached < skip_through {
        Some(Reason::Removed)
    } else {
        None
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Reason::Logical => "the logical stream cannot resume from a save file",
            Reason::NoFile => "no save file reads whole",
            Reason::Format => "the save file has another format fingerprint than this build",
            Reason::Spec => "the save file has another spec hash than the spec",
            Reason::System => "the server has another system identifier than the save file",
            Reason::Timeline => "the server is on another timeline than the save file",
            Reason::Schema => "a spec table, column or type is not as saved",
            Reason::Redo => "the saved redo point is after the saved LSN",
            Reason::Removed => "the server no longer holds the WAL from the saved redo point",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn origin() -> Origin {
        Origin {
            system: 7,
            timeline: 1,
            spec_hash: [1; 32],
            format: 9,
            schema: [2; 32],
        }
    }

    fn save() -> Save {
        Save {
            lsn: Lsn(200),
            redo: Lsn(150),
            origin: origin(),
        }
    }

    fn load(reason: Reason) -> Start {
        Start::Load { reason }
    }

    #[test]
    fn a_save_that_agrees_resumes_from_its_redo_point() {
        let start = decide(Some(&save()), &origin(), true);
        let skip_through = Lsn(200);
        assert_eq!(
            start,
            Start::Resume {
                from: Lsn(150),
                skip_through
            }
        );
    }

    #[test]
    fn a_redo_point_at_the_saved_lsn_resumes() {
        let save = Save {
            redo: Lsn(200),
            ..save()
        };
        let skip_through = Lsn(200);
        let start = decide(Some(&save), &origin(), true);
        assert_eq!(
            start,
            Start::Resume {
                from: Lsn(200),
                skip_through
            }
        );
    }

    #[test]
    fn the_logical_stream_loads_with_a_save_that_agrees() {
        assert_eq!(
            decide(Some(&save()), &origin(), false),
            load(Reason::Logical)
        );
    }

    #[test]
    fn no_whole_file_loads() {
        assert_eq!(decide(None, &origin(), true), load(Reason::NoFile));
    }

    #[test]
    fn each_check_that_fails_loads_and_names_its_check() {
        let now = origin();
        let cases = [
            (Origin { format: 8, ..now }, Reason::Format),
            (
                Origin {
                    spec_hash: [3; 32],
                    ..now
                },
                Reason::Spec,
            ),
            (Origin { system: 8, ..now }, Reason::System),
            (Origin { timeline: 2, ..now }, Reason::Timeline),
            (
                Origin {
                    schema: [4; 32],
                    ..now
                },
                Reason::Schema,
            ),
        ];
        for (was, reason) in cases {
            let save = Save {
                origin: was,
                ..save()
            };
            assert_eq!(decide(Some(&save), &now, true), load(reason), "{reason}");
        }
    }

    #[test]
    fn a_redo_point_after_the_saved_lsn_loads() {
        let save = Save {
            redo: Lsn(201),
            ..save()
        };
        assert_eq!(decide(Some(&save), &origin(), true), load(Reason::Redo));
    }

    #[test]
    fn a_refusal_before_the_saved_lsn_loads() {
        assert_eq!(refused(Lsn(200), Lsn(199)), Some(Reason::Removed));
    }

    #[test]
    fn a_refusal_at_or_after_the_saved_lsn_stops() {
        assert_eq!(refused(Lsn(200), Lsn(200)), None);
        assert_eq!(refused(Lsn(200), Lsn(300)), None);
    }

    #[test]
    fn a_removal_names_the_lsn_it_reached() {
        let removed = WalRemoved {
            reached: Lsn(0x1_6B37_4D48),
        };
        let text = "PostgreSQL removed WAL that the stream needs after 1/6B374D48";
        assert_eq!(removed.to_string(), text);
    }

    #[test]
    fn each_reason_has_its_own_text() {
        let reasons = [
            Reason::Logical,
            Reason::NoFile,
            Reason::Format,
            Reason::Spec,
            Reason::System,
            Reason::Timeline,
            Reason::Schema,
            Reason::Redo,
            Reason::Removed,
        ];
        let texts: std::collections::BTreeSet<String> =
            reasons.iter().map(ToString::to_string).collect();
        assert_eq!(texts.len(), reasons.len());
        let removed = "the server no longer holds the WAL from the saved redo point";
        assert_eq!(Reason::Removed.to_string(), removed);
    }

    /// splitmix64, as in `lag.rs`: a unit test can't reach the helpers
    /// of another module's tests.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, bound: u64) -> u64 {
            self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut bits = self.0;
            bits = (bits ^ (bits >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            bits = (bits ^ (bits >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            (bits ^ (bits >> 31)) % bound
        }

        /// Two values only, so that most fields agree.
        fn origin(&mut self) -> Origin {
            Origin {
                system: self.below(2),
                timeline: u32::from(self.below(2) == 0),
                spec_hash: [u8::from(self.below(2) == 0); 32],
                format: self.below(2),
                schema: [u8::from(self.below(2) == 0); 32],
            }
        }
    }

    /// Whether a load for `reason` is true of these inputs.
    fn holds(reason: Reason, saved: Option<&Save>, now: &Origin, physical: bool) -> bool {
        let Some(save) = saved else {
            return reason == Reason::NoFile || (reason == Reason::Logical && !physical);
        };
        let was = &save.origin;
        match reason {
            Reason::Logical => !physical,
            Reason::NoFile | Reason::Removed => false,
            Reason::Format => was.format != now.format,
            Reason::Spec => was.spec_hash != now.spec_hash,
            Reason::System => was.system != now.system,
            Reason::Timeline => was.timeline != now.timeline,
            Reason::Schema => was.schema != now.schema,
            Reason::Redo => save.redo > save.lsn,
        }
    }

    #[test]
    fn matches_the_rules_of_adr_0027() {
        let mut resumes = 0;
        for seed in 0..5_000 {
            let mut random = Rng(seed);
            let physical = random.below(4) != 0;
            let now = random.origin();
            // Half the saves copy the server, so that a resume occurs.
            let was = if random.below(2) == 0 {
                now
            } else {
                random.origin()
            };
            let lsn = Lsn(random.below(4));
            let redo = Lsn(random.below(4));
            let save = Save {
                lsn,
                redo,
                origin: was,
            };
            let saved = (random.below(8) != 0).then_some(&save);
            // The reference: each rule of ADR-0027, one by one.
            let agrees = saved.is_some() && was == now && redo <= lsn;
            match decide(saved, &now, physical) {
                Start::Resume { from, skip_through } => {
                    resumes += 1;
                    assert!(physical && agrees, "seed {seed}: resumes");
                    assert_eq!((from, skip_through), (redo, lsn), "seed {seed}");
                }
                Start::Load { reason } => {
                    assert!(!(physical && agrees), "seed {seed}: loads, {reason}");
                    assert!(
                        holds(reason, saved, &now, physical),
                        "seed {seed}: {reason}"
                    );
                }
            }
        }
        assert!(resumes > 100, "{resumes}");
    }
}
