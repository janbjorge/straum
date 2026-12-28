//! Tests of the stream's queue: its bounds, its wake-ups and the order of
//! its failure.

use super::*;

use std::sync::mpsc;

use crate::tests::support::{STREAM_MEMORY, scripted};
use crate::wire::ConnectionKind;
use straum_app::Change;
use straum_domain::{Datum, Identifier};

/// Long enough that only a thread that stopped reading passes it.
const STALL: Duration = Duration::from_secs(10);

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

/// A commit whose footprint is above a kilobyte.
fn wide() -> Commit {
    commit_with_text(&"x".repeat(1_000))
}

/// The writer's end and the thread's end of a stream from a fake
/// server, the thread's end not yet running, the tables loading.
fn ends(max_stream_memory: usize) -> (Stream, StreamThread) {
    let server = scripted(Vec::new());
    let connection = Connection::connect(&server.dsn, ConnectionKind::Sql).unwrap();
    let closer = connection.closer().unwrap();
    let shared = Arc::new(Shared::new(Lsn(0)));
    let thread = StreamThread {
        connection,
        decoder: Decoder::new(Vec::new(), 1, STREAM_MEMORY),
        shared: Arc::clone(&shared),
        max_stream_memory,
        sent: Lsn(0),
        idle: Lsn(0),
        last_report: Instant::now(),
    };
    let stream = Stream {
        shared,
        closer,
        thread: None,
        applied: Lsn(0),
    };
    (stream, thread)
}

/// Whether the queue of `thread` takes `commit` now.
fn has_room(thread: &StreamThread, commit: &Commit) -> bool {
    let queue = thread.shared.queue();
    (queue.has_room(footprint(commit), thread.max_stream_memory)).unwrap()
}

/// Ends `thread` as a failed read does.
fn fail(mut thread: StreamThread) {
    // A server that ends the stream, so the next read is an error.
    let server = scripted(Vec::new());
    thread.connection = Connection::connect(&server.dsn, ConnectionKind::Sql).unwrap();
    thread.connection.closer().unwrap().close();
    thread.run();
}

/// The load's check gives the error of a failed stream at once, and the
/// writer takes the commits queued before it first.
#[test]
fn a_failure_comes_after_the_commits_queued_and_a_check_gives_it_at_once() {
    for checked in [false, true] {
        let (mut stream, mut thread) = ends(STREAM_MEMORY);
        thread.deliver(wide()).unwrap();
        stream.check().unwrap();
        fail(thread);
        if !checked {
            assert!(stream.next(STALL).unwrap().is_some());
        }
        let error = if checked {
            stream.check().unwrap_err()
        } else {
            stream.next(STALL).unwrap_err()
        };
        assert!(!matches!(error, Error::Stopped), "{error}");
    }
}

/// A thread that ends without an error, as after a panic, ends the load
/// and the wait of the writer.
#[test]
fn a_thread_that_ends_without_an_error_stops_the_writer() {
    let (mut stream, thread) = ends(STREAM_MEMORY);
    assert_eq!(stream.next(Duration::ZERO).unwrap(), None);
    drop(thread);
    assert!(matches!(stream.check(), Err(Error::Stopped)));
    assert!(matches!(stream.next(STALL), Err(Error::Stopped)));
}

/// Past `--max-stream-memory` a stream fails while the tables load, and
/// says what it held. An empty queue takes a commit of any size.
#[test]
fn while_loading_the_stream_memory_bounds_the_queue() {
    let bytes = footprint(&wide());
    let limit = bytes * 3;
    let (_stream, mut thread) = ends(limit);
    for _ in 0..3 {
        thread.deliver(wide()).unwrap();
    }
    let error = thread.deliver(wide()).unwrap_err().to_string();
    let held = bytes * 4;
    assert_eq!(
        error,
        format!(
            "the stream holds {held} bytes of commits while the tables load, past the \
             --max-stream-memory limit of {limit}"
        )
    );

    let (_stream, mut thread) = ends(bytes / 2);
    thread.deliver(wide()).unwrap();
    let error = thread.deliver(wide()).unwrap_err();
    assert!(matches!(error, Error::StreamMemory { .. }), "{error}");
}

