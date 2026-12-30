//! `[headers]` through a real listener: on a file, on a backend's answer and on the server's own.

use std::path::PathBuf;

use crate::basic_auth::{echo_backend, get_with, HASH, RIGHT};
use crate::harness::*;

fn headers_server(name: &str) -> Option<(Server, PathBuf)> {
    let root = static_root(&format!("headers-{name}"));
    std::fs::create_dir_all(root.join("admin")).expect("create the protected directory");
    std::fs::write(root.join("open.txt"), "for anybody").expect("write the open file");
    std::fs::write(root.join("admin/secret.txt"), "the secret").expect("write the secret");
    std::fs::write(root.join("index.php"), "<?php").expect("write the front controller");

    let server = start_from_toml(&format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}
default_backend = "echo"

[server.headers]
set = {{ "X-Frame-Options" = "DENY", "CDN-Cache-Control" = "max-age=60" }}
default = {{ "Cache-Control" = "public, max-age=5", "X-Extra" = "yes" }}
remove = ["Content-Type"]

[server.basic_auth]
users = {{ alice = "{HASH}" }}
paths = ["/admin"]

[sites.other]
hosts = ["other.test"]
document_root = {root:?}

[sites.other.headers]
set = {{ "X-Frame-Options" = "SAMEORIGIN" }}

[backends.echo]
kind = "external"
socket = "{backend}"
"#,
        root = root.to_string_lossy(),
        backend = echo_backend(),
    ))?;
    Some((server, root.to_path_buf()))
}

#[test]
fn the_rules_reach_a_file_a_backend_and_an_error() {
    let Some((server, root)) = headers_server("everywhere") else {
        return;
    };

    for (path, status) in [("/open.txt", 200), ("/elsewhere", 200), ("/admin", 401)] {
        let answer = get(&server.address, path);
        assert_eq!(answer.status, status, "{path}: {answer:?}");
        assert_eq!(answer.header("x-frame-options"), Some("DENY"), "{path}");
        assert_eq!(answer.header("x-extra"), Some("yes"), "{path}");
        assert_eq!(answer.header("content-type"), None, "{path}");
    }
    // `default` leaves what the producer said.
    let file = get(&server.address, "/open.txt");
    assert_eq!(file.header("cache-control"), Some("public, max-age=3600"));

    let own = get_as(&server.address, "other.test", "/open.txt");
    assert_eq!(own.header("x-frame-options"), Some("SAMEORIGIN"));
    assert_eq!(own.header("x-extra"), Some("yes"));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn no_rule_lets_a_shared_cache_keep_a_protected_answer() {
    let Some((server, root)) = headers_server("restricted") else {
        return;
    };

    let admitted = get_with(
        &server.address,
        "/admin/secret.txt",
        &format!("Authorization: {RIGHT}\r\n"),
    );
    assert_eq!(admitted.status, 200, "{admitted:?}");
    assert_eq!(admitted.header("cdn-cache-control"), None);
    assert_eq!(
        admitted.header("cache-control"),
        Some("private, max-age=3600")
    );

    let _ = std::fs::remove_dir_all(&root);
}
