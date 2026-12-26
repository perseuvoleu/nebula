//! When a link to another host's daemon is tried again, and what its outage
//! writes to the log: one WARN when it drops, one line with the outage's
//! length when it is back, and every failed try between them at debug.

use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

const RETRY_MIN: Duration = Duration::from_secs(2);
const RETRY_MAX: Duration = Duration::from_secs(5 * 60);
/// A link that held this long earns a quick first retry when it drops; one
/// that keeps dropping sooner is retried ever less often.
const HELD: Duration = Duration::from_secs(30);

pub(crate) struct LinkRetry {
    /// What the log calls the link: "relay" or "board".
    link: &'static str,
    host: String,
    state: Mutex<State>,
    kick: Notify,
}

struct State {
    backoff: Duration,
    up_since: Option<Instant>,
    down_since: Option<Instant>,
}

impl LinkRetry {
    pub(crate) fn new(link: &'static str, host: &str) -> Self {
        Self {
            link,
            host: host.to_string(),
            state: Mutex::new(State {
                backoff: RETRY_MIN,
                up_since: None,
                down_since: None,
            }),
            kick: Notify::new(),
        }
    }

    pub(crate) fn up(&self) {
        let mut state = self.state.lock().unwrap();
        state.up_since = Some(Instant::now());
        match state.down_since.take() {
            Some(since) => {
                let down_for = Duration::from_secs(since.elapsed().as_secs());
                tracing::info!(host = %self.host, ?down_for, "{} link up again", self.link);
            }
            None => tracing::info!(host = %self.host, "{} link up", self.link),
        }
    }

    /// A try ended, whether or not the link had come up.
    pub(crate) fn down(&self, error: &anyhow::Error) {
        let mut state = self.state.lock().unwrap();
        if state.up_since.take().is_some_and(|up| up.elapsed() >= HELD) {
            state.backoff = RETRY_MIN;
        }
        if state.down_since.is_some() {
            tracing::debug!(host = %self.host, %error, "{} link still down", self.link);
        } else {
            state.down_since = Some(Instant::now());
            tracing::warn!(host = %self.host, %error, "{} link down", self.link);
        }
    }

    /// Someone wants the link: end the current pause, and start the backoff over.
    pub(crate) fn now(&self) {
        self.kick.notify_one();
    }

    /// Returns when the next try is due.
    pub(crate) async fn pause(&self) {
        let backoff = self.state.lock().unwrap().backoff;
        let next = tokio::select! {
            _ = self.kick.notified() => RETRY_MIN,
            _ = tokio::time::sleep(backoff) => (backoff * 2).min(RETRY_MAX),
        };
        self.state.lock().unwrap().backoff = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn paused_for(retry: &LinkRetry) -> u64 {
        let started = Instant::now();
        retry.pause().await;
        started.elapsed().as_secs()
    }

    #[tokio::test(start_paused = true)]
    async fn a_host_that_stays_away_is_tried_ever_less_often_up_to_five_minutes() {
        let retry = LinkRetry::new("relay", "h");
        let mut pauses = Vec::new();
        for _ in 0..10 {
            retry.down(&anyhow::anyhow!("refused"));
            pauses.push(paused_for(&retry).await);
        }
        assert_eq!(pauses, [2, 4, 8, 16, 32, 64, 128, 256, 300, 300]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_ends_the_pause_at_once_and_the_next_ones_are_short_again() {
        let retry = LinkRetry::new("relay", "h");
        for _ in 0..9 {
            retry.pause().await;
        }
        let asked = async {
            tokio::time::sleep(Duration::from_secs(7)).await;
            retry.now();
        };
        let (paused, ()) = tokio::join!(paused_for(&retry), asked);
        assert_eq!(paused, 7);
        assert_eq!(paused_for(&retry).await, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_link_that_held_gets_a_quick_first_retry() {
        let retry = LinkRetry::new("relay", "h");
        for _ in 0..4 {
            retry.pause().await;
        }
        retry.up();
        tokio::time::sleep(Duration::from_secs(5)).await;
        retry.down(&anyhow::anyhow!("dropped"));
        assert_eq!(paused_for(&retry).await, 32);
        retry.up();
        tokio::time::sleep(Duration::from_secs(60)).await;
        retry.down(&anyhow::anyhow!("dropped"));
        assert_eq!(paused_for(&retry).await, 2);
    }
}
