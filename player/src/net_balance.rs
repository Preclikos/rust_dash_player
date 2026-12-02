//! Several server addresses for the small API calls (manifest, licence):
//! spread them over every machine DNS names for the host, and step around one
//! that stops answering without playback noticing. The same rules the
//! BlackZone clients apply to their own calls (CLIENT_NETWORK_RULES.md R12).
//!
//! - One `reqwest::Client` per address, the host pinned to that IP
//!   (`resolve`), so the URL, `Host`, SNI and the certificate check stay on
//!   the host name and each machine keeps its own connection pool.
//! - The DNS list is kept 60 s and refreshed in the background; a failed
//!   refresh keeps the last good list for up to 24 h.
//! - Choice: two healthy addresses at random, the one with fewer calls in
//!   flight wins.
//! - A connect/TLS failure, or 2 other failures in a row (read timeout, reset,
//!   502, 504, 503 without `Retry-After`), put an address in quarantine:
//!   30 s, 60 s, 2 min, 4 min, at most 5 min. When it ends, a TCP connect to
//!   the address (no HTTP) decides whether it goes on trial: one real call at
//!   a time, whose success makes it healthy again.
//! - A failing call moves on to the next address at once: any method when
//!   nothing was sent (connect/TLS), only GET/HEAD after that.
//!
//! Cost: a host DNS names with ONE address (every storage/CDN host today)
//! goes out on the shared unpinned client exactly as before; only the 60 s
//! DNS check runs beside it. Segments never come here at all (`net.rs`).
//!
//! The state is process-wide, so a quarantine outlives one playback.
//! Time is `tokio::time::Instant`, so tests run on tokio's paused clock.

use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::future::Future;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use bytes::Bytes;
use reqwest::header::{HeaderMap, RETRY_AFTER};
use reqwest::{Client, ClientBuilder, Method, Request, StatusCode};
use tokio::net::TcpStream;
use tokio::time::{Duration, Instant};

/// How long a DNS answer is used before a background refresh.
pub const DNS_FRESH: Duration = Duration::from_secs(60);
/// How long the last good DNS answer is used while refreshes fail.
pub const DNS_STALE_MAX: Duration = Duration::from_secs(24 * 3600);
/// First quarantine; each further one doubles, up to [`QUARANTINE_MAX`].
pub const QUARANTINE_BASE: Duration = Duration::from_secs(30);
pub const QUARANTINE_MAX: Duration = Duration::from_secs(300);
/// Failures other than connect/TLS in a row that quarantine an address.
pub const FAILS_IN_A_ROW: u32 = 2;
/// The TCP check before an address goes on trial.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// Connect timeout per address when there is another one to move on to.
pub const MULTI_CONNECT_TIMEOUT: Duration = Duration::from_secs(4);

type BoxFut<T> = Pin<Box<dyn Future<Output = T> + Send>>;
/// `host`, `port` → the addresses DNS names for it.
pub type LookupFn = Arc<dyn Fn(String, u16) -> BoxFut<io::Result<Vec<SocketAddr>>> + Send + Sync>;
/// Can a TCP connection to the address be opened?
pub type ProbeFn = Arc<dyn Fn(SocketAddr) -> BoxFut<bool> + Send + Sync>;
/// The client settings of every pinned client, given the connect timeout.
pub type BuilderFn = Arc<dyn Fn(Duration) -> ClientBuilder + Send + Sync>;

/// The process-wide balancer `HttpClient` sends manifest and licence calls
/// through.
pub fn global() -> &'static Balancer {
    static B: OnceLock<Balancer> = OnceLock::new();
    B.get_or_init(|| {
        Balancer::new(
            crate::net::client_builder(crate::net::STALL_CONNECT_TIMEOUT)
                .build()
                .expect("reqwest client (balancer base)"),
            Arc::new(crate::net::client_builder),
        )
    })
}

/// How one use of an address went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The machine answered (2xx/3xx).
    Success,
    /// Nothing reached it: connect, TLS or connect timeout.
    ConnectFail,
    /// Read timeout, reset before the whole response, 502, 504, or 503
    /// without `Retry-After`.
    Fail,
    /// An answer that says nothing against the machine: a 4xx, 429, 500, a
    /// 503 with `Retry-After`. Counts like a success for its health.
    Neutral,
}

