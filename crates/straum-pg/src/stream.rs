//! The commit stream, read by a thread that owns the replication socket.
//! The thread decodes commits ahead of the writer (`decode.rs` for the
//! logical stream, `physical.rs` for the physical one) and queues them;
//! `Stream::next` takes them off the queue for `source.rs`. Meanwhile the
//! thread answers keepalives and reports the LSN (a WAL position) it has
//! read in standby status updates, so PostgreSQL never times Straum out
//! and may recycle that WAL: the slot is never streamed again. What the
//! writer has applied goes to the lag instead (`report.rs`).
//! While the tables load the thread reads on and queues every commit, up
//! to `--max-stream-memory` bytes of them; once the writer takes the first,
//! the queue holds a few commits ahead of it, at most
//! `--max-stream-memory` bytes, and the thread waits for room.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering, fence};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use straum_app::{Commit, Lsn};

use crate::decode::{self, Decoder};
use crate::error::Error;
use crate::pgoutput::{self, CopyMessage};
use crate::physical::Replay;
use crate::report::{Progress, Reported, next_report};
use crate::unexpected::Unexpected;
use crate::value;
use crate::wal::pipeline::Sight;
use crate::wal::redo::SafePoints;
use crate::wal::transactions::{Consistency, TransactionSnapshot};
use crate::wire::{Closer, Connection};

/// How long a read waits before the thread checks whether a status update
/// is due or it should stop.
pub(crate) const POLL: Duration = Duration::from_secs(1);
/// How often the thread reports, whether or not the server asks. Short, so
/// a full queue or the wait after DDL, which stop the thread reading,
/// can't outlast a `wal_sender_timeout` of a few seconds.
pub(crate) const REPORT_INTERVAL: Duration = Duration::from_secs(1);
/// Commits read ahead of the writer once it takes them, beside
/// `--max-stream-memory` in bytes. While the tables load the bound is
/// `--max-stream-memory` alone.
const QUEUE: usize = 64;
/// Changes read ahead of the writer, beside [`QUEUE`]: 64 commits at the
/// row limit would hold gigabytes. A commit bigger than this still goes
/// in alone.
const QUEUED_CHANGES: usize = 200_000;
/// How long the thread waits for room in a full queue before trying again.
const WAIT: Duration = Duration::from_millis(10);
/// How long a failed stream may take to hand over its error once the
/// queue has room: one wait for room, with time to spare.
const FAILURE_WAIT: Duration = Duration::from_secs(5);

/// What turns the stream's bytes into commits.
pub(crate) enum Reader {
    /// pgoutput messages from a logical slot.
    Logical(Decoder),
    /// WAL from a physical slot.
    Physical(Box<Replay>),
}

impl Reader {
    /// Holds part of a transaction it hasn't handed out.
    fn in_transaction(&self) -> bool {
        match self {
            Reader::Logical(decoder) => decoder.in_transaction(),
            Reader::Physical(_) => false,
        }
    }
}

/// The writer's end of the stream.
pub(crate) struct Stream {
    commits: Receiver<Result<Queued, Error>>,
    shared: Arc<Shared>,
    closer: Closer,
    /// Other connections the thread reads, closed with the stream so a
    /// read blocked on one can't hold the join.
    others: Vec<Closer>,
    thread: Option<JoinHandle<()>>,
    /// The last commit handed out. Asking for the next one means it is
    /// applied.
    applied: Lsn,
    /// Cached once `shared.loading` is cleared, so `next` does not store
    /// on every commit.
    loaded: bool,
}

