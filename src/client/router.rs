use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use tokio::sync::Notify;

use crate::metrics::Metrics;
use crate::types::{RequestId, StreamId};

use super::buffer::{StreamBuffer, StreamEvent};

/// Most connection-level frames that may wait for one client. They are errors
/// about its messages; a client that lets this many wait does not read them.
/// From half of it on, no more of its messages are read, see `text_room`.
const MAX_PENDING_TEXT: usize = 512;

#[derive(Debug, Default)]
pub(crate) struct RouterState {
    /// Frames that name no stream, sent ahead of any stream's. A frame that
    /// names one goes through its buffer, or it would overtake earlier ones.
    pub text: VecDeque<String>,
    /// One entry per stream id that has an owner or unsent frames.
    pub streams: HashMap<StreamId, StreamBuffer>,
    pub drain_order: VecDeque<StreamId>,
    pub closed: bool,
}

impl RouterState {
    /// Close, and drop every frame that waits: the client will not read them.
    fn abandon(&mut self) {
        *self = Self {
            closed: true,
            ..Self::default()
        };
    }
}

#[derive(Debug)]
pub struct BinaryRouter {
    state: Mutex<RouterState>,
    notify: Notify,
    /// Signalled for each connection-level frame that the writer takes.
    text_taken: Notify,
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
    Chunk(Bytes),
    Terminal(String),
}

