use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const REGISTRY: &str = "version: 1
sites:
  - id: acme
    name: Acme
    domain: acme-widgets.com
    topics: [general]
    language: en
    methods:
      - type: url_pattern
        max_query_terms: 0
";

#[tokio::test]
async fn fetch_cli_blocks_ssrf_targets_without_connecting() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = hits.clone();

    let server = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            hits_srv.fetch_add(1, Ordering::Relaxed);
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 17\r\nConnection: close\r\n\r\nSECRET-LOCAL-DATA",
                )
                .await;
        }
    });

    let dir = std::env::temp_dir().join(format!("magnet-security-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("registry.yaml"), REGISTRY).unwrap();

    let targets = [
        format!("http://127.0.0.1:{}/secret", addr.port()),
        format!("http://[::1]:{}/secret", addr.port()),
        format!("http://localhost:{}/secret", addr.port()),
        format!("http://localhost.:{}/secret", addr.port()),
        "http://169.254.169.254/latest/meta-data/".to_string(),
        "http://[::ffff:127.0.0.1]/".to_string(),
        "http://[::ffff:169.254.169.254]/".to_string(),
        "http://[fdaa::1]/".to_string(),
        "http://100.64.0.1/".to_string(),
        "http://0.0.0.0/".to_string(),
        "http://db.internal/".to_string(),
        "file:///etc/passwd".to_string(),
    ];

    for target in &targets {
        let out = Command::new(env!("CARGO_BIN_EXE_magnet"))
            .current_dir(&dir)
            .args(["fetch", target])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success(),
            "expected fetch to block {target}, got stdout={stdout} stderr={stderr}"
        );
        assert!(
            !stdout.contains("SECRET-LOCAL-DATA") && !stderr.contains("SECRET-LOCAL-DATA"),
            "leaked local response for {target}"
        );
    }

    assert_eq!(
        hits.load(Ordering::Relaxed),
        0,
        "SSRF target must never receive a TCP connection"
    );
    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}