/// What the writer and the stream's thread both read and write.
struct Shared {
    /// The last commit handed out before the writer asked again.
    applied: AtomicU64,
    /// Every commit up to here is applied, as of the thread's last report.
    caught_up: AtomicU64,
    stop: AtomicBool,
    /// Set by the thread before it queues its error, which a full queue
    /// holds back.
    failed: AtomicBool,
    /// Set until the writer asks for its first commit: the tables are
    /// still loading, and the queue is bounded in bytes, not commits.
    loading: AtomicBool,
    /// Items in the queue, the thread's error among them.
    queued_commits: AtomicUsize,
    /// Changes in the queue's commits.
    queued_changes: AtomicUsize,
    /// The queue's commits' footprints, summed.
    queued_bytes: AtomicUsize,
    /// Set while the stream thread waits for queue room, so `count_out`
    /// only locks `room_lock` when the thread may be asleep.
    room_waiting: AtomicBool,
    room_lock: Mutex<()>,
    room_ready: Condvar,
    /// A physical stream's state before its load: how far it is from
    /// where every later commit is whole, the load's snapshot with the WAL
    /// position it was taken at, for the thread to take, and what the
    /// thread made of it.
    consistency: Mutex<Consistency>,
    snapshot: Mutex<Option<(TransactionSnapshot, Lsn)>>,
    sight: Mutex<Option<Sight>>,
    /// The redo points of a physical stream that a save can resume from.
    safe: Mutex<SafePoints>,
}

impl Shared {
    /// Nothing queued, nothing failed, everything before `start` applied,
    /// the tables loading.
    fn new(start: Lsn) -> Shared {
        Shared {
            applied: AtomicU64::new(start.0),
            caught_up: AtomicU64::new(start.0),
            stop: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            loading: AtomicBool::new(true),
            queued_commits: AtomicUsize::new(0),
            queued_changes: AtomicUsize::new(0),
            queued_bytes: AtomicUsize::new(0),
            room_waiting: AtomicBool::new(false),
            room_lock: Mutex::new(()),
            room_ready: Condvar::new(),
            consistency: Mutex::new(Consistency::Unknown),
            snapshot: Mutex::new(None),
            sight: Mutex::new(None),
            safe: Mutex::new(SafePoints::default()),
        }
    }
}

impl Stream {
    /// Takes over a connection on which `START_REPLICATION` has begun,
    /// streaming from `start`. Past `max_stream_memory` bytes of commits
    /// queued while the tables load, the stream fails.
    pub(crate) fn start(
        connection: Connection,
        reader: Reader,
        start: Lsn,
        max_stream_memory: usize,
    ) -> Result<Stream, Error> {
        let shared = Shared::new(start);
        Stream::spawn(connection, reader, start, shared, max_stream_memory)
    }

    /// As [`Stream::start`], for a resume that streams from `from` and
    /// has every commit up to `skip_through` applied. No table loads.
    pub(crate) fn resume(
        connection: Connection,
        reader: Reader,
        from: Lsn,
        skip_through: Lsn,
        max_stream_memory: usize,
    ) -> Result<Stream, Error> {
        let shared = Shared::new(skip_through);
        shared.loading.store(false, Ordering::Release);
        Stream::spawn(connection, reader, from, shared, max_stream_memory)
    }

    /// Starts the thread, which reports `from` until it reads past it.
    fn spawn(
        connection: Connection,
        reader: Reader,
        from: Lsn,
        shared: Shared,
        max_stream_memory: usize,
    ) -> Result<Stream, Error> {
        connection.set_read_timeout(POLL);
        let closer = connection.closer()?;
        let (commits, receiver) = mpsc::channel();
        let applied = Lsn(shared.applied.load(Ordering::Acquire));
        let loading = shared.loading.load(Ordering::Acquire);
        let before_load = matches!(reader, Reader::Physical(_)) && loading;
        let shared = Arc::new(shared);
        let thread = StreamThread {
            connection,
            reader,
            commits,
            shared: Arc::clone(&shared),
            sent: from,
            idle: from,
            reported: Reported {
                applied,
                ..Reported::at(from)
            },
            last_report: Instant::now(),
            max_stream_memory,
            before_load,
        };
        let thread = thread::Builder::new()
            .name("straum-stream".into())
            .spawn(move || thread.run())?;
        Ok(Stream {
            commits: receiver,
            shared,
            closer,
            others: Vec::new(),
            thread: Some(thread),
            applied,
            loaded: !loading,
        })
    }

    /// The newest redo point that a save at `applied` can resume from, if
    /// the stream knows one (`wal/redo.rs`).
    pub(crate) fn redo(&self, applied: Lsn) -> Option<Lsn> {
        self.shared.safe.lock().ok()?.redo(applied)
    }

