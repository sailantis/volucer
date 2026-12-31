//! WebSocket events for an `embedded_language` backend in `mode = "worker"`.
//!
//! A WebSocket event is an ordinary request whose body is the payload and whose response body becomes
//! the reply frame. The embedded interpreter reads `WEBSOCKET_*` from its server parameters; this test
//! drives the dispatcher against the fixture module and asserts that the event reaches a lane and its
//! answer comes back as a frame.

use std::path::PathBuf;

use bytes::Bytes;
use volucer_core::config::Config;
use volucer_server::Dispatcher;
use volucer_worker::message::WsKind;

#[cfg(windows)]
const FIXTURE_NAME: &str = "volucer_module_fixture.dll";
#[cfg(target_os = "macos")]
const FIXTURE_NAME: &str = "libvolucer_module_fixture.dylib";
#[cfg(all(unix, not(target_os = "macos")))]
const FIXTURE_NAME: &str = "libvolucer_module_fixture.so";

fn fixture_path() -> PathBuf {
    if let Some(path) = std::env::var_os("VOLUCER_MODULE_FIXTURE") {
        return PathBuf::from(path);
    }
    let mut dir = std::env::current_exe().expect("the test binary has a path");
    dir.pop();
    if dir.file_name().is_some_and(|name| name == "deps") {
        dir.pop();
    }
    dir.join(FIXTURE_NAME)
}

#[tokio::test]
async fn an_embedded_worker_answers_a_websocket_event_as_a_reply_frame() {
    let path = fixture_path();
    if !path.is_file() {
        eprintln!(
            "skip an_embedded_worker_answers_a_websocket_event_as_a_reply_frame: {} is missing; \
             build -p volucer-module-fixture first",
            path.display()
        );
        return;
    }
    let module = format!("{:?}", path.display().to_string());
    let text = format!(
        r#"
[server]
http = "127.0.0.1:8080"
document_root = "."

[backends.app]
kind = "embedded_language"
module = {module}
request_timeout = "30s"
lanes = 1
mode = "worker"
entrypoint = "worker.php"
"#
    );
    let config = Config::from_toml(&text).expect("parses");
    let dispatcher = Dispatcher::from_config(&config, volucer_fcgi::Routing::default())
        .expect("the dispatcher builds");
    assert!(
        dispatcher.serves_websockets("app"),
        "an embedded worker loop can serve WebSocket endpoints"
    );

    let frame = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        dispatcher.dispatch_websocket(
            "app",
            "example",
            7,
            WsKind::Message,
            false,
            "/ws?token=x",
            &[],
            None,
            None,
            None,
            Some(Bytes::from_static(b"hello")),
        ),
    )
    .await
    .expect("the event is answered in time")
    .expect("the event is served");

    // The fixture echoes the path and the structured WebSocket fields it received through the ABI.
    match frame {
        Some(volucer_websocket::Frame::Text(payload)) => {
            let text = String::from_utf8_lossy(&payload);
            assert!(
                text.contains("/ws")
                    && text.contains("event=message")
                    && text.contains("connection=7")
                    && text.contains("binary=0")
                    && text.contains("payload=hello"),
                "the reply frame carries the fixture's worker answer: {text}"
            );
        }
        other => panic!("expected a text frame, got {other:?}"),
    }
}
