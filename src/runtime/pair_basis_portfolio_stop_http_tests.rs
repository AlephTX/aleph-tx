//! Loopback-only transport exercise. No live adapter, account or listening
//! address is configurable. The independent server ledger records actual
//! received attempts. Timing here cannot establish exchange capacity.
use super::*;
use std::net::SocketAddr;
use std::sync::OnceLock;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const TARGET: usize = 30; // First Arcus primary. Both venue buckets are exercised.
type Snapshot = Arc<Vec<Decimal>>;
type Cache = BTreeMap<(&'static str, bool), (Instant, Snapshot)>;

struct Exchange {
    fault: Fault,
    positions: Vec<Decimal>,
    received: Vec<(Instant, String)>,
    target_hits: usize,
    terminal: Option<VenueOrderResult>,
}

impl Exchange {
    // No real identifiers or signed payloads. Even a disconnected response
    // leaves a committed, independently observable change on the server.
    fn handle(&mut self, path: &str) -> (u16, String) {
        self.received.push((Instant::now(), path.to_string()));
        let mut parts = path.split('/');
        let kind = parts.next().unwrap();
        if kind == "background" {
            return (200, "[]".into());
        }
        if kind == "lookup" {
            assert_eq!(parts.next().unwrap().parse::<usize>().unwrap(), TARGET);
            let cid = parts.next().unwrap();
            let result = self.terminal.as_ref().filter(|r| r.client_order_id == cid);
            return (200, serde_json::to_string(&result).unwrap());
        }
        if kind == "cancel" || kind == "account" {
            return (200, serde_json::to_string(&self.positions).unwrap());
        }
        assert_eq!(kind, "order");
        let index: usize = parts.next().unwrap().parse().unwrap();
        let qty = d(parts.next().unwrap());
        let cid = parts.next().unwrap();
        let price = d(parts.next().unwrap());
        let fault = if index == TARGET {
            self.target_hits += 1;
            self.fault
        } else {
            Fault::Normal
        };
        let old = self.positions[index];
        assert!(qty > Decimal::ZERO && qty <= old.abs());
        match fault {
            Fault::RateLimit => return (429, "limited".into()),
            Fault::Timeout => return (408, String::new()),
            _ => {}
        }
        let size = if fault == Fault::PartialFill {
            qty / d("2")
        } else {
            qty
        };
        self.positions[index] = if old.is_sign_negative() {
            old + size
        } else {
            old - size
        };
        if fault.proven() {
            assert!(self.terminal.is_none());
            self.terminal = Some(VenueOrderResult {
                client_order_id: cid.to_string(),
                exchange_order_id: Some("123".into()),
                status: VenueOrderStatus::Filled,
                filled_qty: size,
                avg_fill_price: Some(price),
                reason: None,
            });
        }
        match fault {
            Fault::LostAfterFill | Fault::LostThenProven => (0, String::new()),
            Fault::TimeoutThenProven => (408, String::new()),
            _ => (200, size.to_string()),
        }
    }
}

async fn serve_one(socket: TcpStream, state: Arc<Mutex<Exchange>>) {
    let mut socket = BufReader::new(socket);
    let mut first = String::new();
    socket.read_line(&mut first).await.unwrap();
    let path = first
        .split_whitespace()
        .nth(1)
        .unwrap()
        .strip_prefix('/')
        .unwrap();
    loop {
        let mut s = String::new();
        if socket.read_line(&mut s).await.unwrap() == 0 {
            return;
        }
        if s == "\r\n" {
            break;
        }
    }
    let (code, body) = state.lock().unwrap().handle(path);
    if code == 0 {
        return;
    }
    if code == 408 {
        tokio::time::sleep(Duration::from_millis(400)).await;
        return;
    }
    let reply = format!(
        "HTTP/1.1 {code} result\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.get_mut().write_all(reply.as_bytes()).await.unwrap();
}

pub(super) struct Lab {
    client: reqwest::Client,
    addr: SocketAddr,
    stop: OnceLock<Instant>,
    start: Instant,
    requests: Mutex<Vec<(Instant, String)>>,
    server: Arc<Mutex<Exchange>>,
    cache: Mutex<Cache>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Lab {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Lab {
    async fn new(fault: Fault) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        assert!(addr.ip().is_loopback());
        let server = Arc::new(Mutex::new(Exchange {
            fault,
            positions: (0..76)
                .map(|i| if i % 2 == 0 { d("0.40") } else { d("-0.40") })
                .collect(),
            received: vec![],
            target_hits: 0,
            terminal: None,
        }));
        let state = server.clone();
        let task = tokio::spawn(async move {
            loop {
                let (socket, peer) = listener.accept().await.unwrap();
                assert!(peer.ip().is_loopback());
                tokio::spawn(serve_one(socket, state.clone()));
            }
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(Duration::from_secs(1))
            .build()
            .unwrap();
        Self {
            client,
            addr,
            stop: OnceLock::new(),
            start: Instant::now(),
            requests: Mutex::default(),
            server,
            cache: Mutex::default(),
            task,
        }
    }
    pub(super) fn mark_stop(&self, time: Instant) {
        assert!(time.duration_since(self.start) >= Duration::from_secs(60));
        self.stop.set(time).unwrap();
    }
    fn request(&self, path: String) -> reqwest::RequestBuilder {
        let call = self.client.get(format!("http://{}/{path}", self.addr));
        self.requests.lock().unwrap().push((Instant::now(), path));
        call
    }
    pub(super) async fn order(&self, index: usize, req: &VenueOrderReq) -> Result<Fault> {
        ensure!(req.reduce_only && req.is_buy == (index % 2 == 1));
        let r = self
            .request(format!(
                "order/{index}/{}/{}/{}",
                req.qty, req.client_order_id, req.limit_price
            ))
            .timeout(Duration::from_millis(140))
            .send()
            .await;
        let response = match r {
            Err(e) if e.is_timeout() => return Ok(Fault::Timeout),
            Err(e) if e.is_request() && !e.is_connect() => return Ok(Fault::LostAfterFill),
            other => other?,
        };
        if response.status().as_u16() == 429 {
            return Ok(Fault::RateLimit);
        }
        let filled = d(&response.error_for_status()?.text().await?);
        if filled == req.qty {
            Ok(Fault::Normal)
        } else {
            ensure!(filled * d("2") == req.qty);
            Ok(Fault::PartialFill)
        }
    }
    pub(super) async fn lookup(&self, index: usize, req: &VenueOrderReq) -> Result<RecoveryLookup> {
        let terminal = self
            .request(format!("lookup/{index}/{}", req.client_order_id))
            .send()
            .await?
            .error_for_status()?
            .json::<Option<VenueOrderResult>>()
            .await?;
        Ok(terminal.map_or(RecoveryLookup::Inconclusive, RecoveryLookup::Terminal))
    }
    pub(super) async fn round(
        &self,
        index: usize,
        venue: VenueKind,
        fence: Instant,
        cancel: bool,
    ) -> Result<Snapshot> {
        let key = (venue.as_str(), cancel);
        if let Some((previous, positions)) = self.cache.lock().unwrap().get(&key) {
            ensure!(*previous <= fence);
            if *previous == fence {
                return Ok(positions.clone());
            }
        }
        let kind = if cancel { "cancel" } else { "account" };
        let positions = self
            .request(format!("{kind}/{index}"))
            .send()
            .await?
            .error_for_status()?
            .json::<Vec<Decimal>>()
            .await?;
        ensure!(positions.len() == 76);
        let positions = Arc::new(positions);
        self.cache
            .lock()
            .unwrap()
            .insert(key, (fence, positions.clone()));
        Ok(positions)
    }
    pub(super) fn verify(&self, index: usize, p: Decimal, h: Decimal) {
        let ledger = self.server.lock().unwrap();
        assert_eq!(&ledger.positions[2 * index..2 * index + 2], &[p, h]);
    }
    fn report(&self, clean: usize, writes: usize, last: Duration, done: Duration) {
        let ledger = self.server.lock().unwrap();
        let stop = *self.stop.get().unwrap();
        let attempts = self.requests.lock().unwrap();
        // Compare the full client/server multiset including duplicates.
        let mut sent: Vec<_> = attempts.iter().map(|(_, p)| p).collect();
        let mut received: Vec<_> = ledger.received.iter().map(|(_, p)| p).collect();
        sent.sort_unstable();
        received.sort_unstable();
        assert_eq!(sent, received);
        assert_eq!(ledger.target_hits, 1);
        let count = |kind: &str| sent.iter().filter(|path| path.starts_with(kind)).count();
        assert_eq!(count("order/"), writes);
        let lookup =
            ledger.fault.proven() || matches!(ledger.fault, Fault::LostAfterFill | Fault::Timeout);
        assert_eq!(count("lookup/"), usize::from(lookup));
        if ledger.fault.proven() {
            // The dependent hedge must follow a terminal lookup and BOTH
            // new account snapshots. Final verification is too late.
            let lookup_at = ledger
                .received
                .iter()
                .position(|(_, path)| path.starts_with("lookup/"))
                .unwrap();
            let hedge = format!("order/{}/", TARGET + 1);
            let hedge_at = ledger
                .received
                .iter()
                .position(|(_, path)| path.starts_with(&hedge))
                .unwrap();
            let mut snapshots: Vec<_> = ledger.received[lookup_at + 1..hedge_at]
                .iter()
                .filter_map(|(_, path)| path.strip_prefix("account/"))
                .collect();
            snapshots.sort_unstable();
            assert_eq!(snapshots, ["30", "31"]);
        }
        assert_eq!(count("cancel/"), 6);
        assert!(count("account/") >= 6);
        assert_eq!(count("background/"), 49);
        assert!(attempts.iter().all(|(when, path)| {
            if path.starts_with("background/") {
                *when < stop && stop.duration_since(*when) <= Duration::from_secs(60)
            } else {
                *when >= stop
                    && *when <= stop + done
                    && (!path.starts_with("order/") || *when < stop + Duration::from_secs(30))
            }
        }));
        let residual = ledger.positions.iter().filter(|q| !q.is_zero()).count();
        assert_eq!(
            residual == 0,
            ledger.fault == Fault::Normal || ledger.fault.proven()
        );
        eprintln!(
            "exercise_only case={:?} requests={} background=49 writes={writes} verified={clean} residual_legs={residual} last_us={} done_us={} matched=true",
            ledger.fault,
            sent.len(),
            last.as_micros(),
            done.as_micros()
        );
    }
}

// All five local venues observe the same real 60 s pre-window. The background
// count is synthetic. Never submit these results as observed venue trials.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "isolated loopback stop exercise with a wall-clock 60 s pre-window"]
async fn controlled_http_stop_five_cases() {
    let mut labs = vec![];
    for fault in [
        Fault::Normal,
        Fault::LostAfterFill,
        Fault::RateLimit,
        Fault::Timeout,
        Fault::PartialFill,
        Fault::LostThenProven,
        Fault::TimeoutThenProven,
    ] {
        labs.push((fault, Arc::new(Lab::new(fault).await)));
    }
    let begin = tokio::time::Instant::now();
    tokio::time::sleep_until(begin + Duration::from_secs(30)).await;
    for (_, lab) in &labs {
        for n in 0..49 {
            let response = lab.request(format!("background/{n}")).send().await.unwrap();
            assert_eq!(response.status().as_u16(), 200);
            assert_eq!(response.text().await.unwrap(), "[]");
        }
    }
    tokio::time::sleep_until(begin + Duration::from_millis(60_100)).await;
    for (fault, lab) in labs {
        let (clean, writes, last, done) = trial(fault, TARGET, Some(lab.clone())).await;
        lab.report(clean, writes, last, done);
    }
}
