//! Origin pools through the front-end: round-robin, least-connections, and passive health.
//!
//! The origins are tiny HTTP servers whose answer the test controls — a label, a toggleable 5xx,
//! or a request held until the test releases it — so each assertion is about what the *client*
//! received and which origin received it.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::Duration;

use crate::harness::*;

#[derive(Clone)]
enum Behaviour {
    /// Answer `200` with this label as the body.
    Label(String),
    /// Answer with `status` (200 or 500), and this label when it is 200.
    Toggle {
        label: String,
        status: Arc<AtomicU16>,
    },
    /// Signal `started`, wait for `release`, then answer 200 with this label.
    Hold {
        label: String,
        started: mpsc::Sender<()>,
        release: Arc<(Mutex<bool>, Condvar)>,
    },
}

/// A controlled HTTP origin for pool tests.
struct PoolOrigin {
    address: String,
    hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

impl PoolOrigin {
    fn start(behaviour: Behaviour) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a pool origin");
        listener.set_nonblocking(true).expect("non-blocking accept");
        let address = listener.local_addr().expect("address").to_string();
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let counted = Arc::clone(&hits);
        let stopped = Arc::clone(&stop);
        std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                        let behaviour = behaviour.clone();
                        let counted = Arc::clone(&counted);
                        std::thread::spawn(move || serve(stream, &behaviour, &counted));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            }
        });
        PoolOrigin {
            address,
            hits,
            stop,
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.address)
    }
}

