use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bytes::Bytes;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::metrics::Metrics;
use crate::types::{RequestId, StreamId};

use super::buffer::{Chunk, StreamBuffer, StreamEvent};

/// From this many waiting frames on, not counting audio, no more messages of
/// the client are read, see `room`.
///
/// This also bounds the audio of finished streams: it goes ahead of their
/// terminal, which still waits then. With the numbers below, 63 of them can be
/// waiting when there is room for a last message. The 4 live streams, 4 that the
/// messages already read may start, and one that the last message starts when
/// those have ended, make it 72 stream buffers, or 18 MiB per connection at the
/// default 256 KiB. (A chunk larger than that is buffered alone.) With the most
/// streams that may be allowed, 64 instead of 4, it is 192 buffers.
const PAUSE_READING: usize = 64;

/// With this many waiting frames, not counting audio, a client is given up: it
/// does not read them.
///
/// A client that reads does not get here while the dispatcher keeps up. There is room for its last message when
/// at most 63 frames wait. The dispatcher may have 257 earlier ones ahead of it:
/// 256 in its channel, one in hand. It answers each of the 258 with one frame at
/// most. A stream ends without a message only by a terminal of its own: those of
/// the streams that were live, of as many started by the earlier messages, and of
/// one that the last starts, which may come when all those have ended. That makes
/// 330 with the default limit of 4 streams, and 450 with 64, the highest that
/// `--max-streams-per-conn` takes. (94 would be the last to stay below.)
///
/// A queue timeout gives a `start` that no backend takes a second answer: its
/// ack, and later its error. With a timeout of 0 that would be every `start`
/// while no backend is free, which is why `--queue-timeout-secs` starts at 1.
/// With a longer one the count holds unless the dispatcher stays behind its
/// channel for that long and the writer of the client with it. Such a client
/// is given up like one that does not read: the limit holds in any case.
const MAX_WAITING: usize = 512;

#[derive(Debug, Default)]
pub(crate) struct RouterState {
    /// Frames that name no stream, sent ahead of any stream's. A frame that
    /// names one goes through its buffer, or it would overtake earlier ones.
    pub text: VecDeque<String>,
    /// One entry per stream id that has an owner or unsent frames.
    pub streams: HashMap<StreamId, StreamBuffer>,
    pub drain_order: VecDeque<StreamId>,
    /// How many frames wait that are not audio: `text`, and every ack and
    /// terminal in `streams`.
    waiting: usize,
    pub closed: bool,
}

impl RouterState {
    /// Close, and drop every frame that waits: the client will not read them.
    /// Returns the drops of each stream that are still to be logged.
    fn abandon(&mut self) -> Vec<(StreamId, u64)> {
        let closed = Self {
            closed: true,
            ..Self::default()
        };
        let streams = std::mem::replace(self, closed).streams.into_iter();
        let unlogged = |(id, mut buf): (_, StreamBuffer)| (id, buf.take_and_reset_drop_count());
        streams.map(unlogged).collect()
    }
}

/// Log the drops of this stream that no line has told of yet, if there are any.
/// Only after the router is unlocked: a log sink that stalls would hold up all
/// who take the lock, and the dispatcher is one of them.
fn log_drops(stream_id: &StreamId, dropped: u64) {
    if dropped > 0 {
        tracing::warn!(
            stream = ?stream_id.0,
            dropped,
            "client reads too slowly: oldest chunks dropped"
        );
    }
}

#[derive(Debug)]
pub struct BinaryRouter {
    state: Mutex<RouterState>,
    notify: Notify,
    /// Signalled when `RouterState::waiting` goes down.
    taken: Notify,
    cap_bytes: usize,
}

#[derive(Clone)]
pub struct ClientChannel {
    router: Arc<BinaryRouter>,
    metrics: Arc<Metrics>,
}

#[derive(Debug)]
pub enum WriteWork {
    Text(String),
    Chunk(Chunk),
    Terminal(String),
}

