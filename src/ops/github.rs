use super::*;
use std::collections::BTreeMap;

const API: &str = "https://api.github.com/repos/Nicarex/timetablebot-files/git/";

struct Client {
    http: reqwest::Client,
    token: String,
}

impl Client {
    async fn api(&self, path: &str, data: Option<Value>) -> Result<Value> {
        crate::telemetry::request("github.api", async {
            let operation = match (data.is_some(), path) {
                (false, "ref/heads/main") => "read_ref",
                (false, _) => "read_tree",
                (true, "refs/heads/main") => "update_ref",
                (true, "commits") => "commit",
                _ => "create_tree",
            };
            crate::telemetry::tag("operation", operation);
            let url = format!("{API}{path}");
            let req = match data {
                None => self.http.get(url),
                Some(body) if path.starts_with("refs/") => self.http.patch(url).json(&body),
                Some(body) => self.http.post(url).json(&body),
            };
            let response = crate::telemetry::request(
                "http.send_and_wait",
                req.bearer_auth(&self.token).send(),
            )
            .await?;
            crate::telemetry::number("http.status_code", response.status().as_u16().into());
            Ok(
                crate::telemetry::request("http.read_json", response.error_for_status()?.json())
                    .await?,
            )
        })
        .await
    }
}

// Git's blob identifier covers the byte count and the original line endings.
fn blob(text: &str) -> String {
    let mut hash = openssl::sha::Sha1::new();
    hash.update(format!("blob {}\0", text.len()).as_bytes());
    hash.update(text.as_bytes());
    hash.finish()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn changed(remote: Option<&str>, before: Option<&str>, after: &str) -> Result<bool> {
    if remote == Some(&blob(after)) {
        return Ok(false);
    }
    match (remote, before) {
        (None, None) => Ok(true),
        (Some(id), Some(text)) if id == blob(text) || id == blob(&text.replace("\r\n", "\n")) => {
            Ok(true)
        }
        _ => bail!("published calendar changed externally"),
    }
}

fn sha(item: &Value) -> Result<String> {
    let id = item["sha"].as_str().context("missing Git object id")?;
    ensure!(id.len() == 40 && id.bytes().all(|b| b.is_ascii_hexdigit()));
    Ok(id.into())
}

pub(super) async fn publish(
    version: i64,
    files: &BTreeMap<String, (Option<String>, String)>,
) -> Result<()> {
    let token = fs::read_to_string("/root/nomad-token")?;
    ensure!(!token.trim().is_empty());
    let vars = crate::telemetry::sync("nomad.variables", || {
        checked_json(
            Command::new("timeout")
                .env("NOMAD_TOKEN", token.trim())
                .args([
                    "10",
                    "nomad",
                    "var",
                    "get",
                    "-out=json",
                    "nomad/jobs/timebot",
                ]),
        )
    })?;
    let client = Client {
        token: vars["Items"]["github_token"]
            .as_str()
            .context("missing token")?
            .into(),
        http: reqwest::Client::builder()
            .user_agent("TimetableBot")
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60))
            .build()?,
    };
    let head = sha(&client.api("ref/heads/main", None).await?["object"])?;
    let tree = client
        .api(&format!("trees/{head}?recursive=1"), None)
        .await?;
    ensure!(tree["truncated"] == false, "incomplete remote tree");
    let mut remote = BTreeMap::new();
    for item in tree["tree"].as_array().context("missing tree")? {
        remote.insert(item["path"].as_str().context("missing path")?, sha(item)?);
    }
    let original = sha(&tree)?;
    let mut base = original.clone();
    let mut batch = vec![];
    let mut size = 0;
    for (name, (before, text)) in files {
        let path = format!("calendars/{name}.ics");
        if !changed(
            remote.get(path.as_str()).map(String::as_str),
            before.as_deref(),
            text,
        )? {
            continue;
        }
        batch.push(json!({"path":path,"type":"blob","mode":"100644","content":text}));
        size += text.len();
        if size >= 3_000_000 {
            base = sha(&client
                .api("trees", Some(json!({"base_tree":base,"tree":batch})))
                .await?)?;
            batch.clear();
            size = 0;
        }
    }
    if !batch.is_empty() {
        base = sha(&client
            .api("trees", Some(json!({"base_tree":base,"tree":batch})))
            .await?)?;
    }
    if base != original {
        let id=sha(&client.api("commits",Some(json!({"message":format!("Update calendars for timetable {version}"),"tree":base,"parents":[head]}))).await?)?;
        client
            .api("refs/heads/main", Some(json!({"sha":id,"force":false})))
            .await?;
    }
    Ok(())
}

#[test]
fn retries_and_conflicts() {
    assert_eq!(blob("hello\n"), "ce013625030ba8dba906f756967f9e9ca394464a");
    assert!(changed(None, None, "new").unwrap());
    assert!(changed(Some(&blob("old\n")), Some("old\r\n"), "new").unwrap());
    assert!(!changed(Some(&blob("new")), None, "new").unwrap());
    assert!(changed(Some("other"), Some("old"), "new").is_err());
    assert!(changed(None, Some("old"), "new").is_err());
}
