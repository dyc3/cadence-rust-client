//! Workflow channels for coordinating parallel execution.
//!
//! Channels are ephemeral (in-memory only) and are not recorded to workflow history.
//! They enable deterministic parallel coordination patterns like fan-out/fan-in and
//! split-merge workflows while maintaining replay safety.
//!
//! # Example
//! ```rust,ignore
//! let (tx, rx) = ctx.new_channel(10); // buffered channel with capacity 10
//!
//! ctx.spawn(async move {
//!     tx.send(42).await.unwrap();
//! });
//!
//! let value = rx.recv().await; // Some(42)
//! ```

use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

/// Error returned when trying to send on a closed channel
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendError<T>(pub T);

impl<T> fmt::Display for SendError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "channel closed")
    }
}

impl<T: fmt::Debug> std::error::Error for SendError<T> {}

/// Error returned when trying to send on a full channel
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrySendError<T> {
    Full(T),
    Closed(T),
}

impl<T> fmt::Display for TrySendError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TrySendError::Full(_) => write!(f, "channel full"),
            TrySendError::Closed(_) => write!(f, "channel closed"),
        }
    }
}

impl<T: fmt::Debug> std::error::Error for TrySendError<T> {}

/// Error returned when trying to receive from an empty channel
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TryRecvError {
    Empty,
    Closed,
}

impl fmt::Display for TryRecvError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TryRecvError::Empty => write!(f, "channel empty"),
            TryRecvError::Closed => write!(f, "channel closed"),
        }
    }
}

impl std::error::Error for TryRecvError {}

/// Internal channel state shared between Sender and Receiver
struct ChannelInner<T> {
    /// Buffer for storing messages
    buffer: VecDeque<T>,
    /// Channel capacity (0 = unbuffered)
    capacity: usize,
    /// Whether the channel is closed
    closed: bool,
    /// Number of active senders
    sender_count: usize,
    /// Wakers for blocked send operations
    blocked_sends: Vec<Waker>,
    /// Wakers for blocked receive operations
    blocked_recvs: Vec<Waker>,
}

impl<T> ChannelInner<T> {
    fn new(capacity: usize) -> Self {
        Self {
            buffer: VecDeque::new(),
            capacity,
            closed: false,
            sender_count: 1,
            blocked_sends: Vec::new(),
            blocked_recvs: Vec::new(),
        }
    }

    /// Wake all blocked senders
    fn wake_senders(&mut self) {
        for waker in self.blocked_sends.drain(..) {
            waker.wake();
        }
    }

    /// Wake all blocked receivers
    fn wake_receivers(&mut self) {
        for waker in self.blocked_recvs.drain(..) {
            waker.wake();
        }
    }

    /// Check if we can send (buffer not full or unbuffered with waiting receiver)
    fn can_send(&self) -> bool {
        if self.closed {
            return false;
        }
        if self.capacity == 0 {
            // Unbuffered: can send if there's a waiting receiver
            !self.blocked_recvs.is_empty()
        } else {
            // Buffered: can send if buffer not full
            self.buffer.len() < self.capacity
        }
    }

    /// Check if we can receive (buffer not empty or unbuffered with waiting sender)
    #[expect(dead_code)]
    fn can_recv(&self) -> bool {
        if !self.buffer.is_empty() {
            return true;
        }
        if self.capacity == 0 {
            // Unbuffered: can recv if there's a waiting sender
            !self.blocked_sends.is_empty()
        } else {
            false
        }
    }

    /// Check if channel is effectively closed for receivers
    fn is_closed_for_recv(&self) -> bool {
        self.closed && self.buffer.is_empty()
    }
}

/// Sending half of a channel
pub struct Sender<T> {
    inner: Arc<Mutex<ChannelInner<T>>>,
}

impl<T> Sender<T> {
    /// Send a value through the channel.
    ///
    /// This will block if the buffer is full (or if unbuffered, until a receiver is ready).
    /// Returns an error if all receivers have been dropped.
    pub fn send(&self, value: T) -> SendFuture<T> {
        SendFuture {
            sender: self.clone(),
            value: Some(value),
        }
    }

    /// Try to send a value without blocking.
    ///
    /// Returns:
    /// - `Ok(())` if the value was sent
    /// - `Err(TrySendError::Full(value))` if the buffer is full
    /// - `Err(TrySendError::Closed(value))` if all receivers are dropped
    pub fn try_send(&self, value: T) -> Result<(), TrySendError<T>> {
        let mut inner = self.inner.lock().unwrap();

        if inner.closed {
            return Err(TrySendError::Closed(value));
        }

        if !inner.can_send() {
            return Err(TrySendError::Full(value));
        }

        // Send the value
        inner.buffer.push_back(value);

        // Wake a blocked receiver
        if let Some(waker) = inner.blocked_recvs.pop() {
            waker.wake();
        }

        Ok(())
    }

