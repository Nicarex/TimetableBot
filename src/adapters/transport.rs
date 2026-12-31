use super::*;
use chat::Chat;
use dispatch::Replies;
use opentelemetry::trace::FutureExt;
use reqwest::{
    RequestBuilder,
    multipart::{Form, Part},
};
use std::path::Path;
use std::sync::Arc;
use twilight_gateway::{Event, EventTypeFlags, Intents, Shard, ShardId, StreamExt};

use tokio::{
    sync::Mutex,
    time::{Instant, sleep_until},
};

#[derive(Default)]
pub(super) struct Pacing {
    telegram: Mutex<std::collections::HashMap<String, Instant>>,
    vk: Mutex<Option<Instant>>,
}

impl Pacing {
    async fn telegram(&self, peer: &str) {
        let start = {
            let mut times = self.telegram.lock().await;
            let now = Instant::now();
            times.retain(|_, until| *until > now);
            let start = times.get(peer).copied().unwrap_or(now);
            let seconds = if peer.starts_with('-') { 3 } else { 1 };
            times.insert(peer.into(), start + Duration::from_secs(seconds));
            start
        };
        sleep_until(start).await;
    }

    async fn vk(&self) {
        let mut next = self.vk.lock().await;
        if let Some(at) = *next {
            sleep_until(at).await
        }
        *next = Some(Instant::now() + Duration::from_millis(400));
    }
}

const DISCORD: &str = "https://discord.com/api/v10";

fn classify(status: u16, v: &Value) -> Outcome {
    let code = v["error"]["error_code"].as_u64().unwrap_or_default();
    if status == 429 || v["error_code"] == 429 || matches!(code, 6 | 9 | 29) {
        let seconds = v["retry_after"]
            .as_f64()
            .or_else(|| v["parameters"]["retry_after"].as_f64())
            .unwrap_or(3.);
        Outcome::Limited(seconds.ceil().max(1.) as u32)
    } else if status >= 500 || status == 408 || matches!(code, 1 | 10) {
        Outcome::Retry
    } else if !(200..300).contains(&status) || code != 0 || v["ok"] == false {
        Outcome::Rejected
    } else {
        Outcome::Delivered
    }
}

async fn response(operation: &'static str, request: RequestBuilder) -> Result<Value, Outcome> {
    crate::telemetry::request("http.request", async {
        crate::telemetry::tag("operation", operation);
        let result = response_inner(operation, request).await;
        if let Err(outcome) = &result {
            crate::telemetry::tag(
                "outcome",
                match outcome {
                    Outcome::Retry => "retry",
                    Outcome::Limited(_) => "limited",
                    Outcome::Rejected => "rejected",
                    Outcome::Delivered => "delivered",
                },
            );
        }
        result
    })
    .await
}

fn error_type(err: &reqwest::Error) -> &'static str {
    if err.is_builder() {
        "builder"
    } else if err.is_timeout() {
        "timeout"
    } else if err.is_connect() {
        "connect"
    } else if err.is_decode() {
        "decode"
    } else {
        "transport"
    }
}

async fn response_inner(
    operation: &'static str,
    request: RequestBuilder,
) -> Result<Value, Outcome> {
    // Empty polls should not produce spans. Collect diagnostics only on failure.
    let started = std::time::SystemTime::now();
    let mut status = None;
    let mut error = None;
    let mut code = None;
    let result = async {
        let r = request
            .send()
            .with_context(crate::telemetry::child("http.send_and_wait"))
            .await
            .map_err(|err| {
                error = Some(error_type(&err));
                Outcome::Retry
            })?;
        let http = r.status().as_u16();
        status = Some(http);
        let value = if http == 204 {
            Value::Null
        } else {
            match r
                .json::<Value>()
                .with_context(crate::telemetry::child("http.read_json"))
                .await
            {
                Ok(v) => v,
                Err(err) if http < 300 => {
                    error = Some(error_type(&err));
                    return Err(Outcome::Retry);
                }
                Err(_) => Value::Null,
            }
        };
        code = value["error"]["error_code"].as_i64();
        if operation == "vk.upload" && http == 404 {
            return Err(Outcome::Retry);
        }
        match classify(http, &value) {
            Outcome::Delivered => Ok(value),
            other => Err(other),
        }
    }
    .await;
    let _poll = (operation == "vk.poll" && result.is_err()).then(|| {
        let guard = crate::telemetry::elapsed(operation, started).attach();
        crate::telemetry::failed();
        tracing::warn!(
            event = "poll_failed",
            operation,
            http_status = status,
            error_type = error,
            vk_error_code = code,
            "Background request failed"
        );
        guard
    });
    if let Some(status) = status {
        crate::telemetry::number("http.status_code", status.into());
    }
    if let Some(code) = code {
        crate::telemetry::number("vk.error_code", code);
    }
    if let Some(error) = error {
        crate::telemetry::tag("error.type", error);
    }
    result
}

