//! Tests of the stream queue, its saved counts and its failure order.

use super::*;

use std::collections::VecDeque;

use crate::test_rng::Rng;
use crate::tests::support::{STREAM_MEMORY, later, scripted};
use crate::unexpected::Unexpected;
use crate::wire::ConnectionKind;
use straum_app::{Change, Drift};
use straum_domain::{Datum, Identifier};

/// Long enough that only a thread that stopped reading passes it.
const STALL: Duration = Duration::from_secs(10);
/// How long a test sleeps between looks, and the most a producer that
/// waits for room may take to wake.
const WAIT: Duration = Duration::from_millis(10);

/// A commit of `count` inserts into one table.
fn commit_of(count: usize) -> Commit {
    let table = Identifier::new("trips").unwrap();
    let mut changes = Vec::new();
    for _ in 0..count {
        let row = Vec::new();
        let table = table.clone();
        changes.push(Change::Insert { table, row });
    }
    Commit {
        lsn: Lsn(0x20),
        committed: SystemTime::now(),
        changes,
    }
}

/// A commit of one insert of a row holding `text` and a number.
fn commit_with_text(text: &str) -> Commit {
    let table = Identifier::new("trips").unwrap();
    let row = vec![Datum::Text(text.into()), Datum::Int(1)];
    Commit {
        lsn: Lsn(0x20),
        committed: SystemTime::now(),
        changes: vec![Change::Insert { table, row }],
    }
}

/// The writer's end and the thread's end of a stream from a fake
/// server, the thread's end not yet running, the tables loading.
fn ends(max_stream_memory: usize) -> (Stream, StreamThread) {
    let server = scripted(Vec::new());
    let connection = Connection::connect(&server.dsn, ConnectionKind::Sql).unwrap();
    let closer = connection.closer().unwrap();
    let (commits, receiver) = mpsc::channel();
    let shared = Arc::new(Shared::new(Lsn(0)));
    let thread = StreamThread {
        connection,
        decoder: Decoder::new(Vec::new(), 1, STREAM_MEMORY),
        commits,
        shared: Arc::clone(&shared),
        max_stream_memory,
        sent: Lsn(0),
        idle: Lsn(0),
        reported: Reported::at(Lsn(0)),
        last_report: Instant::now(),
    };
    let stream = Stream {
        commits: receiver,
        shared,
        closer,
        thread: None,
        applied: Lsn(0),
        loaded: false,
    };
    (stream, thread)
}

/// Once the load's check takes the commits queued before a failure,
/// the error after them fits and the check gives it, not a stream that
/// merely stopped: after a commit past the bound, and after a small one.
#[test]
fn a_check_gives_the_error_after_the_commits_queued() {
    for count in [QUEUED_CHANGES + 1, 1] {
        let (mut stream, mut thread) = ends(STREAM_MEMORY);
        // Loaded, so the queue's bounds hold the error back.
        stream.shared.loading.store(false, Ordering::Release);
        let handle = thread::spawn(move || {
            assert!(thread.deliver(Ok(commit_of(count))).unwrap());
            thread.fail(Error::Protocol(Unexpected::StreamEnded));
        });
        stream.thread = Some(handle);
        while !stream.shared.failed.load(Ordering::Acquire) {
            thread::sleep(WAIT);
        }
        let error = stream.check().unwrap_err().to_string();
        assert_eq!(
            error, "PostgreSQL sent a message that ended the stream",
            "{count}"
        );
    }
}

/// A stream that fails with a full queue and a closed connection still
/// queues its error: the check gives it, not a stream that stopped.
#[test]
fn a_full_queue_keeps_the_error_when_the_server_is_gone() {
    let (mut stream, mut thread) = ends(STREAM_MEMORY);
    stream.shared.loading.store(false, Ordering::Release);
    for _ in 0..QUEUE {
        assert!(thread.deliver(Ok(commit_of(1))).unwrap());
    }
    // A server that has not ended the stream, so the shutdown takes.
    let server = scripted(vec![later(STALL, Vec::new())]);
    thread.connection = Connection::connect(&server.dsn, ConnectionKind::Sql).unwrap();
    thread.connection.closer().unwrap().close();
    assert!(thread.report().is_err());
    // A report is due, and the server cannot take it.
    thread.last_report = Instant::now().checked_sub(REPORT_INTERVAL).unwrap();
    let handle = thread::spawn(move || thread.fail(Error::Protocol(Unexpected::StreamEnded)));
    stream.thread = Some(handle);
    while !stream.shared.failed.load(Ordering::Acquire) {
        thread::sleep(WAIT);
    }
    let error = stream.check().unwrap_err().to_string();
    assert_eq!(error, "PostgreSQL sent a message that ended the stream");
}

