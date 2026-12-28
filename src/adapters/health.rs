use crate::{Store, database};
use anyhow::{Result, ensure};
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

async fn age(store: &Store) -> Result<i64> {
    let active = store.active.clone();
    store.db.run(move |conn| {
        database::check_current(conn)?;
        let version = active.load().version;
        ensure!(version > 0, "missing snapshot");
        let seconds = conn.query_row(
            "SELECT unixepoch()-unixepoch(created_at) FROM versions JOIN active ON versions.id=active.version WHERE versions.id=?",
            [version], |row| row.get::<_,i64>(0))?;
        ensure!(seconds >= 0, "invalid snapshot time");
        Ok(seconds)
    }).await
}

async fn respond(store: &Store, mut socket: TcpStream) -> Result<()> {
    let started = std::time::SystemTime::now();
    let mut buffer = [0; 1024];
    let mut n = 0;
    while !buffer[..n].windows(4).any(|s| s == b"\r\n\r\n") {
        let read = socket.read(&mut buffer[n..]).await?;
        ensure!(read > 0, "invalid request");
        n += read;
    }
    let (status, body) = if !buffer.starts_with(b"GET /ready HTTP/1.") {
        ("404 Not Found", String::new())
    } else if let Ok(seconds) = age(store).await {
        ("200 OK", seconds.to_string())
    } else {
        crate::telemetry::poll_error("health.ready", started);
        ("503 Service Unavailable", String::new())
    };
    socket
        .write_all(
            format!(
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await?;
    Ok(())
}

pub(super) async fn bind(store: &Store) -> Result<Option<TcpListener>> {
    let Ok(port) = std::env::var("TIMETABLE_HEALTH_PORT") else {
        return Ok(None);
    };
    let listener = TcpListener::bind(("127.0.0.1", port.parse::<u16>()?)).await?;
    // Refuse to start polling on an unseeded production volume.
    age(store).await?;
    Ok(Some(listener))
}

pub(super) async fn listen(store: &Store, listener: Option<TcpListener>) -> Result<()> {
    let Some(listener) = listener else {
        return std::future::pending().await;
    };
    loop {
        let (socket, _) = listener.accept().await?;
        let started = std::time::SystemTime::now();
        if !matches!(
            timeout(Duration::from_secs(2), respond(store, socket)).await,
            Ok(Ok(()))
        ) {
            crate::telemetry::poll_error("health.connection", started);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    async fn probe(store: &Store) -> Result<String> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let mut client = TcpStream::connect(listener.local_addr()?).await?;
        client
            .write_all(b"GET /ready HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await?;
        respond(store, listener.accept().await?.0).await?;
        let mut result = String::new();
        client.read_to_string(&mut result).await?;
        Ok(result)
    }
    #[tokio::test]
    async fn readiness_tracks_loaded_snapshot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(database::Database::open(dir.path().into()).await?).await?;
        assert!(probe(&store).await?.starts_with("HTTP/1.1 503"));
        let path = dir.path().join("input.csv");
        std::fs::write(
            &path,
            encoding_rs::WINDOWS_1251
                .encode(include_str!("../../integration/lessons.csv"))
                .0,
        )?;
        store
            .import("test".into(), 6, vec![path.display().to_string()])
            .await?;
        assert!(probe(&store).await?.starts_with("HTTP/1.1 200"));
        store
            .db
            .run(|c| {
                c.execute("DELETE FROM active", [])?;
                Ok(())
            })
            .await?;
        assert!(probe(&store).await?.starts_with("HTTP/1.1 503"));
        Ok(())
    }
}
