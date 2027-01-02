//! Local `tokio_tungstenite` mock WebSocket server for deterministic FMEA tests.

use futures::{SinkExt, StreamExt};
use serde_json::Value;
use std::{future::Future, net::SocketAddr, sync::Arc};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

/// Real local `tokio_tungstenite` WebSocket server for deterministic FMEA tests.
pub struct MockWsServer {
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl MockWsServer {
    pub async fn start<F, Fut>(handler: F) -> Self
    where
        F: Fn(usize, WebSocketStream<TcpStream>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local mock WS listener");
        let addr = listener.local_addr().expect("mock WS listener local_addr");
        let handler = Arc::new(handler);
        let task = tokio::spawn(async move {
            let mut conn_idx = 0usize;
            while let Ok((stream, _)) = listener.accept().await {
                let _ = stream.set_nodelay(true);
                let idx = conn_idx;
                conn_idx += 1;
                let h = Arc::clone(&handler);
                tokio::spawn(async move {
                    if let Ok(ws) = accept_async(stream).await {
                        h(idx, ws).await;
                    }
                });
            }
        });
        Self { addr, task }
    }

    pub fn ws_url(&self) -> String {
        format!("ws://{}", self.addr)
    }
}

impl Drop for MockWsServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub async fn recv_json(ws: &mut WebSocketStream<TcpStream>) -> Option<Value> {
    while let Some(Ok(msg)) = ws.next().await {
        match msg {
            Message::Text(txt) => return serde_json::from_str(txt.as_str()).ok(),
            Message::Ping(p) => {
                let _ = ws.send(Message::Pong(p)).await;
            }
            Message::Close(_) => return None,
            _ => {}
        }
    }
    None
}

pub async fn send_json(ws: &mut WebSocketStream<TcpStream>, val: &Value) {
    let _ = ws.send(Message::Text(val.to_string().into())).await;
}