    /// Closes `other` too when the stream stops: a connection its thread
    /// reads besides the stream's own.
    pub(crate) fn close_too(&mut self, other: Closer) {
        self.others.push(other);
    }

    /// The stream's error once its thread has failed, the commits queued
    /// before it dropped: a load checks between batches, so a stream that
    /// fails while the tables load stops the load then, not at its end.
    pub(crate) fn check(&mut self) -> Result<(), Error> {
        if !self.shared.failed.load(Ordering::Acquire) {
            return Ok(());
        }
        loop {
            match self.commits.recv_timeout(FAILURE_WAIT) {
                // Counted out, so the error the thread holds back finds room.
                Ok(Ok(queued)) => self.count_out(queued.size),
                Ok(Err(error)) => return Err(error),
                Err(_) => return Err(Error::Stopped),
            }
        }
    }

    /// Bytes of the commits queued, which `--max-stream-memory` bounds while
    /// the tables load.
    pub(crate) fn held_bytes(&self) -> usize {
        self.shared.queued_bytes.load(Ordering::Acquire)
    }

    /// Removes the counts saved when the commit entered the queue.
    fn count_out(&self, size: Size) {
        let shared = &self.shared;
        shared.queued_commits.fetch_sub(1, Ordering::AcqRel);
        shared
            .queued_changes
            .fetch_sub(size.changes, Ordering::AcqRel);
        shared.queued_bytes.fetch_sub(size.bytes, Ordering::AcqRel);
        fence(Ordering::SeqCst);
        if shared.room_waiting.load(Ordering::Relaxed)
            && let Ok(guard) = shared.room_lock.lock()
        {
            shared.room_ready.notify_one();
            drop(guard);
        }
    }

    /// The next commit, waiting at most `wait` for one. The first call
    /// ends the load, and the queue's bounds hold from then on.
    pub(crate) fn next(&mut self, wait: Duration) -> Result<Option<Commit>, Error> {
        if !self.loaded {
            self.shared.loading.store(false, Ordering::Release);
            self.loaded = true;
        }
        self.shared.applied.store(self.applied.0, Ordering::Release);
        let item = if wait.is_zero() {
            match self.commits.try_recv() {
                Ok(item) => item,
                Err(TryRecvError::Empty) => return Ok(None),
                Err(TryRecvError::Disconnected) => return Err(Error::Stopped),
            }
        } else {
            match self.commits.recv_timeout(wait) {
                Ok(item) => item,
                Err(RecvTimeoutError::Timeout) => return Ok(None),
                Err(RecvTimeoutError::Disconnected) => return Err(Error::Stopped),
            }
        };
        let queued = item?;
        self.applied = queued.commit.lsn;
        self.count_out(queued.size);
        Ok(Some(queued.commit))
    }

    /// Every commit up to here is applied, as of the thread's last report:
    /// the last one applied, or the last keepalive once nothing waits.
    pub(crate) fn caught_up(&self) -> Lsn {
        Lsn(self.shared.caught_up.load(Ordering::Acquire))
    }
}

impl Stream {
    /// For a physical stream: waits at most `wait` until every
    /// transaction that commits from now on is whole in the WAL read, and
    /// says how far it got. No commit comes before the load's snapshot, so
    /// the queue holds at most the thread's error.
    pub(crate) fn wait_consistent(&mut self, wait: Duration) -> Result<Consistency, Error> {
        let deadline = Instant::now() + wait;
        loop {
            let consistency = self
                .shared
                .consistency
                .lock()
                .map_err(|_| Error::Stopped)?
                .clone();
            let left = deadline.saturating_duration_since(Instant::now());
            if consistency == Consistency::Consistent || left.is_zero() {
                return Ok(consistency);
            }
            match self.commits.recv_timeout(left.min(WAIT)) {
                Ok(Err(error)) => return Err(error),
                Ok(Ok(_)) => return Err(Error::Protocol(Unexpected::CommitBeforeSnapshot)),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(Error::Stopped),
            }
        }
    }