/// The queue takes commits until their changes reach the bound, and
/// a commit past the bound on its own into an empty queue, so a big
/// transaction still streams.
#[test]
fn the_queue_is_bounded_in_changes() {
    let bound = QUEUED_CHANGES;
    assert!(has_room(0, 1, bound));
    assert!(has_room(0, QUEUED_CHANGES * 3, bound));
    assert!(has_room(QUEUED_CHANGES - 10, 10, bound));
    assert!(!has_room(QUEUED_CHANGES - 10, 11, bound));
    assert!(!has_room(1, QUEUED_CHANGES, bound));
    assert!(!has_room(usize::MAX, 1, bound));
}

/// After the load a queue that holds `--max-stream-memory` bytes is
/// full, under its bounds in commits and changes, until the writer
/// takes a commit.
#[test]
fn after_the_load_the_queue_is_bounded_in_bytes() {
    let wide = || commit_with_text(&"x".repeat(1_000));
    let size = Size::of(&wide());
    let (mut stream, mut thread) = ends(size.bytes * 3);
    stream.shared.loading.store(false, Ordering::Release);
    for queued in 0..3 {
        assert_eq!(thread.room(size).unwrap(), Room::Fits, "{queued} queued");
        assert!(thread.deliver(Ok(wide())).unwrap());
    }
    assert_eq!(thread.room(size).unwrap(), Room::Full);
    assert_eq!(thread.room(Size::of(&commit_of(1))).unwrap(), Room::Full);
    stream.next(Duration::ZERO).unwrap().unwrap();
    assert_eq!(thread.room(size).unwrap(), Room::Fits);
}

/// After the load an empty queue takes a commit of any size, so a
/// commit past the bound in bytes still streams, alone.
#[test]
fn an_empty_queue_takes_a_commit_of_any_size() {
    let wide = commit_with_text(&"x".repeat(1_000));
    let size = Size::of(&wide);
    let (stream, mut thread) = ends(size.bytes / 2);
    stream.shared.loading.store(false, Ordering::Release);
    assert_eq!(thread.room(size).unwrap(), Room::Fits);
    assert!(thread.deliver(Ok(wide)).unwrap());
    assert_eq!(thread.room(Size::of(&commit_of(1))).unwrap(), Room::Full);
}

/// While the tables load the thread queues every commit it reads,
/// with nobody taking them, past the bound that holds after.
#[test]
fn while_loading_the_queue_holds_more_than_its_bound() {
    let (stream, mut thread) = ends(STREAM_MEMORY);
    let shared = Arc::clone(&stream.shared);
    let (done, delivered) = mpsc::channel();
    let handle = thread::spawn(move || {
        for _ in 0..QUEUE * 4 {
            let Ok(true) = thread.deliver(Ok(commit_of(1))) else {
                return;
            };
        }
        done.send(()).unwrap();
    });
    let finished = delivered.recv_timeout(STALL);
    // Lets a thread waiting for room go.
    shared.stop.store(true, Ordering::Release);
    handle.join().unwrap();
    let queued = shared.queued_commits.load(Ordering::Acquire);
    assert!(finished.is_ok(), "the thread stopped at {queued} commits");
    assert_eq!(queued, QUEUE * 4);
}

/// Past `--max-stream-memory` the stream fails, and the writer hears it
/// after the commits queued, with what was held and the limit. Up to
/// the limit it does not.
#[test]
fn past_the_stream_memory_the_stream_fails() {
    let bytes = footprint(&commit_of(1));
    let (mut stream, mut thread) = ends(bytes * 3);
    for _ in 0..3 {
        assert!(thread.deliver(Ok(commit_of(1))).unwrap());
    }
    let error = thread.deliver(Ok(commit_of(1))).unwrap_err();
    thread.fail(error);
    let error = stream.check().unwrap_err().to_string();
    let held = bytes * 4;
    let limit = bytes * 3;
    assert_eq!(
        error,
        format!(
            "the stream holds {held} bytes of commits while the tables load, past the \
             --max-stream-memory limit of {limit}"
        )
    );
}

