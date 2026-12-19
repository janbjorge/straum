//! The choice at a start: serve the save file, or load each table in
//! full (ADR-0027). PostgreSQL stays the source of truth, so each doubt
//! gives a full load. The save holds no stream position: a new logical slot cannot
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
    /// The snapshot time of the save, on the server's clock.
    pub taken: SystemTime,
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

/// Serves a save only when its origin agrees with `now` and it is
/// younger than `every` on the server's `clock`. Gives the age of the
/// save, or why the start loads in full.
pub fn serve(
    save: &Save,
    now: &Origin,
    clock: SystemTime,
    every: Duration,
) -> Result<Duration, Reason> {
    if let Some(reason) = differs(&save.origin, now) {
        return Err(reason);
    }
    let age = clock
        .duration_since(save.taken)
        .map_err(|_| Reason::Ahead)?;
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
            Reason::Ahead => "the saved snapshot time is after the clock of the server",
            Reason::Old => "the saved snapshot is as old as the reload interval or older",
            Reason::Uptime => "the saved snapshot is older than the time since this host started",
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
            origin: origin(),
            taken: clock(),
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

    /// A save that is `age` old on [`clock`].
    fn save_aged(age: Duration) -> Save {
        Save {
            taken: clock() - age,
            ..save()
        }
    }

    #[test]
    fn a_young_save_that_agrees_serves_at_its_age() {
        let age = Duration::from_secs(59);
        let served = serve(&save_aged(age), &origin(), clock(), EVERY);
        assert_eq!(served, Ok(age));
        let fresh = serve(&save_aged(Duration::ZERO), &origin(), clock(), EVERY);
        assert_eq!(fresh, Ok(Duration::ZERO));
    }

    #[test]
    fn serve_refuses_each_field_of_the_origin_that_differs() {
        let now = origin();
        for (was, reason) in differing(now) {
            let save = Save {
                origin: was,
                ..save_aged(Duration::ZERO)
            };
            let served = serve(&save, &now, clock(), EVERY);
            assert_eq!(served, Err(reason), "{reason}");
        }
    }

    #[test]
    fn serve_refuses_a_snapshot_time_after_the_clock() {
        let save = Save {
            taken: clock() + Duration::from_secs(1),
            ..save_aged(Duration::ZERO)
        };
        let served = serve(&save, &origin(), clock(), EVERY);
        assert_eq!(served, Err(Reason::Ahead));
    }

    #[test]
    fn serve_refuses_a_save_as_old_as_the_interval() {
        for age in [EVERY, EVERY + Duration::from_secs(1)] {
            let served = serve(&save_aged(age), &origin(), clock(), EVERY);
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
            Reason::Ahead,
            Reason::Old,
            Reason::Uptime,
        ];
        let texts: std::collections::BTreeSet<String> =
            reasons.iter().map(ToString::to_string).collect();
        assert_eq!(texts.len(), reasons.len());
    }
}