impl Drop for PoolOrigin {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn serve(mut stream: TcpStream, behaviour: &Behaviour, hits: &AtomicUsize) {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => {
                raw.extend_from_slice(&chunk[..n]);
                if raw.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => return,
        }
    }
    hits.fetch_add(1, Ordering::Relaxed);
    let (status, body) = match behaviour {
        Behaviour::Label(label) => (200u16, label.clone()),
        Behaviour::Toggle { label, status } => {
            let status = status.load(Ordering::Relaxed);
            (
                status,
                if status == 200 {
                    label.clone()
                } else {
                    "upstream error".to_string()
                },
            )
        }
        Behaviour::Hold {
            label,
            started,
            release,
        } => {
            let _ = started.send(());
            let (lock, cvar) = &**release;
            let mut released = lock.lock().unwrap_or_else(|p| p.into_inner());
            while !*released {
                released = cvar.wait(released).unwrap_or_else(|p| p.into_inner());
            }
            (200u16, label.clone())
        }
    };
    let reason = if status == 200 {
        "OK"
    } else {
        "Internal Server Error"
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

/// An address nothing listens on, for a dead pool member.
fn dead_address() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a probe port");
    let address = listener.local_addr().expect("address").to_string();
    drop(listener);
    address
}

/// A listener whose backend is a pool of `origins`, plus the `[backends.app]` extra keys.
fn pool_server(origins: &[String], extra: &str) -> Option<Server> {
    let list = origins
        .iter()
        .map(|origin| format!("{origin:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    start_from_toml(&format!(
        r#"
[server]
http = "127.0.0.1:0"
default_backend = "app"

[server.static_files]
enabled = false

[backends.app]
kind = "upstream"
origins = [{list}]
{extra}
"#
    ))
}

#[test]
fn round_robin_alternates_between_two_origins() {
    let a = PoolOrigin::start(Behaviour::Label("a".to_string()));
    let b = PoolOrigin::start(Behaviour::Label("b".to_string()));
    let Some(server) = pool_server(&[a.url(), b.url()], "") else {
        return;
    };

    let mut bodies = Vec::new();
    for _ in 0..4 {
        let response = get(&server.address, "/echo");
        assert_eq!(response.status, 200, "{response:?}");
        bodies.push(response.text());
    }
    assert_eq!(bodies, ["a", "b", "a", "b"]);
    assert_eq!(a.hits.load(Ordering::Relaxed), 2);
    assert_eq!(b.hits.load(Ordering::Relaxed), 2);
}

#[test]
fn least_connections_picks_the_idle_origin_under_held_requests() {
    let (started_tx, started_rx) = mpsc::channel();
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let held = PoolOrigin::start(Behaviour::Hold {
        label: "held".to_string(),
        started: started_tx,
        release: Arc::clone(&release),
    });
    let idle = PoolOrigin::start(Behaviour::Label("idle".to_string()));
    let Some(server) = pool_server(
        &[held.url(), idle.url()],
        "strategy = \"least_connections\"",
    ) else {
        return;
    };

    let address = server.address.clone();
    let first = std::thread::spawn(move || get(&address, "/echo"));
    // The first request goes to the first origin and blocks there; wait until it has arrived.
    started_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("the first request must reach the held origin");

    // While the first request is in flight, the idle origin must take the second.
    let second = get(&server.address, "/echo");
    assert_eq!(second.status, 200, "{second:?}");
    assert_eq!(
        second.text(),
        "idle",
        "least_connections must pick the member with nothing in flight"
    );

    {
        let (lock, cvar) = &*release;
        *lock.lock().unwrap_or_else(|p| p.into_inner()) = true;
        cvar.notify_all();
    }
    let first = first.join().expect("the held request thread");
    assert_eq!(first.status, 200, "{first:?}");
    assert_eq!(first.text(), "held");
}

#[test]
fn a_dead_origin_is_ejected_and_the_healthy_one_keeps_serving() {
    let dead = dead_address();
    let live = PoolOrigin::start(Behaviour::Label("live".to_string()));
    let Some(server) = pool_server(
        &[format!("http://{dead}"), live.url()],
        "health = { failure_threshold = 2, cooldown = \"30s\" }",
    ) else {
        return;
    };

    // Round robin alternates dead/live; after the dead origin's second failure it is ejected and
    // every later request goes to the live origin instead of alternating into a 502.
    let statuses: Vec<u16> = (0..8)
        .map(|_| get(&server.address, "/echo").status)
        .collect();
    assert_eq!(
        statuses,
        [502, 200, 502, 200, 200, 200, 200, 200],
        "the dead origin is hit exactly twice before ejection"
    );
    assert_eq!(live.hits.load(Ordering::Relaxed), 6);
}

#[test]
fn a_5xx_head_ejects_and_a_trial_after_the_cooldown_re_admits_the_origin() {
    let status = Arc::new(AtomicU16::new(500));
    let flaky = PoolOrigin::start(Behaviour::Toggle {
        label: "flaky".to_string(),
        status: Arc::clone(&status),
    });
    let backup = PoolOrigin::start(Behaviour::Label("backup".to_string()));
    let Some(server) = pool_server(
        &[flaky.url(), backup.url()],
        "health = { failure_threshold = 2, cooldown = \"1s\" }",
    ) else {
        return;
    };

    // Two 5xx heads eject the flaky origin, and the 5xx answers are still returned to the client.
    let first = get(&server.address, "/echo");
    assert_eq!(first.status, 500, "{first:?}");
    let second = get(&server.address, "/echo");
    assert_eq!(second.text(), "backup");
    let third = get(&server.address, "/echo");
    assert_eq!(
        third.status, 500,
        "the 5xx head is still returned: {third:?}"
    );

    // Ejected: the next requests all go to the backup origin while the cooldown runs.
    for _ in 0..3 {
        let response = get(&server.address, "/echo");
        assert_eq!(response.status, 200, "{response:?}");
        assert_eq!(response.text(), "backup");
    }

    // The origin recovers; after the cooldown one half-open trial request reaches it and
    // re-admits it for ordinary rotation.
    status.store(200, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(1100));
    let trial = get(&server.address, "/echo");
    assert_eq!(trial.status, 200, "{trial:?}");
    assert_eq!(
        trial.text(),
        "flaky",
        "the half-open trial reaches the recovered origin"
    );
    let next = get(&server.address, "/echo");
    assert_eq!(next.text(), "backup");
    let after = get(&server.address, "/echo");
    assert_eq!(
        after.text(),
        "flaky",
        "the recovered origin is back in rotation"
    );
}

#[test]
fn all_origins_ejected_returns_a_502_naming_the_pool() {
    let dead_a = dead_address();
    let dead_b = dead_address();
    let Some(server) = pool_server(
        &[format!("http://{dead_a}"), format!("http://{dead_b}")],
        "health = { failure_threshold = 1, cooldown = \"30s\" }",
    ) else {
        return;
    };

    let first = get(&server.address, "/echo");
    assert_eq!(first.status, 502, "{first:?}");
    let second = get(&server.address, "/echo");
    assert_eq!(second.status, 502, "{second:?}");
    let third = get(&server.address, "/echo");
    assert_eq!(third.status, 502, "{third:?}");
    assert!(
        third
            .text()
            .contains("every origin in this backend's pool is ejected"),
        "the refusal must say the pool is down rather than blame a wrong backend kind: {}",
        third.text()
    );
}
