use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The local publisher holds the registry and credentials outside the bot.
pub(super) async fn links(root: &std::path::Path, platform: &str, id: &str) -> Result<Vec<String>> {
    let mut socket = crate::telemetry::request(
        "calendar.socket_connect",
        tokio::net::UnixStream::connect(root.join("calendar.sock")),
    )
    .await?;
    let headers = crate::telemetry::headers();
    let request = if headers.is_empty() {
        serde_json::to_vec(&(platform, id))?
    } else {
        serde_json::to_vec(&(platform, id, headers))?
    };
    crate::telemetry::request("calendar.socket_send", async {
        socket.write_all(&request).await?;
        socket.shutdown().await
    })
    .await?;
    let mut response = Vec::new();
    crate::telemetry::request(
        "calendar.socket_receive",
        socket.take(1024 * 1024).read_to_end(&mut response),
    )
    .await?;
    let _guard = crate::telemetry::child("calendar.format_links").attach();
    let lines: Vec<String> = serde_json::from_slice(&response)?;
    ensure!(!lines.is_empty());
    let mut messages = vec![String::new()];
    for line in lines {
        let max = limit(platform);
        ensure!(line.encode_utf16().count() <= max);
        let last = messages.last_mut().unwrap();
        if last.encode_utf16().count() + 1 + line.encode_utf16().count() > max {
            messages.push(line);
        } else {
            if !last.is_empty() {
                last.push('\n');
            }
            last.push_str(&line);
        }
    }
    Ok(messages)
}
