//! Token buckets: the process-wide limit, per-route limits, and their reload semantics.
//!
//! Two properties dominate. A limit is *checked before anything does work*, so a throttled request
//! costs a header parse rather than a disk read; and a reload must not hand a caller a fresh
//! allowance, because that would make a reload a way to reset a limit.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use volucer_core::config::Config;
use volucer_core::sites::Sites;
use volucer_fcgi::Routing;
use volucer_http::HttpLimits;
use volucer_server::Dispatcher;

use crate::harness::*;

/// A server whose requests are answered by the static layer, with a rate limit in front of it.
///
/// The static layer is deliberate: it answers without PHP, so the refusal cannot be confused with a
/// backend failure, and a request that reaches it is observable as a 200.
fn rate_limited_server(limit: volucer_core::RateLimitPolicy) -> Option<Server> {
    let root = static_root("rate-limit");
    let routing = Routing {
        document_root: root.to_path_buf(),
        front_controller: Some("index.php".to_string()),
        ..Routing::default()
    };
    let dispatcher = Dispatcher::from_config(&unreachable_config(), routing.clone())
        .expect("a dispatcher that starts no process");
    let sites = Arc::new(sites_for(&routing, static_config()));
    let handles = volucer_http::ReloadHandles::new(Arc::new(volucer_http::Registry::new(
        volucer_http::SharedState::new((*sites).clone()),
    )))
    .with_rate_limit(Arc::new(volucer_http::RateLimitCell::new(Some(limit))));

    Server::start_with_handles(dispatcher, HttpLimits::default(), handles)
}

/// A server whose static layer answers `/api/*` and whose route table states its own limit.
///
/// The static layer is deliberate: it answers without PHP, so a refusal cannot be confused with a
/// backend failure and a request that reaches it is observable as a 200 — the same fixture reasoning
/// the process-wide limit tests use, one level down. `/api` is a plain prefix with no `root`, so the
/// path is joined as written and `/api/a.css` is served from `root/api/a.css`.
fn route_limited_server(routes: &str) -> Option<Server> {
    let root = static_root("route-limit");
    std::fs::create_dir_all(root.join("api")).expect("create api");
    for name in ["a.css", "b.css", "c.css", "d.css"] {
        std::fs::write(root.join("api").join(name), "body { margin: 0 }")
            .expect("write a css file");
    }
    let routing = Routing {
        document_root: root.to_path_buf(),
        front_controller: Some("index.php".to_string()),
        ..Routing::default()
    };
    let text = format!(
        "[server]\nhttp = \"127.0.0.1:0\"\ndocument_root = {root:?}\n\
         front_controller = \"index.php\"\n\
         static_files = {{ enabled = true }}\n{routes}"
    );
    let config = volucer_core::config::Config::from_toml(&text).expect("the test's file parses");
    config.validate().expect("a route limit validates");
    let sites = Arc::new(Sites::from_config(&config, &routing.document_root));
    let dispatcher = Dispatcher::from_config(&unreachable_config(), routing.clone())
        .expect("a dispatcher that starts no process");
    let handles = volucer_http::ReloadHandles::new(Arc::new(volucer_http::Registry::new(
        volucer_http::SharedState::new((*sites).clone()),
    )));
    Server::start_with_handles(dispatcher, HttpLimits::default(), handles)
}

#[test]
fn a_route_limit_throttles_only_the_route_that_states_it() {
    // The stated use: one expensive endpoint gets a tight allowance while the rest of the deployment
    // is untouched. `/api` allows one request; `/assets/app.css` matches no route and must not be
    // affected at all.
    let Some(server) = route_limited_server(
        "\n[[server.routes]]\npath_prefix = \"/api\"\npolicy = \"static\"\n\
         rate_limit = { rate = 1, interval_ms = 3600000, key = \"ip\" }\n",
    ) else {
        return;
    };

    assert_eq!(
        get(&server.address, "/api/a.css").status,
        200,
        "the fixture must serve the route from disk so a refusal is unambiguous"
    );
    let refused = get(&server.address, "/api/b.css");
    assert_eq!(refused.status, 429, "{refused:?}");
    assert_eq!(refused.header("retry-after"), Some("3600"), "{refused:?}");

    // **The half that makes a route limit usable**: a path that matched no route keeps working. A
    // limit that throttled the whole site would be a deployment-wide limit written in the wrong
    // place, which is what this key must not become.
    for _ in 0..3 {
        assert_eq!(
            get(&server.address, "/assets/app.css").status,
            200,
            "an unlimited path must not be charged to the route's bucket"
        );
    }
}

