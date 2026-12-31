use super::*;
use std::time::SystemTime;

// Keep the cursor independently of the short-lived server credentials.
// A failed refresh must not discard the cursor either.
#[derive(Default)]
pub(super) struct Session {
    endpoint: Option<(String, String)>,
    ts: Option<Value>,
    failures: u32,
}

fn cursor(data: &Value) -> Result<Value> {
    let ts = &data["ts"];
    ensure!(
        ts.is_u64() || ts.as_str().is_some_and(|s| !s.is_empty()),
        "invalid ts"
    );
    Ok(ts.clone())
}

impl Session {
    pub fn needs_server(&self) -> bool {
        self.endpoint.is_none()
    }

    pub fn connect(&mut self, data: &Value) -> Result<()> {
        let url = data["server"].as_str().context("missing server")?;
        ensure!(url.starts_with("https://"));
        let key = data["key"].as_str().context("missing key")?;
        ensure!(!key.is_empty());
        if self.ts.is_none() {
            self.ts = Some(cursor(data)?);
        }
        self.endpoint = Some((url.into(), key.into()));
        Ok(())
    }

    pub fn request(&self, http: &reqwest::Client) -> reqwest::RequestBuilder {
        let (url, key) = self.endpoint.as_ref().expect("connected before poll");
        http.get(url)
            .query(&json!({"act":"a_check","key":key,"ts":self.ts,"wait":20}))
            .timeout(Duration::from_secs(35))
    }

    pub fn retry(&mut self) -> Duration {
        self.failures = (self.failures + 1).min(6);
        if self.failures >= 3 {
            self.endpoint = None;
        }
        Duration::from_secs((1 << (self.failures - 1)).min(30))
    }

    pub fn accept<'a>(&mut self, data: &'a Value, started: SystemTime) -> Result<&'a [Value]> {
        if let Some(value) = data.get("failed") {
            let code = value.as_i64().context("invalid failure code")?;
            let _guard = crate::telemetry::elapsed("vk.poll", started).attach();
            crate::telemetry::number("vk.failed_code", code);
            match code {
                1 => self.ts = Some(cursor(data)?),
                2 => self.endpoint = None,
                3 => {
                    self.endpoint = None;
                    self.ts = None;
                }
                _ => {
                    crate::telemetry::failed();
                    tracing::warn!(failed_code = code, "Unknown VK Long Poll response");
                    anyhow::bail!("unknown poll failure");
                }
            }
            tracing::info!(
                event = "vk_poll_refresh",
                failed_code = code,
                "Recovering VK Long Poll"
            );
            return Ok(&[]);
        }
        let updates = data["updates"].as_array().context("missing updates")?;
        self.ts = Some(cursor(data)?);
        self.failures = 0;
        if !updates.is_empty() {
            let _guard = crate::telemetry::elapsed("vk.poll", started).attach();
            crate::telemetry::number("updates", updates.len() as i64);
        }
        Ok(updates)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> Value {
        json!({"server":"https://example.invalid/poll","key":"test","ts":"10"})
    }

    #[test]
    fn refresh_retains_cursor_only_when_protocol_allows() -> Result<()> {
        let mut session = Session::default();
        session.connect(&server())?;
        let now = SystemTime::now();
        session.accept(&json!({"failed":1,"ts":11}), now)?;
        assert!(!session.needs_server());
        assert_eq!(session.ts, Some(json!(11)));
        session.accept(&json!({"failed":2}), now)?;
        assert!(session.needs_server());
        assert!(session.connect(&json!({})).is_err());
        session.connect(&json!({"server":"https://new.invalid","key":"next","ts":22}))?;
        let request = session.request(&reqwest::Client::new()).build()?;
        assert_eq!(request.url().host_str(), Some("new.invalid"));
        let query = request
            .url()
            .query_pairs()
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(query["key"], "next");
        assert_eq!(query["ts"], "11");
        assert_eq!(request.timeout(), Some(&Duration::from_secs(35)));
        session.accept(&json!({"failed":3}), now)?;
        assert!(session.needs_server());
        session.connect(&server())?;
        assert_eq!(session.ts, Some(json!("10")));
        Ok(())
    }

    #[test]
    fn malformed_polls_and_network_failures_preserve_progress() -> Result<()> {
        let mut session = Session::default();
        session.connect(&server())?;
        let now = SystemTime::now();
        for bad in [
            json!({"failed":1}),
            json!({"failed":4,"ts":9}),
            json!({"ts":8}),
            json!({"updates":[],"ts":null}),
        ] {
            assert!(session.accept(&bad, now).is_err());
            assert_eq!(session.ts, Some(json!("10")));
        }
        for seconds in [1, 2, 4, 8, 16, 30, 30] {
            assert_eq!(session.retry().as_secs(), seconds);
            assert_eq!(session.needs_server(), seconds >= 4);
        }
        session.connect(&json!({"server":"https://new.invalid","key":"next","ts":22}))?;
        assert_eq!(session.ts, Some(json!("10")));
        assert_eq!(
            session
                .accept(&json!({"ts":"12","updates":[{}]}), now)?
                .len(),
            1
        );
        assert_eq!(session.ts, Some(json!("12")));
        assert_eq!(session.retry().as_secs(), 1);
        Ok(())
    }
}