pub fn verdict_for_status(status: u16, headers: &HeaderMap) -> Verdict {
    match status {
        502 | 504 => Verdict::Fail,
        503 if !headers.contains_key(RETRY_AFTER) => Verdict::Fail,
        s if s < 400 => Verdict::Success,
        _ => Verdict::Neutral,
    }
}

pub fn verdict_for_error(e: &reqwest::Error) -> Verdict {
    if e.is_connect() {
        Verdict::ConnectFail
    } else if e.is_builder() || e.is_redirect() || e.is_status() || e.is_decode() {
        Verdict::Neutral
    } else {
        Verdict::Fail
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Healthy,
    Quarantined { until: Instant },
    /// The TCP check is running.
    Probing,
    /// One real call at a time; `busy` while it is out.
    Trial { busy: bool },
}

struct Addr {
    sa: SocketAddr,
    client: Client,
    connect_timeout: Duration,
    in_flight: Arc<AtomicUsize>,
    status: Status,
    /// Quarantines since the last success (sets the next one's length).
    level: u32,
    /// Non-connect failures in a row.
    streak: u32,
}

#[derive(Default)]
struct HostState {
    addrs: Vec<Addr>,
    resolved_at: Option<Instant>,
}

struct Host {
    name: String,
    port: u16,
    state: Mutex<HostState>,
    refreshing: AtomicBool,
}

#[derive(Clone)]
pub struct Balancer {
    inner: Arc<Inner>,
}

struct Inner {
    /// Unpinned: one-address hosts, IP literals, `localhost`, and hosts DNS
    /// cannot name.
    base: Client,
    make: BuilderFn,
    lookup: LookupFn,
    probe: ProbeFn,
    hosts: Mutex<HashMap<(String, u16), Arc<Host>>>,
}

/// A complete answer: status, headers and the whole body.
pub struct Full {
    pub status: StatusCode,
    #[allow(dead_code)]
    pub headers: HeaderMap,
    pub body: Bytes,
}

/// One address handed out for one call; dropping it unreported changes
/// nothing (and frees a trial slot).
pub struct Lease {
    host: Arc<Host>,
    sa: SocketAddr,
    client: Client,
    in_flight: Arc<AtomicUsize>,
    trial: bool,
    reported: bool,
}

impl Lease {
    #[cfg(test)]
    pub fn addr(&self) -> SocketAddr {
        self.sa
    }

    pub fn report(mut self, v: Verdict) {
        self.reported = true;
        report(&self.host, self.sa, v, self.trial);
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.in_flight.fetch_sub(1, Ordering::Relaxed);
        if self.trial && !self.reported {
            let mut st = self.host.state.lock().unwrap();
            if let Some(a) = st.addrs.iter_mut().find(|a| a.sa == self.sa) {
                if a.status == (Status::Trial { busy: true }) {
                    a.status = Status::Trial { busy: false };
                }
            }
        }
    }
}

impl Balancer {
    /// Production: system DNS and a real TCP probe.
    pub fn new(base: Client, make: BuilderFn) -> Self {
        let lookup: LookupFn = Arc::new(|host: String, port: u16| {
            Box::pin(async move {
                let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port)).await?.collect();
                Ok(addrs)
            })
        });
        let probe: ProbeFn = Arc::new(|sa| {
            Box::pin(async move {
                matches!(tokio::time::timeout(PROBE_TIMEOUT, TcpStream::connect(sa)).await, Ok(Ok(_)))
            })
        });
        Self::with(base, make, lookup, probe)
    }

    pub fn with(base: Client, make: BuilderFn, lookup: LookupFn, probe: ProbeFn) -> Self {
        Self {
            inner: Arc::new(Inner { base, make, lookup, probe, hosts: Mutex::new(HashMap::new()) }),
        }
    }

    /// Sends `req` over the host's addresses and reads the whole body; a body
    /// that breaks off counts against the address and a GET moves on.
    pub async fn send_full(&self, req: Request) -> reqwest::Result<Full> {
        let target = req
            .url()
            .host_str()
            .map(|h| h.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase())
            .zip(req.url().port_or_known_default());
        let host = match target {
            Some((h, port)) if h.parse::<IpAddr>().is_err() && h != "localhost" => self.host(&h, port).await,
            _ => None,
        };
        let Some(host) = host.filter(|h| h.state.lock().unwrap().addrs.len() > 1) else {
            return full(self.inner.base.execute(req).await?).await;
        };

        let moves_after_send = matches!(*req.method(), Method::GET | Method::HEAD);
        let mut pending = Some(req);
        let mut tried: Vec<SocketAddr> = Vec::new();
        let mut last: Option<reqwest::Result<Full>> = None;
        loop {
            let Some(cur) = pending.take() else {
                return last.expect("a call left before the request was used up");
            };
            let Some(lease) = self.pick(&host, &tried) else {
                return match last {
                    Some(r) => r,
                    None => full(self.inner.base.execute(cur).await?).await,
                };
            };
            tried.push(lease.sa);
            let sa = lease.sa;
            // A streamed body cannot be sent twice: then this is the only try.
            let spare = cur.try_clone();

            let resp = match lease.client.execute(cur).await {
                Ok(r) => r,
                Err(e) => {
                    let v = verdict_for_error(&e);
                    lease.report(v);
                    let move_on = v == Verdict::ConnectFail || (v == Verdict::Fail && moves_after_send);
                    if move_on && spare.is_some() {
                        log::debug!("[net] {}: {sa} failed ({v:?}), moving on", host.name);
                        pending = spare;
                        last = Some(Err(e));
                        continue;
                    }
                    return Err(e);
                }
            };
            let status = resp.status();
            let headers = resp.headers().clone();
            let v = verdict_for_status(status.as_u16(), &headers);
            match resp.bytes().await {
                Ok(body) => {
                    lease.report(v);
                    let answer = Full { status, headers, body };
                    if v == Verdict::Fail && moves_after_send && spare.is_some() {
                        log::debug!("[net] {}: {sa} answered {status}, moving on", host.name);
                        pending = spare;
                        last = Some(Ok(answer));
                        continue;
                    }
                    return Ok(answer);
                }
                Err(e) => {
                    lease.report(Verdict::Fail);
                    if moves_after_send && spare.is_some() {
                        pending = spare;
                        last = Some(Err(e));
                        continue;
                    }
                    return Err(e);
                }
            }
        }
    }

    /// An address for one call, not in `tried`. `None`: the host is not
    /// balanced (DNS cannot name it) or every address was tried.
    #[cfg(test)]
    pub async fn lease(&self, host: &str, port: u16, tried: &[SocketAddr]) -> Option<Lease> {
        let h = self.host(host, port).await?;
        self.pick(&h, tried)
    }

    /// The host's entry with a usable address list, resolving it when there
    /// is none yet. `None`: DNS cannot name it and no good list is left.
    async fn host(&self, name: &str, port: u16) -> Option<Arc<Host>> {
        let h = {
            let mut hosts = self.inner.hosts.lock().unwrap();
            hosts
                .entry((name.to_string(), port))
                .or_insert_with(|| {
                    Arc::new(Host {
                        name: name.to_string(),
                        port,
                        state: Mutex::new(HostState::default()),
                        refreshing: AtomicBool::new(false),
                    })
                })
                .clone()
        };
        let now = Instant::now();
        let age = h.state.lock().unwrap().resolved_at.map(|t| now.saturating_duration_since(t));
        match age {
            Some(a) if a < DNS_FRESH => Some(h),
            Some(a) if a < DNS_STALE_MAX => {
                if !h.refreshing.swap(true, Ordering::AcqRel) {
                    let me = self.clone();
                    let flag = Refreshing(h.clone());
                    tokio::spawn(async move {
                        me.resolve(&flag.0).await;
                        drop(flag);
                    });
                }
                Some(h)
            }
            _ => self.resolve(&h).await.then_some(h),
        }
    }

    /// Looks the host up and merges the answer into its list, keeping each
    /// known address's client and health. False when it has no usable list.
    async fn resolve(&self, h: &Arc<Host>) -> bool {
        let found = (self.inner.lookup)(h.name.clone(), h.port).await;
        let mut st = h.state.lock().unwrap();
        let mut fresh = match found {
            Ok(v) if !v.is_empty() => v,
            other => {
                if let Err(e) = &other {
                    log::debug!("[net] resolving {}: {e}", h.name);
                }
                let usable = st
                    .resolved_at
                    .is_some_and(|t| Instant::now().saturating_duration_since(t) < DNS_STALE_MAX);
                return usable && !st.addrs.is_empty();
            }
        };
        fresh.sort();
        fresh.dedup();
        let timeout = if fresh.len() > 1 { MULTI_CONNECT_TIMEOUT } else { crate::net::STALL_CONNECT_TIMEOUT };
        let before = st.addrs.len();
        let mut old: HashMap<SocketAddr, Addr> = st.addrs.drain(..).map(|a| (a.sa, a)).collect();
        let mut addrs = Vec::with_capacity(fresh.len());
        for sa in fresh {
            match old.remove(&sa) {
                Some(a) if a.connect_timeout == timeout => addrs.push(a),
                prev => {
                    // A one-address host goes out on the base client: no
                    // pinned client (and no pool) is built for it.
                    let client = if timeout == MULTI_CONNECT_TIMEOUT {
                        match (self.inner.make)(timeout).resolve(&h.name, sa).build() {
                            Ok(c) => c,
                            Err(e) => {
                                log::warn!("[net] client for {} at {sa}: {e}", h.name);
                                continue;
                            }
                        }
                    } else {
                        self.inner.base.clone()
                    };
                    let (status, level, streak) =
                        prev.map_or((Status::Healthy, 0, 0), |p| (p.status, p.level, p.streak));
                    addrs.push(Addr {
                        sa,
                        client,
                        connect_timeout: timeout,
                        in_flight: Arc::new(AtomicUsize::new(0)),
                        status,
                        level,
                        streak,
                    });
                }
            }
        }
        if addrs.is_empty() {
            return false;
        }
        if addrs.len() != before && (before > 1 || addrs.len() > 1) {
            log::info!("[net] {}: {} address(es)", h.name, addrs.len());
        }
        st.addrs = addrs;
        st.resolved_at = Some(Instant::now());
        true
    }

    /// Chooses an address not in `tried`: a free trial slot first, else two
    /// healthy ones at random and the less busy; never none while one is
    /// left.
    fn pick(&self, h: &Arc<Host>, tried: &[SocketAddr]) -> Option<Lease> {
        let now = Instant::now();
        let mut st = h.state.lock().unwrap();
        let single = st.addrs.len() == 1;
        if !single {
            // Quarantines that ended: check the machine before trusting it.
            for a in st.addrs.iter_mut() {
                if let Status::Quarantined { until } = a.status {
                    if until <= now {
                        a.status = Status::Probing;
                        let me = self.clone();
                        let mut guard = Probe { host: h.clone(), sa: a.sa, done: false };
                        tokio::spawn(async move {
                            let ok = (me.inner.probe)(guard.sa).await;
                            guard.finish(ok);
                        });
                    }
                }
            }
        }
        let open: Vec<usize> = (0..st.addrs.len()).filter(|&i| !tried.contains(&st.addrs[i].sa)).collect();
        if open.is_empty() {
            return None;
        }
        let (i, trial) = if single {
            (open[0], false)
        } else if let Some(&i) = open.iter().find(|&&i| st.addrs[i].status == Status::Trial { busy: false }) {
            (i, true)
        } else {
            let healthy: Vec<usize> = open.iter().copied().filter(|&i| st.addrs[i].status == Status::Healthy).collect();
            match healthy.len() {
                0 => {
                    // Nothing healthy: a trial, then a probing address, then
                    // the quarantine that ends first.
                    let rank = |a: &Addr| match a.status {
                        Status::Trial { .. } => (0, None),
                        Status::Probing => (1, None),
                        Status::Quarantined { until } => (2, Some(until)),
                        Status::Healthy => (3, None),
                    };
                    (*open.iter().min_by_key(|&&i| rank(&st.addrs[i])).unwrap(), false)
                }
                1 => (healthy[0], false),
                n => {
                    let ia = random(n);
                    let mut ib = random(n - 1);
                    if ib >= ia {
                        ib += 1;
                    }
                    let (a, b) = (healthy[ia], healthy[ib]);
                    let (la, lb) = (
                        st.addrs[a].in_flight.load(Ordering::Relaxed),
                        st.addrs[b].in_flight.load(Ordering::Relaxed),
                    );
                    (if lb < la { b } else { a }, false)
                }
            }
        };
        let a = &mut st.addrs[i];
        if trial {
            a.status = Status::Trial { busy: true };
        }
        a.in_flight.fetch_add(1, Ordering::Relaxed);
        Some(Lease {
            host: h.clone(),
            sa: a.sa,
            client: a.client.clone(),
            in_flight: a.in_flight.clone(),
            trial,
            reported: false,
        })
    }

    #[cfg(test)]
    pub(crate) fn status_of(&self, host: &str, port: u16, sa: SocketAddr) -> Option<&'static str> {
        let hosts = self.inner.hosts.lock().unwrap();
        let h = hosts.get(&(host.to_string(), port))?;
        let st = h.state.lock().unwrap();
        st.addrs.iter().find(|a| a.sa == sa).map(|a| match a.status {
            Status::Healthy => "healthy",
            Status::Quarantined { .. } => "quarantined",
            Status::Probing => "probing",
            Status::Trial { .. } => "trial",
        })
    }
}

