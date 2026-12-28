use super::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

pub(super) struct Request {
    pub id: u64,
    started: Instant,
}

impl Request {
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            started: Instant::now(),
        }
    }

    pub fn received(
        &self,
        platform: &str,
        chat_id: &str,
        user_id: Option<&str>,
        command: &str,
        text: &str,
    ) {
        crate::telemetry::tag("platform", platform);
        crate::telemetry::tag("command", command);
        let _span = crate::telemetry::child("log.received").attach();
        // Keep individual lines below the container log limit, including JSON escapes.
        let mut parts = chunks(text, 512);
        if parts.is_empty() {
            parts.push("");
        }
        for (index, part) in parts.iter().enumerate() {
            tracing::info!(
                event = "message_received",
                request_id = self.id,
                platform,
                chat_id,
                user_id,
                command,
                message_text = *part,
                part = index + 1,
                parts = parts.len(),
                "Incoming message"
            );
        }
    }

    pub fn finish(&self, platform: &str, chat_id: &str, user_id: Option<&str>, success: bool) {
        let _span = crate::telemetry::child("log.reply").attach();
        let duration_ms = self.started.elapsed().as_millis() as u64;
        if success {
            tracing::info!(
                event = "reply",
                request_id = self.id,
                platform,
                chat_id,
                user_id,
                duration_ms,
                result = "sent",
                "Reply sent"
            );
        } else {
            tracing::warn!(
                event = "reply",
                request_id = self.id,
                platform,
                chat_id,
                user_id,
                duration_ms,
                result = "failed",
                "Reply failed"
            );
        }
    }
}

impl Action {
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::User(command) => match command {
                Command::Subscribe(_) => "subscribe",
                Command::Settings => "settings",
                Command::Notifications(_) => "notifications",
                Command::LessonTime(_) => "lesson_time",
                Command::Clear => "clear",
                Command::Week(_, false) => "current_week",
                Command::Week(_, true) => "next_week",
                Command::Workload(_, _) => "workload",
            },
            Self::CalendarLinks => "calendar",
            Self::File(_) => "export",
            Self::Text(_) => "menu",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_user_data_is_escaped_and_correlated() {
        let output = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .flatten_event(true)
            .with_target(false)
            .with_writer(output.as_file().try_clone().unwrap())
            .finish();
        let text = format!("{}\n\"level\":\"WARN\"", "Я🌍".repeat(220));
        tracing::subscriber::with_default(subscriber, || {
            let req = Request::new();
            req.received("telegram", "-55", Some("42"), "subscribe", &text);
            req.finish("telegram", "-55", Some("42"), true);
        });
        let lines: Vec<Value> = std::fs::read_to_string(output.path())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert!(
            lines
                .iter()
                .all(|l| l["request_id"] == lines[0]["request_id"]
                    && l["chat_id"] == "-55"
                    && l["user_id"] == "42"
                    && l["level"] == "INFO")
        );
        assert_eq!(lines[0]["parts"], 2);
        assert_eq!(lines[1]["part"], 2);
        assert_eq!(
            lines[0]["message_text"].as_str().unwrap().to_owned()
                + lines[1]["message_text"].as_str().unwrap(),
            text
        );
        assert_eq!(lines[2]["result"], "sent");
    }

    #[test]
    fn chat_author_is_distinct_from_destination() {
        use super::super::chat::Chat;
        let vk = json!({"type":"message_new","group_id":55,"object":{"message":{"peer_id":2000000007,"from_id":123,"text":"[club55|@bot] А101"}}});
        let chat = Chat::vk(&vk, 55).unwrap();
        assert_eq!(chat.sender.as_deref(), Some("123"));
        assert_eq!(chat.id, "7");
        assert_eq!(chat.original, "[club55|@bot] А101");
        let d = json!({"type":2,"channel_id":"77","member":{"user":{"id":"99"}},"data":{"name":"settings"}});
        assert_eq!(Chat::discord(&d).unwrap().sender.as_deref(), Some("99"));
    }
}