#[test]
fn a_route_limit_and_the_rest_of_the_site_are_independent_buckets_over_one_client() {
    // Two buckets rather than one shared counter, which is the whole reason this is a config key
    // rather than a redesign of the limiter: a policy owns its own table. The route's single token is
    // spent, and the same client is still admitted to a path the route does not select.
    let Some(server) = route_limited_server(
        "\n[[server.routes]]\npath_prefix = \"/api\"\npolicy = \"static\"\n\
         rate_limit = { rate = 1, interval_ms = 3600000, key = \"ip\" }\n",
    ) else {
        return;
    };

    assert_eq!(get(&server.address, "/api/a.css").status, 200);
    assert_eq!(
        get(&server.address, "/api/b.css").status,
        429,
        "the route's single token is spent"
    );
    assert_eq!(
        get(&server.address, "/assets/app.css").status,
        200,
        "an unmatched path must not have been charged to the route's bucket"
    );
}

#[test]
fn a_route_over_its_own_limit_does_not_spend_the_process_bucket() {
    // The ordering rule the documentation promises: the process limit is consulted first and a route
    // limit is additive. A route's refusal must therefore not consume the deployment's allowance —
    // otherwise hitting one endpoint would push the process-wide limit over for everybody.
    let root = static_root("route-limit-order");
    std::fs::create_dir_all(root.join("api")).expect("create api");
    for name in ["a.css", "b.css"] {
        std::fs::write(root.join("api").join(name), "body { margin: 0 }")
            .expect("write a css file");
    }
    let routing = Routing {
        document_root: root.to_path_buf(),
        front_controller: Some("index.php".to_string()),
        ..Routing::default()
    };
    let text = format!(
        "[server]\nhttp = \"127.0.0.1:0\"\ndocument_root = {root:?}\n\
         front_controller = \"index.php\"\n\
         static_files = {{ enabled = true }}\n\
         [server.rate_limit]\nrate = 100\ninterval_ms = 3600000\nburst = 100\n\
         [[server.routes]]\npath_prefix = \"/api\"\npolicy = \"static\"\n\
         rate_limit = {{ rate = 1, interval_ms = 3600000, key = \"ip\" }}\n"
    );
    let config = volucer_core::config::Config::from_toml(&text).expect("parses");
    config.validate().expect("validates");
    let sites = Arc::new(Sites::from_config(&config, &routing.document_root));
    let dispatcher = Dispatcher::from_config(&unreachable_config(), routing.clone())
        .expect("a dispatcher that starts no process");
    let limit = config
        .server
        .rate_limiter()
        .expect("valid")
        .expect("the table states one");
    let handles = volucer_http::ReloadHandles::new(Arc::new(volucer_http::Registry::new(
        volucer_http::SharedState::new((*sites).clone()),
    )))
    .with_rate_limit(Arc::new(volucer_http::RateLimitCell::new(Some(limit))));
    let Some(server) = Server::start_with_handles(dispatcher, HttpLimits::default(), handles)
    else {
        panic!("the listener must start");
    };

    assert_eq!(get(&server.address, "/api/a.css").status, 200);
    assert_eq!(
        get(&server.address, "/api/b.css").status,
        429,
        "the route's limit is the one that refused"
    );
    // The process bucket had 100 tokens and one was spent by the request that reached it. If a route
    // refusal charged the process bucket too, this loop would run out far sooner.
    for n in 0..98 {
        assert_eq!(
            get(&server.address, "/assets/app.css").status,
            200,
            "request {n} must still be inside the process allowance"
        );
    }
}

