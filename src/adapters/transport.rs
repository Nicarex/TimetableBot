use super::*;
use chat::Chat;
use opentelemetry::trace::FutureExt;
use reqwest::{
    RequestBuilder,
    multipart::{Form, Part},
};
use std::path::Path;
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

async fn response(request: RequestBuilder) -> Result<Value, Outcome> {
    async {
        let result = response_inner(request).await;
        if result.is_err() {
            crate::telemetry::failed();
        }
        result
    }
    .with_context(crate::telemetry::child("http.request"))
    .await
}
async fn response_inner(request: RequestBuilder) -> Result<Value, Outcome> {
    let r = request.send().await.map_err(|_| Outcome::Retry)?;
    let status = r.status().as_u16();
    crate::telemetry::tag("http.status_code", &status.to_string());
    let value = if status == 204 {
        Value::Null
    } else {
        match r.json::<Value>().await {
            Ok(v) => v,
            Err(_) if status < 300 => return Err(Outcome::Retry),
            Err(_) => Value::Null,
        }
    };
    match classify(status, &value) {
        Outcome::Delivered => Ok(value),
        other => Err(other),
    }
}

async fn upload(path: &Path) -> Result<Part, Outcome> {
    let bytes = tokio::fs::read(path).await.map_err(|_| Outcome::Retry)?;
    Ok(Part::bytes(bytes).file_name(path.file_name().unwrap().to_string_lossy().into_owned()))
}