/// Clears the host's refresh flag however the refresh task ends (a runtime
/// shut down under it included), so a later call can refresh again.
struct Refreshing(Arc<Host>);

impl Drop for Refreshing {
    fn drop(&mut self) {
        self.0.refreshing.store(false, Ordering::Release);
    }
}

/// A running TCP check. Dropped unfinished (its runtime went away), the
/// address goes back to an ended quarantine so the next call checks again.
struct Probe {
    host: Arc<Host>,
    sa: SocketAddr,
    done: bool,
}

impl Probe {
    fn finish(&mut self, ok: bool) {
        self.done = true;
        let mut st = self.host.state.lock().unwrap();
        let Some(a) = st.addrs.iter_mut().find(|a| a.sa == self.sa) else { return };
        if a.status != Status::Probing {
            return;
        }
        if ok {
            log::debug!("[net] {}: {} answers TCP, on trial", self.host.name, self.sa);
            a.status = Status::Trial { busy: false };
        } else {
            quarantine(&self.host.name, a);
        }
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        if let Ok(mut st) = self.host.state.lock() {
            if let Some(a) = st.addrs.iter_mut().find(|a| a.sa == self.sa && a.status == Status::Probing) {
                a.status = Status::Quarantined { until: Instant::now() };
            }
        }
    }
}

