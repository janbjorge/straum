//! The tests of `subscribe.rs`: the events of a subscription, the feed
//! that clients of equal asks share, and the diff of the rows of each
//! client against a new ask at each id.

use std::collections::{BTreeMap, BTreeSet};
use std::pin::Pin;
use std::task::{Context, Waker};
use std::time::{SystemTime, UNIX_EPOCH};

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
fn next_bytes(events: &mut Events) -> Option<Bytes> {
    let mut context = Context::from_waker(Waker::noop());
    let Poll::Ready(Some(Ok(frame))) = Pin::new(events).poll_frame(&mut context) else {
        return None;
    };
    Some(frame.into_data().unwrap())
}

fn next_chunk(events: &mut Events) -> Option<String> {
    let data = next_bytes(events)?;
    Some(String::from_utf8(data.to_vec()).unwrap())
}

/// A client whose first ask gave `first`, as the route makes it, and its
/// body.
fn subscriber(first: &Answered) -> (Subscriber, Events) {
    let First { state, event, .. } = super::first(ask(), first, budget(), usize::MAX).unwrap();
    let (sender, events) = events::channel();
    sender.try_send(event).unwrap();
    let subscriber = Subscriber {
        sender,
        has: Arc::new(state),
        deadline: Instant::now(),
    };
    (subscriber, events)
}

/// Sends the patches to `answered` with a budget that has room for all.
fn send(answered: &Answered, subscribers: &mut [Subscriber]) -> Arc<State> {
    send_patches(answered, subscribers, &budget(), usize::MAX).unwrap()
}

#[test]
fn the_rows_event_is_the_answer_with_its_row_key() {
    let first = answered(1, vec![row(0, Datum::Int(1), 2, 150, 2)]);
    let (_subscriber, mut events) = subscriber(&first);
    assert_eq!(
        next_chunk(&mut events).unwrap(),
        concat!(
            "id: 0/1\nevent: rows\ndata: ",
            r#"{"as_of":"1970-01-01T00:00:01Z","rows":[{"bucket":"1970-01-01T00:00:00Z","kind":1,"trips":2,"fare_avg":1.5}],"key":["bucket","kind"]}"#,
            "\n\n"
        )
    );
}

/// A client that does not read receives fewer events, and keeps its
/// rows. The next patch that it receives holds each change since the
/// last event it read. A client that reads receives each patch.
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
    let (slow, mut slow_events) = subscriber(&first);
    let (mut fast, mut fast_events) = subscriber(&first);
    fast.has = Arc::clone(&slow.has);
    next_chunk(&mut fast_events).unwrap();
    let mut subscribers = [slow, fast];
    let changed = answered(
        2,
        vec![row(0, one.clone(), 2, 100, 1), row(0, two, 1, 100, 1)],
    );
    send(&changed, &mut subscribers);
    assert_eq!(
        subscribers[0].has.id,
        Lsn(1),
        "the client did not read the rows"
    );
    assert_eq!(subscribers[1].has.id, Lsn(2));
    assert!(
        next_chunk(&mut slow_events)
            .unwrap()
            .starts_with("id: 0/1\nevent: rows\n")
    );
    next_chunk(&mut fast_events).unwrap();
    let last = answered(
        3,
        vec![row(0, one, 2, 100, 1), row(1, Datum::Null, 1, 0, 1)],
    );
    send(&last, &mut subscribers);
    assert_eq!(
        next_chunk(&mut slow_events).unwrap(),
        concat!(
            "id: 0/3\nevent: patch\ndata: ",
            r#"{"upsert":[{"bucket":"1970-01-01T00:00:00Z","kind":1,"trips":2,"fare_avg":1},"#,
            r#"{"bucket":"1970-01-01T01:00:00Z","kind":null,"trips":1,"fare_avg":0}],"#,
            r#""delete":[{"bucket":"1970-01-01T00:00:00Z","kind":2}]}"#,
            "\n\n"
        )
    );
    assert_eq!(
        next_chunk(&mut fast_events).unwrap(),
        concat!(
            "id: 0/3\nevent: patch\ndata: ",
            r#"{"upsert":[{"bucket":"1970-01-01T01:00:00Z","kind":null,"trips":1,"fare_avg":0}],"#,
            r#""delete":[{"bucket":"1970-01-01T00:00:00Z","kind":2}]}"#,
            "\n\n"
        )
    );
    assert_eq!(next_chunk(&mut slow_events), None);
    assert!(Arc::ptr_eq(&subscribers[0].has, &subscribers[1].has));
}