/// While the tables load an empty queue takes a transaction at the byte
/// limit of the decoder, though its commit counts more bytes than its
/// changes. A second such commit still fails the stream.
#[test]
fn while_loading_an_empty_queue_takes_a_transaction_at_the_limit() {
    let wide = || commit_with_text(&"x".repeat(1_000));
    let limit = wide().changes.iter().map(decode::footprint).sum();
    let (_stream, mut thread) = ends(limit);
    assert!(thread.deliver(Ok(wide())).unwrap());
    let error = thread.deliver(Ok(wide())).unwrap_err();
    assert!(matches!(error, Error::StreamMemory { .. }), "{error}");
}

/// Once the writer takes its first commit the queue's bounds hold
/// again: the thread may queue more of a backlog from the load only
/// once the writer has taken it below them, in commits and in changes.
#[test]
fn after_the_load_the_queue_is_bounded_again() {
    let one = Size::of(&commit_of(1));
    let (mut stream, mut thread) = ends(STREAM_MEMORY);
    let backlog = QUEUE * 2;
    // Room is checked first: a stream that bounds the queue while the
    // tables load would block in `deliver`, with nobody to drain it.
    for queued in 0..backlog {
        assert_eq!(thread.room(one).unwrap(), Room::Fits, "{queued} queued");
        assert!(thread.deliver(Ok(commit_of(1))).unwrap());
    }
    assert_eq!(thread.room(one).unwrap(), Room::Fits);
    let mut taken = 0;
    while stream.next(Duration::ZERO).unwrap().is_some() {
        taken += 1;
        let left = backlog - taken;
        let room = if left < QUEUE { Room::Fits } else { Room::Full };
        assert_eq!(thread.room(one).unwrap(), room, "{left} queued");
    }
    assert_eq!(taken, backlog);

    let (mut stream, mut thread) = ends(STREAM_MEMORY);
    for queued in 0..3 {
        let half = commit_of(QUEUED_CHANGES / 2);
        let size = Size::of(&half);
        assert_eq!(thread.room(size).unwrap(), Room::Fits, "{queued} queued");
        assert!(thread.deliver(Ok(half)).unwrap());
    }
    stream.next(Duration::ZERO).unwrap().unwrap();
    assert_eq!(thread.room(one).unwrap(), Room::Full);
    stream.next(Duration::ZERO).unwrap().unwrap();
    assert_eq!(thread.room(one).unwrap(), Room::Fits);
}

/// The count of bytes queued goes back to zero once the writer has
/// taken everything queued, through `next` and through `check`.
#[test]
fn the_bytes_queued_return_to_zero() {
    let (mut stream, mut thread) = ends(STREAM_MEMORY);
    let commits = [commit_of(1), commit_of(5), commit_with_text("trip")];
    let mut total = 0;
    for commit in commits {
        total += footprint(&commit);
        assert!(thread.deliver(Ok(commit)).unwrap());
    }
    let shared = Arc::clone(&stream.shared);
    assert_eq!(shared.queued_bytes.load(Ordering::Acquire), total);
    stream.next(Duration::ZERO).unwrap().unwrap();
    assert!(shared.queued_bytes.load(Ordering::Acquire) < total);
    thread.fail(Error::Protocol(Unexpected::StreamEnded));
    stream.check().unwrap_err();
    assert_eq!(shared.queued_bytes.load(Ordering::Acquire), 0);
    assert_eq!(shared.queued_changes.load(Ordering::Acquire), 0);
}

/// A commit's footprint counts its text by length, and nothing else
/// of a row varies.
#[test]
fn a_commit_counts_its_text() {
    let empty = footprint(&commit_with_text(""));
    assert_eq!(
        footprint(&commit_with_text(&"x".repeat(1000))),
        empty + 1000
    );
    assert_eq!(footprint(&commit_with_text("")), empty);
    assert!(empty > footprint(&commit_of(1)));
}

/// A status update names one position three times, in the order and
/// size the protocol gives, and asks for no reply.
#[test]
fn a_status_update_names_the_position() {
    let message = status_update(0x16_B374_D848);
    assert_eq!(message.len(), STATUS_UPDATE_SIZE);
    assert_eq!(message[0], b'r');
    for position in 0..STATUS_UPDATE_POSITIONS {
        let at = 1 + 8 * position;
        let bytes: [u8; 8] = message[at..at + 8].try_into().unwrap();
        assert_eq!(u64::from_be_bytes(bytes), 0x16_B374_D848);
    }
    assert_eq!(message[STATUS_UPDATE_SIZE - 1], 0);
    assert_ne!(status_update(1), status_update(2));
}

