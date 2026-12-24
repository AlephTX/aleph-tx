use super::private_ws::{
    ArcusPrivateWsConfig, PrivateChannel, PrivateWsCmd, PrivateWsEvent, queue_manual_get,
};
use anyhow::Result;
use futures::SinkExt;
use serde::Serialize;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config, tungstenite::Message,
};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SubscribeMessage<'a> {
    #[serde(rename = "type")]
    msg_type: &'static str,
    channel: &'static str,
    /// Verified live in Phase 0A: Arcus private `subscribe` uses `"id": "<address>"` + `"accountIndex"`.
    id: &'a str,
    account_index: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    market: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    n_fills: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot: Option<bool>,
}

pub(super) fn build_subscribe_messages(cfg: &ArcusPrivateWsConfig) -> Result<Vec<String>> {
    let mut out = Vec::with_capacity(cfg.channels.len());
    for &ch in &cfg.channels {
        let msg = match ch {
            PrivateChannel::Orders => SubscribeMessage {
                msg_type: "subscribe",
                channel: ch.as_str(),
                id: &cfg.address,
                account_index: cfg.account_index,
                market: cfg.market.as_deref(),
                n_fills: None,
                snapshot: None,
            },
            PrivateChannel::UserFills => SubscribeMessage {
                msg_type: "subscribe",
                channel: ch.as_str(),
                id: &cfg.address,
                account_index: cfg.account_index,
                market: cfg.market.as_deref(),
                n_fills: cfg.n_fills,
                snapshot: (!cfg.fills_snapshot).then_some(false),
            },
            PrivateChannel::Positions | PrivateChannel::Account => SubscribeMessage {
                msg_type: "subscribe",
                channel: ch.as_str(),
                id: &cfg.address,
                account_index: cfg.account_index,
                market: None,
                n_fills: None,
                snapshot: None,
            },
        };
        out.push(serde_json::to_string(&msg)?);
    }
    Ok(out)
}

pub(super) const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const WS_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

pub(super) type PrivateWsStream = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

pub(super) enum ConnectOutcome {
    Connected(Box<PrivateWsStream>),
    Failed(String),
    Shutdown,
}

pub(super) async fn connect_cancelable(
    endpoint_url: &str,
    cmd_rx: &mut mpsc::Receiver<PrivateWsCmd>,
    event_tx: &mpsc::Sender<PrivateWsEvent>,
    queued_gets: &mut Vec<Option<String>>,
) -> ConnectOutcome {
    let connect_fut = tokio::time::timeout(
        WS_CONNECT_TIMEOUT,
        connect_async_with_config(endpoint_url, None, true),
    );
    tokio::pin!(connect_fut);
    loop {
        tokio::select! {
            biased;
            _ = event_tx.closed() => return ConnectOutcome::Shutdown,
            cmd = cmd_rx.recv() => match cmd {
                Some(PrivateWsCmd::GetOrders { market }) => queue_manual_get(queued_gets, market),
                Some(PrivateWsCmd::Shutdown) | None => return ConnectOutcome::Shutdown,
            },
            res = &mut connect_fut => {
                return match res {
                    Ok(Ok((ws, _))) => ConnectOutcome::Connected(Box::new(ws)),
                    Ok(Err(err)) => ConnectOutcome::Failed(format!("WS connect failed: {err}")),
                    Err(_) => ConnectOutcome::Failed("WS connect timed out".to_owned()),
                };
            }
        }
    }
}

pub(super) async fn ws_send_bounded<S>(
    ws: &mut S,
    msg: Message,
    label: &str,
) -> std::result::Result<(), String>
where
    S: futures::Sink<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    match tokio::time::timeout(WS_WRITE_TIMEOUT, ws.send(msg)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(format!("{label} failed: {err}")),
        Err(_) => Err(format!("{label} timed out")),
    }
}

pub(super) async fn ws_close_bounded(ws: &mut PrivateWsStream) {
    let _ = tokio::time::timeout(WS_CLOSE_TIMEOUT, ws.close(None)).await;
}