impl BinaryRouter {
    pub fn new(cap_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            notify: Notify::new(),
            taken: Notify::new(),
            cap_bytes,
        })
    }

    /// Also if the client's task panicked while it had the lock: the dispatcher
    /// must outlive that, and only ends the streams of this connection then.
    fn lock(&self) -> MutexGuard<'_, RouterState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Block until at least one unit of work is available; return it.
    /// Returns `None` once the channel is closed AND every queue is drained.
    pub async fn next_work(self: &Arc<Self>) -> Option<WriteWork> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);

            {
                let mut s = self.lock();
                if let Some(t) = s.text.pop_front() {
                    s.waiting -= 1;
                    self.taken.notify_one();
                    return Some(WriteWork::Text(t));
                }
                if let Some(sid) = s.drain_order.pop_front() {
                    let buf = s
                        .streams
                        .get_mut(&sid)
                        .expect("drain_order entry must have a buffer");
                    let event = buf
                        .pop()
                        .expect("drain_order only contains non-empty buffers");
                    let ended = buf.owner.is_none();
                    let buf_empty = buf.is_empty();
                    if !buf_empty {
                        s.drain_order.push_back(sid.clone());
                    } else if ended {
                        s.streams.remove(&sid);
                    }
                    if !matches!(event, StreamEvent::Chunk(_)) {
                        s.waiting -= 1;
                        self.taken.notify_one();
                    }
                    return Some(match event {
                        StreamEvent::Ack(t) => WriteWork::Text(t),
                        StreamEvent::Chunk(b) => WriteWork::Chunk(b),
                        StreamEvent::Terminal(t) => WriteWork::Terminal(t),
                    });
                }
                if s.closed {
                    return None;
                }
            }
            notified.await;
        }
    }

    /// Take no more frames, but still hand out those that wait.
    pub fn close(self: &Arc<Self>) {
        {
            let mut s = self.lock();
            s.closed = true;
        }
        self.notify.notify_one();
    }

    /// Close without sending what still waits: the connection ends.
    pub fn abandon(&self) {
        let unlogged = self.lock().abandon();
        self.notify.notify_one();
        unlogged
            .iter()
            .for_each(|(id, dropped)| log_drops(id, *dropped));
    }

    /// Wait until the client may cause more frames. Its messages are handled
    /// faster than the replies are written, so a burst of them would pile up
    /// replies even for a client that does read.
    pub async fn room(&self) {
        loop {
            let taken = self.taken.notified();
            let waiting = {
                let s = self.lock();
                s.waiting
            };
            if waiting < PAUSE_READING {
                return;
            }
            taken.await;
        }
    }
}

impl ClientChannel {
    pub fn new(router: Arc<BinaryRouter>, metrics: Arc<Metrics>) -> Self {
        Self { router, metrics }
    }

