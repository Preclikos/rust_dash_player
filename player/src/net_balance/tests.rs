//! R12 in the player: calls go to local servers named `bz.test` through a
//! fake DNS answer; quarantine timing runs on tokio's paused clock with no
//! network at all.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::Duration;

use super::*;

const HOST: &str = "bz.test";
const URL: &str = "http://bz.test/api/x";

fn balancer(addrs: Vec<SocketAddr>, probe_ok: Arc<AtomicBool>) -> Balancer {
    let lookup: LookupFn = Arc::new(move |_, _| {
        let a = addrs.clone();
        Box::pin(async move { Ok(a) })
    });
    let probe: ProbeFn = Arc::new(move |_| {
        let ok = probe_ok.load(Ordering::SeqCst);
        Box::pin(async move { ok })
    });
    Balancer::with(
        reqwest::Client::new(),
        Arc::new(|t| reqwest::Client::builder().connect_timeout(t)),
        lookup,
        probe,
    )
}

fn get(url: &str) -> Request {
    reqwest::Client::new().get(url).build().unwrap()
}

fn post(url: &str) -> Request {
    reqwest::Client::new().post(url).body("x").build().unwrap()
}

/// A server answering `status` with `extra` headers; logs each request's method.
async fn server(status: u16, extra: &'static str) -> (SocketAddr, Arc<StdMutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            let log = log.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&buf).to_string();
                log.lock().unwrap().push(head.split_whitespace().next().unwrap_or("").to_string());
                let resp = format!(
                    "HTTP/1.1 {status} X\r\n{extra}Content-Length: 2\r\nConnection: close\r\n\r\nok"
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    (addr, seen)
}

/// An address that refuses connections.
async fn dead() -> SocketAddr {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    l.local_addr().unwrap()
}

fn hits(seen: &StdMutex<Vec<String>>, method: &str) -> usize {
    seen.lock().unwrap().iter().filter(|m| *m == method).count()
}

/// One address refuses: every call succeeds on the other, the dead one is
/// tried once and then left out.
#[tokio::test]
async fn dead_address_is_used_once_then_left_out() {
    let (good, seen) = server(200, "").await;
    let bad = dead().await;
    let b = balancer(vec![good, bad], Arc::new(AtomicBool::new(false)));
    for _ in 0..8 {
        let r = b.send_full(get(URL)).await.unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(&r.body[..], b"ok");
    }
    assert_eq!(hits(&seen, "GET"), 8);
    assert_eq!(b.status_of(HOST, 80, bad), Some("quarantined"));
}

/// A 502 makes a GET move on and succeed; a POST that got one is not resent.
#[tokio::test]
async fn bad_gateway_moves_a_get_but_not_a_post() {
    let (sick, sick_seen) = server(502, "").await;
    let (good, good_seen) = server(200, "").await;
    let b = balancer(vec![sick, good], Arc::new(AtomicBool::new(false)));
    for _ in 0..4 {
        assert_eq!(b.send_full(get(URL)).await.unwrap().status, 200);
    }
    assert!(hits(&sick_seen, "GET") <= 2);
    assert_eq!(hits(&good_seen, "GET"), 4);

    let (sick2, sick2_seen) = server(502, "").await;
    let (good2, good2_seen) = server(200, "").await;
    let b = balancer(vec![sick2, good2], Arc::new(AtomicBool::new(false)));
    let _ = b.send_full(post(URL)).await.unwrap();
    assert_eq!(hits(&sick2_seen, "POST") + hits(&good2_seen, "POST"), 1);
}

/// A licence POST whose connect failed is sent once, to the other address.
#[tokio::test]
async fn post_moves_on_after_a_connect_failure() {
    let (good, seen) = server(200, "").await;
    let bad = dead().await;
    let b = balancer(vec![bad, good], Arc::new(AtomicBool::new(false)));
    for _ in 0..4 {
        assert_eq!(b.send_full(post(URL)).await.unwrap().status, 200);
    }
    assert_eq!(hits(&seen, "POST"), 4);
}

/// Rate limits, a 500 and a 4xx say nothing against the machine.
#[tokio::test]
async fn answers_that_are_not_the_machines_fault_quarantine_nothing() {
    for (status, extra) in [(429, "Retry-After: 1\r\n"), (429, ""), (503, "Retry-After: 1\r\n"), (500, ""), (404, "")] {
        let (a, _) = server(status, extra).await;
        let (c, _) = server(status, extra).await;
        let b = balancer(vec![a, c], Arc::new(AtomicBool::new(false)));
        for _ in 0..6 {
            assert_eq!(b.send_full(get(URL)).await.unwrap().status, status);
        }
        assert_eq!(b.status_of(HOST, 80, a), Some("healthy"), "{status}");
        assert_eq!(b.status_of(HOST, 80, c), Some("healthy"), "{status}");
    }
}

/// One address: the call goes out on the unpinned client as before, and
/// nothing is ever left out.
#[tokio::test]
async fn single_address_goes_out_unchanged() {
    let (only, seen) = server(502, "").await;
    let b = balancer(vec![only], Arc::new(AtomicBool::new(false)));
    // `bz.test` is not in real DNS: the base client cannot reach it, which is
    // how this proves no pinned client was used. Use the literal instead.
    let url = format!("http://{only}/api/x");
    for _ in 0..3 {
        assert_eq!(b.send_full(get(&url)).await.unwrap().status, 502);
    }
    assert_eq!(hits(&seen, "GET"), 3);
    // And by name: one address in the list, the base client is used.
    assert!(b.send_full(get(URL)).await.is_err(), "went out by name on the base client");
    assert_eq!(b.status_of(HOST, 80, only), Some("healthy"));
}

fn fake(n: u8) -> SocketAddr {
    SocketAddr::from(([10, 0, 0, n], 443))
}

async fn settle() {
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
}

/// A failed TCP probe extends the quarantine (60 s) without any call; a good
/// one lets exactly one call through, whose success heals the address.
#[tokio::test(start_paused = true)]
async fn quarantine_probe_and_trial() {
    let probe_ok = Arc::new(AtomicBool::new(false));
    let (a, c) = (fake(1), fake(2));
    let b = balancer(vec![a, c], probe_ok.clone());

    b.lease(HOST, 443, &[c]).await.unwrap().report(Verdict::ConnectFail);
    assert_eq!(b.status_of(HOST, 443, a), Some("quarantined"));
    for _ in 0..5 {
        assert_eq!(b.lease(HOST, 443, &[]).await.unwrap().addr(), c);
    }

    // 30 s later the probe fails: back in, now for 60 s.
    tokio::time::advance(Duration::from_secs(31)).await;
    assert_eq!(b.lease(HOST, 443, &[]).await.unwrap().addr(), c);
    settle().await;
    assert_eq!(b.status_of(HOST, 443, a), Some("quarantined"));
    tokio::time::advance(Duration::from_secs(31)).await;
    assert_eq!(b.lease(HOST, 443, &[]).await.unwrap().addr(), c);
    assert_eq!(b.status_of(HOST, 443, a), Some("quarantined"));

    // After 60 s the probe connects: one trial call at a time.
    probe_ok.store(true, Ordering::SeqCst);
    tokio::time::advance(Duration::from_secs(30)).await;
    let _ = b.lease(HOST, 443, &[]).await.unwrap();
    settle().await;
    assert_eq!(b.status_of(HOST, 443, a), Some("trial"));
    let trial = b.lease(HOST, 443, &[]).await.unwrap();
    assert_eq!(trial.addr(), a);
    for _ in 0..3 {
        assert_eq!(b.lease(HOST, 443, &[]).await.unwrap().addr(), c, "one trial call at a time");
    }
    trial.report(Verdict::Success);
    assert_eq!(b.status_of(HOST, 443, a), Some("healthy"));
}

/// A failed trial call goes back to quarantine one level up.
#[tokio::test(start_paused = true)]
async fn failed_trial_goes_back() {
    let (a, c) = (fake(1), fake(2));
    let b = balancer(vec![a, c], Arc::new(AtomicBool::new(true)));
    b.lease(HOST, 443, &[c]).await.unwrap().report(Verdict::ConnectFail);
    tokio::time::advance(Duration::from_secs(31)).await;
    let _ = b.lease(HOST, 443, &[]).await;
    settle().await;
    let trial = b.lease(HOST, 443, &[]).await.unwrap();
    assert_eq!(trial.addr(), a);
    trial.report(Verdict::Fail);
    assert_eq!(b.status_of(HOST, 443, a), Some("quarantined"));
    tokio::time::advance(Duration::from_secs(31)).await;
    assert_eq!(b.lease(HOST, 443, &[]).await.unwrap().addr(), c);
}

/// A probe whose task is dropped (its runtime went away) does not leave the
/// address stuck: the next call checks it again.
#[tokio::test(start_paused = true)]
async fn dropped_probe_is_checked_again() {
    let (a, c) = (fake(1), fake(2));
    let b = balancer(vec![a, c], Arc::new(AtomicBool::new(true)));
    b.lease(HOST, 443, &[c]).await.unwrap().report(Verdict::ConnectFail);
    let h = b.host(HOST, 443).await.unwrap();
    {
        let mut st = h.state.lock().unwrap();
        st.addrs.iter_mut().find(|x| x.sa == a).unwrap().status = Status::Probing;
    }
    drop(Probe { host: h.clone(), sa: a, done: false });
    assert_eq!(b.status_of(HOST, 443, a), Some("quarantined"));
    let _ = b.lease(HOST, 443, &[]).await;
    settle().await;
    assert_eq!(b.status_of(HOST, 443, a), Some("trial"));
}

/// Every address out: a call still goes to the one whose quarantine ends
/// first. A single address is never left out.
#[tokio::test(start_paused = true)]
async fn never_zero_and_single_address_never_out() {
    let (a, c) = (fake(1), fake(2));
    let b = balancer(vec![a, c], Arc::new(AtomicBool::new(false)));
    b.lease(HOST, 443, &[c]).await.unwrap().report(Verdict::ConnectFail);
    tokio::time::advance(Duration::from_secs(10)).await;
    b.lease(HOST, 443, &[a]).await.unwrap().report(Verdict::ConnectFail);
    assert_eq!(b.lease(HOST, 443, &[]).await.unwrap().addr(), a);

    let only = fake(3);
    let b = balancer(vec![only], Arc::new(AtomicBool::new(false)));
    for _ in 0..3 {
        b.lease(HOST, 443, &[]).await.unwrap().report(Verdict::ConnectFail);
    }
    assert_eq!(b.status_of(HOST, 443, only), Some("healthy"));
}

/// Load spreads over healthy addresses by calls in flight.
#[tokio::test(start_paused = true)]
async fn busy_address_gets_fewer_calls() {
    let (a, c) = (fake(1), fake(2));
    let b = balancer(vec![a, c], Arc::new(AtomicBool::new(false)));
    let held = vec![b.lease(HOST, 443, &[c]).await.unwrap(), b.lease(HOST, 443, &[c]).await.unwrap()];
    for _ in 0..5 {
        assert_eq!(b.lease(HOST, 443, &[]).await.unwrap().addr(), c);
    }
    drop(held);
    let mut seen_a = false;
    for _ in 0..40 {
        seen_a |= b.lease(HOST, 443, &[]).await.unwrap().addr() == a;
    }
    assert!(seen_a, "both addresses get calls");
}

/// A failed DNS refresh keeps the last good list.
#[tokio::test(start_paused = true)]
async fn dns_failure_keeps_the_last_good_list() {
    let fail = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let (f, n) = (fail.clone(), calls.clone());
    let lookup: LookupFn = Arc::new(move |_, _| {
        let fail = f.load(Ordering::SeqCst);
        n.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if fail {
                Err(io::Error::other("no dns"))
            } else {
                Ok(vec![fake(1), fake(2)])
            }
        })
    });
    let probe: ProbeFn = Arc::new(|_| Box::pin(async { false }));
    let b = Balancer::with(reqwest::Client::new(), Arc::new(|t| reqwest::Client::builder().connect_timeout(t)), lookup, probe);
    assert!(b.lease(HOST, 443, &[]).await.is_some());
    fail.store(true, Ordering::SeqCst);
    tokio::time::advance(Duration::from_secs(3600)).await;
    assert!(b.lease(HOST, 443, &[]).await.is_some());
    settle().await;
    assert!(calls.load(Ordering::SeqCst) >= 2, "refreshed in the background");
    assert!(b.lease(HOST, 443, &[]).await.is_some(), "last good list still used");
}