/// A changed private payload makes a second size scan leave counts behind.
/// The public stream never changes a commit in the queue.
fn with_changed_payload() -> (Stream, StreamThread) {
    let (stream, mut thread) = ends(STREAM_MEMORY);
    let commit = commit_with_text("a text value whose bytes were counted");
    let bytes = footprint(&commit);
    assert!(thread.deliver(Ok(commit)).unwrap());
    let mut queued = stream.commits.try_recv().unwrap().unwrap();
    assert_eq!(queued.size.bytes, bytes);
    assert_eq!(queued.size.changes, 1);
    queued.commit.changes.clear();
    assert!(thread.commits.send(Ok(queued)).is_ok());
    (stream, thread)
}

#[test]
fn next_uses_the_size_counted_before_send() {
    let (mut stream, _thread) = with_changed_payload();
    let commit = stream.next(Duration::ZERO).unwrap().unwrap();
    assert_eq!(commit.changes, Vec::<Change>::new());
    assert_counts(&stream, &VecDeque::new(), 0, "cached next");
}

#[test]
fn a_check_uses_the_size_counted_before_send() {
    let (mut stream, mut thread) = with_changed_payload();
    thread.fail(Error::Protocol(Unexpected::StreamEnded));
    assert!(matches!(
        stream.check(),
        Err(Error::Protocol(Unexpected::StreamEnded))
    ));
    assert_counts(&stream, &VecDeque::new(), 1, "cached check");
}

/// The reference walks the rows instead of using the queue's saved size.
fn reference_bytes(commit: &Commit) -> usize {
    let mut bytes = size_of::<Commit>() + commit.changes.len() * size_of::<Change>();
    for change in &commit.changes {
        let rows: &[&[Datum]] = match change {
            Change::Insert { row, .. } => &[row],
            Change::Update { old, new, .. } => &[old, new],
            Change::Delete { old, .. } => &[old],
            Change::Truncate { .. } | Change::Unfit { .. } => &[],
        };
        for row in rows {
            bytes += size_of_val(*row);
            for value in *row {
                if let Datum::Text(text) = value {
                    bytes += text.len();
                }
            }
        }
    }
    bytes
}

fn assert_counts(stream: &Stream, reference: &VecDeque<Commit>, errors: usize, context: &str) {
    let mut bytes = 0;
    let mut changes = 0;
    for commit in reference {
        bytes += reference_bytes(commit);
        changes += commit.changes.len();
    }
    assert_eq!(stream.held_bytes(), bytes, "{context}");
    assert_eq!(
        stream.shared.queued_changes.load(Ordering::Acquire),
        changes,
        "{context}"
    );
    // Errors retain their place in the count after the caller takes them.
    assert_eq!(
        stream.shared.queued_commits.load(Ordering::Acquire),
        reference.len() + errors,
        "{context}"
    );
}

fn random_row(rng: &mut Rng) -> Vec<Datum> {
    vec![
        Datum::Null,
        Datum::Int(i64::try_from(rng.below(1_000)).unwrap()),
        Datum::Text("trip".repeat(rng.below_usize(100)).into()),
        Datum::Text("é".repeat(rng.below_usize(100)).into()),
    ]
}

fn random_commit(rng: &mut Rng, lsn: u64, seen: &mut [usize; 5]) -> Commit {
    let mut changes = Vec::new();
    for _ in 0..rng.below_usize(9) {
        let table = Identifier::new("trips").unwrap();
        let kind = rng.below_usize(seen.len());
        seen[kind] += 1;
        let change = match kind {
            0 => Change::Insert {
                table,
                row: random_row(rng),
            },
            1 => Change::Update {
                table,
                old: random_row(rng),
                new: random_row(rng),
            },
            2 => Change::Delete {
                table,
                old: random_row(rng),
            },
            3 => Change::Truncate { table },
            _ => Change::Unfit {
                table,
                drift: Drift::Altered,
            },
        };
        changes.push(change);
    }
    Commit {
        lsn: Lsn(lsn),
        committed: SystemTime::UNIX_EPOCH + Duration::from_secs(lsn),
        changes,
    }
}