    /// Count a frame that is not audio, for the caller to add. `None` if there
    /// is no client to send it to, or it is given up because of this frame.
    fn count_frame(&self) -> Option<MutexGuard<'_, RouterState>> {
        let mut s = self.router.lock();
        if s.closed {
            return None;
        }
        s.waiting += 1;
        if s.waiting == MAX_WAITING {
            let unlogged = s.abandon();
            drop(s);
            self.router.notify.notify_one();
            tracing::debug!("client does not read its replies: closing the connection");
            unlogged
                .iter()
                .for_each(|(id, dropped)| log_drops(id, *dropped));
            return None;
        }
        Some(s)
    }

    /// Make `request_id` the owner of `stream_id` and queue its ack.
    pub fn open(&self, stream_id: &StreamId, request_id: RequestId, ack: String) {
        {
            let Some(mut s) = self.count_frame() else {
                return;
            };
            let cap = self.router.cap_bytes;
            let buf = s
                .streams
                .entry(stream_id.clone())
                .or_insert_with(|| StreamBuffer::new(cap));
            let was_empty = buf.is_empty();
            buf.push_ack(ack);
            buf.owner = Some(request_id);
            if was_empty {
                s.drain_order.push_back(stream_id.clone());
            }
        }
        self.router.notify.notify_one();
    }

    /// End the stream's current request without a terminal frame: its unsent
    /// frames are dropped and later chunks from it are ignored.
    pub fn discard(&self, stream_id: &StreamId) {
        let mut guard = self.router.lock();
        let s = &mut *guard;
        let Some(buf) = s.streams.get_mut(stream_id) else {
            return;
        };
        if buf.owner.take().is_none() {
            return;
        }
        let unlogged = buf.take_and_reset_drop_count();
        s.waiting -= buf.discard_unfinished();
        self.router.taken.notify_one();
        if buf.is_empty() {
            s.streams.remove(stream_id);
            s.drain_order.retain(|sid| sid != stream_id);
        }
        drop(guard);
        log_drops(stream_id, unlogged);
    }

    /// Queue audio for the client, unless `request_id` no longer owns the
    /// stream: its attempt may not have noticed yet that it was cancelled.
    /// `read_at` is when it was read from the backend.
    pub fn push_chunk(
        &self,
        stream_id: &StreamId,
        request_id: RequestId,
        frame: Bytes,
        read_at: Instant,
    ) {
        let dropped;
        let mut unlogged = 0;
        {
            let mut s = self.router.lock();
            if s.closed {
                return;
            }
            let Some(buf) = s
                .streams
                .get_mut(stream_id)
                .filter(|buf| buf.owner == Some(request_id))
            else {
                return;
            };
            let was_empty = buf.is_empty();
            dropped = buf.push_chunk(Chunk { frame, read_at });
            if buf.may_log_drops() {
                unlogged = buf.take_and_reset_drop_count();
            }
            if was_empty {
                s.drain_order.push_back(stream_id.clone());
            }
        }
        if dropped > 0 {
            self.metrics.backpressure_drops_total.inc_by(dropped);
        }
        self.router.notify.notify_one();
        log_drops(stream_id, unlogged);
    }

    /// Queue the stream's last frame. Also ends a request that was rejected
    /// before it owned the stream, so it is not checked against the owner.
    pub fn push_terminal(&self, stream_id: &StreamId, json: String) {
        let unlogged;
        {
            let Some(mut s) = self.count_frame() else {
                return;
            };
            let cap = self.router.cap_bytes;
            let buf = s
                .streams
                .entry(stream_id.clone())
                .or_insert_with(|| StreamBuffer::new(cap));
            let was_empty = buf.is_empty();
            buf.push_terminal(json);
            buf.owner = None;
            unlogged = buf.take_and_reset_drop_count();
            if was_empty {
                s.drain_order.push_back(stream_id.clone());
            }
        }
        self.router.notify.notify_one();
        log_drops(stream_id, unlogged);
    }

    /// Queue a connection-level frame, one with an empty `stream_id`.
    pub fn push_text(&self, json: String) {
        let Some(mut s) = self.count_frame() else {
            return;
        };
        s.text.push_back(json);
        drop(s);
        self.router.notify.notify_one();
    }
}

