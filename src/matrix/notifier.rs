use crate::models::Conflict;
use crate::notify::{ConflictNotifier, HttpSender, ReqwestSender};
use anyhow::Result;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::{debug, warn};

/// Characters encoded when a Matrix room id is placed in a URL path segment.
///
/// Matrix room ids contain `!` and `:`, which are reserved in a URL path; a
/// raw room id would be split into separate segments and rejected by the
/// homeserver. Keep the RFC-3986 unreserved characters readable while
/// percent-encoding every reserved character.
const ROOM_ID_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'~')
    .remove(b'.');

/// Monotonic per-process transaction id suffix. Matrix deduplicates sends by
/// transaction id, so every notification needs a distinct one.
static TRANSACTION_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Labelled message used by the `notify-test` command. It is deliberately
/// distinct from conflict/error notifications so a test send is unmistakable
/// in the room.
pub const NOTIFY_TEST_MESSAGE: &str = "🔔 couchdb-file-sync notify-test: this is a labelled test message; Matrix notifications are configured and reachable.";

fn transaction_id() -> String {
    let sequence = TRANSACTION_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(
        "couchdb-file-sync-{}-{sequence}",
        chrono::Utc::now().timestamp_millis()
    )
}

/// Matrix bot notifier
pub struct MatrixNotifier {
    homeserver_url: String,
    access_token: String,
    room_id: String,
    message_type: String,
    sender: Arc<dyn HttpSender>,
}

impl std::fmt::Debug for MatrixNotifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MatrixNotifier")
            .field("homeserver_url", &self.homeserver_url)
            .field("access_token", &"<redacted>")
            .field("room_id", &self.room_id)
            .field("message_type", &self.message_type)
            .field("sender", &"<dyn HttpSender>")
            .finish()
    }
}

impl MatrixNotifier {
    /// Create a new Matrix notifier backed by a timed real HTTP transport.
    #[must_use]
    pub fn new(
        homeserver_url: String,
        access_token: String,
        room_id: String,
        message_type: String,
    ) -> Self {
        Self::with_sender(
            homeserver_url,
            access_token,
            room_id,
            message_type,
            Arc::new(ReqwestSender::new()),
        )
    }

    /// Create a notifier backed by an explicit HTTP transport (tests inject a
    /// fake sender).
    #[must_use]
    pub fn with_sender(
        homeserver_url: String,
        access_token: String,
        room_id: String,
        message_type: String,
        sender: Arc<dyn HttpSender>,
    ) -> Self {
        Self {
            homeserver_url,
            access_token,
            room_id,
            message_type,
            sender,
        }
    }

    /// Send notification for multiple new conflicts (single message per sync run)
    ///
    /// # Errors
    ///
    /// Returns an error if the Matrix API request fails.
    pub async fn notify_new_conflicts(
        &self,
        conflicts: &[&Conflict],
        sync_dir: &str,
    ) -> Result<()> {
        if conflicts.is_empty() {
            return Ok(());
        }

        let file_list: String = conflicts
            .iter()
            .map(|c| format!("  • <code>{}</code>", escape_html(&c.path)))
            .collect::<Vec<_>>()
            .join("\n");

        let message = format!(
            "⚠️ <b>CouchDB File Sync: {} New Conflict{}</b>\n\n\
             📂 Location: <code>{}</code>\n\n\
             📁 <b>Files in conflict:</b>\n\
             {}\n\n\
             Run <code>couchdb-file-sync resolve</code> to resolve interactively.",
            conflicts.len(),
            if conflicts.len() == 1 { "" } else { "s" },
            escape_html(sync_dir),
            file_list
        );

        self.send_message(&message).await?;
        debug!("Sent Matrix notification for {} conflicts", conflicts.len());
        Ok(())
    }

    /// Send sync error notification
    ///
    /// # Errors
    ///
    /// Returns an error if the Matrix API request fails.
    pub async fn notify_error(&self, error: &str) -> Result<()> {
        let message = format!(
            "❌ <b>CouchDB File Sync Error</b>\n\n{}\n\nTimestamp: {}",
            escape_html(error),
            chrono::Utc::now().format("%Y-%m-%d %H:%M:%S UTC")
        );

        self.send_message(&message).await?;
        Ok(())
    }

    /// Send a labelled test message through the same Matrix send path used for
    /// real conflict and error notifications.
    ///
    /// # Errors
    ///
    /// Returns an error if the Matrix API request fails.
    pub async fn send_test_message(&self) -> Result<()> {
        self.send_message(NOTIFY_TEST_MESSAGE).await
    }