impl BinaryRouter {
    pub fn new(cap_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::default(),
            notify: Notify::new(),
            text_taken: Notify::new(),
            cap_bytes,
        })
    }

    /// Block until at least one unit of work is available; return it.
    /// Returns `None` once the channel is closed AND every queue is drained.
    pub async fn next_work(self: &Arc<Self>) -> Option<WriteWork> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);

            {
                let mut s = self.state.lock().expect("router mutex poisoned");
                if let Some(t) = s.text.pop_front() {
                    self.text_taken.notify_one();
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

    pub fn close(self: &Arc<Self>) {
        {
            let mut s = self.state.lock().expect("router mutex poisoned");
            s.closed = true;
        }
        self.notify.notify_one();
    }

    /// Close without sending what still waits: the client is gone.
    pub fn abandon(&self) {
        self.state.lock().expect("router mutex poisoned").abandon();
        self.notify.notify_one();
    }

    /// Wait until the client may cause more errors. Its messages are handled
    /// faster than their errors are written, so a burst of bad ones would fill
    /// the queue of a client that does read. The other half of the queue is for
    /// the messages that the dispatcher still has to judge.
    pub async fn text_room(&self) {
        loop {
            let taken = self.text_taken.notified();
            let waiting = {
                let s = self.state.lock().expect("router mutex poisoned");
                s.text.len()
            };
            if waiting < MAX_PENDING_TEXT / 2 {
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

    /// Make `request_id` the owner of `stream_id` and queue its ack.
    pub fn open(&self, stream_id: &StreamId, request_id: RequestId, ack: String) {
        {
            let mut s = self.router.state.lock().expect("router mutex poisoned");
            if s.closed {
                return;
            }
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
        let mut guard = self.router.state.lock().expect("router mutex poisoned");
        let s = &mut *guard;
        let Some(buf) = s.streams.get_mut(stream_id) else {
            return;
        };
        if buf.owner.take().is_none() {
            return;
        }
        buf.discard_unfinished();
        if buf.is_empty() {
            s.streams.remove(stream_id);
            s.drain_order.retain(|sid| sid != stream_id);
        }
    }

    /// Queue audio for the client, unless `request_id` no longer owns the
    /// stream: its attempt may not have noticed yet that it was cancelled.
    pub fn push_chunk(&self, stream_id: &StreamId, request_id: RequestId, chunk: Bytes) {
        let dropped;
        {
            let mut s = self.router.state.lock().expect("router mutex poisoned");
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
            dropped = buf.push_chunk(chunk);
            if was_empty {
                s.drain_order.push_back(stream_id.clone());
            }
        }
        if dropped > 0 {
            self.metrics.backpressure_drops_total.inc_by(dropped);
            tracing::warn!(
                stream = %stream_id,
                dropped,
                "backpressure drop: oldest chunks dropped"
            );
        }
        self.router.notify.notify_one();
    }

    /// Queue the stream's last frame. Also ends a request that was rejected
    /// before it owned the stream, so it is not checked against the owner.
    pub fn push_terminal(&self, stream_id: &StreamId, json: String) {
        {
            let mut s = self.router.state.lock().expect("router mutex poisoned");
            if s.closed {
                return;
            }
            let cap = self.router.cap_bytes;
            let buf = s
                .streams
                .entry(stream_id.clone())
                .or_insert_with(|| StreamBuffer::new(cap));
            let was_empty = buf.is_empty();
            buf.push_terminal(json);
            buf.owner = None;
            if was_empty {
                s.drain_order.push_back(stream_id.clone());
            }
        }
        self.router.notify.notify_one();
    }

    /// Queue a connection-level frame, one with an empty `stream_id`.
    pub fn push_text(&self, json: String) {
        {
            let mut s = self.router.state.lock().expect("router mutex poisoned");
            if s.closed {
                return;
            }
            if s.text.len() < MAX_PENDING_TEXT {
                s.text.push_back(json);
            } else {
                tracing::warn!("client does not read its errors: closing the connection");
                s.abandon();
            }
        }
        self.router.notify.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        c.push_chunk(&sid, REQ, Bytes::from_static(b"abc"));
        match r.next_work().await.unwrap() {
            WriteWork::Chunk(b) => assert_eq!(&b[..], b"abc"),
            _ => panic!("expected Chunk"),
        }
    }

    #[tokio::test]
    async fn chunks_then_terminal_in_order() {
        let (r, c) = mk();
        let sid = open(&r, &c, "s1").await;
        c.push_chunk(&sid, REQ, Bytes::from_static(b"a"));
        c.push_chunk(&sid, REQ, Bytes::from_static(b"b"));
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
        c.push_chunk(&s1, REQ, Bytes::from_static(b"1a"));
        c.push_chunk(&s2, REQ, Bytes::from_static(b"2a"));
        c.push_chunk(&s1, REQ, Bytes::from_static(b"1b"));
        c.push_chunk(&s2, REQ, Bytes::from_static(b"2b"));

        let mut out: Vec<Vec<u8>> = Vec::new();
        for _ in 0..4 {
            let w = timeout(Duration::from_millis(50), r.next_work())
                .await
                .expect("timed out waiting for work")
                .expect("got None from next_work");
            match w {
                WriteWork::Chunk(b) => out.push(b.to_vec()),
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
        c.push_chunk(&sid, REQ, Bytes::from(vec![0u8; 60]));
        c.push_chunk(&sid, REQ, Bytes::from(vec![0u8; 60]));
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

    /// The last one that fits is still sent. One more, and the client is not
    /// reading: nothing is kept for it any longer.
    #[tokio::test]
    async fn text_frames_are_bounded() {
        let (r, c) = mk();
        let sid = open(&r, &c, "s1").await;
        c.push_chunk(&sid, REQ, Bytes::from_static(b"a"));
        for n in 0..MAX_PENDING_TEXT {
            c.push_text(n.to_string());
        }
        assert!(matches!(r.next_work().await, Some(WriteWork::Text(t)) if t == "0"));
        c.push_text("last".into());
        assert_eq!(r.state.lock().unwrap().text.len(), MAX_PENDING_TEXT);
        assert!(!r.state.lock().unwrap().closed);

        c.push_text("one too many".into());
        assert!(drain(&r).await.is_empty());
    }

    #[tokio::test]
    async fn text_room_waits_while_half_of_the_text_queue_is_taken() {
        let (r, c) = mk();
        for _ in 1..MAX_PENDING_TEXT / 2 {
            c.push_text("t".into());
        }
        let soon = Duration::from_millis(50);
        timeout(soon, r.text_room()).await.expect("there is room");

        c.push_text("t".into());
        let room = r.text_room();
        tokio::pin!(room);
        assert!(timeout(soon, &mut room).await.is_err());
        r.next_work().await;
        timeout(soon, room).await.expect("there is room again");
    }

    /// The frames waiting for the writer, in the order it would send them.
    async fn drain(r: &Arc<BinaryRouter>) -> Vec<String> {
        r.close();
        let mut frames = Vec::new();
        while let Some(work) = r.next_work().await {
            frames.push(match work {
                WriteWork::Text(t) | WriteWork::Terminal(t) => t,
                WriteWork::Chunk(b) => String::from_utf8(b.to_vec()).unwrap(),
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
        c.push_chunk(&s1, req1, Bytes::from_static(b"1a"));
        c.push_chunk(&s2, req2, Bytes::from_static(b"2a"));
        c.discard(&s1);
        c.push_chunk(&s1, req1, Bytes::from_static(b"1b"));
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
            c.push_chunk(sid, request, format!("{n}a").into());
            c.push_chunk(sid, request, format!("{n}b").into());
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
            c.push_chunk(&sid, REQ, word.into());
        }
        c.push_terminal(&sid, "done".into());
        assert_eq!(m.backpressure_drops_total.get(), 2);
        assert_eq!(drain(&r).await, ["rejected", "ack", "ccc", "done"]);
    }
}
