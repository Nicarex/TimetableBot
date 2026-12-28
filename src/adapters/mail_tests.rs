use super::*;
use std::io::{Cursor, Read, Write};
use std::sync::{Arc, Mutex};

fn export(id: &str, csv: &str) -> Vec<u8> {
    let mut raw = format!("Message-ID: <{id}@example.org>\r\nContent-Type: multipart/mixed; boundary=test\r\n\r\n--test\r\nContent-Type: application/octet-stream\r\nContent-Disposition: attachment; filename=\"data.csv\"\r\n\r\n").into_bytes();
    raw.extend_from_slice(&encoding_rs::WINDOWS_1251.encode(csv).0);
    raw.extend_from_slice(b"\r\n--test--\r\n");
    raw
}

const CSV: &str = include_str!("../../integration/lessons.csv");

struct MockMail {
    replies: Cursor<Vec<u8>>,
    commands: Arc<Mutex<Vec<u8>>>,
}

impl Read for MockMail {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.replies.read(buf)
    }
}

impl Write for MockMail {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.commands.lock().unwrap().write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn bad_export_does_not_block_next_uid_in_same_poll() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let bot = Bot {
        store: Store::open(crate::Database::open(dir.path().into()).await?).await?,
        root: dir.path().into(),
        mail: Account {
            imap: "example.org".into(),
            user: "fixture".into(),
            password: String::new(),
            policy: CsvPolicy::GmailLabel(1),
            smtp: SmtpTransport::builder_dangerous("localhost").build(),
        },
        http: reqwest::Client::new(),
        pacing: Default::default(),
        telegram: String::new(),
        vk: String::new(),
        group: 0,
        discord: String::new(),
    };
    let mut replies = b"a1 OK login\r\n* SEARCH 2 1\r\na2 OK search\r\n".to_vec();
    for (uid, raw) in [(1, export("bad", "broken")), (2, export("good", CSV))] {
        write!(
            replies,
            "* {uid} FETCH (UID {uid} BODY[] {{{}}}\r\n",
            raw.len()
        )?;
        replies.extend(raw);
        write!(replies, ")\r\na{} OK fetch\r\n", uid + 2)?;
    }
    replies.extend_from_slice(
        b"a5 OK store\r\n* SEARCH\r\na6 OK search\r\n* SEARCH\r\na7 OK search\r\na8 OK logout\r\n",
    );
    let commands = Arc::new(Mutex::new(Vec::new()));
    let stream = MockMail {
        replies: Cursor::new(replies),
        commands: commands.clone(),
    };
    let session = imap::Client::new(stream)
        .login("fixture", "fixture")
        .map_err(|(err, _)| err)?;
    bot.poll_inbox(session, Some(1)).await?;
    let commands = String::from_utf8(commands.lock().unwrap().clone())?;
    assert!(commands.contains("a3 UID FETCH 1"));
    assert!(commands.contains("a4 UID FETCH 2"));
    assert!(commands.contains(r"a5 UID STORE 2 +FLAGS.SILENT (\Seen)"));
    assert_eq!(commands.matches("UID STORE").count(), 1);
    assert_eq!(bot.store.active.load().lessons.len(), 6);
    Ok(())
}

#[tokio::test]
async fn csv_cursor_survives_restart_and_ignores_stale_retry() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let policy = CsvPolicy::GmailLabel(1);
    let inbox = CsvInbox {
        mailbox: "fixture".into(),
        validity: 1,
    };
    let store = Store::open(crate::Database::open(dir.path().into()).await?).await?;
    process_csv(&store, &policy, &export("first", CSV), (inbox.clone(), 1)).await?;
    assert!(
        process_csv(
            &store,
            &policy,
            &export("bad", "broken"),
            (inbox.clone(), 2)
        )
        .await
        .is_err()
    );
    assert_eq!(inbox.clone().last_uid(&store.db).await?, 1);
    process_csv(&store, &policy, &export("same", CSV), (inbox.clone(), 3)).await?;
    drop(store);

    let store = Store::open(crate::Database::open(dir.path().into()).await?).await?;
    let different = export("bad", &CSV.replace("Алгебра", "Физика"));
    process_csv(&store, &policy, &different, (inbox.clone(), 2)).await?;
    process_csv(&store, &policy, &export("first", CSV), (inbox.clone(), 5)).await?;
    assert_eq!(store.active.load().version, 1);
    assert_eq!(inbox.clone().last_uid(&store.db).await?, 3);
    let reset = CsvInbox {
        validity: 2,
        ..inbox
    };
    process_csv(&store, &policy, &different, (reset, 1)).await?;
    assert_eq!(store.active.load().version, 2);
    Ok(())
}
