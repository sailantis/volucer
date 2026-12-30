//! `[path_access]` through a real listener: which addresses get which paths.
//!
//! Every request comes from the loopback, so what the table allows decides whether the client is
//! inside or outside.

use std::path::PathBuf;

use crate::basic_auth::{echo_backend, get_with, HASH, RIGHT};
use crate::harness::*;

/// The loopback, which every test request comes from.
const INSIDE: &str = "127.0.0.1";
/// A range it is not in.
const OUTSIDE: &str = "10.0.0.0/8";

/// A listener whose `/admin` only `allowed` may reach, with a password on top.
fn restricted_server(name: &str, allowed: &str) -> Option<(Server, PathBuf)> {
    let root = static_root(&format!("path-access-{name}"));
    std::fs::create_dir_all(root.join("admin")).expect("create the restricted directory");
    std::fs::write(root.join("admin/secret.txt"), "the secret").expect("write the secret");
    std::fs::write(root.join("open.txt"), "for anybody").expect("write the open file");
    std::fs::write(root.join("index.php"), "<?php").expect("write the front controller");

    let server = start_from_toml(&format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}
default_backend = "echo"

[server.path_access]
default = "deny"
rules = [{{ action = "allow", range = "{allowed}" }}]
paths = ["/admin"]
except = ["/admin/health"]

[server.basic_auth]
users = {{ alice = "{HASH}" }}
paths = ["/admin"]
except = ["/admin/health"]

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
fn an_outside_address_is_refused_before_it_is_asked_for_a_password() {
    let Some((server, root)) = restricted_server("outside", OUTSIDE) else {
        return;
    };

    for path in [
        "/admin/secret.txt",
        "/%61dmin/secret.txt",
        "/ADMIN/secret.txt",
        "/index.php/admin",
    ] {
        let refused = get(&server.address, path);
        assert_eq!(refused.status, 403, "{path}: {refused:?}");
        assert_eq!(refused.header("www-authenticate"), None, "{path}");
        // Error pages already say `no-store`; `private` is added to it.
        assert_eq!(
            refused.header("cache-control"),
            Some("private, no-store"),
            "{path}"
        );
    }
    // The right password does not help from outside.
    let refused = get_with(
        &server.address,
        "/admin/secret.txt",
        &format!("Authorization: {RIGHT}\r\n"),
    );
    assert_eq!(refused.status, 403, "{refused:?}");

    for path in ["/open.txt", "/admin/health"] {
        let open = get(&server.address, path);
        assert_eq!(open.status, 200, "{path}: {open:?}");
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_inside_address_still_needs_the_password_and_the_answer_stays_private() {
    let Some((server, root)) = restricted_server("inside", INSIDE) else {
        return;
    };

    let asked = get(&server.address, "/admin/secret.txt");
    assert_eq!(asked.status, 401, "{asked:?}");

    let admitted = get_with(
        &server.address,
        "/admin/secret.txt",
        &format!("Authorization: {RIGHT}\r\n"),
    );
    assert_eq!(admitted.status, 200, "{admitted:?}");
    assert_eq!(
        admitted.header("cache-control"),
        Some("private, max-age=3600")
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_grpc_call_from_outside_is_permission_denied() {
    let Some((server, root)) = restricted_server("grpc", OUTSIDE) else {
        return;
    };

    let refused = post_grpc(&server.address, "/admin/Service/Method").to_ascii_lowercase();
    assert!(refused.starts_with("http/1.1 200"), "{refused}");
    assert!(refused.contains("grpc-status: 7"), "{refused}");

    let _ = std::fs::remove_dir_all(&root);
}
