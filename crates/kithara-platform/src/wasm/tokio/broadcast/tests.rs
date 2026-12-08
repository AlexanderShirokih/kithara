use kithara_test_utils::kithara;

use super::{
    Sender, Shared, channel,
    error::{RecvError, TryRecvError},
};
use crate::sync::{
    Arc, Weak,
    atomic::{AtomicUsize, Ordering},
};

#[derive(Default)]
struct DropState {
    dropped: AtomicUsize,
    locked: AtomicUsize,
}

impl DropState {
    fn assert_drops(&self, expected: usize) {
        assert_eq!(self.dropped.load(Ordering::Relaxed), expected);
        assert_eq!(
            self.locked.load(Ordering::Relaxed),
            0,
            "buffered payloads must be destroyed outside the channel mutex"
        );
    }
}

/// Receive clones carry the ID, but only the original sent value owns a witness.
struct Payload {
    id: usize,
    shared: Weak<Shared<Payload>>,
    state: Option<Arc<DropState>>,
}

impl Clone for Payload {
    fn clone(&self) -> Self {
        Self {
            id: self.id,
            shared: Weak::new(),
            state: None,
        }
    }
}

impl Drop for Payload {
    fn drop(&mut self) {
        let Some(state) = &self.state else {
            return;
        };
        if self
            .shared
            .upgrade()
            .is_some_and(|shared| shared.inner.try_lock().is_err())
        {
            state.locked.fetch_add(1, Ordering::Relaxed);
        }
        state.dropped.fetch_add(1, Ordering::Relaxed);
    }
}

fn send_payload(tx: &Sender<Payload>, state: &Arc<DropState>, id: usize, receivers: usize) {
    let payload = Payload {
        id,
        shared: Arc::downgrade(&tx.shared),
        state: Some(Arc::clone(state)),
    };
    assert_eq!(tx.send(payload).expect("live receivers"), receivers);
}

#[kithara::test]
async fn last_receive_releases_payload_with_live_sender() {
    let (tx, mut first) = channel(4);
    let mut second = tx.subscribe();
    let state = Arc::new(DropState::default());

    send_payload(&tx, &state, 10, 2);
    let first_value = first.try_recv().expect("first receiver");
    assert_eq!(first_value.id, 10);
    state.assert_drops(0);
    let second_value = second.recv().await.expect("second receiver");
    assert_eq!(second_value.id, 10);
    state.assert_drops(1);
    drop((first_value, second_value));

    send_payload(&tx, &state, 11, 2);
    assert_eq!(first.recv().await.expect("first receiver").id, 11);
    state.assert_drops(1);
    assert_eq!(second.try_recv().expect("second receiver").id, 11);
    state.assert_drops(2);
    assert_eq!(tx.receiver_count(), 2);
    assert!(matches!(first.try_recv(), Err(TryRecvError::Empty)));
    assert!(matches!(second.try_recv(), Err(TryRecvError::Empty)));
}

#[kithara::test]
fn receiver_drop_releases_only_messages_it_owes() {
    let (tx, mut first) = channel(4);
    let mut second = tx.subscribe();
    let state = Arc::new(DropState::default());

    send_payload(&tx, &state, 0, 2);
    send_payload(&tx, &state, 1, 2);
    assert_eq!(first.try_recv().expect("first message").id, 0);
    drop(first);
    state.assert_drops(0);
    assert_eq!(second.try_recv().expect("first message").id, 0);
    state.assert_drops(1);

    let mut late = tx.subscribe();
    send_payload(&tx, &state, 2, 2);
    drop(second);
    state.assert_drops(2);
    assert_eq!(late.try_recv().expect("new message").id, 2);
    state.assert_drops(3);

    send_payload(&tx, &state, 3, 1);
    send_payload(&tx, &state, 4, 1);
    drop(late);
    state.assert_drops(5);
    assert_eq!(tx.receiver_count(), 0);

    let mut fresh = tx.subscribe();
    assert!(matches!(fresh.try_recv(), Err(TryRecvError::Empty)));
    send_payload(&tx, &state, 5, 1);
    assert_eq!(fresh.try_recv().expect("new subscription").id, 5);
    state.assert_drops(6);
}

#[kithara::test]
fn lagged_receiver_drop_releases_retained_messages() {
    let (tx, mut slow) = channel(2);
    let mut fast = tx.subscribe();
    let state = Arc::new(DropState::default());

    for id in 0..5 {
        send_payload(&tx, &state, id, 2);
        assert_eq!(fast.try_recv().expect("fast receiver").id, id);
    }
    state.assert_drops(3);
    assert!(matches!(slow.try_recv(), Err(TryRecvError::Lagged(3))));
    assert_eq!(slow.try_recv().expect("oldest retained message").id, 3);
    state.assert_drops(4);

    for id in 5..7 {
        send_payload(&tx, &state, id, 2);
        assert_eq!(fast.try_recv().expect("fast receiver").id, id);
    }
    state.assert_drops(5);
    drop(slow);
    state.assert_drops(7);
    assert!(matches!(fast.try_recv(), Err(TryRecvError::Empty)));

    send_payload(&tx, &state, 7, 1);
    assert_eq!(fast.try_recv().expect("message after lagged drop").id, 7);
    state.assert_drops(8);
}

#[kithara::test]
async fn resubscribe_skips_old_messages_and_closed_channel_drains() {
    let (tx, mut first) = channel(2);
    let state = Arc::new(DropState::default());

    send_payload(&tx, &state, 0, 1);
    let mut second = first.resubscribe();
    let mut third = tx.subscribe();
    assert!(matches!(second.try_recv(), Err(TryRecvError::Empty)));
    assert!(matches!(third.try_recv(), Err(TryRecvError::Empty)));
    assert_eq!(first.try_recv().expect("old message").id, 0);
    state.assert_drops(1);

    send_payload(&tx, &state, 1, 3);
    send_payload(&tx, &state, 2, 3);
    drop(tx);
    let mut late = first.resubscribe();
    assert!(matches!(late.recv().await, Err(RecvError::Closed)));

    for id in 1..=2 {
        assert_eq!(first.try_recv().expect("first receiver").id, id);
        assert_eq!(second.recv().await.expect("second receiver").id, id);
        state.assert_drops(id);
        assert_eq!(third.try_recv().expect("third receiver").id, id);
        state.assert_drops(id + 1);
    }
    assert!(matches!(first.try_recv(), Err(TryRecvError::Closed)));
    assert!(matches!(second.recv().await, Err(RecvError::Closed)));
    assert!(matches!(third.try_recv(), Err(TryRecvError::Closed)));
}

#[kithara::test]
async fn lagged_receiver_drains_after_close() {
    let (tx, mut rx) = channel(2);
    let state = Arc::new(DropState::default());

    for id in 0..4 {
        send_payload(&tx, &state, id, 1);
    }
    state.assert_drops(2);
    drop(tx);
    assert!(matches!(rx.recv().await, Err(RecvError::Lagged(2))));
    state.assert_drops(2);
    assert_eq!(rx.try_recv().expect("oldest retained message").id, 2);
    state.assert_drops(3);
    assert_eq!(rx.recv().await.expect("last message").id, 3);
    state.assert_drops(4);
    assert!(matches!(rx.try_recv(), Err(TryRecvError::Closed)));
    assert!(matches!(rx.recv().await, Err(RecvError::Closed)));
}
