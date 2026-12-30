use super::*;
use crate::store::CsvInbox;
use lettre::{
    Message, SmtpTransport, Transport,
    message::{Attachment, MultiPart, SinglePart, header::ContentType},
    transport::smtp::authentication::Credentials,
};
use mail_parser::{MessageParser, MimeHeaders};

use std::sync::LazyLock;
use tokio::task::spawn_blocking;

#[derive(Clone)]
enum CsvPolicy {
    Sender(String),
    GmailLabel(usize),
}

#[derive(Clone)]
pub(super) struct Account {
    imap: String,
    user: String,
    password: String,
    policy: CsvPolicy,
    smtp: SmtpTransport,
}

impl Account {
    pub(super) fn load() -> Result<Self> {
        let user = setting("MAIL_USERNAME")?;
        let password = setting("MAIL_PASSWORD")?;
        let smtp = SmtpTransport::relay(&setting("SMTP_HOST")?)?
            .credentials(Credentials::new(user.clone(), password.clone()))
            .timeout(Some(Duration::from_secs(20)))
            .build();
        let imap = setting("IMAP_HOST")?;
        let policy = match std::env::var("CSV_LABEL_FILE_COUNT") {
            Ok(value) => {
                let count = value.parse()?;
                ensure!(
                    count > 0
                        && imap.eq_ignore_ascii_case("imap.gmail.com")
                        && std::env::var_os("CSV_SENDER").is_none(),
                    "invalid Gmail label configuration"
                );
                CsvPolicy::GmailLabel(count)
            }
            Err(std::env::VarError::NotPresent) => CsvPolicy::Sender(setting("CSV_SENDER")?),
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            imap,
            user,
            password,
            policy,
            smtp,
        })
    }
    pub(super) async fn send(&self, to: &str, subject: &str, reply: Reply) -> Outcome {
        let account = self.clone();
        let to = to.to_owned();
        let subject = subject.to_owned();
        crate::telemetry::blocking("smtp.send", move || -> Result<Outcome> {
            let compose = crate::telemetry::child("smtp.compose").attach();
            let message = Message::builder()
                .from(account.user.parse()?)
                .to(to.parse()?)
                .subject(subject);
            let text = reply.parts.join("\n");
            let body = if reply.html {
                SinglePart::html(text)
            } else {
                SinglePart::plain(text)
            };
            let msg = if reply.files.is_empty() {
                message.singlepart(body)?
            } else {
                let mut mixed = MultiPart::mixed().singlepart(body);
                for file in reply.files {
                    let kind = if file.extension().is_some_and(|s| s == "ics") {
                        "text/calendar"
                    } else {
                        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
                    };
                    mixed = mixed.singlepart(
                        Attachment::new(file.file_name().unwrap().to_string_lossy().into_owned())
                            .body(std::fs::read(file)?, ContentType::parse(kind)?),
                    );
                }
                message.multipart(mixed)?
            };
            drop(compose);
            let result = crate::telemetry::sync("smtp.transfer", || account.smtp.send(&msg));
            if result.is_err() {
                crate::telemetry::failed();
            }
            Ok(match result {
                Ok(_) => Outcome::Delivered,
                Err(e) if e.is_permanent() => Outcome::Rejected,
                Err(_) => Outcome::Retry,
            })
        })
        .await
        .unwrap_or(Outcome::Retry)
    }
}

fn unquoted(body: &str) -> &str {
    static QUOTE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?im)^\s*(?:>|on .+ wrote:|.*\d{4}.+написал|--+\s*(?:original message|forwarded message|пересланное сообщение|исходное сообщение)|__+\s*$)").unwrap()
    });
    QUOTE.split(body).next().unwrap_or_default().trim()
}