/// Clients with one state receive one patch: clones of the same bytes.
/// A client that lacks no rows receives none.
#[test]
fn clients_with_one_state_receive_the_same_bytes() {
    let first = answered(1, vec![row(0, Datum::Int(1), 1, 100, 1)]);
    let mut subscribers = Vec::new();
    let mut bodies = Vec::new();
    for _ in 0..3 {
        let (subscriber, mut events) = subscriber(&first);
        next_chunk(&mut events).unwrap();
        subscribers.push(subscriber);
        bodies.push(events);
    }
    let shared = Arc::clone(&subscribers[0].has);
    subscribers[1].has = Arc::clone(&shared);
    let next = answered(2, vec![row(0, Datum::Int(1), 2, 100, 1)]);
    let (mut current, mut current_events) = subscriber(&next);
    next_chunk(&mut current_events).unwrap();
    let new = send(&next, &mut subscribers);
    let mut chunks = Vec::new();
    for events in &mut bodies {
        chunks.push(next_bytes(events).unwrap());
    }
    assert_eq!(
        chunks[0].as_ptr(),
        chunks[1].as_ptr(),
        "one state, one event"
    );
    assert_ne!(chunks[0].as_ptr(), chunks[2].as_ptr(), "a state of its own");
    assert_eq!(chunks[0], chunks[2]);
    assert_eq!(new.id, Lsn(2));
    let again = send(&next, std::slice::from_mut(&mut current));
    assert_eq!(next_chunk(&mut current_events), None);
    assert!(
        Arc::ptr_eq(&current.has, &again),
        "it shares the equal rows"
    );
}

/// A run that no commit touched builds no rows. Each client with room
/// receives an empty patch at the new id, and the new state shares the
/// rows of the oldest client.
#[test]
fn a_run_that_no_commit_touched_shares_the_oldest_rows() {
    let rows = vec![row(0, Datum::Int(1), 1, 100, 1)];
    let mut subscribers = Vec::new();
    let mut bodies = Vec::new();
    for lsn in [2, 1] {
        let (subscriber, mut events) = subscriber(&answered(lsn, rows.clone()));
        next_chunk(&mut events).unwrap();
        subscribers.push(subscriber);
        bodies.push(events);
    }
    let oldest = Arc::clone(&subscribers[1].has);
    let new = send_same(Lsn(3), &mut subscribers, &budget()).unwrap();
    assert!(Arc::ptr_eq(&new.rows, &oldest.rows));
    for (subscriber, events) in subscribers.iter().zip(&mut bodies) {
        assert!(Arc::ptr_eq(&subscriber.has, &new));
        assert_eq!(
            next_chunk(events).unwrap(),
            "id: 0/3\nevent: patch\ndata: {\"upsert\":[],\"delete\":[]}\n\n"
        );
    }
}

/// A row whose JSON does not change is not sent, though its raw value
/// changed: the hash is over the JSON that an event writes.
#[test]
fn a_row_whose_json_is_the_same_is_not_sent() {
    let first = answered(1, vec![row(0, Datum::Int(1), 1, 150, 1)]);
    let (subscriber, mut events) = subscriber(&first);
    next_chunk(&mut events).unwrap();
    let same = answered(2, vec![row(0, Datum::Int(1), 1, 150, 2)]);
    send(&same, &mut [subscriber]);
    assert_eq!(
        next_chunk(&mut events).unwrap(),
        "id: 0/2\nevent: patch\ndata: {\"upsert\":[],\"delete\":[]}\n\n"
    );
}

