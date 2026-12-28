//! The commit stream, read by a thread that owns the replication socket.
//! The thread decodes commits ahead of the writer (`decode.rs`) and
//! queues them; `Stream::next` takes them off the queue for `source.rs`.
//! Meanwhile the thread answers keepalives and reports the LSN (a WAL
//! position) it has read in standby status updates, so PostgreSQL never
//! times Straum out and may recycle that WAL: the slot is never streamed
//! again. What the writer has applied goes to the lag instead.
//! While the tables load the thread reads on and queues every commit, up
//! to `--max-stream-memory` bytes of them. Once the writer takes the first,
//! the queue holds at most `READ_AHEAD` bytes, and the thread waits for
//! room.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use straum_app::{Commit, Lsn};

use crate::decode::{self, Decoder};
use crate::error::Error;
use crate::pgoutput::{self, CopyMessage};
use crate::value;
use crate::wire::{Closer, Connection};

/// How long a read waits before the thread checks whether a status update
/// is due.
pub(crate) const POLL: Duration = Duration::from_secs(1);
/// How often the thread reports, whether or not the server asks. Short, so
/// a full queue or the wait after DDL, which stop the thread reading,
/// can't outlast a `wal_sender_timeout` of a few seconds.
pub(crate) const REPORT_INTERVAL: Duration = Duration::from_secs(1);
/// Bytes of commits read ahead of the writer once it takes them, or
/// `--max-stream-memory` where that is less. A commit bigger than this
/// still goes in alone.
const READ_AHEAD: usize = 64 << 20;

/// The writer's end of the stream.
pub(crate) struct Stream {
    shared: Arc<Shared>,
    closer: Closer,
    thread: Option<JoinHandle<()>>,
    /// The last commit handed out. Asking for the next one means it is
    /// applied.
    applied: Lsn,
}

/// What the writer and the stream's thread share.
struct Shared {
    queue: Mutex<Queue>,
    /// Wakes the writer for a commit or the end of the thread, and the
    /// thread for room or the end of the writer. The queue is never empty
    /// and full at once, so one of them waits at most.
    changed: Condvar,
}

struct Queue {
    commits: VecDeque<Queued>,
    /// The bytes of `commits`, summed.
    bytes: usize,
    /// Set until the writer asks for its first commit: the tables are
    /// still loading, and nobody takes a commit.
    loading: bool,
    /// The last commit handed out before the writer asked again.
    applied: Lsn,
    /// Every commit up to here is applied, as of the thread's last report.
    caught_up: Lsn,
    /// The writer is gone.
    stopped: bool,
    /// The thread is gone, also after a panic.
    ended: bool,
    /// Why the thread ended, until the writer takes it.
    failure: Option<Error>,
}

/// A commit and its [`footprint`], so the writer does not scan its rows
/// again.
struct Queued {
    commit: Commit,
    bytes: usize,
}

impl Shared {
    /// Nothing queued, everything before `start` applied, the tables
    /// loading.
    fn new(start: Lsn) -> Shared {
        Shared {
            queue: Mutex::new(Queue {
                commits: VecDeque::new(),
                bytes: 0,
                loading: true,
                applied: start,
                caught_up: start,
                stopped: false,
                ended: false,
                failure: None,
            }),
            changed: Condvar::new(),
        }
    }

    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Queue {
    /// Whether a commit of `bytes` may be queued now: always into an empty
    /// queue. While the tables load, a commit past `max_stream_memory` is
    /// an error, because nobody makes room.
    fn has_room(&self, bytes: usize, max_stream_memory: usize) -> Result<bool, Error> {
        let held = self.bytes.saturating_add(bytes);
        if self.commits.is_empty() {
            return Ok(true);
        }
        if !self.loading {
            return Ok(held <= READ_AHEAD.min(max_stream_memory));
        }
        if held > max_stream_memory {
            let limit = max_stream_memory;
            return Err(Error::StreamMemory { held, limit });
        }
        Ok(true)
    }

    /// The thread's error, for a queue whose thread ended.
    fn take_failure(&mut self) -> Error {
        self.failure.take().unwrap_or(Error::Stopped)
    }
}

impl Stream {
    /// Takes over a connection on which `START_REPLICATION` has begun,
    /// streaming from `start`, which the thread reports until it reads
    /// past it. Past `max_stream_memory` bytes of commits queued while the
    /// tables load, the stream fails.
    pub(crate) fn start(
        connection: Connection,
        decoder: Decoder,
        start: Lsn,
        max_stream_memory: usize,
    ) -> Result<Stream, Error> {
        connection.set_read_timeout(POLL);
        let closer = connection.closer()?;
        let shared = Arc::new(Shared::new(start));
        let thread = StreamThread {
            connection,
            decoder,
            shared: Arc::clone(&shared),
            sent: start,
            idle: start,
            last_report: Instant::now(),
            max_stream_memory,
        };
        let thread = thread::Builder::new()
            .name("straum-stream".into())
            .spawn(move || thread.run())?;
        Ok(Stream {
            shared,
            closer,
            thread: Some(thread),
            applied: start,
        })
    }

    /// The stream's error once its thread has ended, before the commits
    /// still queued: a load checks between batches, so a stream that fails
    /// while the tables load stops the load then, not at its end.
    pub(crate) fn check(&self) -> Result<(), Error> {
        let mut queue = self.shared.queue();
        if queue.ended {
            return Err(queue.take_failure());
        }
        Ok(())
    }