fn actions(label: &str, body: &str) -> Vec<Action> {
    use Action::*;
    use Command::*;
    let text = unquoted(body);
    let lower = text.to_lowercase();
    let has = |word: &str| lower.contains(word);
    let mut result = vec![];
    if label == "Settings" {
        if has("текущие") {
            return vec![User(Settings)];
        }
        result.push(User(Subscribe(text.replace(['\n', '\r'], ""))));
        if has("включить уведомления") {
            result.push(User(Notifications(true)))
        } else if has("выключить уведомления") {
            result.push(User(Notifications(false)))
        }
        if has("включить отображение времени занятий") {
            result.push(User(LessonTime(true)))
        } else if has("выключить отображение времени занятий") {
            result.push(User(LessonTime(false)))
        }
        if has("календарь") {
            result.push(CalendarLinks)
        }
        if has("сбросить параметры отправки") {
            result.push(User(Clear))
        }
    } else if has("нагрузк") && (has("excel") || has("файл")) {
        result.push(File(Report::Excel((!has("все месяц")).then(today))))
    } else {
        if has("текущ") {
            result.push(User(Week(today(), false)))
        }
        if has("следующ") {
            result.push(User(Week(today(), true)))
        }
        if result.is_empty() {
            result.push(Text(
                "Не удалось распознать ваш запрос\nВозможно вы сделали орфографическую ошибку"
                    .into(),
            ))
        }
    }
    result
}

fn body(message: &mail_parser::Message<'_>) -> String {
    static HTML: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#"(?i)<(?:blockquote|hr\b|div\s+(?:class=["']gmail_quote|id=["'](?:appendonsend|divRplyFwdMsg)))"#).unwrap()
    });
    if let Some(part) = message.text_part(0)
        && part.is_text_html()
    {
        let html = part.text_contents().unwrap_or_default();
        return mail_parser::decoders::html::html_to_text(
            HTML.split(html).next().unwrap_or_default(),
        );
    }
    message.body_text(0).unwrap_or_default().into_owned()
}

// Text MIME parts have already undergone charset conversion in contents().
// Decode only the transfer encoding so lesson::read validates the original bytes.
fn csv_bytes<'a>(
    raw: &'a [u8],
    part: &mail_parser::MessagePart<'_>,
) -> Result<std::borrow::Cow<'a, [u8]>> {
    use mail_parser::{
        Encoding,
        decoders::{base64::base64_decode, quoted_printable::quoted_printable_decode},
    };
    ensure!(!part.is_encoding_problem, "invalid CSV transfer encoding");
    let bytes = raw
        .get(part.offset_body as usize..part.offset_end as usize)
        .context("invalid CSV MIME offsets")?;
    Ok(match part.encoding {
        Encoding::None => bytes.into(),
        Encoding::Base64 => base64_decode(bytes).context("invalid CSV base64")?.into(),
        Encoding::QuotedPrintable => quoted_printable_decode(bytes)
            .context("invalid CSV quoted-printable")?
            .into(),
    })
}

async fn import(
    store: &Store,
    msg: &mail_parser::Message<'_>,
    policy: &CsvPolicy,
    source: (CsvInbox, u32),
) -> Result<()> {
    // The label is taken from UID SEARCH on Gmail, never from a MIME header.
    let rows = msg
        .header("X-Timetable-Rows")
        .map(|v| -> Result<usize> {
            Ok(v.as_text()
                .context("invalid control count")?
                .trim()
                .parse()?)
        })
        .transpose()?;
    match policy {
        CsvPolicy::Sender(sender) => {
            ensure!(
                address(msg)?.eq_ignore_ascii_case(sender),
                "unexpected CSV sender"
            );
            ensure!(rows.is_some(), "missing control count");
        }
        CsvPolicy::GmailLabel(expected) => {
            ensure!(
                msg.attachments().count() == *expected,
                "incomplete Gmail export"
            );
        }
    }
    let id = msg.message_id().context("missing Message-ID")?;
    let dir = crate::telemetry::sync("csv.tempdir", tempfile::tempdir)?;
    let mut files = vec![];
    for (n, part) in msg.attachments().enumerate() {
        ensure!(
            part.attachment_name()
                .is_some_and(|s| s.to_lowercase().ends_with(".csv")),
            "unexpected attachment"
        );
        let path = dir.path().join(format!("{n}.csv"));
        crate::telemetry::request(
            "csv.attachment",
            tokio::fs::write(&path, csv_bytes(&msg.raw_message, part)?),
        )
        .await?;
        files.push(path.to_str().context("invalid temp path")?.to_owned());
    }
    let attachments = files.len();
    crate::telemetry::number("attachments", attachments as i64);
    let changed = store
        .import_snapshot(id.into(), rows, files, crate::schedule::now(), Some(source))
        .await?;
    crate::telemetry::measure("csv.cleanup", || drop(dir));
    let snapshot = store.active.load();
    crate::telemetry::number("schedule_version", snapshot.version);
    crate::telemetry::number("rows", snapshot.lessons.len() as i64);
    crate::telemetry::tag("changed", if changed { "true" } else { "false" });
    tracing::info!(
        event = "schedule_import",
        platform = "email",
        changed,
        attachments,
        schedule_version = snapshot.version,
        rows = snapshot.lessons.len(),
        "Schedule processed"
    );
    Ok(())
}

