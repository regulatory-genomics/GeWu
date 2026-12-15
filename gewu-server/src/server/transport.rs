use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
use futures::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tracing::{info, warn};

use super::{ServerMessage, ServerState, drive_connection};

/// Maximum accepted inbound TCP line length. Larger lines (and lines that
/// never terminate within this budget) are rejected with an error frame
/// instead of being buffered without bound.
pub const MAX_LINE_BYTES: usize = 1024 * 1024;

/// Handle a single WebSocket connection.
pub(super) async fn handle_ws_connection(
    stream: TcpStream,
    peer: SocketAddr,
    state: Arc<ServerState>,
) -> Result<()> {
    // Cap inbound messages instead of relying on tungstenite's 64 MB default.
    let mut config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
    config.max_message_size = Some(MAX_LINE_BYTES);
    config.max_frame_size = Some(MAX_LINE_BYTES);
    let ws = tokio_tungstenite::accept_async_with_config(stream, Some(config))
        .await
        .context("WebSocket handshake failed")?;
    info!("WebSocket client connected: {}", peer);
    let (mut sink, mut ws_stream) = ws.split();

    let (out_tx, mut out_rx) = mpsc::channel::<String>(256);
    let (in_tx, in_rx) = mpsc::channel::<String>(64);

    // Writer task: drains `out_rx` into the WebSocket sink.
    let writer = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if sink.send(WsMessage::text(msg)).await.is_err() {
                break;
            }
        }
    });

    // Reader task: pushes incoming text frames into `in_tx`.
    let reader = tokio::spawn(async move {
        while let Some(Ok(msg)) = ws_stream.next().await {
            match msg {
                WsMessage::Text(text) => {
                    if in_tx.send(text.to_string()).await.is_err() {
                        break;
                    }
                }
                WsMessage::Close(_) => break,
                _ => {}
            }
        }
    });

    let result = drive_connection(state, in_rx, out_tx).await;

    reader.abort();
    let _ = reader.await;
    let _ = writer.await;
    if let Err(e) = &result {
        warn!("WebSocket client {} error: {}", peer, e);
    } else {
        info!("WebSocket client disconnected: {}", peer);
    }
    result
}

/// Handle a single TCP connection (newline-delimited JSON).
pub(super) async fn handle_tcp_connection(
    stream: TcpStream,
    peer: SocketAddr,
    state: Arc<ServerState>,
) -> Result<()> {
    info!("TCP client connected: {}", peer);
    let (reader_half, mut writer_half) = stream.into_split();

    let (out_tx, mut out_rx) = mpsc::channel::<String>(256);
    let (in_tx, in_rx) = mpsc::channel::<String>(64);

    // Writer task: drains `out_rx` into the TCP stream.
    let writer = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if writer_half.write_all(msg.as_bytes()).await.is_err()
                || writer_half.write_all(b"\n").await.is_err()
                || writer_half.flush().await.is_err()
            {
                break;
            }
        }
    });

    // Reader task: pushes validated lines into `in_tx`, answering protocol
    // violations (over-long lines, invalid UTF-8) with an error frame so
    // the client learns why its line was dropped and can keep talking.
    let err_tx = out_tx.clone();
    let reader = tokio::spawn(tcp_reader(reader_half, in_tx, err_tx));

    let result = drive_connection(state, in_rx, out_tx).await;

    reader.abort();
    let _ = writer.await;
    if let Err(e) = &result {
        warn!("TCP client {} error: {}", peer, e);
    } else {
        info!("TCP client disconnected: {}", peer);
    }
    result
}