#[test]
fn a_route_limit_is_reloadable_and_keeps_a_callers_tokens() {
    // The same promise the process limit's `SIGHUP` makes, one level down: tightening a rate applies
    // to the usage a caller already has rather than granting a fresh burst. Without this a reload
    // would be a way to reset every bucket by editing an unrelated line.
    let root = static_root("route-limit-reload");
    std::fs::create_dir_all(root.join("api")).expect("create api");
    for name in ["a.css", "b.css", "c.css", "d.css"] {
        std::fs::write(root.join("api").join(name), "body { margin: 0 }")
            .expect("write a css file");
    }
    let routing = Routing {
        document_root: root.to_path_buf(),
        front_controller: Some("index.php".to_string()),
        ..Routing::default()
    };
    let text = |rate: u32| {
        format!(
            "[server]\nhttp = \"127.0.0.1:0\"\ndocument_root = {root:?}\n\
             front_controller = \"index.php\"\n\
             static_files = {{ enabled = true }}\n\
             [[server.routes]]\npath_prefix = \"/api\"\npolicy = \"static\"\n\
             rate_limit = {{ rate = {rate}, interval_ms = 3600000, key = \"ip\" }}\n"
        )
    };
    let first = volucer_core::config::Config::from_toml(&text(2)).expect("parses");
    first.validate().expect("validates");
    let sites = Arc::new(Sites::from_config(&first, &routing.document_root));
    let dispatcher = Dispatcher::from_config(&unreachable_config(), routing.clone())
        .expect("a dispatcher that starts no process");
    let registry = Arc::new(volucer_http::Registry::new(volucer_http::SharedState::new(
        (*sites).clone(),
    )));
    let handles = volucer_http::ReloadHandles::new(Arc::clone(&registry));
    let Some(server) = Server::start_with_handles(dispatcher, HttpLimits::default(), handles)
    else {
        panic!("the listener must start");
    };

    // Spend the allowance of two.
    assert_eq!(get(&server.address, "/api/a.css").status, 200);
    assert_eq!(get(&server.address, "/api/b.css").status, 200);
    assert_eq!(get(&server.address, "/api/c.css").status, 429);

    // Reload with the same identity and a lower rate: the caller keeps the empty bucket, so the next
    // request is still refused rather than handed a fresh allowance.
    let second = volucer_core::config::Config::from_toml(&text(1)).expect("parses");
    second.validate().expect("validates");
    let _carried = registry.apply(
        Sites::from_config(&second, &routing.document_root),
        Arc::new(second.grpc_grants_all()),
        std::collections::BTreeMap::new(),
    );
    assert_eq!(
        get(&server.address, "/api/d.css").status,
        429,
        "a reload that changes only the rate must not hand the caller a new bucket"
    );
}

/// A policy of `burst` requests, refilling slowly enough that a test cannot outlast it.
fn slow_limit(burst: u32) -> volucer_core::RateLimitPolicy {
    volucer_core::RateLimitPolicy::new(
        volucer_core::KeyMode::Ip,
        None,
        1,
        Duration::from_secs(3600),
        Some(burst),
        None,
    )
    .expect("the test's policy is valid")
}

#[test]
fn a_request_over_the_rate_limit_is_a_429_with_a_retry_after() {
    let Some(server) = rate_limited_server(slow_limit(2)) else {
        return;
    };

    // Two requests inside the burst, and both reach the static layer.
    for n in 0..2 {
        let response = get(&server.address, "/assets/app.css");
        assert_eq!(response.status, 200, "request {n}: {response:?}");
    }

    let refused = get(&server.address, "/assets/app.css");
    assert_eq!(refused.status, 429, "{refused:?}");
    assert_eq!(refused.reason, "Too Many Requests");
    // **`Retry-After` is the whole reason a client can act on a 429.** Its absence is what turns a
    // rate limit into a request that is retried immediately, for ever. One hour is the configured
    // interval, so the number is the limiter's own arithmetic rather than a constant.
    assert_eq!(refused.header("retry-after"), Some("3600"), "{refused:?}");
    assert_eq!(
        refused.header("cache-control"),
        Some("no-store"),
        "a cacheable 429 would be served to every other client: {refused:?}"
    );
    assert!(
        refused.text().contains("rate limit"),
        "the page has to say what happened: {}",
        refused.text()
    );
}