    /// For a physical stream: hands the thread the load's snapshot, taken
    /// with the server's WAL at `at`, and says what it made of it.
    pub(crate) fn see(&mut self, snapshot: TransactionSnapshot, at: Lsn) -> Result<Sight, Error> {
        *self.shared.snapshot.lock().map_err(|_| Error::Stopped)? = Some((snapshot, at));
        loop {
            if let Some(sight) = self.shared.sight.lock().map_err(|_| Error::Stopped)?.take() {
                return Ok(sight);
            }
            // A thread that stopped left its error in the queue.
            if self.thread.as_ref().is_none_or(JoinHandle::is_finished) {
                return Err(match self.commits.try_recv() {
                    Ok(Err(error)) => error,
                    _ => Error::Stopped,
                });
            }
            thread::sleep(WAIT);
        }
    }
}

impl Drop for Stream {
    /// Stops the thread and closes the connection, which drops the slot.
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Ok(guard) = self.shared.room_lock.lock() {
            self.shared.room_ready.notify_one();
            drop(guard);
        }
        self.closer.close();
        for other in &self.others {
            other.close();
        }
        if let Some(thread) = self.thread.take() {
            // A panic in the thread already reached the writer as a closed
            // queue.
            let _ = thread.join();
        }
    }
}

/// The thread's end: the socket, the reader and what it has reported.
struct StreamThread {
    connection: Connection,
    reader: Reader,
    commits: Sender<Result<Queued, Error>>,
    shared: Arc<Shared>,
    /// The bytes of commits the queue may hold while the tables load.
    max_stream_memory: usize,
    /// The LSN of the last commit queued.
    sent: Lsn,
    /// The server's position at the last keepalive between transactions.
    /// Every commit up to it has been queued.
    idle: Lsn,
    /// What the last report told the server, and what it knew applied.
    reported: Reported,
    last_report: Instant,
    /// Set for a non-resumed physical stream until the load's snapshot is
    /// accepted.
    before_load: bool,
}

impl StreamThread {
    fn run(mut self) {
        if let Err(error) = self.serve() {
            let error = match &self.reader {
                Reader::Physical(replay) => error.removed_after(Lsn(replay.read())),
                Reader::Logical(_) => error,
            };
            self.fail(error);
        }
    }

    /// Says the stream failed and queues `error` for the writer.
    fn fail(&mut self, error: Error) {
        self.shared.failed.store(true, Ordering::Release);
        // The writer may be gone, or the connection with it.
        let _ = self.deliver(Err(error));
    }

    fn serve(&mut self) -> Result<(), Error> {
        while !self.shared.stop.load(Ordering::Acquire) {
            if self.before_load && !self.before_load()? {
                return Ok(());
            }
            // libpq takes the notices and settings a walsender may send at
            // any time; the end of the stream is an error.
            if let Some(data) = self.connection.try_read()?
                && !self.copy_data(data.data())?
            {
                return Ok(());
            }
            if self.last_report.elapsed() >= REPORT_INTERVAL {
                self.report()?;
            }
        }
        Ok(())
    }

    /// A physical stream says when it is consistent, and takes the load's
    /// snapshot: the commits held that it didn't see go out. `false` once
    /// the writer is gone.
    fn before_load(&mut self) -> Result<bool, Error> {
        let Reader::Physical(replay) = &mut self.reader else {
            return Ok(true);
        };
        let mut consistency = self.shared.consistency.lock().map_err(|_| Error::Stopped)?;
        if *consistency != Consistency::Consistent {
            *consistency = replay.pipeline.consistency();
        }
        drop(consistency);
        let taken = self
            .shared
            .snapshot
            .lock()
            .map_err(|_| Error::Stopped)?
            .take();
        let Some((snapshot, at)) = taken else {
            return Ok(true);
        };
        let (sight, commits) = replay.pipeline.see(snapshot, at)?;
        if matches!(sight, Sight::Through(_)) {
            self.before_load = false;
        }
        *self.shared.sight.lock().map_err(|_| Error::Stopped)? = Some(sight);
        self.deliver_commits(commits)
    }