fn upload_token(data: &Value) -> Result<&str, Outcome> {
    data["file"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            crate::telemetry::tag("error.type", "invalid_upload_response");
            tracing::warn!(
                event = "vk_upload_invalid",
                "Missing or invalid VK upload token"
            );
            Outcome::Retry
        })
}

async fn upload(path: &Path) -> Result<Part, Outcome> {
    let bytes = crate::telemetry::request("attachment.read", tokio::fs::read(path))
        .await
        .map_err(|_| Outcome::Retry)?;
    Ok(Part::bytes(bytes).file_name(path.file_name().unwrap().to_string_lossy().into_owned()))
}

// One state per logical message, shared by its attempts. Reserve negative IDs
// for queued notifications so their IDs survive process restarts.
pub(super) struct SendState {
    random_id: i32,
    attachment: Option<String>,
}

impl SendState {
    fn reply() -> Self {
        use std::sync::{
            LazyLock,
            atomic::{AtomicU32, Ordering},
        };
        static NEXT: LazyLock<AtomicU32> =
            LazyLock::new(|| AtomicU32::new(chrono::Utc::now().timestamp_millis() as u32));
        let id = NEXT.fetch_add(1, Ordering::Relaxed) % i32::MAX as u32;
        Self {
            random_id: id as i32 + 1,
            attachment: None,
        }
    }

    pub fn notification(job: i64, part: usize) -> Self {
        let id = (job as u64).wrapping_add((part as u64).wrapping_mul(0x9e3779b9));
        Self {
            random_id: -1 - (id % i32::MAX as u64) as i32,
            attachment: None,
        }
    }

    async fn document(
        &mut self,
        upload: impl Future<Output = Result<String, Outcome>>,
    ) -> Result<&str, Outcome> {
        if self.attachment.is_none() {
            self.attachment = Some(upload.await?);
        }
        Ok(self.attachment.as_deref().expect("saved attachment"))
    }
}

async fn send_files<'a, F: Future<Output = Result<()>>>(
    files: &'a [PathBuf],
    mut send: impl FnMut(usize, &'a Path) -> F,
) -> Vec<String> {
    let mut missing = Vec::new();
    for (index, path) in files.iter().enumerate() {
        if send(index, path).await.is_err() {
            missing.push(
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| format!("№{}", index + 1)),
            );
        }
    }
    missing
}

impl Bot {
    fn tg(&self, method: &str) -> RequestBuilder {
        self.http.post(format!(
            "https://api.telegram.org/bot{}/{method}",
            self.telegram
        ))
    }
    async fn vk_api(&self, method: &'static str, mut params: Value) -> Result<Value, Outcome> {
        self.pacing
            .vk()
            .with_context(crate::telemetry::child("vk.rate_limit"))
            .await;
        params["v"] = json!("5.199");
        params["access_token"] = json!(self.vk);
        let res = response(
            method,
            self.http
                .post(format!("https://api.vk.com/method/{method}"))
                .timeout(Duration::from_secs(15))
                .form(&params),
        )
        .await?;
        res.get("response").cloned().ok_or(Outcome::Retry)
    }
    async fn vk_doc(&self, peer: &str, path: &Path) -> Result<String, Outcome> {
        let server = self
            .vk_api(
                "docs.getMessagesUploadServer",
                json!({"peer_id":peer,"type":"doc"}),
            )
            .await?;
        let url = server["upload_url"]
            .as_str()
            .filter(|s| s.starts_with("https://"))
            .ok_or(Outcome::Retry)?;
        let data = response(
            "vk.upload",
            self.http
                .post(url)
                .timeout(Duration::from_secs(90))
                .multipart(Form::new().part("file", upload(path).await?)),
        )
        .await?;
        let saved = self
            .vk_api("docs.save", json!({"file":upload_token(&data)?}))
            .await?;
        let doc = &saved["doc"];
        Ok(format!(
            "doc{}_{}",
            doc["owner_id"].as_i64().ok_or(Outcome::Retry)?,
            doc["id"].as_i64().ok_or(Outcome::Retry)?
        ))
    }