#[cfg(test)]
impl ClientChannel {
    /// The waiting frames that are not audio, counted one by one. That must
    /// agree with the count that is kept.
    pub fn waiting(&self) -> usize {
        let s = self.router.state.lock().unwrap();
        let control = s.streams.values().map(StreamBuffer::control_frames);
        let waiting = s.text.len() + control.sum::<usize>();
        assert_eq!(s.waiting, waiting);
        waiting
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::Logs;
    use std::time::Duration;
    use tokio::time::timeout;

    fn mk() -> (Arc<BinaryRouter>, ClientChannel) {
        let m = Arc::new(Metrics::new().unwrap());
        let r = BinaryRouter::new(1024);
        let c = ClientChannel::new(r.clone(), m);
        (r, c)
    }

    const REQ: RequestId = RequestId(1);

    /// Open a stream for `REQ` with its ack already sent.
    async fn open(r: &Arc<BinaryRouter>, c: &ClientChannel, id: &str) -> StreamId {
        let sid = StreamId::from(id);
        c.open(&sid, REQ, "ack".into());
        assert!(matches!(r.next_work().await, Some(WriteWork::Text(_))));
        sid
    }

    #[tokio::test]
    async fn push_text_drained_immediately() {
        let (r, c) = mk();
        c.push_text("hello".into());
        match r.next_work().await.unwrap() {
            WriteWork::Text(s) => assert_eq!(s, "hello"),
            _ => panic!("expected Text"),
        }
    }

    #[tokio::test]
    async fn push_chunk_then_drain() {
        let (r, c) = mk();
        let sid = open(&r, &c, "s1").await;
        c.push_chunk(&sid, REQ, Bytes::from_static(b"abc"), Instant::now());
        match r.next_work().await.unwrap() {
            WriteWork::Chunk(b) => assert_eq!(&b.frame[..], b"abc"),
            _ => panic!("expected Chunk"),
        }
    }

    #[tokio::test]
    async fn chunks_then_terminal_in_order() {
        let (r, c) = mk();
        let sid = open(&r, &c, "s1").await;
        c.push_chunk(&sid, REQ, Bytes::from_static(b"a"), Instant::now());
        c.push_chunk(&sid, REQ, Bytes::from_static(b"b"), Instant::now());
        c.push_terminal(&sid, "done".into());
        assert!(matches!(r.next_work().await.unwrap(), WriteWork::Chunk(_)));
        assert!(matches!(r.next_work().await.unwrap(), WriteWork::Chunk(_)));
        assert!(matches!(
            r.next_work().await.unwrap(),
            WriteWork::Terminal(_)
        ));
    }

    #[tokio::test]
    async fn two_streams_round_robin() {
        let (r, c) = mk();
        let s1 = open(&r, &c, "s1").await;
        let s2 = open(&r, &c, "s2").await;
        c.push_chunk(&s1, REQ, Bytes::from_static(b"1a"), Instant::now());
        c.push_chunk(&s2, REQ, Bytes::from_static(b"2a"), Instant::now());
        c.push_chunk(&s1, REQ, Bytes::from_static(b"1b"), Instant::now());
        c.push_chunk(&s2, REQ, Bytes::from_static(b"2b"), Instant::now());

        let mut out: Vec<Vec<u8>> = Vec::new();
        for _ in 0..4 {
            let w = timeout(Duration::from_millis(50), r.next_work())
                .await
                .expect("timed out waiting for work")
                .expect("got None from next_work");
            match w {
                WriteWork::Chunk(b) => out.push(b.frame.to_vec()),
                _ => panic!("expected Chunk"),
            }
        }
        assert_eq!(
            out,
            vec![
                b"1a".to_vec(),
                b"2a".to_vec(),
                b"1b".to_vec(),
                b"2b".to_vec()
            ]
        );
    }

    #[tokio::test]
    async fn drop_oldest_increments_metric() {
        let m = Arc::new(Metrics::new().unwrap());
        let r = BinaryRouter::new(100);
        let c = ClientChannel::new(r.clone(), m.clone());
        let sid = open(&r, &c, "s1").await;
        c.push_chunk(&sid, REQ, Bytes::from(vec![0u8; 60]), Instant::now());
        c.push_chunk(&sid, REQ, Bytes::from(vec![0u8; 60]), Instant::now());
        assert_eq!(m.backpressure_drops_total.get(), 1);
    }

    #[tokio::test]
    async fn close_returns_none_after_drain() {
        let (r, c) = mk();
        c.push_text("t".into());
        r.close();
        assert!(matches!(r.next_work().await, Some(WriteWork::Text(_))));
        assert!(r.next_work().await.is_none());
    }

    /// Add the n-th frame that is not audio: an error that names no stream, an
    /// error for a rejected start, or an ack, each for a stream of its own.
    fn push_nth(c: &ClientChannel, n: usize) {
        let sid = StreamId(format!("n{n}"));
        match n % 3 {
            0 => c.push_text(n.to_string()),
            1 => c.push_terminal(&sid, n.to_string()),
            _ => c.open(&sid, REQ, n.to_string()),
        }
    }

    /// One below the bound, all are kept. With one more, of any kind, the client
    /// is not reading: nothing is kept for it any longer.
    #[tokio::test]
    async fn waiting_frames_are_bounded() {
        for last in 0..3 {
            let (r, c) = mk();
            let sid = open(&r, &c, "s1").await;
            c.push_chunk(&sid, REQ, Bytes::from_static(b"a"), Instant::now());
            (1..MAX_WAITING).for_each(|n| push_nth(&c, 3 * n));
            assert!(matches!(r.next_work().await, Some(WriteWork::Text(t)) if t == "3"));
            push_nth(&c, 1);
            assert_eq!(c.waiting(), MAX_WAITING - 1);
            assert!(!r.state.lock().unwrap().closed);

            push_nth(&c, 3000 + last);
            assert!(r.state.lock().unwrap().closed);
            assert!(drain(&r).await.is_empty());
        }
    }

    #[tokio::test]
    async fn room_waits_while_too_many_frames_wait() {
        let (r, c) = mk();
        // The first one taken is of another kind each time.
        for first in 0..3 {
            (first..first + PAUSE_READING - 1).for_each(|n| push_nth(&c, 3 * n + first));
            let soon = Duration::from_millis(50);
            timeout(soon, r.room()).await.expect("there is room");

            push_nth(&c, 3000 + first);
            let room = r.room();
            tokio::pin!(room);
            assert!(timeout(soon, &mut room).await.is_err());
            r.next_work().await;
            timeout(soon, room).await.expect("there is room again");
            while c.waiting() > 0 {
                r.next_work().await;
            }
        }
    }

    #[tokio::test]
    async fn discarded_ack_makes_room() {
        let (r, c) = mk();
        let ids = (0..PAUSE_READING).map(|n| StreamId(n.to_string()));
        let ids = Vec::from_iter(ids);
        ids.iter().for_each(|id| c.open(id, REQ, "ack".into()));
        let room = r.room();
        tokio::pin!(room);
        let soon = Duration::from_millis(50);
        assert!(timeout(soon, &mut room).await.is_err());
        c.discard(&ids[0]);
        timeout(soon, room).await.expect("there is room again");
    }

    #[tokio::test]
    async fn waiting_frames_are_counted_on_every_path() {
        let (r, c) = mk();
        let (s1, s2) = (StreamId::from("s1"), StreamId::from("s2"));
        c.push_text("connection".into());
        c.open(&s1, REQ, "ack".into());
        c.push_chunk(&s1, REQ, "audio".into(), Instant::now());
        assert_eq!(c.waiting(), 2);
        c.push_terminal(&s1, "done".into());
        c.open(&s1, RequestId(2), "ack".into());
        c.open(&s2, RequestId(3), "ack".into());
        c.push_chunk(&s2, RequestId(3), "audio".into(), Instant::now());
        assert_eq!(c.waiting(), 5);
        c.discard(&s1);
        c.discard(&s2);
        assert_eq!(c.waiting(), 3);
        for left in [2, 1, 1, 0] {
            r.next_work().await;
            assert_eq!(c.waiting(), left);
        }
        c.push_terminal(&s1, "rejected".into());
        r.abandon();
        assert_eq!(c.waiting(), 0);
        c.push_text("too late".into());
        assert_eq!(c.waiting(), 0);
    }

    /// The frames waiting for the writer, in the order it would send them.
    async fn drain(r: &Arc<BinaryRouter>) -> Vec<String> {
        r.close();
        let mut frames = Vec::new();
        while let Some(work) = r.next_work().await {
            frames.push(match work {
                WriteWork::Text(t) | WriteWork::Terminal(t) => t,
                WriteWork::Chunk(b) => String::from_utf8(b.frame.to_vec()).unwrap(),
            });
        }
        let s = r.state.lock().unwrap();
        assert!(s.streams.is_empty() && s.drain_order.is_empty() && s.text.is_empty());
        frames
    }

    /// Discarding one stream must leave the others' frames and turns intact,
    /// and no entry may outlive its request.
    #[tokio::test]
    async fn discard_leaves_other_streams_and_no_residue() {
        let (r, c) = mk();
        let (s1, s2) = (StreamId::from("s1"), StreamId::from("s2"));
        let (req1, req2) = (RequestId(1), RequestId(2));
        c.open(&s1, req1, "1 ack".into());
        c.open(&s2, req2, "2 ack".into());
        c.push_chunk(&s1, req1, Bytes::from_static(b"1a"), Instant::now());
        c.push_chunk(&s2, req2, Bytes::from_static(b"2a"), Instant::now());
        c.discard(&s1);
        c.push_chunk(&s1, req1, Bytes::from_static(b"1b"), Instant::now());
        c.push_terminal(&s2, "2 done".into());

        assert!(!r.state.lock().unwrap().streams.contains_key(&s1));
        assert_eq!(drain(&r).await, ["2 ack", "2a", "2 done"]);
    }

    /// Each stream's frames keep their order while the streams take turns, and
    /// only frames that name no stream go ahead of them.
    #[tokio::test]
    async fn frames_of_a_stream_keep_their_order_across_requests() {
        let (r, c) = mk();
        let (s1, s2) = (StreamId::from("s1"), StreamId::from("s2"));
        c.push_terminal(&s1, "1 rejected".into());
        for (sid, request, n) in [(&s1, RequestId(1), 1), (&s2, RequestId(2), 2)] {
            c.open(sid, request, format!("{n} ack"));
            c.push_chunk(sid, request, format!("{n}a").into(), Instant::now());
            c.push_chunk(sid, request, format!("{n}b").into(), Instant::now());
            c.push_terminal(sid, format!("{n} done"));
        }
        c.push_text("connection".into());

        let expected = [
            "connection",
            "1 rejected",
            "2 ack",
            "1 ack",
            "2a",
            "1a",
            "2b",
            "1b",
            "2 done",
            "1 done",
        ];
        assert_eq!(drain(&r).await, expected);
    }

    #[tokio::test]
    async fn byte_cap_drops_audio_but_no_control_frame() {
        let m = Arc::new(Metrics::new().unwrap());
        let r = BinaryRouter::new(3);
        let c = ClientChannel::new(r.clone(), m.clone());
        let sid = StreamId::from("s1");
        c.push_terminal(&sid, "rejected".into());
        c.open(&sid, REQ, "ack".into());
        for word in ["aaa", "bbb", "ccc"] {
            c.push_chunk(&sid, REQ, word.into(), Instant::now());
        }
        c.push_terminal(&sid, "done".into());
        assert_eq!(m.backpressure_drops_total.get(), 2);
        assert_eq!(drain(&r).await, ["rejected", "ack", "ccc", "done"]);
    }

    /// However a stream ends, its log lines add up to what the metric counted. The
    /// other one drops a chunk within the same second, and has a line of its own.
    #[tokio::test(start_paused = true)]
    async fn drops_are_logged_once_a_second_and_at_the_end_of_the_stream() {
        type End = fn(&Arc<BinaryRouter>, &ClientChannel, &StreamId);
        let ends: [End; 5] = [
            |_, c, sid| c.push_terminal(sid, "done".into()),
            |_, c, sid| c.discard(sid),
            |r, _, _| r.abandon(),
            // The service ends: the terminal comes too late.
            |r, c, sid| {
                r.close();
                c.push_terminal(sid, "done".into());
                r.abandon();
            },
            // Given up, as it does not read its replies.
            |_, c, _| (0..MAX_WAITING).for_each(|n| c.push_text(n.to_string())),
        ];
        for end in ends {
            let (logs, _guard) = Logs::capture();
            let m = Arc::new(Metrics::new().unwrap());
            let r = BinaryRouter::new(100);
            let c = ClientChannel::new(r.clone(), m.clone());
            let slow = open(&r, &c, "slow").await;
            let other = open(&r, &c, "other").await;
            let push = |sid, chunks| {
                for _ in 0..chunks {
                    c.push_chunk(sid, REQ, vec![0; 60].into(), Instant::now());
                }
            };
            push(&other, 1);
            push(&slow, 1);
            assert!(logs.lines("dropped").is_empty());
            push(&slow, 5);
            tokio::time::advance(Duration::from_millis(999)).await;
            push(&slow, 1);
            assert_eq!(logs.counts("WARN", "dropped"), [1]);
            push(&other, 1);
            assert_eq!(logs.lines(r#"stream="other""#).len(), 1);
            tokio::time::advance(Duration::from_millis(2)).await;
            push(&slow, 1);
            assert_eq!(logs.counts("WARN", "dropped"), [1, 1, 6]);
            push(&slow, 2);
            end(&r, &c, &slow);
            assert_eq!(logs.counts("WARN", "dropped"), [1, 1, 6, 2]);
            r.abandon();
            assert_eq!(logs.counts("WARN", "dropped"), [1, 1, 6, 2]);
            assert_eq!(m.backpressure_drops_total.get(), 10);
            assert_eq!(logs.lines(r#"stream="slow""#).len(), 3);
        }
    }

    /// The dispatcher takes the same lock, and a log sink may stall.
    #[tokio::test]
    async fn no_line_is_written_while_the_router_is_locked() {
        type End = fn(&Arc<BinaryRouter>, &ClientChannel, &StreamId);
        let ends: [(End, usize); 4] = [
            (|_, c, sid| c.push_terminal(sid, "done".into()), 2),
            (|_, c, sid| c.discard(sid), 2),
            (|r, _, _| r.abandon(), 2),
            // One more line says that the client is given up.
            (
                |_, c, _| (0..MAX_WAITING).for_each(|n| c.push_text(n.to_string())),
                3,
            ),
        ];
        let (_logs, _guard) = Logs::capture();
        for (end, expected) in ends {
            let r = BinaryRouter::new(100);
            let c = ClientChannel::new(r.clone(), Arc::new(Metrics::new().unwrap()));
            let sid = open(&r, &c, "s1").await;
            let lines = Arc::new(Mutex::new(Vec::new()));
            let (router, written) = (r.clone(), lines.clone());
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::DEBUG)
                .with_writer(move || {
                    written
                        .lock()
                        .unwrap()
                        .push(router.state.try_lock().is_ok());
                    std::io::sink()
                })
                .finish();
            let _guard = tracing::subscriber::set_default(subscriber);
            // The second chunk drops the first, and the third is not logged yet.
            for _ in 0..3 {
                c.push_chunk(&sid, REQ, vec![0; 60].into(), Instant::now());
            }
            end(&r, &c, &sid);
            assert_eq!(*lines.lock().unwrap(), vec![true; expected]);
        }
    }

    /// The task of the client panicked, and the dispatcher does not know yet.
    #[tokio::test]
    async fn panic_under_the_lock_does_not_reach_the_dispatcher() {
        let (r, c) = mk();
        let sid = open(&r, &c, "s1").await;
        let task = r.clone();
        let task = tokio::spawn(async move {
            let _locked = task.state.lock().unwrap();
            panic!("under the lock");
        });
        assert!(task.await.unwrap_err().is_panic());
        assert!(r.state.is_poisoned());

        c.push_chunk(&sid, REQ, Bytes::from_static(b"a"), Instant::now());
        c.push_terminal(&sid, "done".into());
        c.push_text("error".into());
        let other = StreamId::from("s2");
        c.open(&other, REQ, "ack".into());
        c.discard(&other);
        r.room().await;
        assert!(matches!(r.next_work().await, Some(WriteWork::Text(t)) if t == "error"));
        assert!(matches!(r.next_work().await, Some(WriteWork::Chunk(_))));
        assert!(matches!(r.next_work().await, Some(WriteWork::Terminal(_))));
        r.abandon();
        r.close();
        assert!(r.next_work().await.is_none());
    }
}
