//! Wires capture, encode, transport, decode and present together (§1, §6), and owns
//! the session protocol on top of QUIC (§3, §9.2). Contains no platform code: every
//! backend arrives through a trait.

pub mod agent;
pub mod audio;
pub mod budget;
pub mod bulk;
pub mod clip;
pub mod cursor;
pub mod feedback;
pub mod framed;
pub mod handshake;
pub mod host;
pub mod input;
pub mod latency;
pub mod mailbox;
pub mod negotiate;
pub mod proto;
pub mod reconnect;
pub mod rendezvous;
pub mod terminal;
pub mod transfer;
pub mod typing;
pub mod viewer;

use std::time::{Duration, Instant};

use thiserror::Error;

/// Spins for the last stretch, since OS sleeps overshoot by more than the pacing step.
/// Linux `nanosleep` timer slack is typically < 100 µs, so a 250 µs spin tail avoids
/// burning a full CPU core while keeping packet spacing tight; Windows/macOS keep a
/// slightly wider lead for 1 ms timer granularity.
pub(crate) fn wait_until(t: Instant) {
    #[cfg(target_os = "linux")]
    const SLEEP_THRESHOLD: Duration = Duration::from_micros(350);
    #[cfg(target_os = "linux")]
    const SPIN_LEAD: Duration = Duration::from_micros(250);

    #[cfg(not(target_os = "linux"))]
    const SLEEP_THRESHOLD: Duration = Duration::from_micros(1500);
    #[cfg(not(target_os = "linux"))]
    const SPIN_LEAD: Duration = Duration::from_millis(1);

    loop {
        let now = Instant::now();
        if now >= t {
            return;
        }
        let left = t - now;
        if left > SLEEP_THRESHOLD {
            std::thread::sleep(left - SPIN_LEAD);
        } else {
            std::hint::spin_loop();
        }
    }
}

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("timed out")]
    Timeout,
    #[error("protocol error: {0}")]
    Protocol(&'static str),
    #[error(transparent)]
    Connection(#[from] quinn::ConnectionError),
    #[error("stream error: {0}")]
    Stream(String),
    /// The other side refused the session.
    #[error("refused by peer ({reason:?}): {message}")]
    Rejected {
        reason: proto::RejectReason,
        message: String,
    },
    /// This side refused the session.
    #[error("refused ({0:?})")]
    Refused(proto::RejectReason),
    #[error(transparent)]
    Auth(nexa_auth::PairError),
    #[error(transparent)]
    Tls(nexa_auth::TlsError),
}
