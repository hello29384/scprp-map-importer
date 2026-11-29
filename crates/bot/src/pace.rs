//! Keeping requests of one kind within Roblox's rate limits.
//!
//! Roblox doesn't publish Open Cloud's per-endpoint limits for asset
//! uploads; each response says where the key's owner stands instead
//! (`x-ratelimit-remaining`: requests left in the window, `x-ratelimit-reset`:
//! seconds until it starts over), and a 429 says how long to wait
//! (`Retry-After`). A [`Pace`] keeps track: a request waits while the window
//! has no requests left over for it (those already in flight count against
//! what's left), and a 429 holds back every request of the kind at once, not
//! just the one that got it (each retrying alone would run into the limit
//! again).

use std::sync::Mutex;
use tokio::time::{Duration, Instant};

/// How long a 429 holds requests back when it doesn't say.
const PAUSE: Duration = Duration::from_secs(5);
/// ...and at most (as `union_assets::wait_for`).
const LONGEST_PAUSE: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(crate) struct Pace(Mutex<State>);

#[derive(Default)]
struct State {
    /// Requests sent whose response hasn't come.
    in_flight: i64,
    /// What the last response said: requests left, and until when.
    left: Option<(i64, Instant)>,
    /// Held back until then (a 429).
    paused: Option<Instant>,
}

/// A request's turn (see [`Pace::turn`]): [`Turn::saw`] its response.
pub(crate) struct Turn<'a> {
    pace: &'a Pace,
    open: bool,
}

impl Pace {
    /// Wait until a request may go, and count it as in flight.
    pub(crate) async fn turn(&self) -> Turn<'_> {
        loop {
            let until = {
                let mut s = self.0.lock().unwrap();
                let now = Instant::now();
                if s.paused.is_some_and(|p| p <= now) {
                    s.paused = None;
                }
                if s.left.is_some_and(|(_, reset)| reset <= now) {
                    s.left = None;
                }
                let full = s.left.and_then(|(left, reset)| (left - s.in_flight <= 0).then_some(reset));
                match s.paused.or(full) {
                    Some(until) => until,
                    None => {
                        s.in_flight += 1;
                        return Turn { pace: self, open: true };
                    }
                }
            };
            tokio::time::sleep_until(until).await;
        }
    }

    fn settle(&self, response: Option<(u16, Header, Header, Header)>) {
        let mut s = self.0.lock().unwrap();
        s.in_flight -= 1;
        let Some((status, left, reset, retry)) = response else { return };
        let now = Instant::now();
        if let (Some(left), Some(reset)) = (left, reset) {
            // Requests still in flight come off this when taking a turn.
            s.left = Some((left as i64, now + Duration::from_secs_f64(reset.max(0.0))));
        }
        if status == 429 {
            let wait = retry.map_or(PAUSE, |secs| Duration::from_secs_f64(secs.max(1.0))).min(LONGEST_PAUSE);
            s.paused = Some(s.paused.map_or(now + wait, |p| p.max(now + wait)));
        }
    }
}

/// A number from a header (the first of a list like `60, 60;w=60`).
type Header = Option<f64>;

fn header(response: &reqwest::Response, name: &str) -> Header {
    let text = response.headers().get(name)?.to_str().ok()?;
    text.split([',', ';']).next()?.trim().parse().ok()
}

impl Turn<'_> {
    /// Note what the response said about the limits.
    pub(crate) fn saw(mut self, response: &reqwest::Response) {
        self.open = false;
        let get = |name: &str| header(response, name);
        self.pace.settle(Some((
            response.status().as_u16(),
            get("x-ratelimit-remaining"),
            get("x-ratelimit-reset"),
            get("retry-after"),
        )));
    }
}

impl Drop for Turn<'_> {
    /// No response (the request failed to send): no longer in flight.
    fn drop(&mut self) {
        if self.open {
            self.pace.settle(None);
        }
    }
}
