//! The body of a reply that does not end at once (ADR-0022). A task sends
//! the chunks through a tokio channel, and hyper sends each chunk when it
//! comes. The task sends the last chunk with `Sender::finish`. If the
//! channel closes before the last chunk, the body fails. So a panic in the
//! task never looks like a normal end: hyper closes the connection, and the
//! client does not receive the end of the body.

use std::error::Error;
use std::fmt::{self, Display};
use std::pin::Pin;
use std::task::{Context, Poll};

use hyper::body::{Body, Bytes, Frame};
use tokio::sync::mpsc::{
    self,
    error::{SendError, TrySendError},
};

/// The chunks that the channel holds: one, so a slow client receives
/// fewer events (ADR-0022).
const CHUNKS_IN_FLIGHT: usize = 1;

/// A body that hyper reads from the channel, one chunk at a time.
pub(crate) struct Events {
    receiver: mpsc::Receiver<Sent>,
    finished: bool,
}

/// The end of the channel that the task sends the chunks into.
pub(crate) struct Sender {
    sender: mpsc::Sender<Sent>,
}

/// One message in the channel.
enum Sent {
    /// A chunk, and more chunks follow.
    Chunk(Bytes),
    /// The last chunk: the body ends after it.
    Last(Bytes),
}

/// The error of a body whose sender stopped before the last chunk.
#[derive(Debug)]
pub(crate) struct Broken;

impl Display for Broken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the sender of the body stopped before the last chunk")
    }
}

impl Error for Broken {}

/// A channel with a sender at one end and a body at the other end.
pub(crate) fn channel() -> (Sender, Events) {
    let (sender, receiver) = mpsc::channel(CHUNKS_IN_FLIGHT);
    let events = Events {
        receiver,
        finished: false,
    };
    (Sender { sender }, events)
}

impl Sender {
    /// Sends a chunk, and more chunks follow. It does not wait: it fails
    /// when the channel is full, and when the body is gone because the
    /// client closed the connection.
    pub(crate) fn try_send(&self, chunk: Bytes) -> Result<(), TrySendError<()>> {
        match self.sender.try_send(Sent::Chunk(chunk)) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(TrySendError::Full(())),
            Err(TrySendError::Closed(_)) => Err(TrySendError::Closed(())),
        }
    }

    /// Whether the channel has room for a chunk: hyper took the last one.
    pub(crate) fn has_room(&self) -> bool {
        self.sender.capacity() > 0
    }

    /// Completes when the body is gone, because the client closed the
    /// connection.
    pub(crate) async fn closed(&self) {
        self.sender.closed().await;
    }

    /// Sends the last chunk. The body then ends normally.
    pub(crate) async fn finish(self, last: Bytes) -> Result<(), SendError<()>> {
        let sent = self.sender.send(Sent::Last(last)).await;
        sent.map_err(|_| SendError(()))
    }
}

impl Body for Events {
    type Data = Bytes;
    type Error = Broken;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Broken>>> {
        if self.finished {
            return Poll::Ready(None);
        }
        let Poll::Ready(sent) = self.receiver.poll_recv(context) else {
            return Poll::Pending;
        };
        match sent {
            Some(Sent::Chunk(chunk)) => Poll::Ready(Some(Ok(Frame::data(chunk)))),
            Some(Sent::Last(last)) => {
                self.finished = true;
                Poll::Ready(Some(Ok(Frame::data(last))))
            }
            // The sender is gone with no last chunk: it panicked or stopped.
            None => Poll::Ready(Some(Err(Broken))),
        }
    }
}

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt;

    use super::*;

    #[test]
    fn a_finished_body_arrives_whole() {
        let (sender, events) = channel();
        let runtime = crate::runtime().unwrap();
        sender.try_send(Bytes::from_static(b"one ")).unwrap();
        runtime.spawn(async move {
            sender.finish(Bytes::from_static(b"end")).await.unwrap();
        });
        let body = runtime.block_on(events.collect()).unwrap();
        assert_eq!(body.to_bytes(), "one end");
    }

    /// The channel holds one chunk. A chunk sent while it is full fails,
    /// and the chunk in the channel arrives.
    #[test]
    fn a_full_channel_refuses_a_chunk_until_the_body_takes_one() {
        let (sender, mut events) = channel();
        assert!(sender.has_room());
        sender.try_send(Bytes::from_static(b"one")).unwrap();
        assert!(!sender.has_room());
        let refused = sender.try_send(Bytes::from_static(b"two"));
        assert!(matches!(refused, Err(TrySendError::Full(()))));
        let mut context = Context::from_waker(std::task::Waker::noop());
        let Poll::Ready(Some(Ok(first))) = Pin::new(&mut events).poll_frame(&mut context) else {
            panic!("no chunk in the channel");
        };
        assert_eq!(first.into_data().unwrap(), "one");
        assert!(sender.has_room());
    }

    #[test]
    fn a_sender_dropped_before_the_last_chunk_breaks_the_body() {
        let (sender, mut events) = channel();
        // A body with no chunk yet waits for one, and does not end.
        let mut context = Context::from_waker(std::task::Waker::noop());
        assert!(Pin::new(&mut events).poll_frame(&mut context).is_pending());
        let runtime = crate::runtime().unwrap();
        runtime.block_on(async {
            sender.try_send(Bytes::from_static(b"one")).unwrap();
            drop(sender);
            let first = events.frame().await.unwrap().unwrap();
            assert_eq!(first.into_data().unwrap(), "one");
            let second = events.frame().await.unwrap().unwrap_err();
            assert_eq!(
                second.to_string(),
                "the sender of the body stopped before the last chunk"
            );
        });
    }

    #[test]
    fn a_panic_in_the_sender_breaks_the_body() {
        let (sender, events) = channel();
        let runtime = crate::runtime().unwrap();
        let task = runtime.spawn(async move {
            sender.try_send(Bytes::from_static(b"one")).unwrap();
            panic!("a planted panic in the sender");
        });
        let body = runtime.block_on(events.collect());
        assert!(matches!(body, Err(Broken)));
        assert!(runtime.block_on(task).unwrap_err().is_panic());
    }

    #[test]
    fn a_send_fails_when_the_body_is_gone() {
        let (sender, events) = channel();
        drop(events);
        let refused = sender.try_send(Bytes::from_static(b"one"));
        assert!(matches!(refused, Err(TrySendError::Closed(()))));
        let runtime = crate::runtime().unwrap();
        runtime.block_on(sender.closed());
        let last = runtime.block_on(sender.finish(Bytes::from_static(b"end")));
        assert!(last.is_err());
    }
}