    /// `false` once the writer is gone.
    fn copy_data(&mut self, data: &[u8]) -> Result<bool, Error> {
        match pgoutput::copy_message(data)? {
            CopyMessage::XLogData { start, bytes } => match &mut self.reader {
                Reader::Logical(decoder) => {
                    if let Some(commit) = decoder.feed(&pgoutput::decode(bytes)?)? {
                        return self.deliver_commit(commit);
                    }
                }
                // The wait after DDL holds this thread, so it answers
                // the server there too.
                Reader::Physical(replay) => {
                    let commits = replay.feed(start, bytes, &mut || {
                        if self.last_report.elapsed() >= REPORT_INTERVAL {
                            let position = self.reported.position.0;
                            self.connection.send_copy_data(&status_update(position))?;
                            self.last_report = Instant::now();
                        }
                        Ok(())
                    })?;
                    let found = replay.pipeline.take_safe();
                    if !found.is_empty() {
                        let mut safe = self.shared.safe.lock().map_err(|_| Error::Stopped)?;
                        safe.extend(found);
                    }
                    return self.deliver_commits(commits);
                }
            },
            CopyMessage::Keepalive { end, reply } => {
                if !self.reader.in_transaction() {
                    self.idle = self.idle.max(Lsn(end));
                }
                if reply {
                    self.report()?;
                }
            }
        }
        Ok(true)
    }

    /// Queues one commit. `false` once the writer is gone or the stream
    /// is stopping.
    fn deliver_commit(&mut self, commit: Commit) -> Result<bool, Error> {
        self.sent = commit.lsn;
        self.deliver(Ok(commit))
    }

    /// Queues each commit in order. `false` once the writer is gone or the
    /// stream is stopping.
    fn deliver_commits(&mut self, commits: Vec<Commit>) -> Result<bool, Error> {
        for commit in commits {
            if !self.deliver_commit(commit)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Queues the item, answering the server while the queue is full, in
    /// commits or in changes. `false` once the writer is gone or the
    /// stream is stopping.
    fn deliver(&mut self, item: Result<Commit, Error>) -> Result<bool, Error> {
        let size = match &item {
            Ok(commit) => Size::of(commit),
            Err(_) => Size::NOTHING,
        };
        if !self.wait_for_room(size, item.is_ok())? {
            return Ok(false);
        }
        // Counted before it is sent: the writer may take it and count it
        // out at once.
        let shared = &self.shared;
        shared.queued_commits.fetch_add(1, Ordering::AcqRel);
        shared
            .queued_changes
            .fetch_add(size.changes, Ordering::AcqRel);
        shared.queued_bytes.fetch_add(size.bytes, Ordering::AcqRel);
        let item = item.map(|commit| Queued { commit, size });
        Ok(self.commits.send(item).is_ok())
    }

    /// Waits on the queue's condition variable until `size` fits or the
    /// stream stops, reporting to the server when `send_reports` is set.
    fn wait_for_room(&mut self, size: Size, send_reports: bool) -> Result<bool, Error> {
        while self.room(size)? == Room::Full {
            if self.shared.stop.load(Ordering::Acquire) {
                return Ok(false);
            }
            // An error waits without a report: a report that fails would
            // drop the error, and the writer would see only a stop.
            let wait = if send_reports {
                let elapsed = self.last_report.elapsed();
                if elapsed >= REPORT_INTERVAL {
                    self.report()?;
                    continue;
                }
                REPORT_INTERVAL.saturating_sub(elapsed)
            } else {
                REPORT_INTERVAL
            };
            let guard = self.shared.room_lock.lock().map_err(|_| Error::Stopped)?;
            self.shared.room_waiting.store(true, Ordering::Relaxed);
            fence(Ordering::SeqCst);
            if !self.shared.stop.load(Ordering::Acquire) && self.room(size)? == Room::Full {
                let _ = self.shared.room_ready.wait_timeout(guard, wait);
            }
            self.shared.room_waiting.store(false, Ordering::Relaxed);
        }
        Ok(true)
    }

    /// Whether an item of `size` may be queued now. While the tables load
    /// it may, unless it takes the queue past `--max-stream-memory`; after,
    /// only within the queue's bounds in commits, changes and bytes.
    fn room(&self, size: Size) -> Result<Room, Error> {
        let shared = &self.shared;
        if shared.loading.load(Ordering::Acquire) {
            let queued = shared.queued_bytes.load(Ordering::Acquire);
            let held = queued.saturating_add(size.bytes);
            if held > self.max_stream_memory {
                let limit = self.max_stream_memory;
                return Err(Error::StreamMemory { held, limit });
            }
            return Ok(Room::Fits);
        }
        let commits = shared.queued_commits.load(Ordering::Acquire);
        let changes = shared.queued_changes.load(Ordering::Acquire);
        let bytes = shared.queued_bytes.load(Ordering::Acquire);
        if commits < QUEUE
            && has_room(changes, size.changes, QUEUED_CHANGES)
            && has_room(bytes, size.bytes, self.max_stream_memory)
        {
            return Ok(Room::Fits);
        }
        Ok(Room::Full)
    }

    /// Tells the server what is read, so it may recycle the WAL before
    /// it, and keeps what is applied for the lag.
    fn report(&mut self) -> Result<(), Error> {
        // A physical keepalive may name WAL not read yet; the replay
        // knows what it has read.
        let idle = match &self.reader {
            Reader::Logical(_) => self.idle,
            Reader::Physical(replay) => Lsn(replay.read()),
        };
        let progress = Progress {
            applied: Lsn(self.shared.applied.load(Ordering::Acquire)),
            sent: self.sent,
            idle,
            in_transaction: self.reader.in_transaction(),
            loading: self.shared.loading.load(Ordering::Acquire),
        };
        self.reported = next_report(self.reported, progress);
        self.shared
            .caught_up
            .store(self.reported.applied.0, Ordering::Release);
        self.connection
            .send_copy_data(&status_update(self.reported.position.0))?;
        self.last_report = Instant::now();
        Ok(())
    }
}

/// Whether an item fits in the queue now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Room {
    Fits,
    Full,
}

/// The commit and its counts, so the writer does not scan its rows again.
struct Queued {
    commit: Commit,
    size: Size,
}

/// What one item adds to the queue's counts.
#[derive(Debug, Clone, Copy)]
struct Size {
    changes: usize,
    bytes: usize,
}

impl Size {
    /// An error: nothing counted but its place in the queue.
    const NOTHING: Size = Size {
        changes: 0,
        bytes: 0,
    };

