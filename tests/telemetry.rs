use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    process::Command,
    time::Duration,
};

#[test]
fn cli_correlates_json_with_otlp_and_survives_unavailable_exporter() {
    let dir = tempfile::tempdir().unwrap();
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/v1/traces", socket.local_addr().unwrap());
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_timetablebot"))
            .env("TIMETABLE_DATA_DIR", dir.path())
            .env("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", &endpoint)
            .output()
            .unwrap()
    };
    let server = std::thread::spawn(move || {
        socket.set_nonblocking(true).unwrap();
        let start = std::time::Instant::now();
        let mut client = loop {
            if let Ok((conn, _)) = socket.accept() {
                break conn;
            }
            assert!(start.elapsed() < Duration::from_secs(8));
            std::thread::sleep(Duration::from_millis(10));
        };
        client
            .set_read_timeout(Some(Duration::from_secs(4)))
            .unwrap();
        let mut input = BufReader::new(&client);
        let mut size = 0;
        for line in input.by_ref().lines() {
            let line = line.unwrap().to_lowercase();
            if line.is_empty() {
                break;
            }
            if let Some(len) = line.strip_prefix("content-length: ") {
                size = len.parse().unwrap();
            }
        }
        let mut body = vec![0; size];
        input.read_exact(&mut body).unwrap();
        client
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
        body
    });
    let result = run();
    assert!(result.status.success(), "{:?}", result);
    let bytes = server.join().unwrap();
    let log: serde_json::Value =
        serde_json::from_slice(result.stderr.split(|b| *b == b'\n').next().unwrap()).unwrap();
    for (field, size) in [("trace_id", 16), ("span_id", 8)] {
        let id = log[field].as_str().unwrap();
        assert_eq!(id.len(), size * 2);
        let raw: Vec<u8> = (0..size)
            .map(|i| u8::from_str_radix(&id[i * 2..i * 2 + 2], 16).unwrap())
            .collect();
        assert!(bytes.windows(size).any(|v| v == raw));
    }
    let body = String::from_utf8_lossy(&bytes);
    assert!(body.contains("cli.request") && body.contains("sqlite.execute"));
    assert!(!body.contains(dir.path().to_str().unwrap()));
    assert!(run().status.success());
}