fn address<'a>(msg: &'a mail_parser::Message<'_>) -> Result<&'a str> {
    msg.from()
        .and_then(|a| a.first())
        .and_then(|a| a.address())
        .context("missing sender")
}

async fn process_csv(
    store: &Store,
    policy: &CsvPolicy,
    raw: &[u8],
    source: (CsvInbox, u32),
) -> Result<()> {
    let msg = crate::telemetry::sync("mail.parse", || {
        MessageParser::default().parse(raw).context("invalid MIME")
    })?;
    import(store, &msg, policy, source).await
}

impl Bot {
    async fn process_mail(&self, label: &str, raw: &[u8]) -> Result<()> {
        let msg = crate::telemetry::sync("mail.parse", || {
            MessageParser::default().parse(raw).context("invalid MIME")
        })?;
        let sender = address(&msg)?;
        if sender.eq_ignore_ascii_case(&self.mail.user) || msg.header("Auto-Submitted").is_some() {
            return Ok(());
        }
        let input = crate::telemetry::measure("mail.body", || body(&msg));
        let actions = crate::telemetry::measure("command.parse", || actions(label, &input));
        let request = logging::Request::new();
        let commands = actions
            .iter()
            .map(Action::label)
            .collect::<Vec<_>>()
            .join(",");
        request.received("email", sender, Some(sender), &commands, unquoted(&input));
        let result: Result<()> = async {
            let reply = self
                .store
                .respond(&self.root, "email", sender, actions)
                .await?;
            ensure!(
                matches!(
                    self.mail
                        .send(sender, msg.subject().unwrap_or_default(), reply)
                        .await,
                    Outcome::Delivered
                ),
                "mail delivery failed"
            );
            Ok(())
        }
        .await;
        request.finish("email", sender, Some(sender), result.is_ok());
        result
    }

    pub(super) async fn mailbox(&self) -> Result<()> {
        loop {
            let started = std::time::SystemTime::now();
            if self.poll_mail().await.is_err() {
                crate::telemetry::poll_error("imap.poll", started)
            }
            sleep(Duration::from_secs(60)).await
        }
    }

    async fn poll_mail(&self) -> Result<()> {
        let account = self.mail.clone();
        let started = std::time::SystemTime::now();
        let (session, validity) = spawn_blocking(move || -> Result<_> {
            let tls = native_tls::TlsConnector::new()?;
            let stream = std::net::TcpStream::connect((account.imap.as_str(), 993))?;
            stream.set_read_timeout(Some(Duration::from_secs(30)))?;
            stream.set_write_timeout(Some(Duration::from_secs(30)))?;
            let mut client = imap::Client::new(tls.connect(&account.imap, stream)?);
            client.read_greeting()?;
            let mut session = client
                .login(account.user, account.password)
                .map_err(|(e, _)| e)?;
            let validity = session.select("INBOX")?.uid_validity;
            Ok((session, validity))
        })
        .await?
        .inspect_err(|_| crate::telemetry::poll_error("imap.connect", started))?;
        if started.elapsed().is_ok_and(|d| d >= Duration::from_secs(5)) {
            drop(crate::telemetry::elapsed("imap.connect", started));
        }
        self.poll_inbox(session, validity).await
    }

