use super::*;
use crate::users::Command::{self, *};

async fn reply(store: &Store, platform: &str, action: Command) -> Result<String> {
    Ok(store
        .user(platform, "12345", action)
        .await?
        .expect("expected response"))
}

#[tokio::test]
async fn python_settings_and_workload_survive_restart() -> Result<()> {
    let f = Fixture::new().await?;
    let expected: serde_json::Value =
        serde_json::from_str(include_str!("../../integration/expected.json"))?;
    let mut actual = vec![];
    for action in [
        Subscribe(format!("{GROUP} {NAME}")),
        Settings,
        Notifications(false),
        LessonTime(false),
    ] {
        actual.push(reply(&f.store, "telegram", action).await?);
    }
    drop(f.store);
    let store = Store::open(Database::open(f.dir.path().into()).await?).await?;
    for (next, key) in [(false, "february"), (true, "march")] {
        let load = reply(&store, "telegram", Workload(date(), next)).await?;
        assert_eq!(load, format!("Cut\n{}\n", expected[key].as_str().unwrap()));
    }
    for action in [Settings, Week(date(), true), Clear, Week(date(), false)] {
        actual.push(reply(&store, "telegram", action).await?);
    }
    assert_eq!(serde_json::to_value(actual)?, expected["settings"]);
    assert!(
        reply(&store, "telegram", Settings)
            .await?
            .starts_with("Нет сохраненных групп и преподавателей\nУведомления отключены")
    );
    reply(&store, "telegram", Subscribe(GROUP.into())).await?;
    assert!(
        !reply(&store, "telegram", Week(date(), false))
            .await?
            .contains("09:00")
    );
    assert!(
        reply(&store, "telegram", LessonTime(true))
            .await?
            .ends_with("успешно включено")
    );
    assert!(
        reply(&store, "telegram", Week(date(), false))
            .await?
            .contains("09:00")
    );
    Ok(())
}

#[tokio::test]
async fn suggestions_and_unknown_requests_do_not_subscribe() -> Result<()> {
    let f = Fixture::new().await?;
    for query in ["А1", "Неизвестный"] {
        assert!(
            f.store
                .user("vk_chat", "12345", Subscribe(query.into()))
                .await?
                .is_none()
        );
    }
    assert_eq!(
        reply(&f.store, "vk_chat", Subscribe("Петров".into())).await?,
        format!("Возможно вы имели ввиду:\n{NAME}\n")
    );
    assert_eq!(
        reply(&f.store, "vk_chat", Settings).await?,
        "Для вас нет сохраненных параметров"
    );
    assert!(
        reply(&f.store, "vk_chat", Notifications(false))
            .await?
            .contains("Добавьте сначала")
    );
    reply(&f.store, "vk_chat", Subscribe(GROUP.into())).await?;
    assert_eq!(
        reply(&f.store, "vk_chat", Subscribe(format!("{GROUP} {NAME}"))).await?,
        format!("Группы уже сохранены: {GROUP}\n\nДобавлены преподаватели: {NAME}")
    );
    assert!(
        reply(&f.store, "vk_chat", Subscribe(NAME.into()))
            .await?
            .starts_with("Преподаватели уже сохранены")
    );
    assert_eq!(
        reply(&f.store, "vk_user", Settings).await?,
        "Для вас нет сохраненных параметров"
    );
    Ok(())
}

#[tokio::test]
async fn recipients_follow_flags_and_cancellations() -> Result<()> {
    let f = Fixture::new().await?;
    for platform in ["telegram", "discord", "vk_user"] {
        reply(&f.store, platform, Subscribe(GROUP.into())).await?;
    }
    reply(&f.store, "discord", Notifications(false)).await?;
    reply(&f.store, "vk_user", Clear).await?;
    reply(&f.store, "telegram", LessonTime(false)).await?;
    let removed = SOURCE
        .lines()
        .filter(|l| !l.starts_with("А 101"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(f.import("removed", 2, &removed).await?);
    assert!(
        reply(&f.store, "telegram", Week(date(), false))
            .await?
            .contains("Не найдено занятий")
    );
    f.store
        .db
        .run(|conn| {
            let mut query = conn.prepare(
                "SELECT t.platform,t.lesson_time FROM notification_targets t
                JOIN schedule_changes c USING(entity,name) WHERE c.monday='2024-02-05'",
            )?;
            let recipients = query
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            assert_eq!(recipients, vec![("telegram".into(), false)]);
            Ok(())
        })
        .await?;
    assert!(
        reply(&f.store, "discord", Notifications(true))
            .await?
            .ends_with("успешно включены")
    );
    assert!(
        reply(&f.store, "discord", Notifications(true))
            .await?
            .ends_with("уже включены")
    );
    assert!(f.import("back", 6, SOURCE).await?);
    assert!(
        reply(&f.store, "discord", Week(date(), false))
            .await?
            .contains("09:00")
    );
    Ok(())
}

#[tokio::test]
async fn email_week_is_html_and_workload_is_plain_text() -> Result<()> {
    let f = Fixture::new().await?;
    f.import("html", 6, &SOURCE.replace("Алгебра", "<A&B>"))
        .await?;
    reply(&f.store, "email", Subscribe(NAME.into())).await?;
    let week = reply(&f.store, "email", Week(date(), false)).await?;
    assert!(week.starts_with("<h2 ") && week.contains("&lt;A&amp;B&gt;"));
    assert!(!week.contains("Cut\n"));
    let load = reply(&f.store, "email", Workload("2023-12-31".parse()?, true)).await?;
    assert_eq!(
        load,
        format!("Преподаватель {NAME}\nИтого за январь - 0 ч. занятий\n")
    );
    Ok(())
}

#[tokio::test]
async fn upgrade_v2_keeps_active_schedule() -> Result<()> {
    let f = Fixture::new().await?;
    f.store
        .db
        .run(|conn| {
            conn.execute_batch(
                "DROP VIEW channel_heads; DROP TABLE deliveries; DROP TABLE channels;
                DROP VIEW notification_targets;
                DROP TABLE subscriptions;
                DROP TABLE users;
                PRAGMA user_version=2;",
            )?;
            Ok(())
        })
        .await?;
    drop(f.store);
    let store = Store::open(Database::open(f.dir.path().into()).await?).await?;
    assert_eq!(store.active.load().version, 1);
    reply(&store, "discord", Subscribe(GROUP.into())).await?;
    assert!(
        reply(&store, "discord", Week(date(), false))
            .await?
            .contains("Алгебра")
    );
    Ok(())
}

#[tokio::test]
async fn failed_subscription_rolls_back_all_targets_and_profile() -> Result<()> {
    let f = Fixture::new().await?;
    f.store
        .db
        .run(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER reject_teacher BEFORE INSERT ON subscriptions
            WHEN NEW.entity='teacher' BEGIN SELECT RAISE(ABORT,'test'); END;",
            )?;
            Ok(())
        })
        .await?;
    assert!(
        f.store
            .user("discord", "12345", Subscribe(format!("{GROUP} {NAME}")))
            .await
            .is_err()
    );
    assert_eq!(
        reply(&f.store, "discord", Settings).await?,
        "Для вас нет сохраненных параметров"
    );
    Ok(())
}
