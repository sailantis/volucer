//! External authentication through `[server.forward_auth]`.
//!
//! A stub HTTP auth service answers the subrequest; a FastCGI echo backend reports what reached it.
//! What the tests pin is the contract: a `2xx` admits and copies the named headers, `401`/`403`/`429`
//! keep their meaning, anything else fails closed, the checks are scoped by `paths`/`except`, and
//! the answer on a checked path is never cacheable by a shared cache.

use std::io::{BufReader, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::harness::*;

/// A stub auth service: records each request head and answers with the closure's status, headers
/// and body.
struct Stub {
    address: String,
    seen: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
}

impl Stub {
    fn start<F>(answer: F) -> Stub
    where
        F: Fn(&str) -> (u16, Vec<(&'static str, String)>, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a stub auth service");
        listener
            .set_nonblocking(true)
            .expect("a non-blocking accept loop");
        let address = listener.local_addr().expect("stub address").to_string();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let seen_loop = Arc::clone(&seen);
        let stop_loop = Arc::clone(&stop);
        let answer = Arc::new(answer);
        std::thread::spawn(move || {
            while !stop_loop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let seen = Arc::clone(&seen_loop);
                        let answer = Arc::clone(&answer);
                        std::thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let raw = read_request(&mut stream, false);
                            let head = String::from_utf8_lossy(&raw).into_owned();
                            seen.lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .push(head.clone());
                            let (status, headers, body) = answer(&head);
                            let reason = if (200..300).contains(&status) {
                                "OK"
                            } else {
                                "Refused"
                            };
                            let mut out = format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\n\
                                 Connection: close\r\n",
                                body.len()
                            );
                            for (name, value) in headers {
                                out.push_str(&format!("{name}: {value}\r\n"));
                            }
                            out.push_str("\r\n");
                            out.push_str(&body);
                            let _ = stream.write_all(out.as_bytes());
                            let _ = stream.flush();
                        });
                    }
                    Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            }
        });
        Stub {
            address,
            seen,
            stop,
        }
    }

    fn requests(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Drop for Stub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// A FastCGI backend that counts calls and reports the identity headers it was given.
fn echo_backend() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a backend port");
    let address = listener.local_addr().expect("address").to_string();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&calls);
    std::thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            let counter = Arc::clone(&counter);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream);
                while let Ok(Some(request)) =
                    volucer_server::frontend::read_request(&mut reader, 1 << 20)
                {
                    counter.fetch_add(1, Ordering::Relaxed);
                    let param = |name: &str| {
                        String::from_utf8_lossy(request.param(name).unwrap_or_default())
                            .into_owned()
                    };
                    let answer = format!(
                        "Status: 200 OK\r\nContent-Type: text/plain\r\n\
                         Cache-Control: public, max-age=60\r\n\r\n\
                         user={} type={} xuser={} xrole={} uri={}",
                        param("REMOTE_USER"),
                        param("AUTH_TYPE"),
                        param("HTTP_X_AUTH_USER"),
                        param("HTTP_X_AUTH_ROLE"),
                        param("REQUEST_URI"),
                    );
                    let written = volucer_server::frontend::write_response(
                        reader.get_mut(),
                        1,
                        answer.as_bytes(),
                        b"",
                        true,
                    );
                    if written.is_err() || !request.keep_conn {
                        break;
                    }
                }
            });
        }
    });
    (address, calls)
}

fn get_with(address: &str, path: &str, headers: &str) -> Exchange {
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: example.test\r\n{headers}Connection: close\r\n\r\n");
    exchange(address, request.as_bytes())
}

fn server_with(
    forward_auth: &str,
    extra: &str,
) -> Option<(Server, Arc<AtomicUsize>, std::path::PathBuf)> {
    let (backend, calls) = echo_backend();
    let root = static_root("forward-auth");
    // A site table needs the root too, which only exists here.
    let root_text = format!("{:?}", root.to_string_lossy());
    let forward_auth = forward_auth.replace("{ROOT}", &root_text);
    let extra = extra.replace("{ROOT}", &root_text);
    let text = format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}
front_controller = "index.php"
default_backend = "echo"

{forward_auth}

{extra}

[backends.echo]
kind = "external"
socket = {backend:?}
"#,
        root = root.to_string_lossy(),
        backend = backend,
    );
    let server = start_from_toml(&text)?;
    Some((server, calls, root))
}

