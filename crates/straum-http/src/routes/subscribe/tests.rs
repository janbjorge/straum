//! The tests of `subscribe.rs`: the events of a subscription, and the
//! diff of its rows against a new ask at each id.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::task::{Context, Waker};
use std::time::UNIX_EPOCH;

use hyper::body::Body;
use serde_json::Value as Json;
use straum_domain::{Answer, AnswerColumn, BoundZone, Cut, Identifier, Value};

use super::*;

/// A budget with room for all that a test writes.
fn budget() -> Budget {
    let share = Arc::new(Semaphore::new(1 << 30));
    let all = Arc::new(Semaphore::new(1 << 30));
    Budget::new(&share, &all)
}

/// An ask by bucket and kind. Only its keys count here.
fn ask() -> Ask {
    let id = |name: &str| Identifier::new(name).unwrap();
    Ask {
        view: id("trips"),
        measures: vec![id("trips"), id("fare_avg")],
        keys: vec![
            straum_domain::AskKey::Key(id("bucket")),
            straum_domain::AskKey::Key(id("kind")),
        ],
        filter: Vec::new(),
        having: Vec::new(),
        from: None,
        to: None,
        bounded: None,
        bound_zone: BoundZone::Utc,
    }
}

fn column(name: &str, scale: u32) -> AnswerColumn {
    AnswerColumn {
        name: name.to_owned(),
        scale,
        is_time: name == "bucket",
    }
}

/// The time of the answer at `lsn`, so that an `as_of` event names
/// the answer that it is for.
fn as_of_at(lsn: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(lsn)
}

/// A row of an hour and a kind. Its average writes `units` hundredths
/// whatever `count` is, so its raw value can change and its JSON not.
fn row(hour: i64, kind: Datum, trips: i128, units: i128, count: u64) -> AnswerRow {
    AnswerRow {
        keys: vec![Datum::Int(hour * 3_600), kind],
        values: vec![
            Value::Int(trips),
            Value::Avg {
                sum: units * i128::from(count),
                count,
            },
        ],
    }
}

fn answered(lsn: u64, rows: Vec<AnswerRow>) -> Answered {
    let total = rows.len();
    Answered {
        answer: Answer {
            columns: vec![
                column("bucket", 0),
                column("kind", 0),
                column("trips", 0),
                column("fare_avg", 2),
            ],
            rows,
        },
        cut: Cut::whole(total),
        applied: Lsn(lsn),
        as_of: as_of_at(lsn),
    }
}

/// The next chunk of the body, if one is in the channel.
fn next_chunk(events: &mut Events) -> Option<String> {
    let mut context = Context::from_waker(Waker::noop());
    let Poll::Ready(Some(Ok(frame))) = Pin::new(events).poll_frame(&mut context) else {
        return None;
    };
    let data = frame.into_data().unwrap();
    Some(String::from_utf8(data.to_vec()).unwrap())
}

fn started(first: &Answered) -> (Subscription, Sender, Events) {
    let Started {
        mut subscription,
        run,
    } = Subscription::start(ask(), first, budget(), usize::MAX).unwrap();
    let (sender, events) = events::channel();
    subscription.deliver(run, &sender).unwrap();
    (subscription, sender, events)
}

#[test]
fn the_rows_event_is_the_answer_with_its_row_key() {
    let first = answered(1, vec![row(0, Datum::Int(1), 2, 150, 2)]);
    let (_subscription, _sender, mut events) = started(&first);
    assert_eq!(
        next_chunk(&mut events).unwrap(),
        concat!(
            "id: 0/1\nevent: rows\ndata: ",
            r#"{"as_of":"1970-01-01T00:00:01Z","rows":[{"bucket":"1970-01-01T00:00:00Z","kind":1,"trips":2,"fare_avg":1.5}],"key":["bucket","kind"]}"#,
            "\n\n"
        )
    );
}

