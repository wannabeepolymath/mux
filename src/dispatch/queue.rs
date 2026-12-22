use std::collections::VecDeque;
use std::time::Duration;

use tokio::time::Instant;

/// A FIFO queue for pending TTS requests, bounded for new admissions. It knows
/// how long each one has been in it.
#[derive(Debug)]
pub struct BoundedQueue<T> {
    /// Each item with the time it entered. One that comes back gets a new
    /// time but its old place, so the times are not in order.
    inner: VecDeque<(Instant, T)>,
    max_depth: usize,
}

impl<T> BoundedQueue<T> {
    pub fn new(max_depth: usize) -> Self {
        Self {
            inner: VecDeque::new(),
            max_depth,
        }
    }

    pub fn len(&self) -> usize {
        self.inner.len()
    }

    pub fn is_full(&self) -> bool {
        self.inner.len() >= self.max_depth
    }

    /// Add to the back of the queue. Returns Err if full.
    pub fn push_back(&mut self, item: T) -> Result<(), T> {
        if self.is_full() {
            return Err(item);
        }
        self.inner.push_back((Instant::now(), item));
        Ok(())
    }

    /// Put an already admitted request back, ahead of the first item that is
    /// `later` than it, or at the back if none is. May exceed `max_depth`: each
    /// one gave up a backend to get here, so the excess is at most the number of
    /// backends.
    pub fn put_back(&mut self, item: T, mut later: impl FnMut(&T) -> bool) {
        let pos = self.inner.iter().position(|(_, other)| later(other));
        let pos = pos.unwrap_or(self.inner.len());
        self.inner.insert(pos, (Instant::now(), item));
    }

    /// Peek at an item by index without removing.
    pub fn peek_at(&self, idx: usize) -> Option<&T> {
        self.inner.get(idx).map(|(_, item)| item)
    }

    /// Remove and return the item at the given index.
    pub fn remove_at(&mut self, idx: usize) -> Option<T> {
        self.inner.remove(idx).map(|(_, item)| item)
    }

    /// Remove and return the first item matching `pred` (for cancellation).
    pub fn remove_first(&mut self, mut pred: impl FnMut(&T) -> bool) -> Option<T> {
        let pos = self.inner.iter().position(|(_, item)| pred(item))?;
        self.remove_at(pos)
    }

    /// How long the item that entered before all others has been waiting.
    pub fn longest_wait(&self) -> Option<Duration> {
        let entered = self.inner.iter().map(|(entered, _)| entered);
        entered.min().map(Instant::elapsed)
    }

    /// Remove and return the first item that has been waiting for `limit`.
    pub fn remove_overdue(&mut self, limit: Duration) -> Option<T> {
        let overdue = |(entered, _): &(Instant, T)| entered.elapsed() >= limit;
        let pos = self.inner.iter().position(overdue)?;
        self.remove_at(pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_fifo() {
        let mut q = BoundedQueue::new(3);
        q.push_back(1).unwrap();
        q.push_back(2).unwrap();
        q.push_back(3).unwrap();
        assert_eq!(q.remove_at(0), Some(1));
        assert_eq!(q.remove_at(0), Some(2));
        assert_eq!(q.remove_at(0), Some(3));
        assert_eq!(q.remove_at(0), None);
    }

    #[test]
    fn rejects_when_full() {
        let mut q = BoundedQueue::new(2);
        q.push_back(1).unwrap();
        q.push_back(2).unwrap();
        assert!(q.push_back(3).is_err());
    }

    #[test]
    fn deep_queue_reserves_nothing_until_it_is_used() {
        let mut q = BoundedQueue::new(1_000_000);
        assert_eq!(q.inner.capacity(), 0);
        (0..1000).for_each(|n| q.push_back(n).unwrap());
        assert!(!q.is_full());
    }

    #[test]
    fn put_back_goes_ahead_of_all_later_items() {
        for (queued, item, expected) in [
            (vec![], 2, vec![2]),
            (vec![2, 3], 1, vec![1, 2, 3]),
            (vec![1, 3], 2, vec![1, 2, 3]),
            (vec![1, 2], 3, vec![1, 2, 3]),
        ] {
            let mut q = BoundedQueue::new(queued.len());
            queued.into_iter().for_each(|n| q.push_back(n).unwrap());
            q.put_back(item, |other| *other > item);
            assert_eq!(q.push_back(4), Err(4), "only a retry may exceed the limit");
            let items: Vec<_> = std::iter::from_fn(|| q.remove_at(0)).collect();
            assert_eq!(items, expected);
        }
    }

    #[test]
    fn remove_first_takes_only_the_match() {
        let mut q = BoundedQueue::new(5);
        q.push_back("a").unwrap();
        q.push_back("b").unwrap();
        q.push_back("c").unwrap();

        assert_eq!(q.remove_first(|item| *item == "b"), Some("b"));
        assert_eq!(q.remove_first(|item| *item == "b"), None);
        assert_eq!(q.len(), 2);
    }
}