    pub(super) async fn send(
        &self,
        platform: &str,
        peer: &str,
        text: &str,
        file: Option<&Path>,
        menu: Option<&[&str]>,
        state: &mut SendState,
    ) -> Outcome {
        match crate::telemetry::request(
            "message.send",
            self.request(platform, peer, text, file, menu, state),
        )
        .await
        {
            Ok(_) => Outcome::Delivered,
            Err(e) => e,
        }
    }

    async fn request(
        &self,
        platform: &str,
        peer: &str,
        text: &str,
        file: Option<&Path>,
        menu: Option<&[&str]>,
        state: &mut SendState,
    ) -> Result<Value, Outcome> {
        match platform {
            "telegram" => {
                self.pacing
                    .telegram(peer)
                    .with_context(crate::telemetry::child("telegram.rate_limit"))
                    .await;
                if let Some(path) = file {
                    return response(
                        "telegram.sendDocument",
                        self.tg("sendDocument").multipart(
                            Form::new()
                                .text("chat_id", peer.to_owned())
                                .part("document", upload(path).await?),
                        ),
                    )
                    .await;
                }
                let mut body = json!({"chat_id":peer,"text":text});
                if let Some(keys) = menu {
                    body["reply_markup"] = json!({"resize_keyboard":true,"keyboard":keys.iter().map(|k|[k]).collect::<Vec<_>>()});
                }
                response("telegram.sendMessage", self.tg("sendMessage").json(&body)).await
            }
            "vk_user" | "vk_chat" => {
                let mut body = json!({"peer_id":peer,"random_id":state.random_id,"message":text});
                if let Some(keys) = menu {
                    body["keyboard"]=json!(json!({"one_time":false,"buttons":keys.iter().map(|k|[json!({"action":{"type":"text","label":k},"color":"secondary"})]).collect::<Vec<_>>()}).to_string());
                }
                if let Some(path) = file {
                    body["attachment"] = json!(state.document(self.vk_doc(peer, path)).await?)
                }
                self.vk_api("messages.send", body).await
            }
            "discord" => {
                let req = if peer.starts_with("webhooks/") {
                    self.http.post(format!("{DISCORD}/{peer}?wait=true"))
                } else {
                    self.http
                        .post(format!("{DISCORD}/channels/{peer}/messages"))
                        .header("Authorization", format!("Bot {}", self.discord))
                };
                let body = json!({"content":text,"allowed_mentions":{"parse":[]}});
                if let Some(path) = file {
                    response(
                        "discord.attachment",
                        req.multipart(
                            Form::new()
                                .text("payload_json", body.to_string())
                                .part("files[0]", upload(path).await?),
                        ),
                    )
                    .await
                } else {
                    response("discord.message", req.json(&body)).await
                }
            }
            _ => Err(Outcome::Rejected),
        }
    }

    async fn answer(&self, chat: Chat, hook: Option<String>, received: Instant) -> Result<()> {
        crate::telemetry::number("dispatch.wait_ms", received.elapsed().as_millis() as i64);
        let result = self.send_reply(&chat, hook).await;
        chat.request.finish(
            chat.platform,
            &chat.id,
            chat.sender.as_deref(),
            result.is_ok(),
        );
        result
    }

