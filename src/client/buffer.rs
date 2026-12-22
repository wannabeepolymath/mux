use bytes::Bytes;
use std::collections::VecDeque;
use std::time::Duration;
use tokio::time::Instant;

use crate::types::RequestId;

/// Audio for the client, as the frame that it is sent.
#[derive(Debug)]
pub struct Chunk {
    pub frame: Bytes,
    /// When it was read from the backend.
    pub read_at: Instant,
}

#[derive(Debug)]
pub enum StreamEvent {
    Ack(String),
    Chunk(Chunk),
    Terminal(String),
}

#[derive(Debug)]
pub struct StreamBuffer {
    /// The request now allowed to add chunks; none once it has ended.
    pub owner: Option<RequestId>,
    queue: VecDeque<StreamEvent>,
    bytes: usize,
    cap_bytes: usize,
    /// Chunks dropped that no log line has told of yet, and when the last one
    /// was written.
    drops_since_log: u64,
    logged_at: Option<Instant>,
}

impl StreamBuffer {
    pub fn new(cap_bytes: usize) -> Self {
        Self {
            owner: None,
            queue: VecDeque::new(),
            bytes: 0,
            cap_bytes,
            drops_since_log: 0,
            logged_at: None,
        }
    }

    /// Push a chunk; drops oldest `Chunk` events until the new chunk fits
    /// (or until no Chunks remain, in which case the new chunk is admitted
    /// even if it exceeds cap — we don't lose data we promised to send).
    /// Returns the number of chunks dropped.
    pub fn push_chunk(&mut self, chunk: Chunk) -> u64 {
        let mut dropped = 0u64;
        while self.bytes + chunk.frame.len() > self.cap_bytes {
            let drop_idx = self
                .queue
                .iter()
                .position(|e| matches!(e, StreamEvent::Chunk(_)));
            let Some(idx) = drop_idx else { break };
            if let Some(StreamEvent::Chunk(old)) = self.queue.remove(idx) {
                self.bytes -= old.frame.len();
                dropped += 1;
            }
        }
        self.bytes += chunk.frame.len();
        self.queue.push_back(StreamEvent::Chunk(chunk));
        self.drops_since_log += dropped;
        dropped
    }

    pub fn push_ack(&mut self, json: String) {
        self.queue.push_back(StreamEvent::Ack(json));
    }

    pub fn push_terminal(&mut self, json: String) {
        self.queue.push_back(StreamEvent::Terminal(json));
    }

    pub fn pop(&mut self) -> Option<StreamEvent> {
        let event = self.queue.pop_front()?;
        if let StreamEvent::Chunk(chunk) = &event {
            self.bytes -= chunk.frame.len();
        }
        Some(event)
    }

    /// Drop everything after the last terminal: the frames of the request that
    /// has not finished. What is left belongs to earlier requests. Returns the
    /// number of acks dropped.
    pub fn discard_unfinished(&mut self) -> usize {
        let mut acks = 0;
        while let Some(StreamEvent::Ack(_) | StreamEvent::Chunk(_)) = self.queue.back() {
            match self.queue.pop_back() {
                Some(StreamEvent::Chunk(chunk)) => self.bytes -= chunk.frame.len(),
                _ => acks += 1,
            }
        }
        acks
    }

    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// Its acks and terminals, counted one by one.
    #[cfg(test)]
    pub fn control_frames(&self) -> usize {
        let is_audio = |e: &&StreamEvent| matches!(e, StreamEvent::Chunk(_));
        self.queue.len() - self.queue.iter().filter(is_audio).count()
    }

    /// Whether a line about drops may be logged now: at most one per second.
    pub fn may_log_drops(&self) -> bool {
        (self.logged_at).is_none_or(|at| at.elapsed() >= Duration::from_secs(1))
    }

