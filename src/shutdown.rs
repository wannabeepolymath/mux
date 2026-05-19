//! Graceful-shutdown orchestration: signal handling, phase watch, and the
//! sequence main runs after a signal is received. See
//! `docs/superpowers/specs/2026-05-19-graceful-shutdown-design.md`.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownPhase {
    Running,
    Draining,
}
