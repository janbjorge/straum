//! The choice at a start: resume from the save file, or load each table
//! in full (ADR-0027). PostgreSQL stays the source of truth, so each
//! doubt gives a full load. Only the physical stream can resume: a new
//! logical slot cannot decode older WAL. The reload mode serves a young
//! save of a reload, and then reloads at its next round.

use std::error;
use std::fmt;
use std::time::{Duration, SystemTime};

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
    /// The snapshot time of a reload save, on the server's clock. A
    /// save of a stream has none.
    pub taken: Option<SystemTime>,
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
    NoFile,
    Format,
    Spec,
    System,
    Timeline,
    Schema,
    Redo,
    Removed,
    /// A stream found the save of a reload.
    Reload,
    /// A reload found the save of a stream.
    Stream,
    /// The snapshot time is after the clock of the server.
    Ahead,
    /// The save is as old as the reload interval, or older.
    Old,
    /// The save is older than the monotonic clock of this host.
    Uptime,
}

/// The first field of the five that is not the same in `was` and
/// `now`, in the order of ADR-0027.
fn differs(was: &Origin, now: &Origin) -> Option<Reason> {
    if was.format != now.format {
        Some(Reason::Format)
    } else if was.spec_hash != now.spec_hash {
        Some(Reason::Spec)
    } else if was.system != now.system {
        Some(Reason::System)
    } else if was.timeline != now.timeline {
        Some(Reason::Timeline)
    } else if was.schema != now.schema {
        Some(Reason::Schema)
    } else {
        None
    }
}

