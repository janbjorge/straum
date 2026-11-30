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
use tokio::sync::mpsc::{self, error::SendError};

/// The chunks that the channel holds before the sender waits: one, so a
/// slow client receives fewer events (ADR-0022).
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
    /// Sends a chunk, and more chunks follow. It waits while the channel is
    /// full. It fails when the body is gone, because the client closed the
    /// connection.
    pub(crate) async fn send(&self, chunk: Bytes) -> Result<(), SendError<()>> {
        let sent = self.sender.send(Sent::Chunk(chunk)).await;
        sent.map_err(|_| SendError(()))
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
        runtime.spawn(async move {
            sender.send(Bytes::from_static(b"one ")).await.unwrap();
            sender.send(Bytes::from_static(b"two ")).await.unwrap();
            sender.finish(Bytes::from_static(b"end")).await.unwrap();
        });
        let body = runtime.block_on(events.collect()).unwrap();
        assert_eq!(body.to_bytes(), "one two end");
    }

    #[test]
    fn a_sender_dropped_before_the_last_chunk_breaks_the_body() {
        let (sender, mut events) = channel();
        // A body with no chunk yet waits for one, and does not end.
        let mut context = Context::from_waker(std::task::Waker::noop());
        assert!(Pin::new(&mut events).poll_frame(&mut context).is_pending());
        let runtime = crate::runtime().unwrap();
        runtime.block_on(async {
            sender.send(Bytes::from_static(b"one")).await.unwrap();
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
            sender.send(Bytes::from_static(b"one")).await.unwrap();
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
        let runtime = crate::runtime().unwrap();
        assert!(
            runtime
                .block_on(sender.send(Bytes::from_static(b"one")))
                .is_err()
        );
    }
}
