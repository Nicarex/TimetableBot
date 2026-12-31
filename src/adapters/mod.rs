mod calendar;
mod chat;
mod dispatch;
mod health;
mod logging;
mod mail;
mod transport;
mod vk_poll;

use crate::{
    Store,
    export::{Report, Selection},
    queue::Outcome,
    schedule::today,
    users::Command,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{path::PathBuf, time::Duration};
use tokio::time::sleep;

fn setting(name: &str) -> Result<String> {
    std::env::var(name)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .with_context(|| format!("missing {name}"))
}

struct Bot {
    pacing: transport::Pacing,
    store: Store,
    root: PathBuf,
    http: reqwest::Client,
    telegram: String,
    vk: String,
    group: u64,
    discord: String,
    mail: mail::Account,
}

pub async fn serve(root: PathBuf) -> Result<()> {
    let (bot, listener) = crate::telemetry::request("bot.startup", async {
        crate::telemetry::measure("startup.log_open", || {
            tracing::info!("Opening local storage")
        });
        let store = Store::open(crate::Database::open(root.clone()).await?).await?;
        let bot = crate::telemetry::sync("adapters.configure", || -> Result<_> {
            Ok(std::sync::Arc::new(Bot {
                pacing: Default::default(),
                store,
                root,
                http: crate::telemetry::sync("http.client", || {
                    reqwest::Client::builder()
                        .user_agent("DiscordBot (https://github.com/Nicarex/TimetableBot, 0.1.0)")
                        .connect_timeout(Duration::from_secs(10))
                        .timeout(Duration::from_secs(35))
                        .redirect(reqwest::redirect::Policy::none())
                        .build()
                })?,
                telegram: setting("TELEGRAM_TOKEN")?,
                vk: setting("VK_TOKEN")?,
                group: setting("VK_GROUP_ID")?.parse()?,
                discord: setting("DISCORD_TOKEN")?,
                mail: crate::telemetry::sync("mail.configure", mail::Account::load)?,
            }))
        })?;
        let listener = crate::telemetry::request("health.bind", health::bind(&bot.store)).await?;
        crate::telemetry::number("schedule_version", bot.store.active.load().version);
        crate::telemetry::measure("startup.log_ready", || {
            tracing::info!(
                event = "bot_started",
                schedule_version = bot.store.active.load().version,
                "Bot started"
            )
        });
        Ok::<_, anyhow::Error>((bot, listener))
    })
    .await?;
    // Transport errors may contain tokens or private message data.
    tokio::try_join!(
        health::listen(&bot.store, listener),
        bot.clone().telegram(),
        bot.clone().vk(),
        bot.clone().discord(),
        bot.mailbox(),
        bot.deliver()
    )
    .map_err(|_| {
        crate::telemetry::poll_error("bot.stopped", std::time::SystemTime::now());
        anyhow::anyhow!("adapter stopped")
    })?;
    Ok(())
}

impl Bot {
    async fn deliver(&self) -> Result<()> {
        self.store
            .db
            .serve_notifications(async |job| {
                if job.platform == "email" {
                    return self
                        .mail
                        .send(
                            &job.recipient,
                            "Изменения в расписании",
                            Reply {
                                parts: vec![job.body.clone()],
                                html: true,
                                ..Default::default()
                            },
                        )
                        .await;
                }
                let Ok(peer) = peer_id(&job.platform, &job.recipient) else {
                    return Outcome::Rejected;
                };
                for (index, part) in chunks(&job.body, limit(&job.platform))
                    .into_iter()
                    .enumerate()
                {
                    let mut state = transport::SendState::notification(job.id, index);
                    let result = self
                        .send(&job.platform, &peer, part, None, None, &mut state)
                        .await;
                    if !matches!(result, Outcome::Delivered) {
                        return result;
                    }
                }
                Outcome::Delivered
            })
            .await
    }
}

fn peer_id(platform: &str, id: &str) -> Result<String> {
    let n = id.parse::<i64>()?;
    ensure!(n > 0 || (platform == "telegram" && n < 0), "invalid peer");
    if platform == "vk_chat" {
        ensure!(n < 2_000_000_000);
        return Ok((n + 2_000_000_000).to_string());
    }
    if platform == "vk_user" {
        ensure!(n < 2_000_000_000)
    }
    Ok(n.to_string())
}

#[derive(Default)]
pub(crate) struct Reply {
    pub parts: Vec<String>,
    pub files: Vec<PathBuf>,
    pub html: bool,
    menu: Option<&'static [&'static str]>,
}