    /// Close the channel from the sender side.
    ///
    /// Wakes every blocked receiver (they observe close as `recv -> None`) *and*
    /// every blocked sender (they observe close as `SendError`), so nothing is
    /// left parked on a channel that can no longer make progress.
    pub fn close(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.closed = true;
        inner.wake_receivers();
        inner.wake_senders();
    }
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        let mut inner = self.inner.lock().unwrap();
        inner.sender_count += 1;
        drop(inner);

        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        let mut inner = self.inner.lock().unwrap();
        inner.sender_count -= 1;

        // If this was the last sender, close the channel
        if inner.sender_count == 0 {
            inner.closed = true;
            inner.wake_receivers();
        }
    }
}

/// Receiving half of a channel
pub struct Receiver<T> {
    inner: Arc<Mutex<ChannelInner<T>>>,
}

impl<T> Receiver<T> {
    /// Receive a value from the channel.
    ///
    /// Returns `None` if the channel is closed and empty.
    /// Blocks if the channel is empty but not closed.
    pub fn recv(&self) -> RecvFuture<T> {
        RecvFuture {
            receiver: self.clone(),
        }
    }

    /// Try to receive a value without blocking.
    ///
    /// Returns:
    /// - `Ok(value)` if a value was received
    /// - `Err(TryRecvError::Empty)` if the channel is empty but not closed
    /// - `Err(TryRecvError::Closed)` if the channel is closed and empty
    pub fn try_recv(&self) -> Result<T, TryRecvError> {
        let mut inner = self.inner.lock().unwrap();

        if let Some(value) = inner.buffer.pop_front() {
            // Wake a blocked sender since space is now available
            if let Some(waker) = inner.blocked_sends.pop() {
                waker.wake();
            }
            return Ok(value);
        }

        if inner.is_closed_for_recv() {
            Err(TryRecvError::Closed)
        } else {
            Err(TryRecvError::Empty)
        }
    }
}

impl<T> Clone for Receiver<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

/// Future returned by `Sender::send()`
pub struct SendFuture<T> {
    sender: Sender<T>,
    value: Option<T>,
}

impl<T> Future for SendFuture<T> {
    type Output = Result<(), SendError<T>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = unsafe { self.get_unchecked_mut() };
        let mut inner = this.sender.inner.lock().unwrap();

        if inner.closed {
            let value = this.value.take().unwrap();
            return Poll::Ready(Err(SendError(value)));
        }

        if inner.can_send() {
            let value = this.value.take().unwrap();
            inner.buffer.push_back(value);

            // Wake a blocked receiver
            if let Some(waker) = inner.blocked_recvs.pop() {
                waker.wake();
            }

            return Poll::Ready(Ok(()));
        }

        // Register waker for when space becomes available
        inner.blocked_sends.push(cx.waker().clone());
        Poll::Pending
    }
}

/// Future returned by `Receiver::recv()`
pub struct RecvFuture<T> {
    receiver: Receiver<T>,
}

impl<T> Future for RecvFuture<T> {
    type Output = Option<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut inner = self.receiver.inner.lock().unwrap();

        // Try to receive from buffer
        if let Some(value) = inner.buffer.pop_front() {
            // Wake a blocked sender since space is now available
            if let Some(waker) = inner.blocked_sends.pop() {
                waker.wake();
            }
            return Poll::Ready(Some(value));
        }

        // Channel is closed and empty
        if inner.is_closed_for_recv() {
            return Poll::Ready(None);
        }

        // Register waker for when a value arrives
        inner.blocked_recvs.push(cx.waker().clone());
        Poll::Pending
    }
}

