//! Bounded resend of a failed model call, and cancellable waits, for [`super::Agent`].

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::mpsc::UnboundedSender;

use super::{AgentEvent, NoteKind};

/// Total tries for one model call inside `run_turn` before a transient failure is reported
/// to the user (1 initial attempt + 2 retries). Bounded so a genuinely dead server surfaces
/// its error instead of looking hung.
pub(super) const STREAM_MAX_ATTEMPTS: usize = 3;

/// True when a `chat_stream` failure happened at the transport layer — connect refused or
/// timed out, TLS handshake, send failure — meaning no HTTP answer to this request exists
/// and an identical retry may succeed. Detection: only transport failures carry a
/// `reqwest::Error` in their chain; an HTTP status rejection is a plain message built from
/// the server's deliberate answer, so it never matches and is never retried.
pub(super) fn is_transient_transport_error(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<reqwest::Error>())
}

/// Backoff before retry `attempt` (1-based): 1 s, then 2 s — long enough for a restarting
/// server or a re-established link, short enough that the UI never feels hung. No jitter:
/// there is exactly one client per server here, so nothing to desynchronize.
pub(super) fn retry_backoff(attempt: usize) -> Duration {
    Duration::from_secs(1u64 << attempt.saturating_sub(1))
}

/// Announce an imminent retry as an Info note and sleep out the backoff, re-checking
/// `cancel` every 100 ms so Esc interrupts the wait. Returns `false` when cancelled —
/// callers must then end the turn on the cancelled path instead of retrying again.
pub(super) async fn wait_to_retry(
    tx: &UnboundedSender<AgentEvent>,
    what: &str,
    detail: &str,
    attempt: usize,
    delay: Duration,
    cancel: &AtomicBool,
) -> bool {
    let _ = tx.send(AgentEvent::Note(
        NoteKind::Info,
        format!(
            "{what} ({detail}) — retry {attempt}/{} in {}s",
            STREAM_MAX_ATTEMPTS - 1,
            delay.as_secs()
        ),
    ));
    sleep_cancellable(delay, cancel).await
}

/// Sleep `delay` while polling `cancel` every 100 ms (Esc must interrupt a backoff wait);
/// `false` if the flag was seen set.
pub(super) async fn sleep_cancellable(delay: Duration, cancel: &AtomicBool) -> bool {
    let mut left = delay;
    while !left.is_zero() {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let nap = left.min(Duration::from_millis(100));
        tokio::time::sleep(nap).await;
        left = left.saturating_sub(nap);
    }
    !cancel.load(Ordering::Relaxed)
}

/// `fut`'s output, or `None` once `cancel` is set; the flag is checked every
/// [`crate::openai::CANCEL_POLL`].
pub(crate) async fn until_cancelled<T>(
    fut: impl std::future::Future<Output = T>,
    cancel: &AtomicBool,
) -> Option<T> {
    tokio::pin!(fut);
    loop {
        tokio::select! {
            v = &mut fut => return Some(v),
            () = tokio::time::sleep(crate::openai::CANCEL_POLL) => {
                if cancel.load(Ordering::Relaxed) {
                    return None;
                }
            }
        }
    }
}