enum Action {
    User(Command),
    CalendarLinks,
    File(Report),
    Text(String),
}
const UNKNOWN: &str = "Нет распознанных групп или преподавателей, если вы их вводили\n\nНапоминаю, что для успешного добавления параметров нужно придерживаться строгих правил ввода, которые можно посмотреть в инструкции\n";
fn limit(platform: &str) -> usize {
    match platform {
        "discord" => 2000,
        _ => 4096,
    }
}
fn chunks(mut text: &str, max: usize) -> Vec<&str> {
    let mut out = vec![];
    while !text.is_empty() {
        let mut size = 0;
        let end = text
            .char_indices()
            .find(|(_, c)| {
                size += c.len_utf16();
                size > max
            })
            .map_or(text.len(), |(i, _)| i);
        let (part, rest) = text.split_at(end);
        out.push(part);
        text = rest;
    }
    out
}

impl Store {
    async fn respond(
        &self,
        root: &std::path::Path,
        platform: &str,
        id: &str,
        actions: Vec<Action>,
    ) -> Result<Reply> {
        let mut reply = Reply::default();
        for action in actions {
            let text = match action {
                Action::Text(s) => s,
                Action::CalendarLinks => {
                    let result = crate::telemetry::request("calendar.links", async {
                        tokio::time::timeout(
                            Duration::from_secs(60),
                            calendar::links(root, platform, id),
                        )
                        .await?
                    })
                    .await;
                    if let Ok(messages) = result {
                        tracing::info!(
                            event = "calendar_links",
                            platform,
                            chat_id = id,
                            result = "ready",
                            "Calendar links ready"
                        );
                        reply.parts.extend(messages);
                        continue;
                    }
                    crate::telemetry::failed();
                    tracing::warn!(
                        event = "calendar_links",
                        platform,
                        chat_id = id,
                        result = "failed",
                        "Calendar publisher unavailable"
                    );
                    "Что-то пошло не так при обработке календарей, попробуйте позже".into()
                }
                Action::File(report) => {
                    let selection = Selection::Subscriptions(platform.into(), id.into());
                    match crate::telemetry::request(
                        "report.export",
                        self.export(root.into(), selection, report),
                    )
                    .await
                    {
                        Ok(paths) => {
                            reply.files.extend(paths);
                            if platform != "email" {
                                continue;
                            }
                            "Файл(ы) нагрузки во вложении".into()
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            if msg.starts_with("Нет ") || msg.starts_with("Не найдено ")
                            {
                                msg
                            } else {
                                return Err(e);
                            }
                        }
                    }
                }
                Action::User(command) => {
                    let split = matches!(command, Command::Week(..) | Command::Workload(..));
                    let text = crate::telemetry::request(
                        "command.execute",
                        self.user(platform, id, command),
                    )
                    .await?
                    .unwrap_or_else(|| {
                        if platform == "discord" {
                            "Нет распознанных групп или преподавателей"
                        } else {
                            UNKNOWN
                        }
                        .into()
                    });
                    if split && platform != "email" {
                        for part in text.split("Cut\n").filter(|p| !p.is_empty()) {
                            reply.parts.extend(
                                chunks(&format!("➡ {part}"), limit(platform))
                                    .into_iter()
                                    .map(String::from),
                            );
                        }
                        continue;
                    }
                    reply.html |= split && platform == "email" && text.starts_with('<');
                    text
                }
            };
            if platform == "email" {
                reply.parts.push(text)
            } else {
                reply
                    .parts
                    .extend(chunks(&text, limit(platform)).into_iter().map(String::from))
            }
        }
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chat::Chat;

    async fn fixture() -> Result<(tempfile::TempDir, Store)> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(crate::Database::open(dir.path().into()).await?).await?;
        let path = dir.path().join("input.csv");
        std::fs::write(
            &path,
            encoding_rs::WINDOWS_1251
                .encode(include_str!("../../integration/lessons.csv"))
                .0,
        )?;
        store
            .import(
                "fixture".into(),
                6,
                vec![path.to_string_lossy().into_owned()],
            )
            .await?;
        Ok((dir, store))
    }