    async fn poll_inbox<T: std::io::Read + std::io::Write + Send + 'static>(
        &self,
        mut session: imap::Session<T>,
        validity: Option<u32>,
    ) -> Result<()> {
        for label in ["CSV files", "Settings", "Send"] {
            let started = std::time::SystemTime::now();
            let (s, mut ids) = spawn_blocking(move || -> Result<_> {
                let mut ids: Vec<_> = session
                    .uid_search(format!("UNSEEN X-GM-LABELS \"{label}\""))?
                    .into_iter()
                    .collect();
                ids.sort_unstable();
                Ok((session, ids))
            })
            .await?
            .inspect_err(|_| crate::telemetry::poll_error("imap.search", started))?;
            session = s;
            let inbox = if label == "CSV files" && !ids.is_empty() {
                let Some(validity) = validity else {
                    crate::telemetry::poll_error("imap.uid_validity", started);
                    continue;
                };
                let inbox = CsvInbox {
                    mailbox: format!("{}@{}", self.mail.user, self.mail.imap),
                    validity,
                };
                let last = inbox.clone().last_uid(&self.store.db).await?;
                // Include equality to acknowledge a commit interrupted before STORE.
                ids.retain(|uid| *uid >= last);
                Some(inbox)
            } else {
                None
            };
            if !ids.is_empty() {
                let _guard = crate::telemetry::elapsed("imap.search", started).attach();
                crate::telemetry::number("messages", ids.len() as i64);
                crate::telemetry::tag("label", label);
            }
            for uid in ids {
                let name = if inbox.is_some() {
                    "schedule.import"
                } else {
                    "email.request"
                };
                session = crate::telemetry::request(name, async {
                    crate::telemetry::tag("platform", "email");
                    let (s, raw) =
                        crate::telemetry::blocking("imap.fetch", move || -> Result<_> {
                            let data = session.uid_fetch(uid.to_string(), "(BODY.PEEK[])")?;
                            let bytes = data.iter().find_map(|f| f.body()).map(<[u8]>::to_vec);
                            Ok((session, bytes))
                        })
                        .await?;
                    session = s;
                    let Some(raw) = raw else {
                        tracing::warn!(label, uid, "Missing message body");
                        crate::telemetry::failed();
                        return Ok(session);
                    };
                    let result = if let Some(inbox) = &inbox {
                        process_csv(&self.store, &self.mail.policy, &raw, (inbox.clone(), uid))
                            .await
                    } else {
                        self.process_mail(label, &raw).await
                    };
                    if result.is_err() {
                        if inbox.is_some() {
                            tracing::warn!(
                                event = "schedule_import",
                                platform = "email",
                                uid,
                                result = "failed",
                                "Schedule import failed, message left unread"
                            );
                        } else {
                            tracing::warn!(label, uid, "Message left unread");
                        }
                        crate::telemetry::failed();
                        return Ok(session);
                    }
                    crate::telemetry::blocking("imap.ack", move || -> Result<_> {
                        session.uid_store(uid.to_string(), r"+FLAGS.SILENT (\Seen)")?;
                        Ok(session)
                    })
                    .await
                })
                .await?;
            }
        }
        let started = std::time::SystemTime::now();
        spawn_blocking(move || session.logout())
            .await?
            .inspect_err(|_| crate::telemetry::poll_error("imap.logout", started))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(uid: u32) -> (CsvInbox, u32) {
        (
            CsvInbox {
                mailbox: "fixture".into(),
                validity: 1,
            },
            uid,
        )
    }
    #[test]
    fn mail_ignores_quoted_commands() {
        for quoted in [
            "> сбросить параметры отправки",
            "On Wed wrote:\nсбросить параметры отправки",
            "---- Original Message ----\nсбросить параметры отправки",
        ] {
            let text = format!("А101\nвыключить уведомления\n{quoted}");
            assert!(matches!(
                actions("Settings", &text).as_slice(),
                [
                    Action::User(Command::Subscribe(_)),
                    Action::User(Command::Notifications(false))
                ]
            ));
        }
        let raw = "From: demo@example.org\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<p>Текущая</p><blockquote>следующая</blockquote>";
        let msg = MessageParser::default().parse(raw.as_bytes()).unwrap();
        assert!(matches!(
            actions("Send", &body(&msg)).as_slice(),
            [Action::User(Command::Week(_, false))]
        ));
        assert_eq!(actions("Send", "текущая и следующая").len(), 2);
    }

    #[tokio::test]
    async fn text_csv_preserves_windows_1251() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(crate::Database::open(dir.path().into()).await?).await?;
        let header = "Group;Date;Les;Subg;Name;Subj_type;Themas;Subject;Aud";
        for (i, (charset, encoding, data)) in [
            ("", "base64", "R3JvdXA7RGF0ZTtMZXM7U3ViZztOYW1lO1N1YmpfdHlwZTtUaGVtYXM7U3ViamVjdDtBdWQK\r\nwCAxMDE7NS0wMi0yMDI0OzE7MDvP5fLw7uIgzy7PLjvLyjs7wOvj5eHw4Dsg4PPkLiAxMgo=".to_owned()),
            ("; charset=windows-1251", "quoted-printable", format!("{header}\r\nA;5-02-2024;1;0;;LK;;=C0=EB=E3=E5=E1=F0=E0;12")),
            ("", "8bit", format!("{header}\r\nA;5-02-2024;1;0;;LK;;Алгебра;12")),
        ].into_iter().enumerate() {
            let raw = format!("Message-ID: <text{i}@example.org>\r\nContent-Type: multipart/mixed; boundary=test\r\n\r\n--test\r\nContent-Type: text/csv{charset}\r\nContent-Disposition: attachment; filename=1.csv\r\nContent-Transfer-Encoding: {encoding}\r\n\r\n{data}\r\n--test--\r\n");
            let bytes = encoding_rs::WINDOWS_1251.encode(&raw).0;
            process_csv(&store, &CsvPolicy::GmailLabel(1), &bytes, source(i as u32+1)).await?;
            assert_eq!(store.active.load().lessons[0].subject, "Алгебра");
        }
        Ok(())
    }

    #[tokio::test]
    async fn gmail_label_checks_the_whole_export_without_custom_headers() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(crate::Database::open(dir.path().into()).await?).await?;
        let mut raw = b"Message-ID: <legacy@example.org>\r\nFrom: demo@example.org\r\nContent-Type: multipart/mixed; boundary=test\r\n\r\n".to_vec();
        for n in 0..3 {
            raw.extend_from_slice(format!("--test\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"{n}.csv\"\r\n\r\n").as_bytes());
            raw.extend_from_slice(
                &encoding_rs::WINDOWS_1251
                    .encode(include_str!("../../integration/lessons.csv"))
                    .0,
            );
            raw.extend_from_slice(b"\r\n");
        }
        raw.extend_from_slice(b"--test--\r\n");
        let msg = MessageParser::default().parse(&raw).unwrap();
        assert!(
            import(
                &store,
                &msg,
                &CsvPolicy::Sender("demo@example.org".into()),
                source(1)
            )
            .await
            .is_err()
        );
        assert!(
            import(&store, &msg, &CsvPolicy::GmailLabel(4), source(1))
                .await
                .is_err()
        );
        let bad = [b"X-Timetable-Rows: 17\r\n".as_slice(), &raw].concat();
        let incomplete = MessageParser::default().parse(&bad).unwrap();
        assert!(
            import(&store, &incomplete, &CsvPolicy::GmailLabel(3), source(1))
                .await
                .is_err()
        );
        assert_eq!(store.active.load().version, 0);
        import(&store, &msg, &CsvPolicy::GmailLabel(3), source(1)).await?;
        assert_eq!(store.active.load().lessons.len(), 18);
        Ok(())
    }

    #[tokio::test]
    async fn mime_count_sender_and_replay() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(crate::Database::open(dir.path().into()).await?).await?;
        for (sender, count, ok) in [
            ("other@example.org", 6, false),
            ("demo@example.org", 5, false),
            ("demo@example.org", 6, true),
            ("demo@example.org", 6, true),
        ] {
            let mut raw=format!("Message-ID: <fixture@example.org>\r\nFrom: demo@example.org\r\nX-Timetable-Rows: {count}\r\nContent-Type: multipart/mixed; boundary=test\r\n\r\n--test\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"../sample.csv\"\r\n\r\n").into_bytes();
            raw.extend_from_slice(
                &encoding_rs::WINDOWS_1251
                    .encode(include_str!("../../integration/lessons.csv"))
                    .0,
            );
            raw.extend_from_slice(b"\r\n--test--\r\n");
            let msg = MessageParser::default().parse(&raw).unwrap();
            let res = import(&store, &msg, &CsvPolicy::Sender(sender.into()), source(1)).await;
            assert_eq!(res.is_ok(), ok, "{res:?}");
            assert_eq!(store.active.load().version, i64::from(ok));
        }
        store
            .respond(
                dir.path(),
                "email",
                "demo@example.org",
                actions("Settings", "А101"),
            )
            .await?;
        let r = store
            .respond(
                dir.path(),
                "email",
                "demo@example.org",
                actions("Send", "текущая следующая"),
            )
            .await?;
        assert!(r.html);
        assert_eq!(r.parts.len(), 2);
        Ok(())
    }
}

#[cfg(test)]
#[path = "mail_tests.rs"]
mod inbox_tests;