/// Once the writer takes commits, a queue at its bound waits for it and
/// does not fail: also one that the load left above the bound.
#[test]
fn after_the_load_a_full_queue_waits_for_the_writer() {
    let (mut stream, mut thread) = ends(STREAM_MEMORY);
    for _ in 0..4 {
        thread.deliver(wide()).unwrap();
    }
    thread.max_stream_memory = footprint(&wide()) * 2;
    // The first call ends the load: 3 commits stay, then 2, then 1.
    for room in [false, false, true] {
        stream.next(Duration::ZERO).unwrap().unwrap();
        assert_eq!(has_room(&thread, &wide()), room);
    }
    stream.next(Duration::ZERO).unwrap().unwrap();
    assert_eq!(stream.held_bytes(), 0);
    thread.max_stream_memory = 1;
    assert!(
        has_room(&thread, &wide()),
        "an empty queue takes any commit"
    );
}

/// `READ_AHEAD` bounds the queue after the load where
/// `--max-stream-memory` is more.
#[test]
fn after_the_load_the_read_ahead_bounds_the_queue() {
    let (mut stream, mut thread) = ends(usize::MAX);
    assert_eq!(stream.next(Duration::ZERO).unwrap(), None);
    thread.deliver(wide()).unwrap();
    let queue = thread.shared.queue();
    let left = READ_AHEAD - queue.bytes;
    assert!(queue.has_room(left, thread.max_stream_memory).unwrap());
    assert!(!queue.has_room(left + 1, thread.max_stream_memory).unwrap());
}

/// A thread that waits on a full queue goes on when the writer takes a
/// commit, and ends when the stream drops.
#[test]
fn a_full_queue_wakes_for_room_and_for_the_end() {
    let (mut stream, mut thread) = ends(1);
    assert_eq!(stream.next(Duration::ZERO).unwrap(), None);
    let (done, delivered) = mpsc::channel();
    let handle = thread::spawn(move || {
        for _ in 0..3 {
            done.send(thread.deliver(wide()).is_ok()).unwrap();
        }
    });
    assert!(delivered.recv_timeout(STALL).unwrap());
    assert!(
        delivered.recv_timeout(POLL / 10).is_err(),
        "the queue is full"
    );
    // Sooner than the next report, which wakes the thread too.
    assert!(stream.next(STALL).unwrap().is_some());
    assert!(delivered.recv_timeout(REPORT_INTERVAL / 2).unwrap());
    drop(stream);
    assert!(!delivered.recv_timeout(REPORT_INTERVAL / 2).unwrap());
    handle.join().unwrap();
}

/// The lag counts from the last commit applied. It counts from the last
/// keepalive only when the tables are loaded, every commit is applied and
/// no transaction is open. It never goes back.
#[test]
fn what_is_applied_counts_the_lag() {
    let (mut stream, mut thread) = ends(STREAM_MEMORY);
    let mut caught_up = |stream: &Stream, idle: u64, begin: bool| {
        thread.idle = Lsn(idle);
        if begin {
            let begin = pgoutput::Message::Begin { final_lsn: 0x50 };
            assert_eq!(thread.decoder.feed(&begin).unwrap(), None);
        }
        // The fake server takes no report; the count comes before it.
        thread.report().unwrap_err();
        if idle == 0x10 {
            thread.deliver(wide()).unwrap();
        }
        stream.caught_up()
    };
    assert_eq!(caught_up(&stream, 0x10, false), Lsn(0), "the tables load");
    assert_eq!(stream.next(STALL).unwrap().unwrap().lsn, Lsn(0x20));
    assert_eq!(caught_up(&stream, 0x30, false), Lsn(0), "not applied yet");
    assert_eq!(stream.next(Duration::ZERO).unwrap(), None);
    assert_eq!(caught_up(&stream, 0x30, false), Lsn(0x30), "all applied");
    assert_eq!(
        caught_up(&stream, 0x40, true),
        Lsn(0x30),
        "a transaction is open"
    );
}

/// A commit's footprint counts its text by length, and nothing else
/// of a row varies.
#[test]
fn a_commit_counts_its_text() {
    let empty = footprint(&commit_with_text(""));
    assert_eq!(footprint(&wide()), empty + 1000);
    assert!(empty > size_of::<Commit>());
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