    #[tokio::test]
    async fn telegram_chat_settings_and_files() -> Result<()> {
        let (dir, store) = fixture().await?;
        let mut event =
            json!({"message":{"chat":{"id":-13},"from":{"id":3},"text":"А101 Петров П.П."}});
        let listener = tokio::net::UnixListener::bind(dir.path().join("calendar.sock"))?;
        let publisher = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut client, _) = listener.accept().await.unwrap();
            let mut request = String::new();
            client.read_to_string(&mut request).await.unwrap();
            assert_eq!(request, r#"["telegram","-13"]"#);
            let line = "Группа А101: https://raw.githubusercontent.com/Nicarex/timetablebot-files/main/calendars/%D0%90101.ics";
            client
                .write_all(&serde_json::to_vec(&vec![line; 50]).unwrap())
                .await
                .unwrap();
        });
        for command in [
            "А101 Петров П.П.",
            "/текущая",
            "Нагрузка все месяцы (Excel)",
            "Да, я прочитал инструкцию",
        ] {
            event["message"]["text"] = json!(command);
            let chat = Chat::telegram(&event).unwrap();
            assert_eq!(chat.id, "-13");
            let r = chat.reply(&store, dir.path()).await?;
            match command {
                "/текущая" => {
                    assert_eq!(r.parts.len(), 2);
                    assert!(
                        r.parts
                            .iter()
                            .all(|s| s.starts_with("➡ ") && !s.contains("Cut\n"))
                    )
                }
                "Да, я прочитал инструкцию" => {
                    assert!(r.files.is_empty());
                    assert!(r.parts.len() > 1);
                    assert_eq!(
                        r.parts
                            .iter()
                            .flat_map(|p| p.lines())
                            .filter(|l| l.ends_with(".ics"))
                            .count(),
                        50
                    );
                }
                "Нагрузка все месяцы (Excel)" => {
                    assert_eq!(r.files.len(), 2);
                    assert!(r.files.iter().all(|f| f.exists()))
                }
                _ => assert!(r.parts[0].contains("А101")),
            }
        }
        publisher.await?;
        assert!(Chat::telegram(&json!({"message":{"chat":{"id":1},"photo":[]}})).is_none());
        Ok(())
    }

    #[tokio::test]
    async fn vk_chat_and_private_are_isolated() -> Result<()> {
        let (dir, store) = fixture().await?;
        let mut event = json!({"type":"message_new","group_id":55,"object":{"message":{"peer_id":2000000007,"text":"[club55|@bot] А101"}}});
        assert!(Chat::vk(&event, 54).is_none());
        let chat = Chat::vk(&event, 55).unwrap();
        assert_eq!(chat.id, "7");
        assert_eq!(peer_id(chat.platform, &chat.id)?, "2000000007");
        chat.reply(&store, dir.path()).await?;
        event["object"]["message"]["text"] = json!("@all А101");
        assert!(Chat::vk(&event, 55).is_none());
        event["object"]["message"] = json!({"peer_id":7,"text":"Настройки"});
        let reply = Chat::vk(&event, 55)
            .unwrap()
            .reply(&store, dir.path())
            .await?;
        assert!(!reply.parts[0].contains("А101"));
        assert!(
            store
                .user("vk_chat", "7", Command::Settings)
                .await?
                .unwrap()
                .contains("А101")
        );
        Ok(())
    }

    #[tokio::test]
    async fn discord_options_and_channel() -> Result<()> {
        let (dir, store) = fixture().await?;
        for (name, arg) in [
            ("add", "А101"),
            ("notifications", "no"),
            ("lesson_time", "no"),
        ] {
            let event = json!({"type":2,"channel":{"id":"12"},"data":{"name":name,"options":[{"name":"values","value":arg}]}});
            Chat::discord(&event)
                .unwrap()
                .reply(&store, dir.path())
                .await?;
        }
        let event = json!({"type":2,"channel_id":"12","data":{"name":"settings"}});
        let r = Chat::discord(&event)
            .unwrap()
            .reply(&store, dir.path())
            .await?;
        assert!(r.parts[0].contains("А101") && r.parts[0].contains("отключ"));
        Ok(())
    }

    #[test]
    fn utf16_limits_preserve_characters() {
        let text = "а😊".repeat(2200);
        let parts = chunks(&text, limit("discord"));
        assert!(parts.iter().all(|p| p.encode_utf16().count() <= 2000));
        assert_eq!(parts.concat(), text)
    }
}
