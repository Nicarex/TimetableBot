use super::*;
use lettre::{Message, SmtpTransport, Transport, transport::smtp::authentication::Credentials};
use std::env::var;

pub(super) async fn status() -> Result<()> {
    let jobs = crate::telemetry::sync("nomad.deployments", || {
        checked_json(Command::new("timeout").args([
            "10",
            "nomad",
            "job",
            "deployments",
            "-json",
            "timebot-rust",
        ]))
    })?;
    ensure!(jobs.is_array() || jobs.is_null());
    let failed: Vec<_> = jobs
        .as_array()
        .into_iter()
        .flatten()
        .filter(|j| j["Status"] == "failed")
        .map(|j| &j["ID"])
        .collect();
    let mut info = json!({"failed":failed});
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(4))
        .build()?;
    if let Ok(age) = crate::telemetry::request("monitor.ready", async {
        let response = client.get("http://127.0.0.1:18447/ready").send().await?;
        ensure!(response.status().is_success());
        Ok::<_, anyhow::Error>(response.text().await?.trim().parse::<u64>()?)
    })
    .await
    {
        info["age"] = json!(age);
    }
    println!("{info}");
    Ok(())
}

fn notify(body: String) -> Result<()> {
    let user = var("MAIL_USERNAME")?;
    let message = Message::builder()
        .from(user.parse()?)
        .to(var("ALERT_TO")?.parse()?)
        .subject("TimetableBot / Nomad")
        .body(body)?;
    SmtpTransport::relay(&var("SMTP_HOST")?)?
        .port(465)
        .timeout(Some(Duration::from_secs(20)))
        .credentials(Credentials::new(user, var("MAIL_PASSWORD")?))
        .build()
        .send(&message)?;
    Ok(())
}

fn evaluate(now: i64, latest: i64, old: &Value, info: &Value) -> (Value, Vec<String>) {
    let mut alerts = Vec::new();
    let down = info["age"]
        .as_u64()
        .is_none()
        .then(|| old["down"].as_i64().unwrap_or(now));
    if down.is_some_and(|t| now - t >= 300) {
        alerts.push("Нет ответа проверки готовности или агента более 5 минут");
    }
    if info["age"].as_u64().unwrap_or_default() > 864000 {
        alerts.push("Расписание не менялось более 10 суток");
    }
    if now - latest > 26 * 3600 {
        alerts.push("Нет свежей резервной копии за 26 часов");
    }
    let prior = old["failed"].as_array().cloned().unwrap_or_default();
    let failed = info["failed"].as_array().unwrap_or(&prior);
    let new: Vec<_> = failed
        .iter()
        .filter(|v| !prior.contains(v))
        .filter_map(Value::as_str)
        .collect();
    let mut messages = vec![];
    if !new.is_empty() {
        messages.push(format!("Сбой развёртывания Nomad {}", new.join(", ")));
    }
    if old["alerts"].as_array().cloned().unwrap_or_default()
        != json!(alerts).as_array().unwrap().as_slice()
    {
        if alerts.is_empty() {
            messages.push("Проверки снова проходят".into());
        } else {
            messages.extend(alerts.iter().map(|s| s.to_string()));
        }
    }
    (
        json!({"alerts":alerts,"failed":failed,"down":down}),
        messages,
    )
}

pub(super) fn monitor(dir: &Path) -> Result<()> {
    backup::private(dir)?;
    let path = dir.join("monitor.json");
    let old = if path.try_exists()? {
        serde_json::from_slice(&fs::read(&path)?)?
    } else {
        Value::Null
    };
    let info = crate::telemetry::sync("ssh.status", || {
        checked_json(backup::ssh("30").arg("status"))
    })
    .unwrap_or_default();
    let mut latest = 0;
    for entry in fs::read_dir(dir)? {
        let file = entry?;
        if file.path().extension().is_some_and(|ext| ext == "db") && file.file_type()?.is_file() {
            latest = latest.max(
                chrono::DateTime::<chrono::Utc>::from(file.metadata()?.modified()?).timestamp(),
            );
        }
    }
    let (state, messages) = evaluate(chrono::Utc::now().timestamp(), latest, &old, &info);
    if !messages.is_empty() {
        crate::telemetry::sync("smtp.notify", || notify(messages.join("\n")))?;
    }
    atomic(&path, &serde_json::to_vec(&state)?)
}

#[test]
fn outages_and_deployments_are_reported_once() {
    let now = 200000;
    let (old, m) = evaluate(now, now, &Value::Null, &json!({"failed":["abc"]}));
    assert_eq!(m.len(), 1);
    let (old, m) = evaluate(now + 300, now, &old, &Value::Null);
    assert_eq!(m.len(), 1);
    assert!(evaluate(now + 301, now, &old, &Value::Null).1.is_empty());
    assert_eq!(
        evaluate(now + 302, now, &old, &json!({"failed":["abc"],"age":0})).1,
        ["Проверки снова проходят"]
    );
    assert_eq!(
        evaluate(now, 0, &Value::Null, &json!({"age":900000}))
            .1
            .len(),
        2
    );
}
