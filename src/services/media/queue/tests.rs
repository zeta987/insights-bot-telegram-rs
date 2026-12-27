//! Deterministic queue interleavings from Go 91184ab media_enricher.go.
use super::*;
use std::sync::Arc;

const KEY: (i64, i64) = (-41, 12);

#[tokio::test]
async fn slots_are_nonblocking_bounded_and_existing_ids_can_be_replaced_when_full() {
    let slots = Slots::new();
    for n in 0..100 {
        assert!(slots.submit((-41, n), n));
    }
    assert!(!slots.submit((-41, 100), 100));
    assert!(slots.submit(KEY, 222));
    assert!(!slots.submit((-41, 100), 101));
    let mut messages = Vec::new();
    for _ in 0..100 {
        let mut ticket = slots.next().await;
        let active = ticket.current();
        assert_eq!(
            *active,
            Some(if ticket.key == KEY { 222 } else { ticket.key.1 })
        );
        messages.push(ticket.key);
        assert!(slots.retire(&ticket, &active));
    }
    assert_eq!(messages, (0..100).map(|n| (-41, n)).collect::<Vec<_>>());
    assert!(slots.submit((-41, 100), 101));
    let mut last = slots.next().await;
    assert_eq!(*last.current(), Some(101));
    slots.close().await;
    slots.wait_idle().await;
    assert!(!slots.submit(KEY, 0));
}

#[tokio::test(start_paused = true)]
async fn the_current_edit_owns_the_old_slot_until_its_original_deadline() {
    let slots = Slots::new();
    assert!(slots.submit(KEY, 1));
    let mut work = slots.next().await;
    let expiry = work.deadline;
    let old = work.current();
    tokio::time::advance(Duration::from_secs(170)).await;
    let hold = slots.pause(KEY).unwrap();
    assert!(!slots.retire(&work, &old));
    assert!(work.changed().await);
    let waiting = work.current();
    assert!(waiting.is_none());
    assert!(hold.publish(2));
    assert!(work.changed().await);
    assert!(!slots.retire(&work, &waiting));
    let edited = work.current();
    assert_eq!(*edited, Some(2));
    assert_eq!(work.deadline, expiry);
    assert_eq!(work.deadline - Instant::now(), Duration::from_secs(10));
    let paused = slots.pause(KEY).unwrap();
    tokio::time::advance(Duration::from_secs(10)).await;
    slots.expire(&work);
    assert!(
        !paused.publish(3),
        "a late edit must not obtain another 180 seconds"
    );
    slots.wait_idle().await;
}

#[tokio::test]
async fn late_cleanup_cannot_remove_another_edit_or_a_recreated_slot() {
    let slots = Slots::new();
    assert!(slots.submit(KEY, 1));
    let mut first = slots.next().await;
    let v = first.current();
    let one = slots.pause(KEY).unwrap();
    let two = slots.pause(KEY).unwrap();
    assert!(!one.publish(9));
    assert!(two.publish(2));
    assert!(!slots.retire(&first, &v));
    assert_eq!(*first.current(), Some(2));
    drop(slots.pause(KEY).unwrap());
    slots.wait_idle().await;
    assert!(!first.changed().await || !slots.owns(&first, &v));
    assert!(slots.submit(KEY, 3));
    let mut next = slots.next().await;
    slots.expire(&first);
    let current = next.current();
    assert!(slots.owns(&next, &current));
    assert_eq!(*current, Some(3));
    assert!(slots.retire(&next, &current));
    slots.wait_idle().await;
}

#[tokio::test]
async fn closing_the_queue_wakes_pending_edits_and_discards_unstarted_items() {
    let slots = Arc::new(Slots::new());
    assert!(slots.submit(KEY, 1));
    let mut first = slots.next().await;
    let edit = slots.pause(KEY).unwrap();
    assert!(first.current().is_none());
    assert!(slots.submit((-9, 1), 2));
    slots.close().await;
    assert!(!first.changed().await);
    assert!(!edit.publish(3));
    slots.wait_idle().await;
    assert!(!slots.submit(KEY, 4));
}
