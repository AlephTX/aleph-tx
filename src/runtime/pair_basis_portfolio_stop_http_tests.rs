//! Loopback-only transport exercise. No live adapter, account or listening
//! address is configurable. The independent server ledger records actual
//! received attempts. Timing here cannot establish exchange capacity.
use super::*;
use std::net::SocketAddr;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const TARGET: usize = 30; // First Arcus primary. Both venue buckets are exercised.
const POOL_WAIT_MS: u64 = 60;
type Snapshot = Arc<Vec<Decimal>>;
type Cache = BTreeMap<(&'static str, bool), (Instant, Snapshot)>;

#[derive(Clone, Copy, PartialEq)]
enum Run {
    Regression,
    Exercise,
}

struct Exchange {
    fault: Fault,
    positions: Vec<Decimal>,
    received: Vec<(Instant, String)>,
    stop: Option<Instant>,
    pool_ready_at: Option<Instant>,
    target_hits: usize,
    terminal: Option<VenueOrderResult>,
}

impl Exchange {
    fn pool(&mut self, index: usize, now: Instant) -> (u16, String) {
        assert!(index >= TARGET && index.is_multiple_of(2));
        if !self.fault.pool_probe() {
            return (
                200,
                serde_json::to_string(&((index - TARGET) / 2, 100, Some(0_u64))).unwrap(),
            );
        }
        // Emulate the venue's relative delay, starting after the first 15 slots.
        assert!(self.stop.is_some());
        let ready = *self
            .pool_ready_at
            .get_or_insert(now + Duration::from_millis(POOL_WAIT_MS));
        let empty = self.fault == Fault::PoolStillEmpty || now < ready;
        let used = if empty { 100 } else { (index - TARGET) / 2 };
        let next_ms = Some(if empty { POOL_WAIT_MS } else { 0 });
        (200, serde_json::to_string(&(used, 100, next_ms)).unwrap())
    }

    // No real identifiers or signed payloads. Even a disconnected response
    // leaves a committed, independently observable change on the server.
    fn handle(&mut self, path: &str) -> (u16, String) {
        let now = Instant::now();
        self.received.push((now, path.to_string()));
        let mut parts = path.split('/');
        let kind = parts.next().unwrap();
        if kind == "background" {
            return (200, "[]".into());
        }
        if kind == "pool" {
            return self.pool(parts.next().unwrap().parse().unwrap(), now);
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
        if kind == "open-orders" {
            // No mutation is allowed on this endpoint, including a cancel.
            return (200, "[]".into());
        }
        assert_eq!(kind, "order");
        let index: usize = parts.next().unwrap().parse().unwrap();
        let qty = d(parts.next().unwrap());
        let cid = parts.next().unwrap();
        let price = d(parts.next().unwrap());
        let fault = if index == TARGET {
            self.target_hits += 1;
            match self.fault {
                Fault::PartialRechecked if self.target_hits == 1 => Fault::PartialFill,
                Fault::PartialRechecked => Fault::Normal,
                other => other,
            }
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
            Fault::RateLimitAfterFill => (429, "limited".into()),
            Fault::TimeoutThenProven => (408, String::new()),
            _ => (200, size.to_string()),
        }
    }
}

async fn serve_one(socket: TcpStream, state: Arc<Mutex<Exchange>>) {
    let mut socket = BufReader::new(socket);
    let mut first = String::new();
    socket.read_line(&mut first).await.unwrap();
    let mut request = first.split_whitespace();
    let method = request.next().unwrap();
    let path = request.next().unwrap().strip_prefix('/').unwrap();
    // Assert the actual wire method independently of the scenario labels.
    if path.starts_with("order/") || path.starts_with("cancel/") {
        assert_eq!(method, "POST");
    } else {
        assert_eq!(method, "GET");
    }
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
    run: Run,
    probe: bool,
    start: Instant,
    requests: Mutex<Vec<(Instant, String)>>,
    books: Mutex<Vec<(Instant, usize)>>,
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
    async fn new(fault: Fault, run: Run) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        assert!(addr.ip().is_loopback());
        let server = Arc::new(Mutex::new(Exchange {
            fault,
            positions: (0..76)
                .map(|i| if i % 2 == 0 { d("0.40") } else { d("-0.40") })
                .collect(),
            received: vec![],
            stop: None,
            pool_ready_at: None,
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
            run,
            probe: fault.pool_probe() || fault == Fault::PartialRechecked,
            start: Instant::now(),
            requests: Mutex::default(),
            books: Mutex::default(),
            server,
            cache: Mutex::default(),
            task,
        }
    }
    pub(super) fn mark_stop(&self, time: Instant) {
        if self.run == Run::Exercise {
            assert!(time.duration_since(self.start) >= Duration::from_secs(60));
        }
        assert!(self.server.lock().unwrap().stop.replace(time).is_none());
    }
    pub(super) fn note_book(&self, index: usize) {
        if self.probe && index >= TARGET {
            self.books.lock().unwrap().push((Instant::now(), index));
        }
    }
    pub(super) async fn order_pool(&self, index: usize) -> Result<ShutdownOrderPool> {
        let (used, cap, next_available_ms) = self
            .request(format!("pool/{index}"))
            .send()
            .await?
            .error_for_status()?
            .json::<(u64, u64, Option<u64>)>()
            .await?;
        Ok(ShutdownOrderPool {
            used,
            cap,
            next_available_ms,
        })
    }
    fn request(&self, path: String) -> reqwest::RequestBuilder {
        let url = format!("http://{}/{path}", self.addr);
        let call = if path.starts_with("order/") || path.starts_with("cancel/") {
            self.client.post(url)
        } else {
            self.client.get(url)
        };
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
    pub(super) fn observed_position(
        &self,
        index: usize,
        venue: VenueKind,
        w: ShutdownObservationWindow,
    ) -> Option<Decimal> {
        let cache = self.cache.try_lock().ok()?;
        let (listing, orders) = cache.get(&(venue.as_str(), true))?;
        let (account, positions) = cache.get(&(venue.as_str(), false))?;
        if *listing != w.list_fence
            || *account != w.account_fence
            || !orders.is_empty()
            || positions.len() != 76
        {
            return None;
        }
        positions.get(index).copied()
    }
    pub(super) async fn verify_no_orders(
        &self,
        index: usize,
        venue: VenueKind,
        fence: Instant,
    ) -> Result<()> {
        let key = (venue.as_str(), true);
        if let Some((previous, data)) = self.cache.lock().unwrap().get(&key) {
            ensure!(*previous <= fence);
            if *previous == fence {
                ensure!(
                    data.is_empty(),
                    "a cancel cannot act as the read-only probe"
                );
                return Ok(());
            }
        }
        let orders = self
            .request(format!("open-orders/{index}"))
            .send()
            .await?
            .error_for_status()?
            .json::<Vec<Decimal>>()
            .await?;
        ensure!(orders.is_empty());
        self.cache
            .lock()
            .unwrap()
            .insert(key, (fence, Arc::new(orders)));
        Ok(())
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
                ensure!(positions.len() == 76, "a read-only probe cannot cancel");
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
    fn check_pool(&self, ledger: &Exchange, attempts: &[(Instant, String)]) {
        let probes: Vec<_> = ledger
            .received
            .iter()
            .enumerate()
            .filter_map(|(i, (at, path))| {
                path.strip_prefix("pool/")
                    .map(|index| (i, *at, index.parse::<usize>().unwrap()))
            })
            .collect();
        if ledger.fault == Fault::PartialRechecked {
            let calls = &ledger.received;
            assert_eq!(probes.len(), 24);
            assert_eq!((probes[0].2, probes[1].2), (TARGET, TARGET));
            for (ofs, &(_, _, idx)) in probes[2..].iter().enumerate() {
                assert_eq!(idx, TARGET + 2 * (ofs + 1));
            }
            let hit: Vec<_> = calls
                .iter()
                .enumerate()
                .filter_map(|(i, (_, p))| {
                    (p.starts_with("order/30/") || p.starts_with("order/31/")).then_some(i)
                })
                .collect();
            assert_eq!(hit.len(), 4);
            assert!(hit[1] < probes[1].0 && probes[1].0 < hit[2]);
            let mut accounts = Vec::new();
            for (t, p) in &calls[hit[1] + 1..hit[2]] {
                if let Some(index) = p.strip_prefix("account/") {
                    accounts.push((*t, index));
                }
            }
            assert!(
                accounts.iter().any(|(_, id)| *id == "30")
                    && accounts.iter().any(|(_, id)| *id == "31")
            );
            let later = probes[1]
                .1
                .max(accounts.iter().map(|(at, _)| *at).max().unwrap());
            let books = self.books.lock().unwrap();
            let before = calls[hit[2]].0;
            for idx in [TARGET, TARGET + 1] {
                assert!(
                    books
                        .iter()
                        .any(|(ts, book)| *book == idx && *ts >= later && *ts < before)
                );
            }
            return;
        }
        if !ledger.fault.pool_probe() {
            // Even a healthy matched Arcus pair needs one pre-dispatch
            // snapshot. A write-side 429 prevents the next pool probe.
            assert_eq!(
                probes.len(),
                if matches!(ledger.fault, Fault::RateLimit | Fault::RateLimitAfterFill) {
                    1
                } else {
                    23
                }
            );
            for (offset, &(_, _, index)) in probes.iter().enumerate() {
                assert_eq!(index, TARGET + 2 * offset);
            }
            return;
        }
        let recovered = ledger.fault == Fault::PoolRecovered;
        assert_eq!(probes.len(), if recovered { 24 } else { 2 });
        assert_eq!((probes[0].2, probes[1].2), (TARGET, TARGET));
        let due = ledger.pool_ready_at.unwrap();
        assert!(due >= probes[0].1 + Duration::from_millis(POOL_WAIT_MS));
        // Check when the client actually attempted the retry. A slow loopback
        // response or a scheduler stall on the server must not hide early I/O.
        let retry = attempts
            .iter()
            .filter(|(_, p)| p.starts_with("pool/"))
            .nth(1)
            .unwrap();
        assert!(retry.0 >= due && probes[1].1 >= due);
        let books = self.books.lock().unwrap();
        if !recovered {
            assert!(
                books.is_empty(),
                "no new Arcus pair while quota is exhausted"
            );
            return;
        }
        for (offset, &(_, _, index)) in probes[2..].iter().enumerate() {
            assert_eq!(index, TARGET + 2 * (offset + 1));
        }
        let order = format!("order/{TARGET}/");
        let sent = attempts
            .iter()
            .find(|(_, p)| p.starts_with(&order))
            .unwrap()
            .0;
        let mut snapshots = Vec::new();
        let mut last_snapshot = probes[1].1;
        for (at, path) in &ledger.received[probes[1].0 + 1..] {
            if *at > sent {
                break;
            }
            if let Some(index) = path.strip_prefix("account/") {
                snapshots.push(index.parse::<usize>().unwrap());
                last_snapshot = *at;
            }
        }
        snapshots.sort_unstable();
        assert_eq!(snapshots, [TARGET, TARGET + 1]);
        for leg in [TARGET, TARGET + 1] {
            let first_book = books.iter().find(|(_, index)| *index == leg).unwrap().0;
            assert!(last_snapshot <= first_book && first_book <= sent);
        }
    }
    fn report(&self, clean: usize, writes: usize, last: Duration, done: Duration) {
        let ledger = self.server.lock().unwrap();
        let stop = ledger.stop.unwrap();
        let attempts = self.requests.lock().unwrap();
        // Compare the full client/server multiset including duplicates.
        let mut sent: Vec<_> = attempts.iter().map(|(_, p)| p).collect();
        let mut received: Vec<_> = ledger.received.iter().map(|(_, p)| p).collect();
        sent.sort_unstable();
        received.sort_unstable();
        assert_eq!(sent, received);
        self.check_pool(&ledger, &attempts);
        let blocked = ledger.fault == Fault::PoolStillEmpty;
        assert_eq!(
            ledger.target_hits,
            usize::from(!blocked) + usize::from(ledger.fault == Fault::PartialRechecked)
        );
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
        let sweeps = if blocked { 5 } else { 6 };
        let limited = matches!(ledger.fault, Fault::RateLimit | Fault::RateLimitAfterFill);
        assert_eq!(count("cancel/") + count("open-orders/"), sweeps);
        assert_eq!(count("open-orders/"), usize::from(limited));
        if limited {
            let start = ledger
                .received
                .iter()
                .position(|(_, path)| path.starts_with("order/30/"))
                .unwrap();
            let after = &ledger.received[start + 1..];
            // One listing and one account read per domain. Projecting
            // the 22 unsubmitted markets adds no HTTP request.
            assert_eq!(after.len(), 6);
            assert_eq!(count("account/"), 6);
            assert!(after.iter().all(|(_, path)| !path.starts_with("order/")
                && !path.starts_with("pool/")
                && !path.starts_with("lookup/")));
            assert!(after.iter().all(|(_, path)| {
                !path.strip_prefix("cancel/").is_some_and(|index| {
                    let i = index.parse::<usize>().unwrap();
                    i >= TARGET && i.is_multiple_of(2)
                })
            }));
            let probe = after
                .iter()
                .position(|(_, path)| path == "open-orders/30")
                .unwrap();
            assert!(
                after[probe + 1..]
                    .iter()
                    .any(|(_, path)| path == "account/30")
            );
        }
        assert!(count("account/") >= sweeps);
        assert_eq!(
            count("background/"),
            if self.run == Run::Exercise { 49 } else { 0 }
        );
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
        match ledger.fault {
            Fault::RateLimit => assert_eq!((clean, writes, residual), (15, 31, 46)),
            Fault::RateLimitAfterFill => assert_eq!((clean, writes, residual), (15, 31, 45)),
            Fault::PoolStillEmpty => assert_eq!((clean, writes, residual), (15, 30, 46)),
            Fault::PoolRecovered => assert_eq!((clean, writes, residual), (38, 76, 0)),
            Fault::PartialRechecked => assert_eq!((clean, writes, residual), (38, 78, 0)),
            _ => assert_eq!(
                residual == 0,
                ledger.fault == Fault::Normal || ledger.fault.proven()
            ),
        }
        if self.run == Run::Regression {
            return;
        }
        eprintln!(
            "exercise_only case={:?} requests={} background=49 writes={writes} verified={clean} residual_legs={residual} pool_probes={} lookups={} target_hits={} last_us={} done_us={} matched=true",
            ledger.fault,
            sent.len(),
            count("pool/"),
            count("lookup/"),
            ledger.target_hits,
            last.as_micros(),
            done.as_micros()
        );
    }
}

#[tokio::test]
async fn loopback_stop_pool_recovery_does_not_retry_a_throttled_submission() {
    for fault in [
        Fault::PoolRecovered,
        Fault::PartialRechecked,
        Fault::PoolStillEmpty,
        Fault::RateLimit,
        Fault::RateLimitAfterFill,
    ] {
        let lab = Arc::new(Lab::new(fault, Run::Regression).await);
        let (clean, writes, last, done) = trial(fault, TARGET, Some(lab.clone())).await;
        lab.report(clean, writes, last, done);
    }
}

// All loopback scenarios observe the same real 60 s pre-window. The background
// count is synthetic. Never submit these results as observed venue trials.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "isolated loopback stop exercise with a wall-clock 60 s pre-window"]
async fn controlled_http_stop_five_cases() {
    let mut labs = vec![];
    for fault in [
        Fault::Normal,
        Fault::LostAfterFill,
        Fault::RateLimit,
        Fault::RateLimitAfterFill,
        Fault::Timeout,
        Fault::PartialFill,
        Fault::LostThenProven,
        Fault::TimeoutThenProven,
        Fault::PoolRecovered,
        Fault::PartialRechecked,
        Fault::PoolStillEmpty,
    ] {
        labs.push((fault, Arc::new(Lab::new(fault, Run::Exercise).await)));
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