    async fn send_reply(&self, chat: &Chat, hook: Option<String>) -> Result<()> {
        let peer = hook.unwrap_or(peer_id(chat.platform, &chat.id)?);
        let reply = chat
            .reply(&self.store, &self.root)
            .await
            .unwrap_or_else(|_| {
                crate::telemetry::failed();
                tracing::warn!(
                    event = "command_failed",
                    request_id = chat.request.id,
                    platform = chat.platform,
                    "Command failed"
                );
                Reply {
                    parts: vec!["Не удалось выполнить запрос".into()],
                    ..Default::default()
                }
            });
        let count = reply.parts.len();
        crate::telemetry::number("reply.parts", count as i64);
        crate::telemetry::number("reply.files", reply.files.len() as i64);
        for (i, text) in reply.parts.iter().enumerate() {
            let menu = if i + 1 == count { reply.menu } else { None };
            self.send_part(chat, &peer, text, None, menu, i + 1).await?;
        }
        let missing = send_files(&reply.files, |i, path| {
            self.send_part(chat, &peer, "", Some((i + 1, path)), None, count + i + 1)
        })
        .await;
        if !missing.is_empty() {
            crate::telemetry::number("reply.failed_files", missing.len() as i64);
            let notice = format!(
                "Не удалось отправить следующие файлы. Попробуйте запросить их позже:\n{}",
                missing.join("\n")
            );
            for (i, text) in chunks(&notice, limit(chat.platform))
                .into_iter()
                .enumerate()
            {
                self.send_part(
                    chat,
                    &peer,
                    text,
                    None,
                    None,
                    count + reply.files.len() + i + 1,
                )
                .await?;
            }
            anyhow::bail!("incomplete attachment delivery");
        }
        Ok(())
    }

    async fn send_part(
        &self,
        chat: &Chat,
        peer: &str,
        text: &str,
        file: Option<(usize, &Path)>,
        menu: Option<&[&str]>,
        part: usize,
    ) -> Result<()> {
        let mut state = SendState::reply();
        for attempt in 0..3 {
            let outcome = async {
                crate::telemetry::number("attempt", attempt + 1);
                crate::telemetry::number("part", part as i64);
                if let Some((index, _)) = file {
                    crate::telemetry::number("file.index", index as i64);
                }
                let result = self
                    .send(
                        chat.platform,
                        peer,
                        text,
                        file.map(|(_, path)| path),
                        menu,
                        &mut state,
                    )
                    .await;
                if !matches!(result, Outcome::Delivered) {
                    crate::telemetry::failed();
                }
                result
            }
            .with_context(crate::telemetry::child("reply.attempt"))
            .await;
            match outcome {
                Outcome::Delivered => break,
                Outcome::Limited(s) if attempt < 2 => {
                    tracing::warn!(
                        event = "reply_retry",
                        request_id = chat.request.id,
                        platform = chat.platform,
                        attempt = attempt + 1,
                        "Rate limited"
                    );
                    sleep(Duration::from_secs(s.into()))
                        .with_context(crate::telemetry::child("reply.rate_limit_backoff"))
                        .await
                }
                Outcome::Retry if attempt < 2 => {
                    tracing::warn!(
                        event = "reply_retry",
                        request_id = chat.request.id,
                        platform = chat.platform,
                        attempt = attempt + 1,
                        "Retrying reply"
                    );
                    sleep(Duration::from_secs(2))
                        .with_context(crate::telemetry::child("reply.retry_backoff"))
                        .await
                }
                _ => anyhow::bail!("delivery failed"),
            }
        }
        Ok(())
    }

    pub(super) async fn telegram(self: Arc<Self>) -> Result<()> {
        let mut replies = Replies::new();
        loop {
            let offset = replies.telegram_offset().await?;
            let started = std::time::SystemTime::now();
            let result = response_inner(
                "telegram.poll",
                self.tg("getUpdates")
                    .json(&json!({"offset":offset,"timeout":20,"allowed_updates":["message"]})),
            )
            .await;
            let Ok(data) = result else {
                crate::telemetry::poll_error("telegram.poll", started);
                sleep(Duration::from_secs(5)).await;
                continue;
            };
            let updates = data["result"].as_array().ok_or_else(|| {
                crate::telemetry::poll_error("telegram.poll", started);
                anyhow::anyhow!("missing updates")
            })?;
            let received = Instant::now();
            let mut fresh = 0;
            for update in updates {
                let id = update["update_id"].as_i64().context("missing offset")?;
                if !replies.fresh_telegram(id) {
                    continue;
                }
                fresh += 1;
                if let Some(chat) = Chat::telegram(update) {
                    let bot = self.clone();
                    replies
                        .submit(
                            (chat.platform, chat.id.clone()),
                            Some(id),
                            "telegram.request",
                            async move { bot.answer(chat, None, received).await },
                        )
                        .await?;
                }
            }
            if fresh > 0 {
                let _guard = crate::telemetry::elapsed("telegram.poll", started).attach();
                crate::telemetry::number("updates", fresh);
            }
        }
    }

