use std::collections::VecDeque;

/// A FIFO queue for pending TTS requests, bounded for new admissions.
#[derive(Debug)]
pub struct BoundedQueue<T> {
    inner: VecDeque<T>,
    max_depth: usize,
}

impl<T> BoundedQueue<T> {
    pub fn new(max_depth: usize) -> Self {
        Self {
            inner: VecDeque::with_capacity(max_depth),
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
        self.inner.push_back(item);
        Ok(())
    }

    /// Add an already admitted request to the front (for priority retries).
    /// May exceed `max_depth`: each one gave up a backend to get here, so the
    /// excess is at most the number of backends.
    pub fn push_front(&mut self, item: T) {
        self.inner.push_front(item);
    }

    /// Peek at an item by index without removing.
    pub fn peek_at(&self, idx: usize) -> Option<&T> {
        self.inner.get(idx)
    }

    /// Remove and return the item at the given index.
    pub fn remove_at(&mut self, idx: usize) -> Option<T> {
        self.inner.remove(idx)
    }

    /// Remove and return the first item matching `pred` (for cancellation).
    pub fn remove_first(&mut self, pred: impl FnMut(&T) -> bool) -> Option<T> {
        let pos = self.inner.iter().position(pred)?;
        self.inner.remove(pos)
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
    fn push_front_for_retry() {
        let mut q = BoundedQueue::new(2);
        q.push_back(2).unwrap();
        q.push_back(3).unwrap();
        q.push_front(1);
        assert_eq!(q.len(), 3, "a retry is admitted past the limit");
        assert_eq!(q.peek_at(0).copied(), Some(1));
        assert_eq!(q.push_back(4), Err(4));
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