/// Against a real host, by hand:
/// `RUST_PLAYER_FAILOVER_URL=https://host/path cargo test -p player -- --ignored real_host`.
/// The host's real machines plus a dead address (127.0.0.1:443): every call
/// succeeds and the dead one is left out.
#[tokio::test]
#[ignore]
async fn real_host_failover_around_a_dead_address() {
    let Ok(url) = std::env::var("RUST_PLAYER_FAILOVER_URL") else {
        eprintln!("RUST_PLAYER_FAILOVER_URL not set, skipping");
        return;
    };
    let host = reqwest::Url::parse(&url).unwrap().host_str().unwrap().to_string();
    let lookup: LookupFn = Arc::new(|host, port| {
        Box::pin(async move {
            let mut v: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port)).await?.collect();
            v.push(SocketAddr::from(([127, 0, 0, 1], 443)));
            Ok(v)
        })
    });
    let probe: ProbeFn = Arc::new(|_| Box::pin(async { false }));
    let b = Balancer::with(
        crate::net::client_builder(crate::net::STALL_CONNECT_TIMEOUT).build().unwrap(),
        Arc::new(crate::net::client_builder),
        lookup,
        probe,
    );
    for _ in 0..4 {
        assert_eq!(b.send_full(get(&url)).await.unwrap().status, 200);
    }
    let dead = SocketAddr::from(([127, 0, 0, 1], 443));
    assert_eq!(b.status_of(&host, 443, dead), Some("quarantined"));
}