    pub(super) async fn vk(self: Arc<Self>) -> Result<()> {
        let mut replies = Replies::new();
        let mut session = vk_poll::Session::default();
        loop {
            if session.needs_server() {
                let connected = crate::telemetry::request("vk.connect", async {
                    let server = self
                        .vk_api("groups.getLongPollServer", json!({"group_id":self.group}))
                        .await
                        .map_err(|_| anyhow::anyhow!("VK server"))?;
                    session.connect(&server)
                })
                .await;
                if connected.is_err() {
                    tracing::warn!("VK Long Poll refresh failed");
                    sleep(session.retry()).await;
                    continue;
                }
            }
            let started = std::time::SystemTime::now();
            let data = match response_inner("vk.poll", session.request(&self.http)).await {
                Ok(data) => data,
                Err(outcome) => {
                    let delay = session.retry();
                    let delay = match outcome {
                        Outcome::Limited(s) => delay.max(Duration::from_secs(s.into())),
                        _ => delay,
                    };
                    sleep(delay).await;
                    continue;
                }
            };
            let Ok(updates) = session.accept(&data, started) else {
                crate::telemetry::poll_error("vk.poll", started);
                sleep(session.retry()).await;
                continue;
            };
            let received = Instant::now();
            for update in updates {
                if let Some(chat) = Chat::vk(update, self.group) {
                    let bot = self.clone();
                    replies
                        .submit(
                            (chat.platform, chat.id.clone()),
                            None,
                            "vk.request",
                            async move { bot.answer(chat, None, received).await },
                        )
                        .await?;
                }
            }
        }
    }

    pub(super) async fn discord(self: std::sync::Arc<Self>) -> Result<()> {
        let mut shard = Shard::new(ShardId::ONE, self.discord.clone(), Intents::empty());
        let mut requests = tokio::task::JoinSet::new();
        while let Some(event) = shard.next_event(EventTypeFlags::INTERACTION_CREATE).await {
            if event.is_err() {
                crate::telemetry::poll_error("discord.gateway", std::time::SystemTime::now());
            }
            let Ok(Event::InteractionCreate(event)) = event else {
                continue;
            };
            let received = Instant::now();
            let context = crate::telemetry::span("discord.request");
            while let Some(result) = requests.try_join_next() {
                if result.is_err() {
                    crate::telemetry::poll_error("discord.task", std::time::SystemTime::now());
                }
            }
            if requests.len() >= 32 {
                let waiting = context.clone();
                async {
                    let result = requests
                        .join_next()
                        .with_context(crate::telemetry::child("discord.wait"))
                        .await;
                    if matches!(result, Some(Err(_))) {
                        crate::telemetry::poll_error("discord.task", std::time::SystemTime::now());
                    }
                }
                .with_context(waiting)
                .await;
            }
            let bot = self.clone();
            requests.spawn(
                async move {
                    crate::telemetry::tag("platform", "discord");
                    let Ok(data) = serde_json::to_value(&event.0) else {
                        crate::telemetry::failed();
                        return;
                    };
                    if let Some(chat) = Chat::discord(&data) {
                        let url = format!(
                            "{DISCORD}/interactions/{}/{}/callback",
                            event.id, event.token
                        );
                        let hook = format!("webhooks/{}/{}", event.application_id, event.token);
                        if response("discord.ack", bot.http.post(url).json(&json!({"type":5})))
                            .await
                            .is_err()
                            || bot.answer(chat, Some(hook), received).await.is_err()
                        {
                            crate::telemetry::failed();
                            tracing::warn!("Discord reply failed")
                        }
                    }
                }
                .with_context(context),
            );
        }
        anyhow::bail!("gateway closed")
    }
}

