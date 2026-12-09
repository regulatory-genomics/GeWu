use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, mpsc};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackgroundNotification {
    pub source: String,
    pub id: String,
    pub status: String,
    pub output: String,
}

impl BackgroundNotification {
    pub fn text(&self) -> String {
        format!(
            "Background {} {}: {}\n{}",
            self.source, self.id, self.status, self.output
        )
    }
}

#[derive(Clone, Debug)]
pub enum InboxMessage {
    User(String),
    Background(BackgroundNotification),
    Tracked {
        id: String,
        text: String,
        user: bool,
    },
}

#[derive(Clone)]
pub struct Steering {
    inner: Arc<Inner>,
}

#[must_use]
pub struct BackgroundJob(Steering);

impl Drop for BackgroundJob {
    fn drop(&mut self) {
        self.0.inner.queue.lock().unwrap().active_jobs -= 1;
        self.0.wake();
    }
}

#[derive(Default)]
struct Queue {
    users: VecDeque<String>,
    background: VecDeque<BackgroundNotification>,
    paused: bool,
    closed: bool,
    active_jobs: usize,
    passive: VecDeque<BackgroundNotification>,
    tracked: VecDeque<(InboxMessage, bool)>,
    consumed: Vec<String>,
}

impl Queue {
    fn pending(&self) -> bool {
        !self.users.is_empty()
            || !self.background.is_empty()
            || self.tracked.iter().any(|(_, wake)| *wake)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdleAction {
    Resume,
    Wait,
    Finish,
}

struct Inner {
    queue: Mutex<Queue>,
    wake: Notify,
}

impl std::fmt::Debug for Steering {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Steering")
            .field("pending", &self.is_pending())
            .finish()
    }
}

impl Default for Steering {
    fn default() -> Self {
        Self::new()
    }
}

impl Steering {
    pub fn same_inbox(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                queue: Mutex::new(Queue::default()),
                wake: Notify::new(),
            }),
        }
    }

    pub fn send(&self, message: impl Into<String>) -> Result<(), mpsc::error::SendError<String>> {
        let message = message.into();
        let mut queue = self.inner.queue.lock().unwrap();
        if queue.closed {
            return Err(mpsc::error::SendError(message));
        }
        queue.users.push_back(message);
        queue.paused = false;
        self.wake();
        Ok(())
    }

    pub fn send_tracked(
        &self,
        id: impl Into<String>,
        text: impl Into<String>,
    ) -> anyhow::Result<()> {
        self.deliver(id.into(), text.into(), true, true)
    }

    pub fn notify_tracked(
        &self,
        id: impl Into<String>,
        text: impl Into<String>,
        wake: bool,
    ) -> anyhow::Result<()> {
        self.deliver(id.into(), text.into(), false, wake)
    }

    fn deliver(&self, id: String, text: String, user: bool, wake: bool) -> anyhow::Result<()> {
        let mut queue = self.inner.queue.lock().unwrap();
        anyhow::ensure!(!queue.closed, "inbox closed");
        anyhow::ensure!(
            queue.tracked.len() + queue.consumed.len() < 32,
            "inbox capacity reached"
        );
        queue
            .tracked
            .push_back((InboxMessage::Tracked { id, text, user }, wake));
        if user {
            queue.paused = false;
        }
        if wake {
            self.wake();
        }
        Ok(())
    }

    pub(crate) fn acknowledge_delivery(&self, id: String) {
        let mut queue = self.inner.queue.lock().unwrap();
        queue.tracked.retain(|(message, _)| !matches!(message, InboxMessage::Tracked { id: pending, .. } if pending == &id));
        queue.consumed.push(id);
    }

    pub fn delivery_consumed(&self, id: &str) -> bool {
        self.inner
            .queue
            .lock()
            .unwrap()
            .consumed
            .iter()
            .any(|entry| entry == id)
    }

    pub fn forget_delivery(&self, id: &str) {
        self.inner
            .queue
            .lock()
            .unwrap()
            .consumed
            .retain(|entry| entry != id);
    }

    pub fn take_consumed_deliveries(&self) -> Vec<String> {
        std::mem::take(&mut self.inner.queue.lock().unwrap().consumed)
    }

    pub fn discard_tracked(&self) {
        let mut queue = self.inner.queue.lock().unwrap();
        queue.tracked.clear();
        queue.consumed.clear();
    }

    pub fn begin_background_job(&self) -> Option<BackgroundJob> {
        let mut queue = self.inner.queue.lock().unwrap();
        if queue.closed {
            return None;
        }
        queue.active_jobs += 1;
        Some(BackgroundJob(self.clone()))
    }

    pub fn idle_action(&self) -> IdleAction {
        let mut queue = self.inner.queue.lock().unwrap();
        if queue.pending() {
            IdleAction::Resume
        } else if queue.active_jobs != 0 {
            IdleAction::Wait
        } else {
            queue.closed = true;
            IdleAction::Finish
        }
    }

    pub fn close(&self) {
        let mut queue = self.inner.queue.lock().unwrap();
        queue.closed = true;
        queue.users.clear();
        queue.background.clear();
        queue.passive.clear();
        queue.tracked.clear();
        queue.consumed.clear();
        self.wake();
    }

    pub fn notify(&self, mut notification: BackgroundNotification) {
        const MAX_OUTPUT: usize = 16 * 1024;
        if notification.output.len() > MAX_OUTPUT {
            let mut end = MAX_OUTPUT;
            while !notification.output.is_char_boundary(end) {
                end -= 1;
            }
            notification.output.truncate(end);
            notification
                .output
                .push_str("\n[truncated; use workflow_status for full details]");
        }
        let mut queue = self.inner.queue.lock().unwrap();
        if queue.closed {
            return;
        }
        if let Some(existing) = queue
            .background
            .iter_mut()
            .find(|entry| entry.source == notification.source && entry.id == notification.id)
        {
            *existing = notification;
            self.wake();
            return;
        }
        if queue.background.len() >= 32 {
            queue.background.pop_front();
        }
        queue.background.push_back(notification);
        self.wake();
    }

    pub fn drain_messages(&self) -> Vec<InboxMessage> {
        let mut queue = self.inner.queue.lock().unwrap();
        let mut messages: Vec<_> = queue.users.drain(..).map(InboxMessage::User).collect();
        // Tracked items stay leased until memory insertion acknowledges them.
        messages.extend(queue.tracked.iter().map(|(message, _)| message.clone()));
        messages.extend(queue.background.drain(..).map(InboxMessage::Background));
        messages.extend(queue.passive.drain(..).map(InboxMessage::Background));
        messages
    }

    /// Collected at the next normal model boundary, never an idle wakeup.
    pub fn notify_passive(&self, notification: BackgroundNotification) {
        let mut queue = self.inner.queue.lock().unwrap();
        if !queue.closed {
            if queue.passive.len() == 32 {
                queue.passive.pop_front();
            }
            queue.passive.push_back(notification);
        }
    }

    pub fn drain(&self) -> Vec<String> {
        self.drain_messages()
            .into_iter()
            .map(|message| match message {
                InboxMessage::User(text) => text,
                InboxMessage::Background(notification) => notification.text(),
                InboxMessage::Tracked { text, .. } => text,
            })
            .collect()
    }

    pub fn is_pending(&self) -> bool {
        let queue = self.inner.queue.lock().unwrap();
        queue.pending()
    }

    pub fn should_resume(&self) -> bool {
        let queue = self.inner.queue.lock().unwrap();
        !queue.paused && queue.pending()
    }

    pub fn pause(&self) {
        let mut queue = self.inner.queue.lock().unwrap();
        queue.users.clear();
        queue.paused = true;
    }

    pub fn unpause(&self) {
        self.inner.queue.lock().unwrap().paused = false;
    }

    pub fn wake(&self) {
        self.inner.wake.notify_one();
    }

    pub async fn notified(&self) {
        self.inner.wake.notified().await;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn passive_bash_cancellation_does_not_request_another_turn() {
        let inbox = Steering::new();
        inbox.notify_passive(BackgroundNotification {
            source: "bash".into(),
            id: "job".into(),
            status: "canceled".into(),
            output: "use bash_output".into(),
        });
        assert!(!inbox.is_pending());
        assert!(!inbox.should_resume());
        assert_eq!(inbox.drain_messages().len(), 1);
    }

    use super::*;

    #[test]
    fn send_drain_and_is_pending() {
        let steering = Steering::new();
        assert!(!steering.is_pending());
        steering.send("first").unwrap();
        steering.send("second").unwrap();
        assert!(steering.is_pending());
        assert_eq!(steering.drain(), vec!["first", "second"]);
        assert!(!steering.is_pending());
        assert!(steering.drain().is_empty());
    }

    #[test]
    fn clones_share_one_buffer() {
        let steering = Steering::new();
        steering.clone().send("via clone").unwrap();
        assert_eq!(steering.drain(), vec!["via clone"]);
    }

    #[test]
    fn idle_waits_for_background_and_drains_late_input_before_closing() {
        let inbox = Steering::new();
        let job = inbox.begin_background_job().unwrap();
        assert_eq!(inbox.idle_action(), IdleAction::Wait);
        inbox.send("late input").unwrap();
        drop(job);
        assert_eq!(inbox.idle_action(), IdleAction::Resume);
        assert_eq!(inbox.drain(), vec!["late input"]);
        assert_eq!(inbox.idle_action(), IdleAction::Finish);
        assert!(inbox.send("closed").is_err());
        assert!(inbox.begin_background_job().is_none());
    }

    #[test]
    fn background_is_separate_bounded_and_session_local() {
        let inbox = Steering::new();
        let other = Steering::new();
        inbox.notify(BackgroundNotification {
            source: "workflow".into(),
            id: "run".into(),
            status: "completed".into(),
            output: "界".repeat(10000),
        });
        inbox.send("user").unwrap();
        let messages = inbox.drain_messages();
        assert!(matches!(&messages[0], InboxMessage::User(text) if text == "user"));
        assert!(
            matches!(&messages[1], InboxMessage::Background(n) if n.output.len() < 17000 && n.output.contains("truncated"))
        );
        assert!(!other.is_pending());
    }

    #[tokio::test]
    async fn wakes_coalesce_and_pause_retains_background() {
        let inbox = Steering::new();
        inbox.send("one").unwrap();
        inbox.send("two").unwrap();
        inbox.notified().await;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), inbox.notified())
                .await
                .is_err()
        );
        inbox.pause();
        inbox.notify(BackgroundNotification {
            source: "workflow".into(),
            id: "paused".into(),
            status: "completed".into(),
            output: "done".into(),
        });
        assert!(!inbox.should_resume());
        assert!(inbox.is_pending());
        assert_eq!(inbox.drain_messages().len(), 1);
        inbox.send("three").unwrap();
        assert!(inbox.should_resume());
        assert_eq!(inbox.drain(), vec!["three"]);
    }
}
