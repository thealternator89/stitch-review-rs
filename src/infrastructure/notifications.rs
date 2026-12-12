use crate::domain::PrMetadata;

#[derive(Debug, Clone)]
pub struct NotificationService {
    enabled: bool,
}

impl Default for NotificationService {
    fn default() -> Self {
        Self::enabled()
    }
}

impl NotificationService {
    pub fn enabled() -> Self {
        Self { enabled: true }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn disabled() -> Self {
        Self { enabled: false }
    }

    pub fn show(&self, title: impl Into<String>, body: impl Into<String>) {
        if !self.enabled {
            return;
        }
        let title = title.into();
        let body = body.into();
        std::thread::spawn(move || {
            if let Err(err) = notify_rust::Notification::new()
                .summary(&title)
                .body(&body)
                .show()
            {
                eprintln!("Desktop notification failed: {err}");
            }
        });
    }

    pub fn notify_review_completed(&self, pr: &PrMetadata, active_comment_count: usize) {
        let title = format!("Review Complete — PR #{}", pr.id);
        let noun = if active_comment_count == 1 {
            "comment"
        } else {
            "comments"
        };
        let body = format!(
            "{} ({}): {} {noun} ready.",
            pr.repository_name, pr.title, active_comment_count
        );
        self.show(title, body);
    }

    pub fn notify_review_failed(&self, pr: &PrMetadata, error_message: &str) {
        let title = format!("Review Failed — PR #{}", pr.id);
        let body = format!("{}: {}", pr.repository_name, error_message);
        self.show(title, body);
    }
}