/// Create a new channel with the specified buffer size.
///
/// # Arguments
/// * `buffer_size` - Capacity of the buffer. Use 0 for unbuffered channel.
///
/// # Returns
/// A tuple of (Sender, Receiver)
pub fn channel<T>(buffer_size: usize) -> (Sender<T>, Receiver<T>) {
    let inner = Arc::new(Mutex::new(ChannelInner::new(buffer_size)));

    let sender = Sender {
        inner: inner.clone(),
    };

    let receiver = Receiver { inner };

    (sender, receiver)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Wake, Waker};

    use super::*;

    /// A waker that counts how many times it was woken, so a test can assert
    /// that `close()` woke every parked half.
    struct CountingWaker(AtomicUsize);

    impl Wake for CountingWaker {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn counting_waker() -> (Arc<CountingWaker>, Waker) {
        let state = Arc::new(CountingWaker(AtomicUsize::new(0)));
        let waker = Waker::from(state.clone());
        (state, waker)
    }

    /// Closing a channel wakes *every* blocked receiver — not just one — so all
    /// parked receivers observe `recv -> None` and none is left stranded.
    #[test]
    fn test_close_wakes_all_blocked_receivers() {
        let (tx, rx) = channel::<i32>(1);
        let rx2 = rx.clone();

        let (w1, waker1) = counting_waker();
        let (w2, waker2) = counting_waker();
        let mut cx1 = Context::from_waker(&waker1);
        let mut cx2 = Context::from_waker(&waker2);

        // Both receivers park on the empty channel.
        let mut f1 = rx.recv();
        let mut f2 = rx2.recv();
        assert_eq!(Pin::new(&mut f1).poll(&mut cx1), Poll::Pending);
        assert_eq!(Pin::new(&mut f2).poll(&mut cx2), Poll::Pending);
        assert_eq!(w1.0.load(Ordering::SeqCst), 0);
        assert_eq!(w2.0.load(Ordering::SeqCst), 0);

        tx.close();

        assert_eq!(
            w1.0.load(Ordering::SeqCst),
            1,
            "close must wake the first blocked receiver"
        );
        assert_eq!(
            w2.0.load(Ordering::SeqCst),
            1,
            "close must wake the second blocked receiver too"
        );
        assert_eq!(Pin::new(&mut f1).poll(&mut cx1), Poll::Ready(None));
        assert_eq!(Pin::new(&mut f2).poll(&mut cx2), Poll::Ready(None));
    }

    /// Closing a channel wakes a blocked sender (exercising `wake_senders`), which
    /// then observes the close as a `SendError` carrying its unsent value.
    #[test]
    fn test_close_wakes_blocked_sender() {
        let (tx, _rx) = channel::<i32>(1);

        // Fill the single buffer slot so the next send blocks.
        tx.try_send(1).unwrap();

        let (w, waker) = counting_waker();
        let mut cx = Context::from_waker(&waker);

        let mut send_fut = tx.send(2);
        assert_eq!(
            Pin::new(&mut send_fut).poll(&mut cx),
            Poll::Pending,
            "a full buffer blocks the sender"
        );
        assert_eq!(w.0.load(Ordering::SeqCst), 0);

        tx.close();

        assert_eq!(
            w.0.load(Ordering::SeqCst),
            1,
            "close must wake the blocked sender"
        );
        match Pin::new(&mut send_fut).poll(&mut cx) {
            Poll::Ready(Err(SendError(value))) => {
                assert_eq!(value, 2, "the SendError returns the unsent value")
            }
            other => panic!("expected SendError after close, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_buffered_channel_send_recv() {
        let (tx, rx) = channel(2);

        tx.send(1).await.unwrap();
        tx.send(2).await.unwrap();

        assert_eq!(rx.recv().await, Some(1));
        assert_eq!(rx.recv().await, Some(2));
    }

    #[tokio::test]
    async fn test_channel_closes_when_sender_dropped() {
        let (tx, rx) = channel::<i32>(1);

        drop(tx);

        assert_eq!(rx.recv().await, None);
    }

    #[tokio::test]
    async fn test_try_send_full() {
        let (tx, _rx) = channel(1);

        tx.try_send(1).unwrap();
        assert!(matches!(tx.try_send(2), Err(TrySendError::Full(_))));
    }

    #[tokio::test]
    async fn test_try_recv_empty() {
        let (_tx, rx) = channel::<i32>(1);

        assert_eq!(rx.try_recv(), Err(TryRecvError::Empty));
    }

    #[tokio::test]
    async fn test_try_recv_closed() {
        let (tx, rx) = channel::<i32>(1);

        drop(tx);

        assert_eq!(rx.try_recv(), Err(TryRecvError::Closed));
    }

    #[tokio::test]
    async fn test_multiple_senders() {
        let (tx1, rx) = channel(3);
        let tx2 = tx1.clone();

        tx1.send(1).await.unwrap();
        tx2.send(2).await.unwrap();

        assert_eq!(rx.recv().await, Some(1));
        assert_eq!(rx.recv().await, Some(2));

        drop(tx1);
        // Channel should still be open because tx2 is alive
        // Verify by sending and receiving another value
        tx2.send(3).await.unwrap();
        assert_eq!(rx.recv().await, Some(3));

        drop(tx2);
        assert_eq!(rx.recv().await, None); // Now closed
    }

    #[tokio::test]
    async fn test_unbuffered_channel() {
        let (tx, rx) = channel(0);

        // Spawn a task to receive
        let recv_handle = tokio::spawn(async move { rx.recv().await });

        // Give receiver time to block
        tokio::task::yield_now().await;

        // Send should complete immediately since receiver is waiting
        tx.send(42).await.unwrap();

        assert_eq!(recv_handle.await.unwrap(), Some(42));
    }

    #[test]
    fn test_sender_close() {
        let (tx, rx) = channel::<i32>(1);

        tx.close();

        assert!(matches!(tx.try_send(1), Err(TrySendError::Closed(_))));
        assert_eq!(rx.try_recv(), Err(TryRecvError::Closed));
    }
}