#[test]
fn separates_rate_limits_and_transient_errors() {
    assert!(matches!(
        classify(429, &json!({"retry_after":1.2})),
        Outcome::Limited(2)
    ));
    assert!(matches!(
        classify(429, &json!({"parameters":{"retry_after":12}})),
        Outcome::Limited(12)
    ));
    assert!(matches!(
        classify(200, &json!({"error":{"error_code":6}})),
        Outcome::Limited(_)
    ));
    assert!(matches!(
        classify(200, &json!({"error":{"error_code":15}})),
        Outcome::Rejected
    ));
    assert!(matches!(classify(503, &Value::Null), Outcome::Retry));
}

#[tokio::test]
async fn local_http_handles_empty_ack_and_api_errors() -> Result<()> {
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}/", listener.local_addr()?);
    let server = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        for (status, body) in [
            ("204 No Content", ""),
            (
                "429 Too Many Requests",
                r#"{"parameters":{"retry_after":15}}"#,
            ),
            ("200 OK", r#"{"error":{"error_code":15}}"#),
            ("200 OK", "bad JSON"),
            ("404 Not Found", ""),
            ("404 Not Found", ""),
            ("500 Internal Server Error", ""),
        ] {
            let (mut socket, _) = listener.accept()?;
            let mut buf = [0; 4096];
            let n = socket.read(&mut buf)?;
            assert!(buf[..n].starts_with(b"GET / "));
            write!(
                socket,
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )?;
        }
        Ok(())
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()?;
    assert!(response("test", client.get(&url)).await.is_ok());
    assert!(matches!(
        response("test", client.get(&url)).await,
        Err(Outcome::Limited(15))
    ));
    assert!(matches!(
        response("test", client.get(&url)).await,
        Err(Outcome::Rejected)
    ));
    assert!(matches!(
        response("test", client.get(&url)).await,
        Err(Outcome::Retry)
    ));
    assert!(matches!(
        response("vk.upload", client.get(&url)).await,
        Err(Outcome::Retry)
    ));
    assert!(matches!(
        response("docs.save", client.get(&url)).await,
        Err(Outcome::Rejected)
    ));
    assert!(matches!(
        response("vk.upload", client.get(&url)).await,
        Err(Outcome::Retry)
    ));
    server.await??;
    Ok(())
}

#[test]
fn rejects_missing_or_malformed_upload_tokens() {
    for data in [
        json!({}),
        json!({"file":null}),
        json!({"file":"  "}),
        json!({"file":{"error":"bad"}}),
    ] {
        assert!(matches!(upload_token(&data), Err(Outcome::Retry)));
    }
    assert!(matches!(
        upload_token(&json!({"file":"saved"})),
        Ok("saved")
    ));
}

#[tokio::test]
async fn vk_retries_reuse_saved_document_and_message_id() {
    let mut state = SendState::reply();
    let id = state.random_id;
    assert_ne!(id, 0);
    assert!(matches!(
        state.document(async { Err(Outcome::Retry) }).await,
        Err(Outcome::Retry)
    ));
    assert!(matches!(
        state.document(async { Ok("doc1_2".into()) }).await,
        Ok("doc1_2")
    ));
    assert!(matches!(
        state.document(async { panic!("already saved") }).await,
        Ok("doc1_2")
    ));
    assert_eq!(id, state.random_id);
    assert_ne!(id, SendState::reply().random_id);
    let queued = SendState::notification(42, 0).random_id;
    assert_ne!(queued, 0);
    assert_eq!(queued, SendState::notification(42, 0).random_id);
    assert_ne!(queued, SendState::notification(42, 1).random_id);
    assert_ne!(queued, SendState::notification(43, 0).random_id);
}

#[tokio::test]
async fn sends_remaining_files_and_reports_only_failed_names() {
    let files = ["dir/a.xlsx", "dir/b.xlsx", "dir/c.xlsx", "dir/d.xlsx"].map(PathBuf::from);
    let mut attempted = Vec::new();
    let missing = send_files(&files, |i, _| {
        attempted.push(i);
        std::future::ready(if i % 2 == 0 {
            Err(anyhow::anyhow!("rejected"))
        } else {
            Ok(())
        })
    })
    .await;
    assert_eq!(attempted, [0, 1, 2, 3]);
    assert_eq!(missing, ["a.xlsx", "c.xlsx"]);
}

#[test]
fn distinguishes_local_request_builder_failures() {
    let error = reqwest::Client::new()
        .post("invalid url")
        .build()
        .unwrap_err();
    assert_eq!(error_type(&error), "builder");
}