/// Read newline-delimited lines from `stream`, enforcing [`MAX_LINE_BYTES`]
/// and UTF-8 validity.
///
/// Valid lines are forwarded on `in_tx`. Over-long lines and lines that are
/// not valid UTF-8 are answered with an error frame on `err_tx` and skipped;
/// the stream keeps reading, so a bad line no longer kills the connection
/// and no line can buffer without bound.
async fn tcp_reader<R: AsyncRead + Unpin>(
    mut stream: R,
    in_tx: mpsc::Sender<String>,
    err_tx: mpsc::Sender<String>,
) {
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    let mut chunk = [0u8; 8192];
    // Set while the bytes of an over-long line are being discarded up to
    // (and including) its terminating newline.
    let mut discarding = false;

    let line_too_long = || {
        ServerMessage::Error {
            id: None,
            error: format!(
                "line exceeds the maximum of {} bytes; skipped",
                MAX_LINE_BYTES
            ),
            details: None,
        }
        .to_line()
    };

    loop {
        // Deliver complete buffered lines.
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let line = buf.drain(..=pos).collect::<Vec<u8>>();
            let line = &line[..line.len() - 1]; // strip '\n'
            let line = line.strip_suffix(b"\r").unwrap_or(line); // tolerate CRLF
            if discarding {
                // Reached the end of an over-long line: resume normal reads.
                discarding = false;
                continue;
            }
            if line.len() > MAX_LINE_BYTES {
                if err_tx.send(line_too_long()).await.is_err() {
                    return;
                }
                continue;
            }
            match String::from_utf8(line.to_vec()) {
                Ok(text) => {
                    if in_tx.send(text).await.is_err() {
                        return;
                    }
                }
                Err(_) => {
                    let msg = ServerMessage::Error {
                        id: None,
                        error: "line is not valid UTF-8; skipped".to_string(),
                        details: None,
                    }
                    .to_line();
                    if err_tx.send(msg).await.is_err() {
                        return;
                    }
                }
            }
        }
        if discarding {
            buf.clear();
        }

        match stream.read(&mut chunk).await {
            Ok(0) => return, // EOF
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                // Enforce the cap between newlines. When the pending bytes
                // exceed the limit with no newline in sight, drop them and
                // keep discarding until the line ends (the error frame is
                // sent once, here). When a newline is already buffered,
                // leave the data alone: the delivery loop will reject the
                // over-long line and keep any following lines intact.
                if !discarding && buf.len() > MAX_LINE_BYTES && !buf.contains(&b'\n') {
                    discarding = true;
                    buf.clear();
                    if err_tx.send(line_too_long()).await.is_err() {
                        return;
                    }
                }
            }
            Err(e) => {
                warn!("TCP read error: {}", e);
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn tcp_reader_skips_invalid_utf8_and_keeps_reading() {
        let (mut client, server) = tokio::io::duplex(65_536);
        let (in_tx, mut in_rx) = mpsc::channel::<String>(16);
        let (err_tx, mut err_rx) = mpsc::channel::<String>(16);
        tokio::spawn(tcp_reader(server, in_tx, err_tx));

        client
            .write_all(b"{\"id\":1,\"op\":\"ping\"}\n")
            .await
            .unwrap();
        client.write_all(b"\xff\xfe bad\n").await.unwrap();
        client
            .write_all(b"{\"id\":2,\"op\":\"ping\"}\n")
            .await
            .unwrap();

        let good = in_rx.recv().await.unwrap();
        assert!(good.contains("\"id\":1"), "{good}");
        let err = err_rx.recv().await.unwrap();
        assert!(err.contains("UTF-8"), "{err}");
        // The connection is still usable after the bad line.
        let good2 = in_rx.recv().await.unwrap();
        assert!(good2.contains("\"id\":2"), "{good2}");
    }

    #[tokio::test]
    async fn tcp_reader_rejects_overlong_lines_and_keeps_reading() {
        let (mut client, server) = tokio::io::duplex(65_536);
        let (in_tx, mut in_rx) = mpsc::channel::<String>(16);
        let (err_tx, mut err_rx) = mpsc::channel::<String>(16);
        tokio::spawn(tcp_reader(server, in_tx, err_tx));

        // A line far over the cap, written in pieces, then a normal line.
        let pad = vec![b'x'; MAX_LINE_BYTES + 4096];
        client.write_all(&pad).await.unwrap();
        client.write_all(b"\n").await.unwrap();
        client
            .write_all(b"{\"id\":2,\"op\":\"ping\"}\n")
            .await
            .unwrap();

        let err = err_rx.recv().await.unwrap();
        assert!(err.contains("maximum"), "{err}");
        let good = in_rx.recv().await.unwrap();
        assert!(good.contains("\"id\":2"), "{good}");
        // Exactly one error frame for the one bad line.
        assert!(err_rx.try_recv().is_err());
    }
}
