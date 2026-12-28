//! A local HTTP server that follows a script, for the API clients.

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

/// Answers each request with the next `(status, body)`, SSE when 200, and records the request
/// head (lowercased) and body (null when there is none).
pub async fn fake_api(replies: Vec<(u16, String)>) -> (String, mpsc::UnboundedReceiver<(String, Value)>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        for (status, reply) in replies {
            let (mut s, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let body = loop {
                let mut chunk = [0u8; 8192];
                let n = s.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                if let Some(h) = text.find("\r\n\r\n") {
                    let len: usize = text[..h]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse().unwrap())
                        })
                        .unwrap_or(0);
                    if buf.len() >= h + 4 + len {
                        break buf[h + 4..h + 4 + len].to_vec();
                    }
                }
            };
            let text = String::from_utf8_lossy(&buf).to_string();
            let request_head = text[..text.find("\r\n\r\n").unwrap()].to_ascii_lowercase();
            let body = if body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&body).unwrap()
            };
            tx.send((request_head, body)).unwrap();
            let head = if status == 200 {
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n".to_string()
            } else {
                format!(
                    "HTTP/1.1 {status} Busy\r\nContent-Type: application/json\r\nRetry-After: 0\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    reply.len()
                )
            };
            s.write_all(head.as_bytes()).await.unwrap();
            s.write_all(reply.as_bytes()).await.unwrap();
            s.shutdown().await.unwrap();
        }
    });
    (url, rx)
}
