/// State machine for a backend connection.
///
/// `Connecting` and `Draining` are explicit phases that align with the
/// assignment spec's required state machine. `Draining` is what makes the
/// multiplexer the passive TCP closer (we drain reads to receive the peer's
/// FIN before our own drop sends ours).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendState {
    /// Backoff, connect (lookup+TCP+WS) or the settle window after it in progress,
    /// or the drain of a connection that did not last through that window.
    Connecting,
    /// Warm connection in the slot, idle, eligible for dispatch.
    Ready,
    /// Forwarding task is using the connection.
    Busy,
    /// The connection is being drained (passive-close window), after a request or
    /// because it was lost while idle or at the hand-off of one; or the output of
    /// an attempt that was given up is being discarded.
    ///
    /// The first is set by the `StreamCompleted` or `ConnectionLost`, if that says
    /// that a drain follows. Cleared (→ `Disconnected`) when the matching
    /// `DrainEnded` arrives. The drain itself runs inside the task that owns the
    /// connection — see `forward::drain_close`. An attempt without one (hung,
    /// stopped, or its connection lost during the write of `start`) goes to
    /// `Disconnected` directly, unless its slot has a standby: then this lasts
    /// until the standby is closed.
    Draining,
    /// No connection, no in-flight connect. Transient — should immediately
    /// be followed by spawning a connect task (unless circuit is open). After a
    /// hand-off to a dead connection, that waits for the report of its loss.
    Disconnected,
}

impl BackendState {
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Ready => "ready",
            Self::Busy => "busy",
            Self::Draining => "draining",
            Self::Disconnected => "disconnected",
        }
    }
}

impl std::fmt::Display for BackendState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}
