/// Circuit breaker states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CircuitState {
    /// Normal operation, requests flow through.
    Closed,
    /// Too many failures: no connects and no requests until the cooldown ends.
    Open,
    /// Cooldown over: the first connect probes the backend, then one request
    /// decides. Failed connects in between are treated as in `Closed`.
    HalfOpen,
}

/// Tracks consecutive failures and manages circuit state transitions. It has no
/// clock: whoever is told that it opened runs the cooldown.
#[derive(Debug)]
pub struct CircuitBreaker {
    state: CircuitState,
    consecutive_failures: u32,
    threshold: u32,
    /// Whether a connect has succeeded since the last cooldown.
    probe_passed: bool,
}

impl CircuitBreaker {
    pub fn new(threshold: u32) -> Self {
        Self {
            state: CircuitState::Closed,
            consecutive_failures: 0,
            threshold,
            probe_passed: false,
        }
    }

    pub fn state(&self) -> CircuitState {
        self.state
    }

    /// Failed requests since the last successful one.
    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    /// Returns true if a connect or request may be attempted on this backend.
    pub fn can_attempt(&self) -> bool {
        self.state != CircuitState::Open
    }

    /// Record a successful request — resets failure counter, closes circuit.
    pub fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.state = CircuitState::Closed;
    }

    /// Record a failed request. Returns whether that opened the circuit.
    #[must_use]
    pub fn record_failure(&mut self) -> bool {
        self.consecutive_failures += 1;
        let half_open = self.state == CircuitState::HalfOpen;
        self.failed(half_open || self.consecutive_failures >= self.threshold)
    }

    /// Record a successful connect.
    pub fn record_connect(&mut self) {
        self.probe_passed = true;
    }

    /// Record a failed connect. It opens the circuit if it was the probe, and
    /// otherwise only if the outage `outlasted_backoff`; the threshold is for
    /// requests. Returns whether that opened the circuit.
    #[must_use]
    pub fn record_failed_connect(&mut self, outlasted_backoff: bool) -> bool {
        let probe = self.state == CircuitState::HalfOpen && !self.probe_passed;
        self.failed(probe || outlasted_backoff)
    }

    fn failed(&mut self, too_often: bool) -> bool {
        let opens = too_often && self.state != CircuitState::Open;
        if opens {
            self.state = CircuitState::Open;
        }
        opens
    }

    /// The cooldown is over: open → half-open. Returns false, and changes
    /// nothing, if the circuit was not open.
    #[must_use]
    pub fn end_cooldown(&mut self) -> bool {
        let open = self.state == CircuitState::Open;
        if open {
            self.state = CircuitState::HalfOpen;
            self.probe_passed = false;
        }
        open
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_closed() {
        let cb = CircuitBreaker::new(3);
        assert_eq!(cb.state(), CircuitState::Closed);
        assert!(cb.can_attempt());
    }

    #[test]
    fn opens_once_at_the_threshold() {
        let mut cb = CircuitBreaker::new(3);
        assert!(!cb.record_failure());
        assert!(!cb.record_failure());
        assert_eq!(cb.state(), CircuitState::Closed);
        assert!(cb.record_failure());
        assert_eq!(cb.state(), CircuitState::Open);
        assert!(!cb.can_attempt());
        // Already open: nobody may start another cooldown.
        assert!(!cb.record_failure());
        assert!(!cb.record_failed_connect(true));
    }

    #[test]
    fn success_resets() {
        let mut cb = CircuitBreaker::new(3);
        let _ = cb.record_failure();
        let _ = cb.record_failure();
        cb.record_success();
        assert_eq!(cb.consecutive_failures(), 0);
        assert_eq!(cb.state(), CircuitState::Closed);
    }

    #[test]
    fn failed_connects_are_not_failed_requests() {
        let mut cb = CircuitBreaker::new(3);
        assert!(!cb.record_failure());
        assert!(!cb.record_failure());
        for _ in 0..5 {
            assert!(!cb.record_failed_connect(false));
        }
        assert_eq!(cb.consecutive_failures(), 2);
        assert_eq!(cb.state(), CircuitState::Closed);
        assert!(cb.record_failed_connect(true));
        assert_eq!(cb.consecutive_failures(), 2);
        assert_eq!(cb.state(), CircuitState::Open);
    }

    #[test]
    fn only_an_open_circuit_becomes_half_open() {
        let mut cb = CircuitBreaker::new(1);
        assert!(!cb.end_cooldown());
        assert_eq!(cb.state(), CircuitState::Closed);
        assert!(cb.record_failure());
        assert!(cb.end_cooldown());
        assert_eq!(cb.state(), CircuitState::HalfOpen);
        assert!(cb.can_attempt());
        assert!(!cb.end_cooldown());
        assert_eq!(cb.state(), CircuitState::HalfOpen);
    }

    #[test]
    fn only_the_first_connect_after_a_cooldown_is_a_probe() {
        let mut cb = CircuitBreaker::new(3);
        cb.record_connect();
        // Neither a connect before the opening nor one after the last cooldown
        // counts for the next.
        for _ in 0..2 {
            assert!(cb.record_failed_connect(true));
            assert!(cb.end_cooldown());
            assert!(cb.record_failed_connect(false));
            assert!(cb.end_cooldown());
            cb.record_connect();
            assert_eq!(cb.state(), CircuitState::HalfOpen);
            assert!(!cb.record_failed_connect(false));
            assert_eq!(cb.state(), CircuitState::HalfOpen);
        }
        assert!(cb.record_failure());
        assert_eq!(cb.state(), CircuitState::Open);
    }

    #[test]
    fn any_failure_reopens_a_half_open_circuit() {
        for connect in [true, false] {
            let mut cb = CircuitBreaker::new(3);
            assert!(cb.record_failed_connect(true));
            assert!(cb.end_cooldown());
            let reopened = match connect {
                true => cb.record_failed_connect(false),
                false => cb.record_failure(),
            };
            assert!(reopened);
            assert_eq!(cb.state(), CircuitState::Open);
        }
    }
}