/// Partial drains and both error paths must leave the reference counts.
#[test]
fn queue_counts_follow_a_random_reference() {
    let mut seen = [0; 5];
    for seed in 0..32 {
        let mut rng = Rng::new(seed);
        let (mut stream, mut thread) = ends(STREAM_MEMORY);
        let mut reference = VecDeque::new();
        for step in 0..256 {
            let context = format!("seed {seed}, step {step}");
            if reference.len() < QUEUE / 2 && rng.below(3) != 0 {
                let commit = random_commit(&mut rng, step + 1, &mut seen);
                reference.push_back(commit.clone());
                assert!(thread.deliver(Ok(commit)).unwrap(), "{context}");
            } else {
                let applied = stream.applied;
                let actual = stream.next(Duration::ZERO).unwrap();
                assert_eq!(actual, reference.pop_front(), "{context}");
                assert_eq!(
                    stream.shared.applied.load(Ordering::Acquire),
                    applied.0,
                    "{context}"
                );
            }
            stream.check().unwrap();
            assert_counts(&stream, &reference, 0, &context);
        }
        thread.fail(Error::Protocol(Unexpected::StreamEnded));
        let context = format!("seed {seed}, failure");
        assert_counts(&stream, &reference, 1, &context);
        for _ in 0..rng.below_usize(reference.len() + 1) {
            assert_eq!(
                stream.next(Duration::ZERO).unwrap(),
                reference.pop_front(),
                "{context}"
            );
            assert_counts(&stream, &reference, 1, &context);
        }
        let error = if seed % 2 == 0 {
            stream.check().unwrap_err()
        } else {
            while let Some(commit) = reference.pop_front() {
                assert_eq!(stream.next(Duration::ZERO).unwrap(), Some(commit));
                assert_counts(&stream, &reference, 1, &context);
            }
            stream.next(Duration::ZERO).unwrap_err()
        };
        assert!(matches!(error, Error::Protocol(Unexpected::StreamEnded)));
        reference.clear();
        assert_counts(&stream, &reference, 1, &context);
    }
    for count in seen {
        assert!(count > 0);
    }
}

/// A thread waiting on a full queue wakes at once when the writer takes a
/// commit, without sleeping through `WAIT`, and also wakes at once when
/// the stream drops.
#[test]
fn full_queue_wakes_immediately_on_count_out_and_drop() {
    let (mut stream, mut thread) = ends(STREAM_MEMORY);
    stream.shared.loading.store(false, Ordering::Release);
    stream.loaded = true;
    for _ in 0..QUEUE {
        assert!(thread.deliver(Ok(commit_of(1))).unwrap());
    }
    let shared = Arc::clone(&stream.shared);
    let (done_tx, done_rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        assert!(thread.deliver(Ok(commit_of(1))).unwrap());
        done_tx.send(Instant::now()).unwrap();
        // Second full-queue block, woken by Stream::drop.
        assert!(!thread.deliver(Ok(commit_of(1))).unwrap());
    });
    // Wait until the producer enters the condition variable wait.
    while !shared.room_waiting.load(Ordering::Acquire) {
        thread::yield_now();
    }
    let freed_at = Instant::now();
    assert!(stream.next(Duration::ZERO).unwrap().is_some());
    let woke_at = done_rx.recv_timeout(STALL).unwrap();
    let latency = woke_at.saturating_duration_since(freed_at);
    assert!(
        latency < WAIT,
        "producer woke after {latency:?}, expected under {WAIT:?}"
    );
    while !shared.room_waiting.load(Ordering::Acquire) {
        thread::yield_now();
    }
    let dropped_at = Instant::now();
    drop(stream);
    handle.join().unwrap();
    let drop_latency = dropped_at.elapsed();
    assert!(
        drop_latency < Duration::from_millis(500),
        "drop took {drop_latency:?}"
    );
}

/// Zero-wait `next` uses non-blocking receive, caches `loaded`, and
/// reports a disconnected channel as `Error::Stopped`.
#[test]
fn zero_wait_next_drains_and_caches_loaded() {
    let (mut stream, mut thread) = ends(STREAM_MEMORY);
    assert!(!stream.loaded);
    assert_eq!(stream.next(Duration::ZERO).unwrap(), None);
    assert!(stream.loaded);
    assert!(!stream.shared.loading.load(Ordering::Acquire));
    assert!(thread.deliver(Ok(commit_of(1))).unwrap());
    assert!(stream.next(Duration::ZERO).unwrap().is_some());
    assert_eq!(stream.next(Duration::ZERO).unwrap(), None);
    drop(thread);
    assert!(matches!(stream.next(Duration::ZERO), Err(Error::Stopped)));
}

/// A stream thread that ends without `fail`, as after a panic, makes
/// the load's check give an error: a closed channel alone must not let
/// the load go on.
#[test]
fn a_check_gives_an_error_when_the_thread_ends_without_failing() {
    let (mut stream, thread) = ends(STREAM_MEMORY);
    assert!(stream.check().is_ok());
    drop(thread);
    assert!(!stream.shared.failed.load(Ordering::Acquire));
    assert!(matches!(stream.check(), Err(Error::Stopped)));
}
