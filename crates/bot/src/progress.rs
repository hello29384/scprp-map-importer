//! Showing how an upload is getting on, in its Discord message.
//!
//! The upload pipeline reports what it's doing to a [`Progress`] (a stage,
//! and for uploads to Roblox a count of how many are done); [`show`] keeps
//! the command's message saying so, at most once every few seconds (Discord
//! limits how often a message can be edited). A command's own message can
//! only be edited for 15 minutes; after that the progress moves to a message
//! of its own in the channel.

use serenity::all::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Shortest time between two edits of the message.
const MIN_GAP: Duration = Duration::from_secs(3);
/// Longest time between edits, so the elapsed time keeps moving.
const REFRESH: Duration = Duration::from_secs(10);
/// How long after the command its message stops being editable, give or
/// take (Discord allows 15 minutes).
const EDIT_WINDOW: Duration = Duration::from_secs(14 * 60);

/// Where an upload reports what it's doing. Cheap to clone; the default one
/// isn't connected to anything and ignores it all.
#[derive(Clone, Default)]
pub struct Progress(Option<Arc<watch::Sender<String>>>);

impl Progress {
    /// One whose reports [`show`] can put in a message.
    pub fn channel() -> (Progress, watch::Receiver<String>) {
        let (sender, receiver) = watch::channel(String::new());
        (Progress(Some(Arc::new(sender))), receiver)
    }

    /// What's being done now.
    pub fn stage(&self, text: impl Into<String>) {
        if let Some(sender) = &self.0 {
            sender.send_replace(text.into());
        }
    }

    /// A stage of `total` things (e.g. uploads), shown as `label: done/total`
    /// as each is [`Counter::tick`]ed.
    pub fn counter(&self, label: impl Into<String>, total: usize) -> Counter {
        let counter = Counter(Arc::new((self.clone(), label.into(), total, AtomicUsize::new(0))));
        counter.show();
        counter
    }
}

/// See [`Progress::counter`].
#[derive(Clone)]
pub struct Counter(Arc<(Progress, String, usize, AtomicUsize)>);

impl Counter {
    /// One more done.
    pub fn tick(&self) {
        self.0 .3.fetch_add(1, Ordering::Relaxed);
        self.show();
    }

    fn show(&self) {
        let (progress, label, total, done) = &*self.0;
        progress.stage(format!("{label}: {}/{total}", done.load(Ordering::Relaxed).min(*total)));
    }
}

/// Keep the command's message showing the latest report from `reports`, until
/// every [`Progress`] for it is gone. Returns the message the progress moved
/// to, if the command's own couldn't be edited any more (it's the caller's
/// to replace with the result or remove).
pub async fn show(http: Arc<Http>, cmd: CommandInteraction, mut reports: watch::Receiver<String>) -> Option<Message> {
    let started = Instant::now();
    let mut own: Option<Message> = None;
    let mut interaction_open = true;
    loop {
        let open = tokio::select! {
            changed = reports.changed() => changed.is_ok(),
            _ = tokio::time::sleep(REFRESH) => true,
        };
        if !open {
            break;
        }
        let stage = reports.borrow_and_update().clone();
        if stage.is_empty() {
            continue;
        }
        let text = format!("⏳ {stage} ({})", elapsed(started.elapsed()));
        if interaction_open {
            let edit = EditInteractionResponse::new().content(text.clone());
            // A failed edit is only taken as the window having closed near
            // its end; before that it's a hiccup, and the next edit may work.
            if cmd.edit_response(&http, edit).await.is_err() && started.elapsed() > EDIT_WINDOW {
                interaction_open = false;
            }
        }
        if !interaction_open {
            match &mut own {
                Some(message) => {
                    let _ = message.edit(&http, EditMessage::new().content(text)).await;
                }
                None => {
                    let content = format!("<@{}> {text}", cmd.user.id);
                    own = cmd.channel_id.send_message(&http, CreateMessage::new().content(content)).await.ok();
                }
            }
        }
        tokio::time::sleep(MIN_GAP).await;
    }
    own
}

/// `1m 05s`, or `42s` under a minute.
fn elapsed(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}s")
    } else {
        format!("{}m {:02}s", s / 60, s % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_report_how_many_are_done() {
        let (progress, reports) = Progress::channel();
        progress.stage("Reading the map");
        assert_eq!(*reports.borrow(), "Reading the map");
        let uploads = progress.counter("Uploading union meshes", 3);
        assert_eq!(*reports.borrow(), "Uploading union meshes: 0/3");
        uploads.clone().tick();
        uploads.tick();
        assert_eq!(*reports.borrow(), "Uploading union meshes: 2/3");
        // Reporting nowhere is fine too.
        Progress::default().counter("x", 1).tick();
        assert_eq!(elapsed(Duration::from_secs(65)), "1m 05s");
    }
}
