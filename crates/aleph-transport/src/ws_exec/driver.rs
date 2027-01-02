//! Default `tokio-tungstenite` framing driver (`rustls-tls-webpki-roots` + `TCP_NODELAY`).

use super::{WsFrame, WsFrameStream, WsFramingDriver};
use anyhow::{Context, Result};
use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config, tungstenite::Message,
};

/// Default event-driven `tokio-tungstenite` driver (`rustls-tls-webpki-roots` + `TCP_NODELAY`).
#[derive(Debug, Default, Clone, Copy)]
pub struct TungsteniteDriver;

struct TungsteniteStream {
    inner: WebSocketStream<MaybeTlsStream<TcpStream>>,
}

#[async_trait]
impl WsFrameStream for TungsteniteStream {
    async fn send_text(&mut self, text: String) -> Result<()> {
        self.inner.send(Message::Text(text.into())).await?;
        Ok(())
    }

    async fn send_ping(&mut self, payload: Vec<u8>) -> Result<()> {
        self.inner.send(Message::Ping(payload.into())).await?;
        Ok(())
    }

    async fn next_frame(&mut self) -> Result<Option<WsFrame>> {
        match self.inner.next().await {
            None => Ok(None),
            Some(Ok(msg)) => match msg {
                Message::Text(text) => Ok(Some(WsFrame::Text(text.as_str().to_owned()))),
                Message::Binary(bin) => Ok(Some(WsFrame::Binary(bin.to_vec()))),
                Message::Ping(p) => Ok(Some(WsFrame::Ping(p.to_vec()))),
                Message::Pong(p) => Ok(Some(WsFrame::Pong(p.to_vec()))),
                Message::Close(frame) => {
                    Ok(Some(WsFrame::Close(frame.map(|f| f.reason.to_string()))))
                }
                Message::Frame(_) => Ok(Some(WsFrame::Pong(Vec::new()))),
            },
            Some(Err(err)) => Err(err.into()),
        }
    }

    async fn close_gracefully(&mut self) -> Result<()> {
        self.inner.close(None).await?;
        Ok(())
    }
}

#[async_trait]
impl WsFramingDriver for TungsteniteDriver {
    async fn connect(&self, url: &str) -> Result<Box<dyn WsFrameStream>> {
        // `disable_nagle = true` sets `TCP_NODELAY` on the underlying `TcpStream`.
        let (stream, _) = connect_async_with_config(url, None, true)
            .await
            .with_context(|| format!("WS connect failed for {url}"))?;
        Ok(Box::new(TungsteniteStream { inner: stream }))
    }
}