    fn of(commit: &Commit) -> Size {
        Size {
            changes: commit.changes.len(),
            bytes: footprint(commit),
        }
    }
}

/// The bytes `commit` holds, near enough to bound memory by: its changes,
/// as [`decode::footprint`] counts them.
fn footprint(commit: &Commit) -> usize {
    let mut bytes = size_of::<Commit>();
    for change in &commit.changes {
        bytes += decode::footprint(change);
    }
    bytes
}

/// Whether a commit that adds `added` changes or bytes fits beside the
/// `queued` ones under `bound`: always into an empty queue.
fn has_room(queued: usize, added: usize, bound: usize) -> bool {
    queued == 0 || queued.saturating_add(added) <= bound
}

/// A standby status update saying the server may recycle the WAL before
/// `done`.
pub(crate) fn status_update(done: u64) -> [u8; STATUS_UPDATE_SIZE] {
    let now = value::timestamp_micros(SystemTime::now());
    let done = done.to_be_bytes();
    let mut message = [0_u8; STATUS_UPDATE_SIZE];
    message[0] = b'r';
    // Written, flushed and applied are one point for straum.
    for position in 0..STATUS_UPDATE_POSITIONS {
        let start = 1 + 8 * position;
        message[start..start + 8].copy_from_slice(&done);
    }
    let clock = 1 + 8 * STATUS_UPDATE_POSITIONS;
    message[clock..clock + 8].copy_from_slice(&now.to_be_bytes());
    // The final byte stays 0: asks for no reply.
    message
}

/// The positions a standby status update reports: written, flushed and
/// applied.
const STATUS_UPDATE_POSITIONS: usize = 3;
/// The tag, eight bytes for each position and for the clock, and the
/// reply flag.
pub(crate) const STATUS_UPDATE_SIZE: usize = 1 + 8 * STATUS_UPDATE_POSITIONS + 8 + 1;

#[cfg(test)]
mod tests;