#[test]
fn a_2xx_admits_copies_headers_and_records_the_user() {
    let stub = Stub::start(|_| {
        (
            200,
            vec![
                ("X-Auth-User", "alice".to_string()),
                ("X-Auth-Role", "admin".to_string()),
            ],
            String::new(),
        )
    });
    let Some((server, calls, root)) = server_with(
        &format!(
            r#"
[server.forward_auth]
origin = "http://{stub}"
path = "/verify"
copy_headers = ["X-Auth-User", "X-Auth-Role"]
user_header = "X-Auth-User"
"#,
            stub = stub.address
        ),
        "",
    ) else {
        return;
    };

    let answer = get_with(
        &server.address,
        "/admin?x=1",
        "Cookie: sid=42\r\nAuthorization: Bearer token\r\n",
    );
    assert_eq!(answer.status, 200, "{answer:?}");
    let body = answer.text();
    assert!(
        body.contains("user=alice type=Forward xuser=alice xrole=admin uri=/admin?x=1"),
        "the backend sees the user and the copied headers: {body}"
    );
    let cache = answer.header("cache-control").unwrap_or("");
    assert!(
        cache.contains("private"),
        "a checked path must not be kept by a shared cache: {cache}"
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    let seen = stub.requests();
    assert_eq!(seen.len(), 1);
    let request = seen[0].to_ascii_lowercase();
    assert!(
        request.starts_with("get /verify?x=1 http/1.1"),
        "the configured path plus the original query is the target: {request}"
    );
    for expected in [
        "cookie: sid=42",
        "authorization: bearer token",
        "x-original-method: get",
        "x-original-uri: /admin?x=1",
        "x-forwarded-proto: http",
        "x-forwarded-for: 127.0.0.1",
        "x-forwarded-host: example.test",
    ] {
        assert!(
            request.contains(expected),
            "{expected} is missing: {request}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_401_carries_the_auth_services_challenge_or_none() {
    let stub = Stub::start(|_| {
        (
            401,
            vec![("WWW-Authenticate", "Bearer realm=\"sso\"".to_string())],
            "login required".to_string(),
        )
    });
    let Some((server, calls, root)) = server_with(
        &format!(
            "[server.forward_auth]\norigin = \"http://{}\"\npath = \"/verify\"\n",
            stub.address
        ),
        "",
    ) else {
        return;
    };
    let answer = get_with(&server.address, "/admin", "");
    assert_eq!(answer.status, 401, "{answer:?}");
    assert_eq!(
        answer.header("www-authenticate"),
        Some("Bearer realm=\"sso\""),
        "the auth service's challenge reaches the client: {answer:?}"
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let _ = std::fs::remove_dir_all(&root);
    drop(stub);

    // A 401 with no challenge is sent as a bare 401, never with an empty header.
    let bare = Stub::start(|_| (401, Vec::new(), String::new()));
    let Some((server, calls, root)) = server_with(
        &format!(
            "[server.forward_auth]\norigin = \"http://{}\"\npath = \"/verify\"\n",
            bare.address
        ),
        "",
    ) else {
        return;
    };
    let answer = get_with(&server.address, "/admin", "");
    assert_eq!(answer.status, 401, "{answer:?}");
    assert!(answer.header("www-authenticate").is_none(), "{answer:?}");
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_403_is_forbidden_and_a_429_carries_retry_after() {
    let forbidden = Stub::start(|_| (403, Vec::new(), "not allowed".to_string()));
    let Some((server, calls, root)) = server_with(
        &format!(
            "[server.forward_auth]\norigin = \"http://{}\"\npath = \"/verify\"\n",
            forbidden.address
        ),
        "",
    ) else {
        return;
    };
    let answer = get_with(&server.address, "/admin", "");
    assert_eq!(answer.status, 403, "{answer:?}");
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let _ = std::fs::remove_dir_all(&root);
    drop(forbidden);

    let limited = Stub::start(|_| (429, vec![("Retry-After", "30".to_string())], String::new()));
    let Some((server, calls, root)) = server_with(
        &format!(
            "[server.forward_auth]\norigin = \"http://{}\"\npath = \"/verify\"\n",
            limited.address
        ),
        "",
    ) else {
        return;
    };
    let answer = get_with(&server.address, "/admin", "");
    assert_eq!(answer.status, 429, "{answer:?}");
    assert_eq!(answer.header("retry-after"), Some("30"), "{answer:?}");
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_failing_or_slow_auth_service_fails_closed() {
    // 5xx from the auth service: refuse, do not admit.
    let broken = Stub::start(|_| (500, Vec::new(), "boom".to_string()));
    let Some((server, calls, root)) = server_with(
        &format!(
            "[server.forward_auth]\norigin = \"http://{}\"\npath = \"/verify\"\n",
            broken.address
        ),
        "",
    ) else {
        return;
    };
    let answer = get_with(&server.address, "/admin", "");
    assert_eq!(answer.status, 502, "a 5xx fails closed: {answer:?}");
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let _ = std::fs::remove_dir_all(&root);
    drop(broken);

    // A slow auth service: the configured timeout refuses the request as a 502.
    let slow = Stub::start(|_| {
        std::thread::sleep(Duration::from_millis(500));
        (200, Vec::new(), String::new())
    });
    let Some((server, calls, root)) = server_with(
        &format!(
            "[server.forward_auth]\norigin = \"http://{}\"\npath = \"/verify\"\ntimeout = \"150ms\"\n",
            slow.address
        ),
        "",
    ) else {
        return;
    };
    let started = Instant::now();
    let answer = get_with(&server.address, "/admin", "");
    assert_eq!(answer.status, 502, "a timeout fails closed: {answer:?}");
    assert!(
        started.elapsed() < Duration::from_millis(450),
        "the configured timeout bounds the wait: {:?}",
        started.elapsed()
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let _ = std::fs::remove_dir_all(&root);

    // An auth service that is not listening at all: 502, never admitted.
    let closed = TcpListener::bind("127.0.0.1:0").expect("a probe port");
    let address = closed.local_addr().expect("address");
    drop(closed);
    let Some((server, calls, root)) = server_with(
        &format!("[server.forward_auth]\norigin = \"http://{address}\"\npath = \"/verify\"\n"),
        "",
    ) else {
        return;
    };
    let answer = get_with(&server.address, "/admin", "");
    assert_eq!(
        answer.status, 502,
        "an unreachable auth service fails closed: {answer:?}"
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn paths_and_except_scope_the_check() {
    let stub = Stub::start(|_| (403, Vec::new(), "no".to_string()));
    let Some((server, calls, root)) = server_with(
        &format!(
            "[server.forward_auth]\norigin = \"http://{}\"\npath = \"/verify\"\n\
             paths = [\"/admin\"]\nexcept = [\"/admin/health\"]\n",
            stub.address
        ),
        "",
    ) else {
        return;
    };

    assert_eq!(
        get_with(&server.address, "/public", "").status,
        200,
        "an uncovered path reaches the backend without a subrequest"
    );
    assert_eq!(
        get_with(&server.address, "/admin/users", "").status,
        403,
        "a covered path is checked"
    );
    assert_eq!(
        get_with(&server.address, "/admin/health", "").status,
        200,
        "an excepted path is not checked"
    );
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(stub.requests().len(), 1, "only /admin/users was checked");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_site_can_turn_off_or_replace_the_servers_table() {
    let deny = Stub::start(|_| (403, Vec::new(), "denied".to_string()));
    let allow = Stub::start(|_| (200, vec![("X-Auth-User", "bob".to_string())], String::new()));
    let Some((server, _calls, root)) = server_with(
        &format!(
            r#"
[server.forward_auth]
origin = "http://{deny}"
path = "/verify"
user_header = "X-Auth-User"

[sites.open]
hosts = ["open.test"]
document_root = {{ROOT}}
forward_auth = false

[sites.own]
hosts = ["own.test"]
document_root = {{ROOT}}

[sites.own.forward_auth]
origin = "http://{allow}"
path = "/check"
user_header = "X-Auth-User"
"#,
            deny = deny.address,
            allow = allow.address,
        ),
        "",
    ) else {
        return;
    };

    assert_eq!(
        get_as(&server.address, "example.test", "/admin").status,
        403,
        "the server's table covers the default site"
    );
    assert_eq!(
        get_as(&server.address, "open.test", "/admin").status,
        200,
        "forward_auth = false turns it off for the site"
    );
    let own = get_as(&server.address, "own.test", "/admin");
    assert_eq!(own.status, 200, "the site's own table is used: {own:?}");
    assert!(own.text().contains("user=bob"), "{}", own.text());
    assert!(allow
        .requests()
        .iter()
        .all(|request| request.starts_with("GET /check ")));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn basic_auth_and_forward_auth_both_must_admit() {
    let admit = Arc::new(AtomicBool::new(true));
    let flag = Arc::clone(&admit);
    let stub = Stub::start(move |_| {
        if flag.load(Ordering::Relaxed) {
            (200, Vec::new(), String::new())
        } else {
            (403, Vec::new(), "no".to_string())
        }
    });
    let Some((server, calls, root)) = server_with(
        &format!(
            r#"
[server.forward_auth]
origin = "http://{stub}"
path = "/verify"

[server.basic_auth]
users = {{ alice = "$2y$04$XtwCfHXbprk6k8smDTpjfOw09urELyo9mREJ7u8lwzi9wEKqJFrSO" }}
"#,
            stub = stub.address
        ),
        "",
    ) else {
        return;
    };

    // No password: refused before the auth service is asked.
    assert_eq!(get_with(&server.address, "/admin", "").status, 401);
    assert_eq!(stub.requests().len(), 0, "the password gate runs first");

    // Right password, auth service refuses: refused.
    admit.store(false, Ordering::Relaxed);
    let refused = get_with(
        &server.address,
        "/admin",
        "Authorization: Basic YWxpY2U6b3BlbiBzZXNhbWU=\r\n",
    );
    assert_eq!(refused.status, 403, "{refused:?}");

    // Right password and auth service admits: served.
    admit.store(true, Ordering::Relaxed);
    let admitted = get_with(
        &server.address,
        "/admin",
        "Authorization: Basic YWxpY2U6b3BlbiBzZXNhbWU=\r\n",
    );
    assert_eq!(admitted.status, 200, "{admitted:?}");
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn satisfy_any_admits_a_refused_address_through_the_auth_service() {
    let stub = Stub::start(|_| {
        (
            200,
            vec![("X-Auth-User", "alice".to_string())],
            String::new(),
        )
    });
    let Some((server, calls, root)) = server_with(
        &format!(
            r#"
[server.path_access]
default = "deny"
rules = [{{ action = "allow", range = "10.0.0.0/8" }}]
paths = ["/admin"]
satisfy = "any"

[server.forward_auth]
origin = "http://{stub}"
path = "/verify"
user_header = "X-Auth-User"
"#,
            stub = stub.address
        ),
        "",
    ) else {
        return;
    };

    let answer = get_with(&server.address, "/admin", "");
    assert_eq!(answer.status, 200, "{answer:?}");
    assert!(
        answer.text().contains("user=alice type=Forward"),
        "the auth service admitted the refused address: {:?}",
        answer.text()
    );
    let cache = answer.header("cache-control").unwrap_or("");
    assert!(cache.contains("private"), "{cache}");
    assert_eq!(stub.requests().len(), 1, "the auth service was asked");
    assert_eq!(calls.load(Ordering::Relaxed), 1);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn satisfy_any_admits_an_allowed_address_without_a_subrequest() {
    let stub = Stub::start(|_| (403, Vec::new(), "no".to_string()));
    let Some((server, calls, root)) = server_with(
        &format!(
            r#"
[server.path_access]
default = "deny"
rules = [{{ action = "allow", range = "127.0.0.1" }}]
paths = ["/admin"]
satisfy = "any"

[server.forward_auth]
origin = "http://{stub}"
path = "/verify"
"#,
            stub = stub.address
        ),
        "",
    ) else {
        return;
    };

    let answer = get_with(&server.address, "/admin", "");
    assert_eq!(answer.status, 200, "{answer:?}");
    assert_eq!(
        stub.requests().len(),
        0,
        "the allowed address short-circuits the auth service"
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    let cache = answer.header("cache-control").unwrap_or("");
    assert!(cache.contains("private"), "{cache}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_grpc_call_is_refused_with_a_status_a_grpc_client_reads() {
    let status = Arc::new(std::sync::atomic::AtomicU16::new(401));
    let shared = Arc::clone(&status);
    let stub = Stub::start(move |_| (shared.load(Ordering::Relaxed), Vec::new(), String::new()));
    let Some((server, _calls, root)) = server_with(
        &format!(
            "[server.forward_auth]\norigin = \"http://{}\"\npath = \"/verify\"\n",
            stub.address
        ),
        "",
    ) else {
        return;
    };

    for (http_status, grpc_code) in [(401, 16), (403, 7), (429, 8), (500, 14)] {
        status.store(http_status, Ordering::Relaxed);
        let refused = post_grpc(&server.address, "/admin/Service/Method").to_ascii_lowercase();
        assert!(
            refused.starts_with("http/1.1 200"),
            "{http_status}: {refused}"
        );
        assert!(
            refused.contains(&format!("grpc-status: {grpc_code}")),
            "{http_status} must map to grpc status {grpc_code}: {refused}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}
