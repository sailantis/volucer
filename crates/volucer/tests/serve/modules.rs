//! One embedded interpreter shared by several `embedded_language` backends.
//!
//! The fixture module is used because it reports one process-global engine: a second `start` would be
//! refused, so a server that starts with two backends sharing one `[modules.<name>]` entry proves
//! the host loaded the module once and attached both lane pools to that engine.

use std::path::PathBuf;

use crate::harness::*;

#[cfg(windows)]
const FIXTURE_NAME: &str = "volucer_module_fixture.dll";
#[cfg(target_os = "macos")]
const FIXTURE_NAME: &str = "libvolucer_module_fixture.dylib";
#[cfg(all(unix, not(target_os = "macos")))]
const FIXTURE_NAME: &str = "libvolucer_module_fixture.so";

fn fixture_module() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("VOLUCER_MODULE_FIXTURE") {
        let path = PathBuf::from(path);
        return path.is_file().then_some(path);
    }
    let mut dir = std::env::current_exe().ok()?;
    dir.pop();
    if dir.file_name().is_some_and(|name| name == "deps") {
        dir.pop();
    }
    let candidate = dir.join(FIXTURE_NAME);
    candidate.is_file().then_some(candidate)
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("volucer-modules-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the scratch directory");
    dir
}

#[test]
fn two_embedded_language_backends_share_one_named_module_in_different_modes() {
    require_binary!(binary);
    let Some(fixture) = fixture_module() else {
        skip_or_fail!(
            "the fixture module is not built (run `cargo build -p volucer-module-fixture`)"
        );
    };

    let root = scratch("mixed");
    let entrypoint = root.join("worker.php");
    std::fs::write(&entrypoint, "<?php // the fixture only needs a path\n").expect("entrypoint");
    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\n\
         http = \"127.0.0.1:0\"\n\
         document_root = {root}\n\
         default_backend = \"api\"\n\
         \n\
         [modules.fixture]\n\
         path = {module}\n\
         \n\
         [backends.api]\n\
         kind = \"embedded_language\"\n\
         module = \"fixture\"\n\
         request_timeout = \"30s\"\n\
         lanes = 2\n\
         \n\
         [backends.app]\n\
         kind = \"embedded_language\"\n\
         module = \"fixture\"\n\
         request_timeout = \"30s\"\n\
         lanes = 2\n\
         mode = \"worker\"\n\
         entrypoint = {entrypoint}\n\
         \n\
         [sites.api]\n\
         hosts = [\"api.test\"]\n\
         document_root = {root}\n\
         default_backend = \"api\"\n\
         \n\
         [sites.app]\n\
         hosts = [\"app.test\"]\n\
         document_root = {root}\n\
         default_backend = \"app\"\n",
        root = toml_string(&root.display().to_string()),
        module = toml_string(&fixture.display().to_string()),
        entrypoint = toml_string(&entrypoint.display().to_string()),
    );
    std::fs::write(&config_path, config).expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        panic!(
            "the server did not start from {}; sharing one module across two backends failed",
            config_path.display()
        )
    };
    let address = server
        .http_address
        .clone()
        .expect("the config asks for an http listener");

    let per_request = http_get_with(&address, "/one.fixture", &[("Host", "api.test")]);
    assert_eq!(
        per_request.status,
        200,
        "the per-request backend must serve: {}",
        per_request.text()
    );
    assert!(
        per_request.text().contains("GET /one.fixture"),
        "the per-request lane should have answered the request, got {:?}",
        per_request.text()
    );

    let worker = http_get_with(&address, "/two.fixture", &[("Host", "app.test")]);
    assert_eq!(
        worker.status,
        200,
        "the worker backend must serve: {}",
        worker.text()
    );
    assert!(
        worker.text().starts_with("worker "),
        "the worker lane should have answered through vm_worker_run, got {:?}",
        worker.text()
    );
    assert!(
        worker.text().contains("/two.fixture"),
        "the worker response must name the request path, got {:?}",
        worker.text()
    );
}