/// A client that does not read receives fewer events. The next patch
/// that it receives holds each change since the last event it read.
#[test]
fn a_slow_client_receives_one_patch_for_many_commits() {
    let one = Datum::Int(1);
    let two = Datum::Int(2);
    let first = answered(
        1,
        vec![
            row(0, one.clone(), 1, 100, 1),
            row(0, two.clone(), 1, 100, 1),
        ],
    );
    let (mut subscription, sender, mut events) = started(&first);
    let changed = answered(
        2,
        vec![row(0, one.clone(), 2, 100, 1), row(0, two, 1, 100, 1)],
    );
    let run = subscription.patch(&changed).unwrap();
    subscription.deliver(run, &sender).unwrap();
    assert_eq!(subscription.id, Lsn(1), "the client did not read the rows");
    assert!(
        next_chunk(&mut events)
            .unwrap()
            .starts_with("id: 0/1\nevent: rows\n")
    );
    let last = answered(
        3,
        vec![row(0, one, 2, 100, 1), row(1, Datum::Null, 1, 0, 1)],
    );
    let run = subscription.patch(&last).unwrap();
    subscription.deliver(run, &sender).unwrap();
    assert_eq!(
        next_chunk(&mut events).unwrap(),
        concat!(
            "id: 0/3\nevent: patch\ndata: ",
            r#"{"upsert":[{"bucket":"1970-01-01T00:00:00Z","kind":1,"trips":2,"fare_avg":1},"#,
            r#"{"bucket":"1970-01-01T01:00:00Z","kind":null,"trips":1,"fare_avg":0}],"#,
            r#""delete":[{"bucket":"1970-01-01T00:00:00Z","kind":2}]}"#,
            "\n\n"
        )
    );
    assert_eq!(next_chunk(&mut events), None);
}

/// A row whose JSON does not change is not sent, though its raw value
/// changed: the hash is over the JSON that an event writes.
#[test]
fn a_row_whose_json_is_the_same_is_not_sent() {
    let first = answered(1, vec![row(0, Datum::Int(1), 1, 150, 1)]);
    let (mut subscription, sender, mut events) = started(&first);
    next_chunk(&mut events).unwrap();
    let same = answered(2, vec![row(0, Datum::Int(1), 1, 150, 2)]);
    let run = subscription.patch(&same).unwrap();
    subscription.deliver(run, &sender).unwrap();
    assert_eq!(
        next_chunk(&mut events).unwrap(),
        "id: 0/2\nevent: patch\ndata: {\"upsert\":[],\"delete\":[]}\n\n"
    );
}

#[test]
fn an_as_of_event_comes_only_when_no_commit_came_after_the_last_event() {
    let first = answered(1, Vec::new());
    let (subscription, _sender, _events) = started(&first);
    let as_of = subscription.as_of(Lsn(1), as_of_at(1)).unwrap();
    assert_eq!(
        as_of,
        "id: 0/1\nevent: as_of\ndata: \"1970-01-01T00:00:01Z\"\n\n"
    );
    assert_eq!(subscription.as_of(Lsn(2), as_of_at(2)), None);
}

/// Straum as it stands at `applied`, which it applied at `as_of_at`.
fn status(applied: Option<u64>) -> Status {
    Status {
        ready: applied.is_some(),
        applied: applied.map(Lsn),
        committed: None,
        as_of: applied.map(as_of_at),
        lag: None,
        wal: None,
        applying: None,
        loading: None,
        memory: None,
        limits: straum_app::Limits {
            max_lag: Duration::from_secs(30),
            max_retained_wal: 1 << 30,
            max_stream_memory: 1 << 30,
        },
    }
}

/// The task sends an `as_of` event only while Straum is at the id of
/// the last event, and stops when the client hung up.
#[test]
fn the_task_sends_an_as_of_event_while_no_commit_came() {
    let first = answered(1, Vec::new());
    let (subscription, sender, mut events) = started(&first);
    next_chunk(&mut events).unwrap();
    for not_now in [None, Some(2)] {
        assert!(send_as_of(&status(not_now), &subscription, &sender).is_ok());
        assert_eq!(next_chunk(&mut events), None, "{not_now:?}");
    }
    assert!(send_as_of(&status(Some(1)), &subscription, &sender).is_ok());
    assert!(send_as_of(&status(Some(1)), &subscription, &sender).is_ok());
    let as_of = next_chunk(&mut events).unwrap();
    assert!(as_of.starts_with("id: 0/1\nevent: as_of\n"), "{as_of}");
    assert_eq!(next_chunk(&mut events), None, "a full channel took one");
    drop(events);
    assert!(send_as_of(&status(Some(1)), &subscription, &sender).is_err());
}