/// Equal texts give equal hashes in one process. Another text, or a change
/// of one byte, gives another hash.
#[test]
fn a_hash_changes_with_each_byte_of_the_json() {
    let text = r#"{"bucket":"2024-01-01T03:00:00Z","kind":1,"trips":1,"fare":1.00}"#;
    assert_eq!(hash_of(text), hash_of(text));
    assert_ne!(
        hash_of(text),
        hash_of(r#"{"bucket":"2024-01-01T04:00:00Z","kind":null}"#)
    );
    for index in 0..text.len() {
        let mut changed = text.as_bytes().to_vec();
        changed[index] ^= 1;
        let changed = String::from_utf8(changed).unwrap();
        assert_ne!(hash_of(text), hash_of(&changed), "byte {index}");
    }
}

/// The two lanes of a hash have different keys, so they give different
/// hashes of one text. A hash with one lane twice, or with no second lane,
/// fails here.
#[test]
fn the_two_lanes_of_a_hash_differ() {
    let [first, second] = hash_of(r#"{"kind":1}"#);
    assert_ne!(first, second);
    assert_ne!(second, 0);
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

/// The task sends an `as_of` event only to a client at the applied LSN,
/// and only while its channel has room.
#[test]
fn an_as_of_event_comes_only_when_no_commit_came_after_the_last_event() {
    let first = answered(1, Vec::new());
    let (subscriber, mut events) = subscriber(&first);
    next_chunk(&mut events).unwrap();
    let subscribers = [subscriber];
    for not_now in [None, Some(2)] {
        send_as_of(&status(not_now), &subscribers);
        assert_eq!(next_chunk(&mut events), None, "{not_now:?}");
    }
    send_as_of(&status(Some(1)), &subscribers);
    send_as_of(&status(Some(1)), &subscribers);
    assert_eq!(
        next_chunk(&mut events).unwrap(),
        "id: 0/1\nevent: as_of\ndata: \"1970-01-01T00:00:01Z\"\n\n"
    );
    assert_eq!(next_chunk(&mut events), None, "a full channel took one");
}

/// A run is needed while a client with room lacks the rows at the
/// applied LSN.
#[test]
fn a_run_is_needed_only_for_a_client_with_room_that_lacks_the_rows() {
    let first = answered(1, Vec::new());
    let (subscriber, mut events) = subscriber(&first);
    let subscribers = [subscriber];
    assert!(
        !needs_run(&subscribers, Some(Lsn(2))),
        "the rows are not read"
    );
    next_chunk(&mut events).unwrap();
    assert!(!needs_run(&subscribers, Some(Lsn(1))));
    assert!(needs_run(&subscribers, Some(Lsn(2))));
    assert!(!needs_run(&[], Some(Lsn(2))));
}

/// The rows that a client has hold their bytes of the share and of the
/// whole budget, and an event holds its bytes until hyper drops it. A
/// run past the free bytes keeps the rows that the client has.
#[test]
fn a_state_holds_its_bytes_of_the_share_and_of_the_budget() {
    let share = Arc::new(Semaphore::new(10_000));
    let all = Arc::new(Semaphore::new(20_000));
    let first = answered(1, vec![row(0, Datum::Text("Bronx".into()), 1, 1, 1)]);
    let budget = Budget::new(&share, &all);
    let First { state, event, .. } = super::first(ask(), &first, budget.empty(), 10_000).unwrap();
    let held = held_bytes(&first.answer.rows[0].keys);
    assert_eq!(held, size_of::<Held>() + 2 * size_of::<Datum>() + 5);
    let length = event.len();
    assert_eq!(share.available_permits(), 10_000 - held - length);
    assert_eq!(all.available_permits(), 20_000 - held - length);
    let (sender, mut events) = events::channel();
    sender.try_send(event).unwrap();
    drop(next_chunk(&mut events));
    assert_eq!(share.available_permits(), 10_000 - held);

    let mut subscribers = [Subscriber {
        sender,
        has: Arc::new(state),
        deadline: Instant::now(),
    }];
    let mut many = Vec::new();
    for kind in 0..100 {
        many.push(row(0, Datum::Int(kind), 1, 1, 1));
    }
    let refused = send_patches(&answered(2, many), &mut subscribers, &budget, 10_000);
    assert!(matches!(refused, Err(Unwritten::NoBytes { .. })));
    assert_eq!(share.available_permits(), 10_000 - held);
    assert_eq!(subscribers[0].has.rows.len(), 1);
    drop(subscribers);
    assert_eq!(share.available_permits(), 10_000);
    assert_eq!(all.available_permits(), 20_000);
}

/// An event past the most bytes one event may hold is refused, and no
/// retry can fit it.
#[test]
fn an_event_past_the_most_bytes_of_one_event_is_too_big() {
    let first = answered(1, vec![row(0, Datum::Int(1), 1, 1, 1)]);
    let refused = super::first(ask(), &first, budget(), 100);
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

/// An ask of the trips by bucket alone: not equal to [`ask`].
fn other_ask() -> Ask {
    Ask {
        keys: vec![straum_domain::AskKey::Key(
            Identifier::new("bucket").unwrap(),
        )],
        ..ask()
    }
}

/// Joins a client whose first ask gave `answered` to the feed of `asked`,
/// as the route does.
fn join(shares: &Shares, asked: Ask, answered: &Answered) -> (Joined, Events) {
    let First { state, event, .. } =
        super::first(asked.clone(), answered, budget(), usize::MAX).unwrap();
    let (sender, events) = events::channel();
    sender.try_send(event).unwrap();
    (shares.join(asked, state, sender, Instant::now()), events)
}

/// The first client of an ask starts its feed. A client of an equal ask
/// joins that feed, and shares its state at the same id. A client of
/// another ask starts a feed of its own.
#[test]
fn a_client_joins_the_feed_of_an_equal_ask() {
    let shares = Shares::new(2, 1 << 30);
    let first = answered(1, vec![row(0, Datum::Int(1), 1, 100, 1)]);
    assert!(!shares.runs(&ask()));
    let (Joined::New(listed, founder), _founder_events) = join(&shares, ask(), &first) else {
        panic!("no feed started");
    };
    assert!(shares.runs(&ask()));
    assert!(!shares.runs(&other_ask()));
    let (Joined::Feed, _events) = join(&shares, ask(), &first) else {
        panic!("an equal ask started a feed");
    };
    let later = answered(2, Vec::new());
    let (Joined::Feed, _later_events) = join(&shares, ask(), &later) else {
        panic!("an equal ask started a feed");
    };
    let joined = listed.take_joined();
    assert_eq!(joined.len(), 2);
    assert!(
        Arc::ptr_eq(&joined[0].has, &founder.has),
        "one state at one id"
    );
    assert!(
        !Arc::ptr_eq(&joined[1].has, &founder.has),
        "a state of its own"
    );
    let (Joined::New(other, _), _other_events) = join(&shares, other_ask(), &first) else {
        panic!("another ask joined a feed");
    };
    assert_eq!(lock(&shares.feeds).len(), 2);
    drop(other);
    assert!(
        !shares.runs(&other_ask()),
        "a feed leaves the list when its task ends"
    );
    assert!(shares.runs(&ask()));
}

/// A feed with no client leaves the list, unless a client joined. A
/// feed that closes gives each client that joined, so each receives its
/// last event.
#[test]
fn a_feed_leaves_the_list_only_when_no_client_joined() {
    let shares = Shares::new(2, 1 << 30);
    let first = answered(1, Vec::new());
    let (Joined::New(listed, _), _events) = join(&shares, ask(), &first) else {
        panic!("no feed started");
    };
    let (Joined::Feed, _joined_events) = join(&shares, ask(), &first) else {
        panic!("an equal ask started a feed");
    };
    assert!(!listed.leave_unless_joined());
    assert!(shares.runs(&ask()));
    assert_eq!(listed.close().len(), 1);
    assert!(!shares.runs(&ask()));
    let (Joined::New(again, _), _again_events) = join(&shares, ask(), &first) else {
        panic!("a client joined a closed feed");
    };
    assert!(again.leave_unless_joined());
    assert!(!shares.runs(&ask()));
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

/// What a client has read: each row by its row key, and the id of the
/// last `rows` or `patch` event.
struct Client {
    events: Events,
    rows: BTreeMap<String, Json>,
    id: String,
}

impl Client {
    fn new(events: Events) -> Client {
        Client {
            events,
            rows: BTreeMap::new(),
            id: String::new(),
        }
    }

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
/// Commits, runs, joins, reads and ticks of each random run.
const STEPS: usize = 80;
/// The slow client reads one in this many of its turns to read.
const SLOW: u64 = 6;

/// A feed and its clients in a test: the task of the feed is the test.
struct Fed {
    shares: Shares,
    listed: Option<Listed>,
    subscribers: Vec<Subscriber>,
    clients: Vec<Client>,
}

impl Fed {
    /// A client asks at `answered` and joins the feed, as the route does.
    fn join(&mut self, answered: &Answered) {
        let (joined, events) = join(&self.shares, ask(), answered);
        if let Joined::New(listed, first) = joined {
            self.listed = Some(listed);
            self.subscribers.push(first);
        }
        self.clients.push(Client::new(events));
    }

    /// One run of the feed at `lsn`, as the task does it. It sends an
    /// empty patch when no commit after the oldest rows of a client is in
    /// `touched`.
    fn run(&mut self, answers: &BTreeMap<String, Answered>, touched: &BTreeSet<Lsn>, lsn: u64) {
        let listed = self.listed.as_ref().unwrap();
        self.subscribers.append(&mut listed.take_joined());
        let since = oldest(&self.subscribers).id;
        let applied = Lsn(lsn);
        let untouched =
            since == applied || touched.range(Lsn(since.0 + 1)..=applied).next().is_none();
        let latest = if untouched {
            send_same(applied, &mut self.subscribers, &budget()).unwrap()
        } else {
            send(&answers[&applied.to_string()], &mut self.subscribers)
        };
        lock(&listed.feed.joins).latest = latest;
    }
}

/// The `rows` event and each patch up to an id give the rows of a new
/// ask at that id, whatever each client reads and when. Clients join the
/// feed at random steps, and one client is slow. Each patch holds only
/// the rows that changed, and an `as_of` names the rows that the client
/// has. Some commits touch nothing that the ask reads, and a run after
/// them reads no rows.
#[test]
fn events_give_the_rows_of_a_new_ask_at_each_id() {
    for seed in 0..SEEDS {
        let mut random = Random(seed);
        let mut lsn = 1;
        let mut answers = BTreeMap::new();
        // The commits that touched what the ask reads.
        let mut touched = BTreeSet::new();
        answers.insert(Lsn(lsn).to_string(), random_answer(&mut random, lsn));
        let mut fed = Fed {
            shares: Shares::new(2, 1 << 30),
            listed: None,
            subscribers: Vec::new(),
            clients: Vec::new(),
        };
        fed.join(&answers[&Lsn(lsn).to_string()]);
        for _ in 0..STEPS {
            let applied = Lsn(lsn).to_string();
            match random.below(7) {
                0 => {
                    lsn += 1;
                    touched.insert(Lsn(lsn));
                    let next = random_answer(&mut random, lsn);
                    answers.insert(Lsn(lsn).to_string(), next);
                }
                1 => {
                    let rows = answers[&applied].answer.rows.clone();
                    lsn += 1;
                    answers.insert(Lsn(lsn).to_string(), answered(lsn, rows));
                }
                // A run even when a channel is full: then that client keeps
                // its rows.
                2 => fed.run(&answers, &touched, lsn),
                3 => fed.join(&answers[&applied]),
                4 | 5 => {
                    let clients = u64::try_from(fed.clients.len()).unwrap();
                    let reader = usize::try_from(random.below(clients)).unwrap();
                    // Client 0 is slow: it seldom reads.
                    if reader > 0 || random.below(SLOW) == 0 {
                        fed.clients[reader].read(&answers);
                    }
                }
                _ => send_as_of(&status(Some(lsn)), &fed.subscribers),
            }
        }
        for client in &mut fed.clients {
            client.read(&answers);
        }
        let applied = Lsn(lsn).to_string();
        fed.run(&answers, &touched, lsn);
        for client in &mut fed.clients {
            client.read(&answers);
            assert_eq!(client.id, applied, "seed {seed}");
        }
    }
}
