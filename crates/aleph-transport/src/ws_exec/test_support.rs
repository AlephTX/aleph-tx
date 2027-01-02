//! In-memory [`WsFramingDriver`] for deterministic tests (works with paused Tokio time).
use super::{WsFrame, WsFrameStream, WsFramingDriver};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::{Semaphore, mpsc};

/// Server half of one fake connection.
pub struct ServerConn {
    pub rx: mpsc::UnboundedReceiver<String>,
    pub tx: mpsc::UnboundedSender<WsFrame>,
}

impl ServerConn {
    pub async fn recv(&mut self) -> String {
        self.rx.recv().await.expect("client closed")
    }

    pub fn reply(&self, text: impl Into<String>) {
        let _ = self.tx.send(WsFrame::Text(text.into()));
    }
}

pub struct FakeDriver {
    conns_tx: mpsc::UnboundedSender<ServerConn>,
    /// Number of upcoming connect attempts that fail.
    pub fail_connects: Arc<AtomicUsize>,
    /// When set, every write waits for one permit after the frame reached the server.
    pub write_gate: Option<Arc<Semaphore>>,
    /// When set, every ping waits for one permit before completing.
    pub ping_gate: Option<Arc<Semaphore>>,
}

pub fn fake_driver() -> (FakeDriver, mpsc::UnboundedReceiver<ServerConn>) {
    let (conns_tx, conns_rx) = mpsc::unbounded_channel();
    (
        FakeDriver {
            conns_tx,
            fail_connects: Arc::new(AtomicUsize::new(0)),
            write_gate: None,
            ping_gate: None,
        },
        conns_rx,
    )
}

struct FakeStream {
    to_server: mpsc::UnboundedSender<String>,
    from_server: mpsc::UnboundedReceiver<WsFrame>,
    write_gate: Option<Arc<Semaphore>>,
    ping_gate: Option<Arc<Semaphore>>,
}

#[async_trait]
impl WsFrameStream for FakeStream {
    async fn send_text(&mut self, text: String) -> Result<()> {
        self.to_server
            .send(text)
            .map_err(|_| anyhow!("server gone"))?;
        if let Some(gate) = &self.write_gate {
            gate.acquire()
                .await
                .map_err(|_| anyhow!("gate closed"))?
                .forget();
        }
        Ok(())
    }

    async fn send_ping(&mut self, _payload: Vec<u8>) -> Result<()> {
        if let Some(gate) = &self.ping_gate {
            gate.acquire()
                .await
                .map_err(|_| anyhow!("gate closed"))?
                .forget();
        }
        Ok(())
    }

    async fn next_frame(&mut self) -> Result<Option<WsFrame>> {
        Ok(self.from_server.recv().await)
    }

    async fn close_gracefully(&mut self) -> Result<()> {
        Ok(())
    }
}

#[async_trait]
impl WsFramingDriver for FakeDriver {
    async fn connect(&self, _url: &str) -> Result<Box<dyn WsFrameStream>> {
        if self.fail_connects.load(Ordering::SeqCst) > 0 {
            self.fail_connects.fetch_sub(1, Ordering::SeqCst);
            return Err(anyhow!("synthetic connect failure"));
        }
        let (to_server, rx) = mpsc::unbounded_channel();
        let (tx, from_server) = mpsc::unbounded_channel();
        self.conns_tx
            .send(ServerConn { rx, tx })
            .map_err(|_| anyhow!("test dropped"))?;
        Ok(Box::new(FakeStream {
            to_server,
            from_server,
            write_gate: self.write_gate.clone(),
            ping_gate: self.ping_gate.clone(),
        }))
    }
}