/// The rows that the client has hold their bytes of the share and of
/// the whole budget, and an event holds its bytes until hyper drops
/// it. A run past the free bytes keeps the rows that the client has.
#[test]
fn a_subscription_holds_its_bytes_of_the_share_and_of_the_budget() {
    let share = Arc::new(Semaphore::new(10_000));
    let all = Arc::new(Semaphore::new(20_000));
    let first = answered(1, vec![row(0, Datum::Text("Bronx".into()), 1, 1, 1)]);
    let Started {
        mut subscription,
        run,
    } = Subscription::start(ask(), &first, Budget::new(&share, &all), 10_000).unwrap();
    let state = held_bytes(&first.answer.rows[0].keys);
    assert_eq!(state, size_of::<Held>() + 2 * size_of::<Datum>() + 5);
    let event = run.event.len();
    assert_eq!(share.available_permits(), 10_000 - state - event);
    assert_eq!(all.available_permits(), 20_000 - state - event);
    let (sender, mut events) = events::channel();
    subscription.deliver(run, &sender).unwrap();
    drop(next_chunk(&mut events));
    assert_eq!(share.available_permits(), 10_000 - state);

    let mut many = Vec::new();
    for kind in 0..100 {
        many.push(row(0, Datum::Int(kind), 1, 1, 1));
    }
    let refused = subscription.patch(&answered(2, many));
    assert!(matches!(refused, Err(Unwritten::NoBytes { .. })));
    assert_eq!(share.available_permits(), 10_000 - state);
    assert_eq!(subscription.rows.len(), 1);
    drop(subscription);
    assert_eq!(share.available_permits(), 10_000);
    assert_eq!(all.available_permits(), 20_000);
}

/// An event past the most bytes one event may hold is refused, and no
/// retry can fit it.
#[test]
fn an_event_past_the_most_bytes_of_one_event_is_too_big() {
    let first = answered(1, vec![row(0, Datum::Int(1), 1, 1, 1)]);
    let refused = Subscription::start(ask(), &first, budget(), 100);
    assert!(matches!(refused, Err(Unwritten::TooBig(_))));
}

#[test]
fn subscriptions_take_half_of_the_turns_and_of_the_bytes() {
    for (cores, turns) in [(1, 1), (2, 1), (3, 1), (8, 4)] {
        let shares = Shares::new(cores, 1001);
        assert_eq!(shares.turns.available_permits(), turns, "{cores} cores");
        assert_eq!(shares.bytes.available_permits(), 500);
        assert_eq!(shares.max_bytes, 500);
    }
}

/// A run needs a turn of the share and an ask turn.
#[test]
fn a_run_takes_a_turn_of_the_share_and_an_ask_turn() {
    let shares = Shares::new(2, 0);
    let ask_turns = Arc::new(Semaphore::new(1));
    let turns = take_turns(&shares, &ask_turns).unwrap();
    assert!(take_turns(&shares, &Arc::new(Semaphore::new(1))).is_none());
    drop(turns);
    assert!(take_turns(&shares, &Arc::new(Semaphore::new(0))).is_none());
    assert_eq!(shares.turns.available_permits(), 1);
    assert!(take_turns(&shares, &ask_turns).is_some());
}

/// `SplitMix64`: random enough for a test, with no crate.
struct Random(u64);

impl Random {
    fn below(&mut self, bound: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (mixed ^ (mixed >> 31)) % bound
    }
}

/// An answer at `lsn` of some of nine row keys, with values that can
/// change their raw form and keep their JSON.
fn random_answer(random: &mut Random, lsn: u64) -> Answered {
    let mut rows = Vec::new();
    for hour in 0..3 {
        for kind in [Datum::Null, Datum::Int(0), Datum::Int(1)] {
            if random.below(2) == 0 {
                continue;
            }
            let trips = i128::from(random.below(2));
            let units = i128::from(random.below(2));
            rows.push(row(hour, kind, trips, units, 1 + random.below(2)));
        }
    }
    answered(lsn, rows)
}

/// Each row of an answer by its row key, as a new ask writes it.
fn by_key(rows: &[Json]) -> BTreeMap<String, Json> {
    let mut keyed = BTreeMap::new();
    for row in rows {
        keyed.insert(key_of(row), row.clone());
    }
    keyed
}