/// Chooses a resume only when each check of ADR-0027 passes. `saved`
/// is `None` when no save file reads whole. The server can refuse the
/// WAL only after the stream starts: [`refused`] gives that choice.
pub fn decide(saved: Option<&Save>, now: &Origin) -> Start {
    let reason = if let Some(save) = saved {
        if let Some(reason) = differs(&save.origin, now) {
            reason
        } else if save.taken.is_some() {
            Reason::Reload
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

/// Serves a reload save only when its origin agrees with `now`, a
/// reload wrote it, and it is younger than `every` on the server's
/// `clock`. Gives the age of the save, or why the start loads in full.
pub fn serve(
    saved: Option<&Save>,
    now: &Origin,
    clock: SystemTime,
    every: Duration,
) -> Result<Duration, Reason> {
    let save = saved.ok_or(Reason::NoFile)?;
    if let Some(reason) = differs(&save.origin, now) {
        return Err(reason);
    }
    let taken = save.taken.ok_or(Reason::Stream)?;
    let age = clock.duration_since(taken).map_err(|_| Reason::Ahead)?;
    if age >= every {
        return Err(Reason::Old);
    }
    Ok(age)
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
            Reason::NoFile => "no save file reads whole",
            Reason::Format => "the save file has another format fingerprint than this build",
            Reason::Spec => "the save file has another spec hash than the spec",
            Reason::System => "the server has another system identifier than the save file",
            Reason::Timeline => "the server is on another timeline than the save file",
            Reason::Schema => "a spec table, column or type is not as saved",
            Reason::Redo => "the saved redo point is after the saved LSN",
            Reason::Removed => "the server no longer holds the WAL from the saved redo point",
            Reason::Reload => "the save file holds the store of a reload, not of a stream",
            Reason::Stream => "the save file holds the store of a stream, not of a reload",
            Reason::Ahead => "the saved snapshot time is after the clock of the server",
            Reason::Old => "the saved snapshot is as old as the reload interval or older",
            Reason::Uptime => "the saved snapshot is older than the time since this host started",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_rng::Rng;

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
            taken: None,
        }
    }

    fn load(reason: Reason) -> Start {
        Start::Load { reason }
    }

    #[test]
    fn a_save_that_agrees_resumes_from_its_redo_point() {
        let start = decide(Some(&save()), &origin());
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
        let start = decide(Some(&save), &origin());
        assert_eq!(
            start,
            Start::Resume {
                from: Lsn(200),
                skip_through
            }
        );
    }

    #[test]
    fn no_whole_file_loads() {
        assert_eq!(decide(None, &origin()), load(Reason::NoFile));
    }

    #[test]
    fn each_check_that_fails_loads_and_names_its_check() {
        let now = origin();
        for (was, reason) in differing(now) {
            let save = Save {
                origin: was,
                ..save()
            };
            assert_eq!(decide(Some(&save), &now), load(reason), "{reason}");
        }
    }

    /// An origin for each of the five fields that differs from `now`
    /// in that field alone, with the reason it gives.
    fn differing(now: Origin) -> [(Origin, Reason); 5] {
        [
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
        ]
    }

    /// The reload interval of the serve tests.
    const EVERY: Duration = Duration::from_secs(60);

    /// The clock of the server in the serve tests.
    fn clock() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_000)
    }

    /// A reload save that is `age` old on [`clock`].
    fn reload_save(age: Duration) -> Save {
        Save {
            redo: Lsn(0),
            taken: clock().checked_sub(age),
            ..save()
        }
    }

    #[test]
    fn a_young_reload_save_that_agrees_serves_at_its_age() {
        let age = Duration::from_secs(59);
        let served = serve(Some(&reload_save(age)), &origin(), clock(), EVERY);
        assert_eq!(served, Ok(age));
        let fresh = serve(
            Some(&reload_save(Duration::ZERO)),
            &origin(),
            clock(),
            EVERY,
        );
        assert_eq!(fresh, Ok(Duration::ZERO));
    }

    #[test]
    fn serve_refuses_each_field_of_the_origin_that_differs() {
        let now = origin();
        for (was, reason) in differing(now) {
            let save = Save {
                origin: was,
                ..reload_save(Duration::ZERO)
            };
            let served = serve(Some(&save), &now, clock(), EVERY);
            assert_eq!(served, Err(reason), "{reason}");
        }
    }

    #[test]
    fn serve_refuses_no_file_and_the_save_of_a_stream() {
        assert_eq!(serve(None, &origin(), clock(), EVERY), Err(Reason::NoFile));
        let stream = serve(Some(&save()), &origin(), clock(), EVERY);
        assert_eq!(stream, Err(Reason::Stream));
    }

    #[test]
    fn serve_refuses_a_snapshot_time_after_the_clock() {
        let save = Save {
            taken: Some(clock() + Duration::from_secs(1)),
            ..reload_save(Duration::ZERO)
        };
        let served = serve(Some(&save), &origin(), clock(), EVERY);
        assert_eq!(served, Err(Reason::Ahead));
    }

    #[test]
    fn serve_refuses_a_save_as_old_as_the_interval() {
        for age in [EVERY, EVERY + Duration::from_secs(1)] {
            let served = serve(Some(&reload_save(age)), &origin(), clock(), EVERY);
            assert_eq!(served, Err(Reason::Old), "{age:?}");
        }
    }

    #[test]
    fn decide_refuses_the_save_of_a_reload() {
        let save = Save {
            redo: Lsn(150),
            ..reload_save(Duration::ZERO)
        };
        assert_eq!(decide(Some(&save), &origin()), load(Reason::Reload));
    }

    #[test]
    fn a_redo_point_after_the_saved_lsn_loads() {
        let save = Save {
            redo: Lsn(201),
            ..save()
        };
        assert_eq!(decide(Some(&save), &origin()), load(Reason::Redo));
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
            Reason::NoFile,
            Reason::Format,
            Reason::Spec,
            Reason::System,
            Reason::Timeline,
            Reason::Schema,
            Reason::Redo,
            Reason::Removed,
            Reason::Reload,
            Reason::Stream,
            Reason::Ahead,
            Reason::Old,
            Reason::Uptime,
        ];
        let texts: std::collections::BTreeSet<String> =
            reasons.iter().map(ToString::to_string).collect();
        assert_eq!(texts.len(), reasons.len());
        let removed = "the server no longer holds the WAL from the saved redo point";
        assert_eq!(Reason::Removed.to_string(), removed);
    }

    impl Rng {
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
    fn holds(reason: Reason, saved: Option<&Save>, now: &Origin) -> bool {
        let Some(save) = saved else {
            return reason == Reason::NoFile;
        };
        let was = &save.origin;
        match reason {
            Reason::NoFile
            | Reason::Removed
            | Reason::Stream
            | Reason::Ahead
            | Reason::Old
            | Reason::Uptime => false,
            Reason::Format => was.format != now.format,
            Reason::Spec => was.spec_hash != now.spec_hash,
            Reason::System => was.system != now.system,
            Reason::Timeline => was.timeline != now.timeline,
            Reason::Schema => was.schema != now.schema,
            Reason::Reload => save.taken.is_some(),
            Reason::Redo => save.redo > save.lsn,
        }
    }

    /// What [`serve`] gives by the rules of a reload save, one by one.
    fn served_by_rules(
        saved: Option<&Save>,
        now: &Origin,
        clock: SystemTime,
        every: Duration,
    ) -> Result<Duration, Reason> {
        let Some(save) = saved else {
            return Err(Reason::NoFile);
        };
        let was = &save.origin;
        let reason = if was.format != now.format {
            Reason::Format
        } else if was.spec_hash != now.spec_hash {
            Reason::Spec
        } else if was.system != now.system {
            Reason::System
        } else if was.timeline != now.timeline {
            Reason::Timeline
        } else if was.schema != now.schema {
            Reason::Schema
        } else if let Some(taken) = save.taken {
            if taken > clock {
                Reason::Ahead
            } else if clock.duration_since(taken).unwrap() >= every {
                Reason::Old
            } else {
                return Ok(clock.duration_since(taken).unwrap());
            }
        } else {
            Reason::Stream
        };
        Err(reason)
    }

    /// A time a few seconds after the epoch, drawn from `random`.
    fn seconds(random: &mut Rng) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(random.below(4))
    }

    #[test]
    fn matches_the_rules_of_adr_0027() {
        let mut resumes = 0;
        let mut serves = 0;
        for seed in 0..5_000 {
            let mut random = Rng::new(seed);
            let now = random.origin();
            // Half the saves copy the server, so that a resume occurs.
            let was = if random.below(2) == 0 {
                now
            } else {
                random.origin()
            };
            let lsn = Lsn(random.below(4));
            let redo = Lsn(random.below(4));
            // A quarter of the saves come from a reload.
            let taken = (random.below(4) == 0).then(|| seconds(&mut random));
            let save = Save {
                lsn,
                redo,
                origin: was,
                taken,
            };
            let saved = (random.below(8) != 0).then_some(&save);
            // The reference: each rule of ADR-0027, one by one.
            let agrees = saved.is_some() && was == now && taken.is_none() && redo <= lsn;
            match decide(saved, &now) {
                Start::Resume { from, skip_through } => {
                    resumes += 1;
                    assert!(agrees, "seed {seed}: resumes");
                    assert_eq!((from, skip_through), (redo, lsn), "seed {seed}");
                }
                Start::Load { reason } => {
                    assert!(!agrees, "seed {seed}: loads, {reason}");
                    assert!(holds(reason, saved, &now), "seed {seed}: {reason}");
                }
            }
            let clock = seconds(&mut random);
            let every = Duration::from_secs(1 + random.below(3));
            let answer = serve(saved, &now, clock, every);
            let expected = served_by_rules(saved, &now, clock, every);
            assert_eq!(answer, expected, "seed {seed}");
            serves += usize::from(answer.is_ok());
        }
        assert!(resumes > 100, "{resumes}");
        assert!(serves > 50, "{serves}");
    }
}
