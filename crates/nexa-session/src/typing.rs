//! How long typing takes to show at this host (agent.log's stream line): from a key
//! going in to the next picture captured. That is the host's share of typing delay (the
//! program drawing the key, the system composing, capture), the part a viewer's figures
//! cannot see. One measurement at a time for the process: the first key-down not yet
//! shown, matched by the next new picture.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

static PENDING: Mutex<Option<Instant>> = Mutex::new(None);
static PENDING_CLICK: Mutex<Option<Instant>> = Mutex::new(None);

/// A key that comes later than this after the last picture is not what it shows.
const TOO_LONG: Duration = Duration::from_secs(2);
/// Clicks frequently land on dead areas that trigger no repaint; drop stale clicks quickly
/// so they never attribute a later unrelated repaint to an old click.
const CLICK_TOO_LONG: Duration = Duration::from_millis(300);

/// A key went in (a key-down that should draw something: not a modifier).
pub fn key_down(at: Instant) {
    let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    if pending.is_none_or(|p| at.duration_since(p) > TOO_LONG) {
        *pending = Some(at);
    }
}

/// A mouse button press went in. Newer clicks replace any earlier pending click so a
/// click that painted nothing cannot inflate the latency of the next click.
pub fn button_down(at: Instant) {
    let mut pending = PENDING_CLICK.lock().unwrap_or_else(|e| e.into_inner());
    *pending = Some(at);
}

/// A new picture was captured at `at`: how long after the key waiting to be shown.
pub fn picture(at: Instant) -> Option<Duration> {
    let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    let key = (*pending)?;
    if at < key {
        return None; // captured before the key went in
    }
    *pending = None;
    Some(at - key).filter(|d| *d <= TOO_LONG)
}

/// A new picture was captured at `at`: how long after the latest mouse button press
/// (bounded by [`CLICK_TOO_LONG`]).
pub fn click_picture(at: Instant) -> Option<Duration> {
    let mut pending = PENDING_CLICK.lock().unwrap_or_else(|e| e.into_inner());
    let click = (*pending)?;
    if at < click {
        return None;
    }
    *pending = None;
    Some(at - click).filter(|d| *d <= CLICK_TOO_LONG)
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn a_key_is_matched_by_the_next_picture_after_it() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t0 = Instant::now();
        // Reset global state from any sibling test.
        *PENDING.lock().unwrap() = None;
        *PENDING_CLICK.lock().unwrap() = None;
        assert_eq!(picture(t0), None);
        key_down(t0);
        key_down(t0 + Duration::from_millis(30)); // the first one still waits
        assert_eq!(picture(t0 - Duration::from_millis(1)), None);
        assert_eq!(
            picture(t0 + Duration::from_millis(40)),
            Some(Duration::from_millis(40))
        );
        assert_eq!(picture(t0 + Duration::from_millis(60)), None);
    }

    #[test]
    fn no_repaint_click_does_not_pollute_later_typing_or_clicks() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t0 = Instant::now();
        *PENDING.lock().unwrap() = None;
        *PENDING_CLICK.lock().unwrap() = None;

        // A click with no repaint at t0, then a key at 900 ms that paints at 930 ms:
        // typing must report 30 ms and the stale click must be dropped (> 300 ms).
        button_down(t0);
        key_down(t0 + Duration::from_millis(900));
        assert_eq!(
            picture(t0 + Duration::from_millis(930)),
            Some(Duration::from_millis(30))
        );
        assert_eq!(click_picture(t0 + Duration::from_millis(930)), None);

        // A newer click replaces an earlier pending click.
        button_down(t0 + Duration::from_secs(2));
        button_down(t0 + Duration::from_millis(2100));
        assert_eq!(
            click_picture(t0 + Duration::from_millis(2125)),
            Some(Duration::from_millis(25))
        );
    }
}
