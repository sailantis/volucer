//! `[basic_auth]` through a real listener: who gets in, what the application is told, and what a
//! shared cache is told.
//!
//! The backend is a FastCGI server written here that answers with the `REMOTE_USER` it was given, so
//! none of this needs `php`.

use std::io::BufReader;
use std::net::TcpListener;
use std::path::PathBuf;

use crate::harness::*;

/// `open sesame`, hashed at bcrypt's lowest cost so a debug build does not spend the test hashing.
pub(crate) const HASH: &str = "$2y$04$XtwCfHXbprk6k8smDTpjfOw09urELyo9mREJ7u8lwzi9wEKqJFrSO";
/// `alice:open sesame`
pub(crate) const RIGHT: &str = "Basic YWxpY2U6b3BlbiBzZXNhbWU=";

/// A FastCGI backend that answers every request with what it was told about the user.
pub(crate) fn echo_backend() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a backend port");
    let address = listener.local_addr().expect("address").to_string();
    std::thread::spawn(move || {
        while let Ok((stream, _)) = listener.accept() {
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream);
                while let Ok(Some(request)) =
                    volucer_server::frontend::read_request(&mut reader, 1 << 20)
                {
                    let param = |name: &str| {
                        String::from_utf8_lossy(request.param(name).unwrap_or_default())
                            .into_owned()
                    };
                    let answer = format!(
                        "Status: 200 OK\r\nContent-Type: text/plain\r\n\
                         Cache-Control: public, max-age=60\r\n\r\nuser={} type={}",
                        param("REMOTE_USER"),
                        param("AUTH_TYPE"),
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
    address
}

/// A listener with `/admin` protected, over a document root holding one file on each side.
fn protected_server(name: &str, attempts: u32) -> Option<(Server, PathBuf)> {
    let root = static_root(&format!("basic-auth-{name}"));
    std::fs::create_dir_all(root.join("admin")).expect("create the protected directory");
    std::fs::write(root.join("admin/secret.txt"), "the secret").expect("write the secret");
    std::fs::write(root.join("open.txt"), "for anybody").expect("write the open file");
    std::fs::write(root.join("index.php"), "<?php").expect("write the front controller");

    let server = start_from_toml(&format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}
default_backend = "echo"

[server.basic_auth]
realm = "Staging"
users = {{ alice = "{HASH}" }}
paths = ["/admin"]
except = ["/admin/health"]
max_attempts = {{ rate = {attempts}, interval = "1m" }}

[[server.routes]]
path_prefix = "/admin/old"
redirect = {{ status = 301, to = "/new" }}

[sites.open]
hosts = ["open.test"]
document_root = {root:?}
basic_auth = false

[backends.echo]
kind = "external"
socket = "{backend}"
"#,
        root = root.to_string_lossy(),
        backend = echo_backend(),
    ))?;
    Some((server, root.to_path_buf()))
}

/// A `GET` with extra header lines.
pub(crate) fn get_with(address: &str, path: &str, headers: &str) -> Exchange {
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: example.test\r\n{headers}Connection: close\r\n\r\n");
    exchange(address, request.as_bytes())
}

fn authorized(address: &str, path: &str) -> Exchange {
    get_with(address, path, &format!("Authorization: {RIGHT}\r\n"))
}

#[test]
fn a_protected_file_asks_for_a_password_and_stays_out_of_shared_caches() {
    let Some((server, root)) = protected_server("static", 10) else {
        return;
    };

    let refused = get(&server.address, "/admin/secret.txt");
    assert_eq!(refused.status, 401, "{refused:?}");
    assert_eq!(
        refused.header("www-authenticate"),
        Some(r#"Basic realm="Staging", charset="UTF-8""#)
    );
    assert!(!refused.text().contains("the secret"), "{refused:?}");

    // `alice:wrong`
    let wrong = get_with(
        &server.address,
        "/admin/secret.txt",
        "Authorization: Basic YWxpY2U6d3Jvbmc=\r\n",
    );
    assert_eq!(wrong.status, 401, "{wrong:?}");

    let admitted = authorized(&server.address, "/admin/secret.txt");
    assert_eq!(admitted.status, 200, "{admitted:?}");
    assert_eq!(admitted.text(), "the secret");
    assert_eq!(
        admitted.header("cache-control"),
        Some("private, max-age=3600")
    );

    let open = get(&server.address, "/open.txt");
    assert_eq!(open.status, 200, "{open:?}");
    assert_eq!(open.header("cache-control"), Some("public, max-age=3600"));

    // A site that turns the table off serves the same file to anybody.
    let off = get_as(&server.address, "open.test", "/admin/secret.txt");
    assert_eq!(off.status, 200, "{off:?}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn no_other_spelling_of_a_protected_path_gets_round_the_password() {
    let Some((server, root)) = protected_server("spellings", 10) else {
        return;
    };

    for path in [
        "/%61dmin/secret.txt",
        "/Admin/secret.txt",
        "//admin/secret.txt",
        "/admin//secret.txt",
        "/x/../admin/secret.txt",
        "/%2e/admin/secret.txt",
        "/admin%2Fsecret.txt",
        "/admin%5Csecret.txt",
        "/admin./secret.txt",
        "/admin/health/../secret.txt",
        "/index.php/admin",
    ] {
        let answer = get(&server.address, path);
        assert_eq!(answer.status, 401, "{path}: {answer:?}");
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn the_application_is_told_who_got_in_and_nobody_else() {
    let Some((server, root)) = protected_server("application", 10) else {
        return;
    };

    let admitted = authorized(&server.address, "/admin/users");
    assert_eq!(admitted.text(), "user=alice type=Basic", "{admitted:?}");
    assert_eq!(
        admitted.header("cache-control"),
        Some("private, max-age=60")
    );

    let open = get_with(&server.address, "/elsewhere", "Remote-User: mallory\r\n");
    assert_eq!(open.text(), "user= type=", "{open:?}");
    assert_eq!(open.header("cache-control"), Some("public, max-age=60"));

    let excepted = get(&server.address, "/admin/health");
    assert_eq!(excepted.status, 200, "{excepted:?}");
    assert_eq!(excepted.text(), "user= type=");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_redirect_under_a_protected_path_asks_first() {
    let Some((server, root)) = protected_server("redirect", 10) else {
        return;
    };

    let refused = get(&server.address, "/admin/old");
    assert_eq!(refused.status, 401, "{refused:?}");

    let admitted = authorized(&server.address, "/admin/old");
    assert_eq!(admitted.status, 301, "{admitted:?}");
    assert_eq!(admitted.header("cache-control"), Some("private"));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn guessing_is_cut_off_with_a_429() {
    let Some((server, root)) = protected_server("guessing", 2) else {
        return;
    };

    // `alice:a`, `alice:b`, `alice:c`
    let statuses: Vec<u16> = ["YWxpY2U6YQ==", "YWxpY2U6Yg==", "YWxpY2U6Yw=="]
        .iter()
        .map(|guess| {
            get_with(
                &server.address,
                "/admin",
                &format!("Authorization: Basic {guess}\r\n"),
            )
            .status
        })
        .collect();
    assert_eq!(statuses, [401, 401, 429]);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_grpc_call_is_refused_in_a_way_a_grpc_client_reads() {
    let Some((server, root)) = protected_server("grpc", 10) else {
        return;
    };

    let refused = post_grpc(&server.address, "/admin/Service/Method").to_ascii_lowercase();
    assert!(refused.starts_with("http/1.1 200"), "{refused}");
    assert!(refused.contains("grpc-status: 16"), "{refused}");

    let _ = std::fs::remove_dir_all(&root);
}
