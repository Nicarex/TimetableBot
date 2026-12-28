use super::*;
use Action::*;
use Command::*;

const MAIN: &[&str] = &[
    "Текущая неделя",
    "Следующая неделя",
    "Нагрузка (Excel)",
    "Нагрузка все месяцы (Excel)",
    "Настройки",
];
const SETTINGS: &[&str] = &[
    "Настроить уведомления об изменениях",
    "Настроить отображение времени занятий",
    "Удалить параметры групп и преподавателей",
    "Календарь",
    "Инструкция",
    "Об авторе",
    "Вернуться назад",
];
const HELP: &str = "https://nicarex.github.io/timetablebot-site/";
const AUTHOR: &str = "Автор бота:\nстудент 307 группы\nНасонов Никита\n\nКонтакты:\nVK: https://vk.com/nicarex\nEmail: my.profile.protect@gmail.com";

pub struct Chat {
    pub platform: &'static str,
    pub id: String,
    pub request: logging::Request,
    pub sender: Option<String>,
    pub original: String,
    pub text: String,
    pub arg: Option<String>,
}

impl Chat {
    pub fn telegram(update: &Value) -> Option<Self> {
        let m = &update["message"];
        if m["from"]["is_bot"] == true {
            return None;
        }
        Some(Self {
            platform: "telegram",
            request: logging::Request::new(),
            sender: m["from"]["id"].as_i64().map(|n| n.to_string()),
            original: m["text"].as_str()?.to_owned(),
            id: m["chat"]["id"].as_i64()?.to_string(),
            text: m["text"].as_str()?.to_owned(),
            arg: m["from"]["username"].as_str().map(String::from),
        })
    }
    pub fn vk(update: &Value, group: u64) -> Option<Self> {
        if update["type"] != "message_new" || update["group_id"] != group {
            return None;
        }
        let m = &update["object"]["message"];
        let peer = m["peer_id"].as_u64()?;
        let mut text = m["text"].as_str()?.trim();
        if m["out"] == 1 || text.is_empty() {
            return None;
        }
        let (platform, id) = if peer > 2_000_000_000 {
            if ["@all", "*all", "@все", "*все"]
                .iter()
                .any(|s| text.contains(s))
            {
                return None;
            }
            if text.starts_with(&format!("[club{group}|")) {
                text = text.split_once(']')?.1.trim()
            }
            ("vk_chat", peer - 2_000_000_000)
        } else {
            ("vk_user", peer)
        };
        Some(Self {
            platform,
            request: logging::Request::new(),
            sender: m["from_id"].as_i64().map(|n| n.to_string()),
            original: m["text"].as_str()?.to_owned(),
            id: id.to_string(),
            text: text.to_owned(),
            arg: None,
        })
    }
    pub fn discord(d: &Value) -> Option<Self> {
        if d["type"] != 2 {
            return None;
        }
        let data = &d["data"];
        Some(Self {
            platform: "discord",
            request: logging::Request::new(),
            sender: d["member"]["user"]["id"]
                .as_str()
                .or_else(|| d["user"]["id"].as_str())
                .map(String::from),
            original: data["name"].as_str()?.to_owned(),
            id: d["channel_id"]
                .as_str()
                .or_else(|| d["channel"]["id"].as_str())?
                .into(),
            text: data["name"].as_str()?.to_owned(),
            arg: data["options"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|x| x["name"] == "values")
                .and_then(|x| x["value"].as_str())
                .map(String::from),
        })
    }

    pub async fn reply(&self, store: &Store, root: &std::path::Path) -> Result<Reply> {
        let started = std::time::SystemTime::now();
        let is_discord = self.platform == "discord";
        let mut menu = MAIN;
        let name = self.text.trim().trim_start_matches('/').to_lowercase();
        let action = match name.as_str() {
            "start" | "начать" => {
                let hello = if self.platform == "telegram" {
                    format!("Привет, {}", self.arg.as_deref().unwrap_or("None"))
                } else {
                    "Привет".into()
                };
                Text(format!(
                    "{hello}!\nЯ - бот, который помогает с расписанием\nНастоятельно рекомендую ознакомиться с инструкцией:\n{HELP}"
                ))
            }
            "current_week" | "текущая" | "текущая неделя" => {
                User(Week(today(), false))
            }
            "next_week" | "следующая" | "следующая неделя" => {
                User(Week(today(), true))
            }
            "workload" | "учебная нагрузка на текущий месяц" => {
                User(Workload(today(), false))
            }
            "workload_next" | "учебная нагрузка на следующий месяц" => {
                User(Workload(today(), true))
            }
            "нагрузка" | "нагрузка excel" | "нагрузка (excel)" => {
                File(Report::Excel(Some(today())))
            }
            "нагрузка все" | "нагрузка все месяцы excel" | "нагрузка все месяцы (excel)" => {
                File(Report::Excel(None))
            }
            "settings" | "настройки" => {
                menu = SETTINGS;
                User(Settings)
            }
            "delete_settings" | "удалить параметры групп и преподавателей" => {
                User(Clear)
            }
            "настроить уведомления об изменениях" => {
                menu = &[
                    "Включить уведомления",
                    "Выключить уведомления",
                    "Вернуться назад",
                ];
                Text("Выберите параметры:".into())
            }
            "настроить отображение времени занятий" => {
                menu = &[
                    "Включить отображение времени занятий",
                    "Выключить отображение времени занятий",
                    "Вернуться назад",
                ];
                Text("Выберите параметры:".into())
            }
            "включить уведомления" => User(Notifications(true)),
            "выключить уведомления" => User(Notifications(false)),
            "включить отображение времени занятий" => {
                User(LessonTime(true))
            }
            "выключить отображение времени занятий" => {
                User(LessonTime(false))
            }
            "календарь" => {
                menu = &["Инструкция", "Да, я прочитал инструкцию", "Вернуться назад"];
                Text(format!(
                    "❗️ВНИМАНИЕ❗️\nПеред импортом календаря прочитайте инструкцию\n{HELP}"
                ))
            }
            "calendar"
            | "да, я прочитал инструкцию"
            | "да, я прочитал(а) инструкцию"
            | "да, я знаю, что делаю" => CalendarLinks,
            "вернуться назад" => Text("Хорошо".into()),
            "help" | "инструкция" => Text(HELP.into()),
            "about" | "об авторе" => Text(AUTHOR.into()),
            "add" | "notifications" | "lesson_time" if is_discord => {
                match self.arg.as_deref().filter(|s| !s.trim().is_empty()) {
                    None => Text("Не передано значение".into()),
                    Some(s) if name == "add" => User(Subscribe(s.into())),
                    Some(s @ ("yes" | "no")) => User(if name == "notifications" {
                        Notifications(s == "yes")
                    } else {
                        LessonTime(s == "yes")
                    }),
                    _ => Text("Неизвестный параметр".into()),
                }
            }
            _ if is_discord => Text("Неизвестный параметр".into()),
            _ => User(Subscribe(self.text.clone())),
        };
        let input = match (is_discord, self.arg.as_deref()) {
            (true, Some(value)) => format!("{} {}", self.original, value),
            _ => self.original.to_owned(),
        };
        drop(crate::telemetry::elapsed("command.parse", started));
        self.request.received(
            self.platform,
            &self.id,
            self.sender.as_deref(),
            action.label(),
            &input,
        );
        let mut reply = store
            .respond(root, self.platform, &self.id, vec![action])
            .await?;
        if !is_discord {
            reply.menu = Some(menu)
        }
        Ok(reply)
    }
}