    /// How many chunks were dropped since the last line, for the next one.
    pub fn take_and_reset_drop_count(&mut self) -> u64 {
        if self.drops_since_log > 0 {
            self.logged_at = Some(Instant::now());
        }
        std::mem::take(&mut self.drops_since_log)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(n: usize) -> Chunk {
        Chunk {
            frame: vec![0; n].into(),
            read_at: Instant::now(),
        }
    }

    #[test]
    fn empty_buffer() {
        let b = StreamBuffer::new(1024);
        assert!(b.is_empty());
        assert_eq!(b.bytes, 0);
    }

    #[test]
    fn push_chunk_under_cap_no_drop() {
        let mut b = StreamBuffer::new(1024);
        assert_eq!(b.push_chunk(chunk(100)), 0);
        assert_eq!(b.push_chunk(chunk(200)), 0);
        assert_eq!(b.bytes, 300);
    }

    #[test]
    fn push_chunk_over_cap_drops_oldest() {
        let mut b = StreamBuffer::new(300);
        assert_eq!(b.push_chunk(chunk(100)), 0);
        assert_eq!(b.push_chunk(chunk(100)), 0);
        assert_eq!(b.push_chunk(chunk(100)), 0);
        assert_eq!(b.push_chunk(chunk(100)), 1);
        assert_eq!(b.bytes, 300);
        assert_eq!(b.drops_since_log, 1);
    }

    #[test]
    fn push_chunk_drops_multiple_to_fit_large_chunk() {
        let mut b = StreamBuffer::new(300);
        for _ in 0..6 {
            b.push_chunk(chunk(50));
        }
        let dropped = b.push_chunk(chunk(200));
        assert_eq!(dropped, 4);
        assert_eq!(b.bytes, 100 + 200);
    }

    #[test]
    fn push_chunk_larger_than_cap_admitted_alone() {
        let mut b = StreamBuffer::new(100);
        b.push_chunk(chunk(50));
        let dropped = b.push_chunk(chunk(500));
        assert_eq!(dropped, 1);
        assert_eq!(b.bytes, 500);
    }

    #[test]
    fn terminal_never_dropped_and_not_counted() {
        let mut b = StreamBuffer::new(300);
        b.push_chunk(chunk(100));
        b.push_terminal(r#"{"type":"done"}"#.into());
        b.push_chunk(chunk(100));
        b.push_chunk(chunk(100));
        b.push_chunk(chunk(100));
        let mut saw_terminal = false;
        let mut chunk_count = 0;
        while let Some(e) = b.pop() {
            match e {
                StreamEvent::Ack(_) => unreachable!("no ack was pushed"),
                StreamEvent::Terminal(_) => saw_terminal = true,
                StreamEvent::Chunk(_) => chunk_count += 1,
            }
        }
        assert!(saw_terminal, "terminal must survive chunk overflow");
        assert_eq!(chunk_count, 3, "exactly 3 chunks fit in 300 bytes");
    }

    #[test]
    fn fifo_ordering_within_stream() {
        let mut b = StreamBuffer::new(1024);
        b.push_chunk(chunk(1));
        b.push_chunk(chunk(2));
        b.push_terminal("done".into());
        match b.pop() {
            Some(StreamEvent::Chunk(c)) => assert_eq!(c.frame.len(), 1),
            _ => panic!("expected Chunk(1)"),
        }
        match b.pop() {
            Some(StreamEvent::Chunk(c)) => assert_eq!(c.frame.len(), 2),
            _ => panic!("expected Chunk(2)"),
        }
        match b.pop() {
            Some(StreamEvent::Terminal(s)) => assert_eq!(s, "done"),
            _ => panic!("expected Terminal"),
        }
        assert!(b.pop().is_none());
    }

    #[test]
    fn drop_count_is_resettable() {
        let mut b = StreamBuffer::new(100);
        b.push_chunk(chunk(60));
        b.push_chunk(chunk(60));
        assert_eq!(b.take_and_reset_drop_count(), 1);
        assert_eq!(b.take_and_reset_drop_count(), 0);
    }

    #[test]
    fn discard_unfinished_stops_at_the_last_terminal() {
        let mut b = StreamBuffer::new(300);
        b.push_chunk(chunk(100));
        b.push_terminal("done".into());
        b.push_ack("ack".into());
        b.push_chunk(chunk(50));
        b.push_chunk(chunk(50));
        assert_eq!(b.discard_unfinished(), 1);
        assert_eq!(b.bytes, 100, "discarded bytes must not count to the cap");
        assert!(matches!(b.pop(), Some(StreamEvent::Chunk(_))));
        assert!(matches!(b.pop(), Some(StreamEvent::Terminal(_))));
        assert!(b.is_empty());
    }
}