    /// Send a message to a Matrix room
    async fn send_message(&self, text: &str) -> Result<()> {
        let encoded_room_id = utf8_percent_encode(&self.room_id, ROOM_ID_ENCODE_SET);
        let transaction_id = transaction_id();
        // Matrix send is a PUT keyed by transaction id; the server dedupes
        // retries with the same id. POST without a transaction id is not a
        // recognized send path.
        let url = format!(
            "{}/_matrix/client/v3/rooms/{}/send/m.room.message/{}",
            self.homeserver_url.trim_end_matches('/'),
            encoded_room_id,
            transaction_id
        );

        let body = serde_json::json!({
            "msgtype": self.message_type,
            "body": strip_html(text),
            "format": "org.matrix.custom.html",
            "formatted_body": text,
        });

        let headers = [("Authorization", format!("Bearer {}", self.access_token))];
        let header_refs: Vec<(&str, &str)> =
            headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let response = self.sender.put_json(&url, &header_refs, &body).await?;

        if !(200..300).contains(&response.status) {
            anyhow::bail!("Matrix API error: {}", response.body);
        }

        Ok(())
    }

    /// Test the connection by checking if the room is accessible
    ///
    /// # Errors
    ///
    /// Returns an error if the Matrix API request fails.
    pub async fn test(&self) -> Result<bool> {
        let encoded_room_id = utf8_percent_encode(&self.room_id, ROOM_ID_ENCODE_SET);
        let url = format!(
            "{}/_matrix/client/v3/rooms/{}/state/m.room.name",
            self.homeserver_url.trim_end_matches('/'),
            encoded_room_id
        );

        let headers = [("Authorization", format!("Bearer {}", self.access_token))];
        let header_refs: Vec<(&str, &str)> =
            headers.iter().map(|(k, v)| (*k, v.as_str())).collect();
        match self.sender.get(&url, &header_refs).await {
            Ok(response) => Ok((200..300).contains(&response.status)),
            Err(e) => {
                warn!("Matrix connection test failed: {}", e);
                Ok(false)
            }
        }
    }
}

impl ConflictNotifier for MatrixNotifier {
    fn notify_new_conflicts<'a>(
        &'a self,
        conflicts: &'a [&'a Conflict],
        sync_dir: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move { Self::notify_new_conflicts(self, conflicts, sync_dir).await })
    }
}

/// Strip HTML tags for plain text body
fn strip_html(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut in_tag = false;
    for ch in text.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ => {
                if !in_tag {
                    result.push(ch);
                }
            }
        }
    }
    // Decode common entities
    result
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
}

/// Escape HTML characters for Matrix formatted body
fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notify::HttpResponse;
    use crate::notify::tests::{FakeSender, make_conflict};
    use crate::test_support::Must;

    fn ok_response() -> HttpResponse {
        HttpResponse {
            status: 200,
            body: String::new(),
        }
    }

    fn notifier_with(sender: Arc<dyn HttpSender>) -> MatrixNotifier {
        MatrixNotifier::with_sender(
            "https://matrix.example.com/".into(),
            "test-token".into(),
            "!room:example.com".into(),
            "m.notice".into(),
            sender,
        )
    }

    #[tokio::test]
    async fn notify_new_conflicts_percent_encodes_room_id_in_path() {
        let sender = Arc::new(FakeSender::new(vec![Ok(ok_response())]));
        let notifier = notifier_with(sender.clone());
        let conflict = make_conflict("/a.txt", "2-abc");

        notifier
            .notify_new_conflicts(&[&conflict], "/tmp/root")
            .await
            .must_with("fake sender accepts the notification");

        let urls = sender.urls();
        assert_eq!(urls.len(), 1);
        assert!(
            urls[0].contains("/_matrix/client/v3/rooms/%21room%3Aexample.com/send/m.room.message/"),
            "room id must be percent-encoded and the send must carry a transaction id: {}",
            urls[0]
        );
        assert_eq!(
            sender.methods(),
            vec!["PUT".to_string()],
            "Matrix sends must use PUT, not POST"
        );
    }

    #[tokio::test]
    async fn test_probe_percent_encodes_room_id_in_path() {
        let sender = Arc::new(FakeSender::new(vec![Ok(ok_response())]));
        let notifier = notifier_with(sender.clone());

        assert!(
            notifier
                .test()
                .await
                .must_with("fake sender accepts the probe")
        );

        let urls = sender.urls();
        assert_eq!(urls.len(), 1);
        assert!(
            urls[0].ends_with("/_matrix/client/v3/rooms/%21room%3Aexample.com/state/m.room.name"),
            "room id must be percent-encoded in the state probe URL: {}",
            urls[0]
        );
    }

    #[test]
    fn test_escape_html() {
        assert_eq!(escape_html("<test>"), "&lt;test&gt;");
        assert_eq!(escape_html("a & b"), "a &amp; b");
        assert_eq!(escape_html("\"quoted\""), "&quot;quoted&quot;");
    }

    #[test]
    fn test_strip_html() {
        assert_eq!(strip_html("<b>bold</b>"), "bold");
        assert_eq!(strip_html("a &amp; b"), "a & b");
        assert_eq!(strip_html("Hello<br>World"), "HelloWorld");
    }
}