fn key_of(row: &Json) -> String {
    format!("{} {}", row["bucket"], row["kind"])
}

fn reference(answered: &Answered) -> BTreeMap<String, Json> {
    let json = answer::write(answered, usize::MAX, &mut |_| true).unwrap();
    let json: Json = serde_json::from_slice(&json).unwrap();
    by_key(json["rows"].as_array().unwrap())
}

/// What the client has read: each row by its row key, and the id of the
/// last `rows` or `patch` event.
struct Client {
    events: Events,
    rows: BTreeMap<String, Json>,
    id: String,
}

impl Client {
    /// Reads the next event, if one is in the channel, and checks it
    /// against a new ask at its id.
    fn read(&mut self, answers: &BTreeMap<String, Answered>) {
        let Some(chunk) = next_chunk(&mut self.events) else {
            return;
        };
        let mut lines = chunk.lines();
        let id = lines.next().unwrap().strip_prefix("id: ").unwrap();
        let name = lines.next().unwrap().strip_prefix("event: ").unwrap();
        let data = lines.next().unwrap().strip_prefix("data: ").unwrap();
        let data: Json = serde_json::from_str(data).unwrap();
        match name {
            "rows" => self.rows = by_key(data["rows"].as_array().unwrap()),
            "patch" => self.patch(&data),
            "as_of" => {
                assert_eq!(id, self.id, "an as_of names other rows");
                let lsn = answers[id].applied.0;
                let written = answer::as_of_text(as_of_at(lsn));
                assert_eq!(data, Json::from(written), "an as_of of another LSN");
                return;
            }
            other => panic!("no event {other}"),
        }
        assert_eq!(self.rows, reference(&answers[id]), "the rows at {id}");
        id.clone_into(&mut self.id);
    }

    /// Applies a patch. Each row that it names changes.
    fn patch(&mut self, data: &Json) {
        for row in data["upsert"].as_array().unwrap() {
            let old = self.rows.insert(key_of(row), row.clone());
            assert_ne!(old.as_ref(), Some(row), "an upsert that changes nothing");
        }
        for key in data["delete"].as_array().unwrap() {
            let old = self.rows.remove(&key_of(key));
            assert!(old.is_some(), "a delete of a row the client lacks: {key}");
        }
    }
}

/// Seeds of the random runs.
const SEEDS: u64 = 300;
/// Commits, runs, reads and ticks of each random run.
const STEPS: usize = 60;

/// The `rows` event and each patch up to an id give the rows of a new
/// ask at that id, whatever the client reads and when. Each patch
/// holds only the rows that changed, and an `as_of` names the rows
/// that the client has.
#[test]
fn events_give_the_rows_of_a_new_ask_at_each_id() {
    for seed in 0..SEEDS {
        let mut random = Random(seed);
        let mut lsn = 1;
        let mut answers = BTreeMap::new();
        let first = random_answer(&mut random, lsn);
        let (mut subscription, sender, events) = started(&first);
        answers.insert(Lsn(lsn).to_string(), first);
        let mut client = Client {
            events,
            rows: BTreeMap::new(),
            id: String::new(),
        };
        for _ in 0..STEPS {
            let applied = Lsn(lsn).to_string();
            match random.below(4) {
                0 => {
                    lsn += 1;
                    let next = random_answer(&mut random, lsn);
                    answers.insert(Lsn(lsn).to_string(), next);
                }
                // A run even when the channel is full: then it skips.
                1 if subscription.id != Lsn(lsn) => {
                    let run = subscription.patch(&answers[&applied]).unwrap();
                    subscription.deliver(run, &sender).unwrap();
                }
                2 => client.read(&answers),
                3 if let Some(as_of) = subscription.as_of(Lsn(lsn), as_of_at(lsn)) => {
                    sender.try_send(as_of).ok();
                }
                _ => {}
            }
        }
        client.read(&answers);
        let applied = Lsn(lsn).to_string();
        let run = subscription.patch(&answers[&applied]).unwrap();
        subscription.deliver(run, &sender).unwrap();
        client.read(&answers);
        assert_eq!(client.id, applied, "seed {seed}");
    }
}
