//! `well_known` through a real listener: files under `/.well-known/`, and the application for the
//! rest.

use crate::basic_auth::echo_backend;
use crate::harness::*;

#[test]
fn a_published_well_known_serves_its_files_and_asks_the_application_for_the_rest() {
    let root = static_root("well-known");
    std::fs::create_dir_all(root.join(".well-known")).expect("create the directory");
    std::fs::write(root.join(".well-known/security.txt"), "Contact: x").expect("write the file");
    std::fs::write(root.join(".well-known/.env"), "SECRET").expect("write the hidden file");
    std::fs::write(root.join(".env"), "SECRET").expect("write the hidden file");
    std::fs::write(root.join("index.php"), "<?php").expect("write the front controller");

    let Some(server) = start_from_toml(&format!(
        r#"
[server]
http = "127.0.0.1:0"
document_root = {root:?}
default_backend = "echo"
well_known = true

[sites.closed]
hosts = ["closed.test"]
document_root = {root:?}
well_known = false

[backends.echo]
kind = "external"
socket = "{backend}"
"#,
        root = root.to_string_lossy(),
        backend = echo_backend(),
    )) else {
        return;
    };

    let file = get(&server.address, "/.well-known/security.txt");
    assert_eq!(file.status, 200, "{file:?}");
    assert_eq!(file.text(), "Contact: x");

    let app = get(&server.address, "/.well-known/openid-configuration");
    assert_eq!(app.status, 200, "{app:?}");
    assert!(app.text().starts_with("user="), "{app:?}");

    for path in ["/.env", "/.well-known/.env"] {
        let hidden = get(&server.address, path);
        assert_eq!(hidden.status, 404, "{path}: {hidden:?}");
    }
    let closed = get_as(&server.address, "closed.test", "/.well-known/security.txt");
    assert_eq!(closed.status, 404, "{closed:?}");

    let _ = std::fs::remove_dir_all(&root);
}
