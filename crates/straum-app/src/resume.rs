//! The choice at a start: serve the save file, or load each table in
//! full (ADR-0027). PostgreSQL stays the source of truth, so each doubt
//! gives a full load. No stream resumes: a new logical slot cannot
//! decode older WAL. The reload mode serves a young save of a reload,
//! and then reloads at its next round.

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
    pub origin: Origin,
    /// The snapshot time of a reload save, on the server's clock. A
    /// save of a stream has none.
    pub taken: Option<SystemTime>,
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

impl fmt::Display for Reason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Reason::NoFile => "no save file reads whole",
            Reason::Format => "the save file has another format fingerprint than this build",
            Reason::Spec => "the save file has another spec hash than the spec",
            Reason::System => "the server has another system identifier than the save file",
            Reason::Timeline => "the server is on another timeline than the save file",
            Reason::Schema => "a spec table, column or type is not as saved",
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
            origin: origin(),
            taken: None,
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
    fn each_reason_has_its_own_text() {
        let reasons = [
            Reason::NoFile,
            Reason::Format,
            Reason::Spec,
            Reason::System,
            Reason::Timeline,
            Reason::Schema,
            Reason::Stream,
            Reason::Ahead,
            Reason::Old,
            Reason::Uptime,
        ];
        let texts: std::collections::BTreeSet<String> =
            reasons.iter().map(ToString::to_string).collect();
        assert_eq!(texts.len(), reasons.len());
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
        let mut serves = 0;
        for seed in 0..5_000 {
            let mut random = Rng::new(seed);
            let now = random.origin();
            // Half the saves copy the server, so that a serve occurs.
            let was = if random.below(2) == 0 {
                now
            } else {
                random.origin()
            };
            let lsn = Lsn(random.below(4));
            // A quarter of the saves come from a reload.
            let taken = (random.below(4) == 0).then(|| seconds(&mut random));
            let save = Save {
                lsn,
                origin: was,
                taken,
            };
            let saved = (random.below(8) != 0).then_some(&save);
            let clock = seconds(&mut random);
            let every = Duration::from_secs(1 + random.below(3));
            let answer = serve(saved, &now, clock, every);
            let expected = served_by_rules(saved, &now, clock, every);
            assert_eq!(answer, expected, "seed {seed}");
            serves += usize::from(answer.is_ok());
        }
        assert!(serves > 50, "{serves}");
    }
}