/// **A `grpc_proto` grant is widened by re-reading the files, exactly as a written list is.**
///
/// The end-to-end half of the feature: `expand_grpc_proto` on the configuration, then the same
/// `apply` a `SIGHUP` reaches. Asserted through the socket rather than on the `Config`, because the
/// claim is that a *running listener* consults the grants its snapshot carries — a test that only
/// checked the expanded list would pass on an implementation that read the files and installed
/// nothing.
///
/// The `.proto` file is rewritten between the two halves, which is the whole point of the key: the
/// set of services comes from the file, so a deploy that adds one is a reload rather than an edit to
/// `volucer.toml`.
#[test]
fn a_reload_follows_a_proto_file_on_a_running_listener() {
    if let Some(reason) = skip_reason() {
        report_skip(reason);
        return;
    }

    let fixture = proto_fixture("reload");
    // One file, one package: `admin.proto` is a file a later deploy adds, and its service is granted
    // only once the entry that reaches it exists.
    fixture.write("greeter.proto", "package greeter;\nservice Greeter {}");

    let script = example_worker();
    let text_for = |entries: &str| {
        format!(
            r#"
[server]
default_backend = "app"
http = "127.0.0.1:0"
[backends.app]
kind = "worker"
command = 'php "{}"'
workers = 1
grpc_proto = [{entries}]
"#,
            script.display()
        )
    };

    let mut before = Config::from_toml(&text_for(r#""greeter.proto""#)).expect("the first file");
    before.validate().expect("a proto path validates");
    before
        .expand_grpc_proto(&fixture.0)
        .expect("the first file resolves a service");

    // The second generation names a file that did not exist when the server started. That is the
    // shape this key is for: the grant comes out of the application's own `.proto` files rather
    // than out of a list somebody maintains by hand in `volucer.toml`.
    fixture.write("admin.proto", "package admin;\nservice Admin {}");
    let mut after =
        Config::from_toml(&text_for(r#""greeter.proto", "admin.proto""#)).expect("the second file");
    after.validate().expect("two proto paths validate");
    after
        .expand_grpc_proto(&fixture.0)
        .expect("both files resolve a service");

    let routing = front_controller_routing();
    let document_root = routing.document_root.clone();
    let sites = Arc::new(sites_for(
        &routing,
        volucer_core::config::StaticConfig::default(),
    ));
    let handles = volucer_http::ReloadHandles::new(Arc::new(volucer_http::Registry::new(
        volucer_http::SharedState::new((*sites).clone()),
    )))
    .with_grpc_grants(Arc::new(before.grpc_grants_all()));

    let dispatcher = match Dispatcher::from_config(&before, routing.clone()) {
        Ok(dispatcher) => dispatcher,
        Err(err) => {
            eprintln!("skipping: the worker pool could not start: {err}");
            return;
        }
    };
    let Some(server) = Server::start_with_handles(dispatcher, HttpLimits::default(), handles)
    else {
        panic!("the listener must start");
    };
    let address = server.address.clone();

    let reached_a_worker = |path: &str| -> (String, bool) {
        let body = b"\x00\x00\x00\x00\x05hello";
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: example.test\r\n\
             Content-Type: application/grpc+proto\r\nTE: trailers\r\nContent-Length: {}\r\n\
             Connection: close\r\n\r\n",
            body.len()
        );
        let mut raw = head.into_bytes();
        raw.extend_from_slice(body);
        let answer = String::from_utf8_lossy(&exchange_raw(&address, &raw)).into_owned();
        let asked = answer.contains("hello from volucer's gRPC handler");
        (answer, asked)
    };

    // The service the first `.proto` declared: granted, and the application implements `SayHello`,
    // so the reply carries its message. Asserted on the *method* the handler accepts, because that
    // is the signal "a worker was asked": an ungranted service never reaches one at all.
    let (answer, asked) = reached_a_worker("/greeter.Greeter/SayHello");
    assert!(
        asked,
        "the service came from the .proto file and must be granted.\nGot: {answer}"
    );

    // The service the second `.proto` declares, before the reload.
    let (answer, asked) = reached_a_worker("/admin.Admin/SayHello");
    assert!(
        !asked,
        "the service is not granted yet, so no worker may be asked.\nGot: {answer}"
    );
    let (_, tail) = answer.split_once("\r\n0\r\n").unwrap_or((&answer, ""));
    assert!(
        tail.to_ascii_lowercase().contains("grpc-status: 12"),
        "an ungranted service is UNIMPLEMENTED before the reload.\nGot: {answer}"
    );

    let _ = server.reload.apply(
        Sites::from_config(&after, &document_root),
        Arc::new(after.grpc_grants_all()),
        std::collections::BTreeMap::new(),
    );

    let (answer, asked) = reached_a_worker("/admin.Admin/SayHello");
    assert!(
        asked,
        "re-reading the .proto must widen the grant on the running listener.\nGot: {answer}"
    );

    drop(server);
}

/// A `grpc_proto` entry that resolves nothing refuses the reload, leaving the grants it had.
///
/// The counterpart, and the direction that matters: a reload that resolved nothing must not install
/// an empty grant, because an empty grant is a worker that answers `UNIMPLEMENTED` to everything with
/// no line saying why. `Registry::apply` is never reached here — the refusal happens while the
/// configuration is loaded, which is what makes "the previous one is still serving" true.
#[test]
fn a_reload_that_resolves_no_service_keeps_the_grants_it_had() {
    let fixture = proto_fixture("refuse");
    fixture.write("greeter.proto", "package greeter;\nservice Greeter {}");

    let text = r#"
[server]
default_backend = "app"
http = "127.0.0.1:8080"
[backends.app]
kind = "worker"
command = "php worker.php"
grpc_proto = ["greeter.proto"]
"#;
    let mut config = Config::from_toml(text).expect("the file parses");
    config.validate().expect("a proto path validates");
    config.expand_grpc_proto(&fixture.0).expect("expands");
    let grants = Arc::new(config.grpc_grants_all());
    assert!(grants["app"].granted("/greeter.Greeter/SayHello").is_some());

    // The `.proto` now declares only a message, so there is nothing to grant.
    fixture.write("greeter.proto", "package greeter;\nmessage OnlyA { }");
    let mut next = Config::from_toml(text).expect("the file parses");
    next.validate().expect("a proto path validates");
    let err = next
        .expand_grpc_proto(&fixture.0)
        .expect_err("a set that resolves nothing must refuse");
    assert!(
        err.to_string().contains("resolved no gRPC service"),
        "{err}"
    );

    // And the grant the running generation holds is untouched, because nothing replaced it.
    assert!(
        grants["app"].granted("/greeter.Greeter/SayHello").is_some(),
        "a refused expansion must leave the installed grants alone"
    );
}

/// A `.proto` fixture that removes itself, named after the test so two tests cannot collide.
struct ProtoFixture(PathBuf);

impl ProtoFixture {
    fn write(&self, relative: &str, text: &str) {
        let path = self.0.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create the parent");
        }
        std::fs::write(&path, text).expect("write the fixture");
    }
}

impl Drop for ProtoFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn proto_fixture(name: &str) -> ProtoFixture {
    // Unique per call for the reason `static_root` documents: the name alone did not keep two
    // fixtures apart, and this function deletes the directory it is about to reuse.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "volucer-http-proto-{name}-{}-{unique}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).expect("create the fixture");
    ProtoFixture(path)
}

/// **A reload replaces the limit, and a depleted caller stays depleted.**
///
/// The property that makes a reloadable limit a limit: a naive swap would hand every caller a fresh
/// burst, which is a limit that can be escaped by asking the operator to edit the file and signal.
/// The change here is only the interval, so the identity is unchanged and every bucket must survive.
///
/// Asserted through the socket, because the cell's own unit test cannot show that a *running listener*
/// consults the replacement rather than a stale copy.
#[test]
fn a_reloaded_rate_limit_does_not_hand_out_a_fresh_allowance() {
    let root = static_root("rate-limit-reload");
    let routing = Routing {
        document_root: root.to_path_buf(),
        front_controller: Some("index.php".to_string()),
        ..Routing::default()
    };
    let dispatcher = Dispatcher::from_config(&unreachable_config(), routing.clone())
        .expect("a dispatcher that starts no process");
    let sites = Arc::new(sites_for(&routing, static_config()));
    let cell = Arc::new(volucer_http::RateLimitCell::new(Some(slow_limit(1))));
    let handles = volucer_http::ReloadHandles::new(Arc::new(volucer_http::Registry::new(
        volucer_http::SharedState::new((*sites).clone()),
    )))
    .with_rate_limit(Arc::clone(&cell));

    let Some(server) = Server::start_with_handles(dispatcher, HttpLimits::default(), handles)
    else {
        panic!("the listener must start");
    };

    assert_eq!(get(&server.address, "/assets/app.css").status, 200);
    assert_eq!(
        get(&server.address, "/assets/app.css").status,
        429,
        "the single token is spent"
    );

    // The reload: same key mode, same header, a longer interval. Everything about the identity is
    // unchanged, so the buckets must be carried.
    assert!(
        cell.replace(Some(
            volucer_core::RateLimitPolicy::new(
                volucer_core::KeyMode::Ip,
                None,
                1,
                Duration::from_secs(7200),
                Some(1),
                None,
            )
            .expect("the test's policy is valid"),
        )),
        "a change of interval alone must carry every bucket"
    );

    let after = get(&server.address, "/assets/app.css");
    assert_eq!(
        after.status, 429,
        "a reload must not hand a depleted caller a fresh allowance: {after:?}"
    );
    // And the replacement is the one being consulted, which the *number* proves: a stale policy
    // would still say 3600.
    assert_eq!(after.header("retry-after"), Some("7200"), "{after:?}");
}

#[test]
fn a_rate_limit_is_checked_before_the_static_layer_or_a_backend_does_any_work() {
    // The placement test, and the reason it is a separate assertion: a limiter that ran after
    // `static_files::respond` would still answer a 429 eventually — but only after every refused
    // request had already cost a filesystem `stat`, and after a path naming no file had fallen
    // through to a backend the test deliberately made unreachable. What distinguishes the two
    // placements is therefore the status a *missing* file earns: refused first is a 429, and refused
    // later is whatever the request became next — a 404 on a files-only site, or a 502 here.
    //
    // Verified by moving the check behind the static layer and watching this assertion fail with
    // `left: 502`, which is the answer a request that reached the front controller gets.
    let root = static_root("rate-limit-placement");
    let Some(server) = rate_limited_server_for_root(&root, slow_limit(1)) else {
        return;
    };

    // The file must exist for the first request to be served by the static layer, which is what
    // spends the burst. It is then deleted, so a check that runs *after* the layer sees a path
    // naming no file — and one that runs before it never looks.
    assert_eq!(get(&server.address, "/assets/app.css").status, 200);
    std::fs::remove_file(root.join("assets/app.css")).expect("remove the file");

    let refused = get(&server.address, "/assets/app.css");
    assert_eq!(
        refused.status, 429,
        "anything else here means the static layer ran before the limit: {refused:?}"
    );
}

/// [`rate_limited_server`] around a root the caller owns, so a test can change the files mid-run.
fn rate_limited_server_for_root(
    root: &Path,
    limit: volucer_core::RateLimitPolicy,
) -> Option<Server> {
    let routing = Routing {
        document_root: root.to_path_buf(),
        front_controller: Some("index.php".to_string()),
        ..Routing::default()
    };
    let dispatcher = Dispatcher::from_config(&unreachable_config(), routing.clone())
        .expect("a dispatcher that starts no process");
    let sites = Arc::new(sites_for(&routing, static_config()));
    let handles = volucer_http::ReloadHandles::new(Arc::new(volucer_http::Registry::new(
        volucer_http::SharedState::new((*sites).clone()),
    )))
    .with_rate_limit(Arc::new(volucer_http::RateLimitCell::new(Some(limit))));

    Server::start_with_handles(dispatcher, HttpLimits::default(), handles)
}

#[test]
fn a_rate_limited_grpc_call_is_resource_exhausted_rather_than_a_429() {
    // A gRPC client reads its outcome from the trailer section and has no status code to branch on,
    // so a 429 reaches it as "unexpected HTTP status" and the retry never happens. The answer has to
    // be the gRPC spelling of the same instruction — `RESOURCE_EXHAUSTED`, HTTP 200.
    let Some(server) = rate_limited_server(slow_limit(1)) else {
        return;
    };

    // The single allowed request: refused for not being a granted service, which is *after* the
    // limiter and therefore spends the token — that is what makes the second one limited.
    let spent = post_grpc(&server.address, "/pkg.Service/Method");
    assert!(
        spent.contains("grpc-status: 12"),
        "the first call is UNIMPLEMENTED, not limited: {spent}"
    );

    let limited = post_grpc(&server.address, "/pkg.Service/Method");
    assert!(
        limited.contains("grpc-status: 8"),
        "a limited gRPC call must be RESOURCE_EXHAUSTED: {limited}"
    );
    assert!(
        !limited.contains("429"),
        "a gRPC failure must not use an HTTP error status: {limited}"
    );
}

// ------------------------------------------------------------ sendfile
//
// `X-Sendfile` lets a backend answer with a *path* instead of a body. The security boundary is the
// allow-list, so these tests are mostly about what must be refused: a header naming a path is a
// request to read any file this process can read, and a backend is often the thing that was
// exploited. The positive tests use a real FastCGI backend rather than a mock, because the header is
// read out of a real response payload — a unit test of the parser would not show that.