    /// Bytes of the commits queued, which `--max-stream-memory` bounds while
    /// the tables load.
    pub(crate) fn held_bytes(&self) -> usize {
        self.shared.queue().bytes
    }

    /// The next commit, waiting at most `wait` for one. The first call
    /// ends the load, and `READ_AHEAD` bounds the queue from then on.
    pub(crate) fn next(&mut self, wait: Duration) -> Result<Option<Commit>, Error> {
        let mut queue = self.shared.queue();
        queue.loading = false;
        queue.applied = self.applied;
        let (mut queue, _) = self
            .shared
            .changed
            .wait_timeout_while(queue, wait, |queue| {
                queue.commits.is_empty() && !queue.ended
            })
            .unwrap_or_else(PoisonError::into_inner);
        let Some(queued) = queue.commits.pop_front() else {
            if queue.ended {
                return Err(queue.take_failure());
            }
            return Ok(None);
        };
        queue.bytes -= queued.bytes;
        self.applied = queued.commit.lsn;
        self.shared.changed.notify_one();
        Ok(Some(queued.commit))
    }

    /// Every commit up to here is applied, as of the thread's last report:
    /// the last one applied, or the last keepalive once nothing waits.
    pub(crate) fn caught_up(&self) -> Lsn {
        self.shared.queue().caught_up
    }
}

impl Drop for Stream {
    /// Stops the thread and closes the connection, which drops the slot.
    fn drop(&mut self) {
        self.shared.queue().stopped = true;
        self.shared.changed.notify_one();
        // Ends a read that waits on the socket.
        self.closer.close();
        if let Some(thread) = self.thread.take() {
            // The writer already took the end of a thread that panicked.
            let _ = thread.join();
        }
    }
}

/// The thread's end: the socket, the decoder and what it has reported.
struct StreamThread {
    connection: Connection,
    decoder: Decoder,
    shared: Arc<Shared>,
    /// The bytes of commits the queue may hold while the tables load.
    max_stream_memory: usize,
    /// The LSN of the last commit queued.
    sent: Lsn,
    /// The server's position at the last keepalive between transactions.
    /// Every commit up to it has been queued.
    idle: Lsn,
    last_report: Instant,
}

impl Drop for StreamThread {
    /// Tells the writer, also after a panic, before the connection closes.
    fn drop(&mut self) {
        self.shared.queue().ended = true;
        self.shared.changed.notify_one();
    }
}

impl StreamThread {
    fn run(mut self) {
        let Err(error) = self.serve();
        self.shared.queue().failure = Some(error);
    }

    /// Reads until the stream fails or [`Stream`] shuts the socket.
    fn serve(&mut self) -> Result<Infallible, Error> {
        loop {
            // libpq takes the notices and settings a walsender may send at
            // any time; the end of the stream is an error.
            if let Some(data) = self.connection.try_read()? {
                self.copy_data(data.data())?;
            }
            if self.last_report.elapsed() >= REPORT_INTERVAL {
                self.report()?;
            }
        }
    }

    fn copy_data(&mut self, data: &[u8]) -> Result<(), Error> {
        match pgoutput::copy_message(data)? {
            CopyMessage::XLogData { bytes, .. } => {
                if let Some(commit) = self.decoder.feed(&pgoutput::decode(bytes)?)? {
                    self.deliver(commit)?;
                }
            }
            CopyMessage::Keepalive { end, reply } => {
                if !self.decoder.in_transaction() {
                    self.idle = self.idle.max(Lsn(end));
                }
                if reply {
                    self.report()?;
                }
            }
        }
        Ok(())
    }

    /// Queues the commit once there is room, and reports to the server
    /// while it waits.
    fn deliver(&mut self, commit: Commit) -> Result<(), Error> {
        self.sent = commit.lsn;
        let bytes = footprint(&commit);
        loop {
            let mut queue = self.shared.queue();
            if queue.stopped {
                return Err(Error::Stopped);
            }
            if queue.has_room(bytes, self.max_stream_memory)? {
                queue.bytes += bytes;
                queue.commits.push_back(Queued { commit, bytes });
                self.shared.changed.notify_one();
                return Ok(());
            }
            let wait = REPORT_INTERVAL.saturating_sub(self.last_report.elapsed());
            drop(self.shared.changed.wait_timeout(queue, wait));
            if self.last_report.elapsed() >= REPORT_INTERVAL {
                self.report()?;
            }
        }
    }

    /// Tells the server what is read, so it may recycle the WAL before
    /// it, and keeps what is applied for the lag.
    fn report(&mut self) -> Result<(), Error> {
        let mut queue = self.shared.queue();
        let mut applied = queue.applied;
        // With every commit applied and no transaction open, all that the
        // thread read is applied.
        if applied >= self.sent && !self.decoder.in_transaction() && !queue.loading {
            applied = applied.max(self.idle);
        }
        // The last commit applied can lie before a keepalive counted here.
        queue.caught_up = queue.caught_up.max(applied);
        drop(queue);
        let read = self.sent.max(self.idle);
        self.connection.send_copy_data(&status_update(read.0))?;
        self.last_report = Instant::now();
        Ok(())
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