impl Bot {
    fn tg(&self, method: &str) -> RequestBuilder {
        self.http.post(format!(
            "https://api.telegram.org/bot{}/{method}",
            self.telegram
        ))
    }
    async fn vk_api(&self, method: &str, mut params: Value) -> Result<Value, Outcome> {
        self.pacing
            .vk()
            .with_context(crate::telemetry::child("vk.rate_limit"))
            .await;
        params["v"] = json!("5.199");
        params["access_token"] = json!(self.vk);
        let res = response(
            self.http
                .post(format!("https://api.vk.com/method/{method}"))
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
            self.http
                .post(url)
                .multipart(Form::new().part("file", upload(path).await?)),
        )
        .await?;
        let saved = self
            .vk_api("docs.save", json!({"file":data["file"]}))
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
    ) -> Outcome {
        match crate::telemetry::request(
            "message.send",
            self.request(platform, peer, text, file, menu),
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
    ) -> Result<Value, Outcome> {
        match platform {
            "telegram" => {
                self.pacing
                    .telegram(peer)
                    .with_context(crate::telemetry::child("telegram.rate_limit"))
                    .await;
                if let Some(path) = file {
                    return response(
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
                response(self.tg("sendMessage").json(&body)).await
            }
            "vk_user" | "vk_chat" => {
                let mut body = json!({"peer_id":peer,"random_id":0,"message":text});
                if let Some(keys) = menu {
                    body["keyboard"]=json!(json!({"one_time":false,"buttons":keys.iter().map(|k|[json!({"action":{"type":"text","label":k},"color":"secondary"})]).collect::<Vec<_>>()}).to_string());
                }
                if let Some(path) = file {
                    body["attachment"] = json!(self.vk_doc(peer, path).await?)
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
                        req.multipart(
                            Form::new()
                                .text("payload_json", body.to_string())
                                .part("files[0]", upload(path).await?),
                        ),
                    )
                    .await
                } else {
                    response(req.json(&body)).await
                }
            }
            _ => Err(Outcome::Rejected),
        }
    }

    async fn answer(&self, chat: Chat<'_>, hook: Option<String>) -> Result<()> {
        let result = self.send_reply(&chat, hook).await;
        chat.request.finish(
            chat.platform,
            &chat.id,
            chat.sender.as_deref(),
            result.is_ok(),
        );
        result
    }

    async fn send_reply(&self, chat: &Chat<'_>, hook: Option<String>) -> Result<()> {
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
        for (i, (text, file)) in reply
            .parts
            .iter()
            .map(|s| (s.as_str(), None))
            .chain(reply.files.iter().map(|p| ("", Some(p.as_path()))))
            .enumerate()
        {
            let menu = if i + 1 == count { reply.menu } else { None };
            for attempt in 0..3 {
                match self.send(chat.platform, &peer, text, file, menu).await {
                    Outcome::Delivered => break,
                    Outcome::Limited(s) if attempt < 2 => {
                        tracing::warn!(
                            event = "reply_retry",
                            request_id = chat.request.id,
                            platform = chat.platform,
                            attempt = attempt + 1,
                            "Rate limited"
                        );
                        sleep(Duration::from_secs(s.into())).await
                    }
                    Outcome::Retry if attempt < 2 => {
                        tracing::warn!(
                            event = "reply_retry",
                            request_id = chat.request.id,
                            platform = chat.platform,
                            attempt = attempt + 1,
                            "Retrying reply"
                        );
                        sleep(Duration::from_secs(2)).await
                    }
                    _ => anyhow::bail!("delivery failed"),
                }
            }
        }
        Ok(())
    }

    pub(super) async fn telegram(&self) -> Result<()> {
        let mut offset = 0;
        loop {
            let result = response(
                self.tg("getUpdates")
                    .json(&json!({"offset":offset,"timeout":20,"allowed_updates":["message"]})),
            )
            .await;
            let Ok(data) = result else {
                crate::telemetry::poll_error("telegram.poll");
                sleep(Duration::from_secs(5)).await;
                continue;
            };
            for update in data["result"].as_array().context("missing updates")? {
                if let Some(chat) = Chat::telegram(update)
                    && crate::telemetry::request("telegram.request", self.answer(chat, None))
                        .await
                        .is_err()
                {
                    tracing::warn!("Telegram reply failed")
                }
                offset = update["update_id"].as_i64().context("missing offset")? + 1;
            }
        }
    }

    pub(super) async fn vk(&self) -> Result<()> {
        loop {
            if self.vk_poll().await.is_err() {
                crate::telemetry::poll_error("vk.poll");
                sleep(Duration::from_secs(5)).await
            }
        }
    }
    async fn vk_poll(&self) -> Result<()> {
        let server = self
            .vk_api("groups.getLongPollServer", json!({"group_id":self.group}))
            .await
            .map_err(|_| anyhow::anyhow!("VK server"))?;
        let url = server["server"].as_str().context("server")?;
        ensure!(url.starts_with("https://"));
        let mut ts = server["ts"].clone();
        loop {
            let data = response(
                self.http
                    .get(url)
                    .query(&json!({"act":"a_check","key":server["key"],"ts":ts,"wait":20})),
            )
            .await
            .map_err(|_| anyhow::anyhow!("VK poll"))?;
            ts = data.get("ts").context("missing ts")?.clone();
            if data["failed"] == 1 {
                continue;
            }
            for update in data["updates"].as_array().context("missing updates")? {
                if let Some(chat) = Chat::vk(update, self.group)
                    && crate::telemetry::request("vk.request", self.answer(chat, None))
                        .await
                        .is_err()
                {
                    tracing::warn!("VK reply failed")
                }
            }
        }
    }

    pub(super) async fn discord(self: std::sync::Arc<Self>) -> Result<()> {
        let mut shard = Shard::new(ShardId::ONE, self.discord.clone(), Intents::empty());
        let mut requests = tokio::task::JoinSet::new();
        while let Some(event) = shard.next_event(EventTypeFlags::INTERACTION_CREATE).await {
            let Ok(Event::InteractionCreate(event)) = event else {
                continue;
            };
            while requests.try_join_next().is_some() {}
            if requests.len() >= 32 {
                requests.join_next().await;
            }
            let bot = self.clone();
            requests.spawn(
                async move {
                    let Ok(data) = serde_json::to_value(&event.0) else {
                        return;
                    };
                    if let Some(chat) = Chat::discord(&data) {
                        let url = format!(
                            "{DISCORD}/interactions/{}/{}/callback",
                            event.id, event.token
                        );
                        let hook = format!("webhooks/{}/{}", event.application_id, event.token);
                        if response(bot.http.post(url).json(&json!({"type":5})))
                            .await
                            .is_err()
                            || bot.answer(chat, Some(hook)).await.is_err()
                        {
                            crate::telemetry::failed();
                            tracing::warn!("Discord reply failed")
                        }
                    }
                }
                .with_context(crate::telemetry::span("discord.request")),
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
    assert!(response(client.get(&url)).await.is_ok());
    assert!(matches!(
        response(client.get(&url)).await,
        Err(Outcome::Limited(15))
    ));
    assert!(matches!(
        response(client.get(&url)).await,
        Err(Outcome::Rejected)
    ));
    assert!(matches!(
        response(client.get(&url)).await,
        Err(Outcome::Retry)
    ));
    server.await??;
    Ok(())
}