async fn full(r: reqwest::Response) -> reqwest::Result<Full> {
    let status = r.status();
    let headers = r.headers().clone();
    let body = r.bytes().await?;
    Ok(Full { status, headers, body })
}

fn report(h: &Host, sa: SocketAddr, v: Verdict, trial: bool) {
    let mut st = h.state.lock().unwrap();
    if st.addrs.len() < 2 {
        return;
    }
    let Some(a) = st.addrs.iter_mut().find(|a| a.sa == sa) else { return };
    match v {
        Verdict::Success | Verdict::Neutral => {
            match a.status {
                Status::Trial { .. } => {
                    log::info!("[net] {}: {sa} is back", h.name);
                    a.status = Status::Healthy;
                    a.level = 0;
                }
                Status::Healthy => a.level = 0,
                // A call that left before the quarantine says nothing new.
                Status::Quarantined { .. } | Status::Probing => {}
            }
            a.streak = 0;
        }
        Verdict::ConnectFail => quarantine(&h.name, a),
        Verdict::Fail => {
            a.streak += 1;
            if trial || a.streak >= FAILS_IN_A_ROW {
                quarantine(&h.name, a);
            }
        }
    }
}

/// Into quarantine for 30 s × 2^level (at most 5 min); a call already out on
/// an address that is in quarantine changes nothing.
fn quarantine(host: &str, a: &mut Addr) {
    if matches!(a.status, Status::Quarantined { .. }) {
        return;
    }
    let d = QUARANTINE_BASE.saturating_mul(1 << a.level.min(4)).min(QUARANTINE_MAX);
    a.status = Status::Quarantined { until: Instant::now() + d };
    a.level = (a.level + 1).min(5);
    a.streak = 0;
    log::warn!("[net] {host}: {} left out for {} s", a.sa, d.as_secs());
}

/// 0..n, good enough for spreading load.
fn random(n: usize) -> usize {
    if n <= 1 {
        return 0;
    }
    (RandomState::new().build_hasher().finish() % n as u64) as usize
}

#[cfg(test)]
mod tests;
