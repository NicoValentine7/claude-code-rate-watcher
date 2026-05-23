use chrono::{DateTime, TimeDelta, Utc};
use notify_rust::Notification;

pub struct NotificationState {
    last_warning_sent: Option<DateTime<Utc>>,
    last_critical_sent: Option<DateTime<Utc>>,
}

impl NotificationState {
    pub fn new() -> Self {
        Self {
            last_warning_sent: None,
            last_critical_sent: None,
        }
    }

    pub fn check_and_notify(&mut self, usage_percent: u32) {
        let now = Utc::now();
        if let Some(kind) = self.notification_due(usage_percent, now) {
            match kind {
                NotificationKind::Critical => {
                    self.send(
                        "🔴 Rate limit critical!",
                        &format!("Usage at {}%. You may hit the limit soon.", usage_percent),
                    );
                    self.last_critical_sent = Some(now);
                }
                NotificationKind::Warning => {
                    self.send(
                        "🟡 Rate limit warning",
                        &format!("Usage at {}% of current 5h limit.", usage_percent),
                    );
                    self.last_warning_sent = Some(now);
                }
            }
        }
    }

    fn notification_due(&self, usage_percent: u32, now: DateTime<Utc>) -> Option<NotificationKind> {
        if usage_percent >= 90 {
            return cooldown_elapsed(self.last_critical_sent, now)
                .then_some(NotificationKind::Critical);
        }
        if usage_percent >= 75 {
            return cooldown_elapsed(self.last_warning_sent, now)
                .then_some(NotificationKind::Warning);
        }
        None
    }

    fn send(&self, title: &str, body: &str) {
        let _ = Notification::new()
            .summary(title)
            .body(body)
            .appname("Rate Watcher")
            .show();
    }
}

fn cooldown_elapsed(last_sent: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    last_sent
        .map(|last| now - last >= TimeDelta::minutes(10))
        .unwrap_or(true)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NotificationKind {
    Warning,
    Critical,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warning_does_not_suppress_critical_escalation() {
        let mut state = NotificationState::new();
        let start = Utc::now();

        assert_eq!(
            state.notification_due(76, start),
            Some(NotificationKind::Warning)
        );
        state.last_warning_sent = Some(start);

        assert_eq!(
            state.notification_due(91, start + TimeDelta::minutes(1)),
            Some(NotificationKind::Critical)
        );
    }

    #[test]
    fn same_severity_respects_cooldown() {
        let mut state = NotificationState::new();
        let start = Utc::now();
        state.last_critical_sent = Some(start);

        assert_eq!(
            state.notification_due(92, start + TimeDelta::minutes(5)),
            None
        );
        assert_eq!(
            state.notification_due(92, start + TimeDelta::minutes(10)),
            Some(NotificationKind::Critical)
        );
    }

    #[test]
    fn below_threshold_does_not_notify() {
        let state = NotificationState::new();
        assert_eq!(state.notification_due(74, Utc::now()), None);
    }
}
