//! Redirects, per-route document roots, tracing, the call plane and response framing.
//!
//! The last group of tests in the original file. What they share is that each one changes one thing
//! about how a response is *produced* rather than what a backend does: a route that never reaches
//! its backend, a file served from outside the document root, the `traceparent` this hop writes, and
//! the chunked framing a relayed answer gets.

use crate::harness::*;

#[test]
fn a_redirect_wins_over_a_file_that_still_exists_at_the_old_path() {
    // The whole point of a migration: the old URL still has something at it, and the deployment has
    // decided clients should stop using it. A redirect placed after the static layer would serve the
    // retired file and the migration would never take effect — which is why the placement is
    // asserted with a file that *does* exist rather than with one that does not.
    let Some(server) = redirect_server(
        r#"
[[server.routes]]
path_prefix = "/assets"
redirect = { status = 301, to = "/static" }
"#,
    ) else {
        return;
    };

    let answer = get(&server.address, "/assets/app.css");
    assert_eq!(
        answer.status, 301,
        "a redirect must win over the file at the old path: {answer:?}"
    );
    let location = answer
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("location"))
        .map(|(_, value)| value.clone());
    assert_eq!(location.as_deref(), Some("/static"));

    // A `301` is meant to be cached — that is what permanent means — and a `no-store` on it would
    // make a browser ask again for ever.
    let cache = answer
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("cache-control"))
        .map(|(_, value)| value.clone());
    assert_eq!(cache.as_deref(), Some("public"));
}

#[test]
fn a_temporary_redirect_is_not_cacheable() {
    // The other half of the rule above: a `302` that a cache kept would outlive the condition it
    // described, so the status decides the header rather than the caller.
    let Some(server) = redirect_server(
        r#"
[[server.routes]]
path_prefix = "/promo"
redirect = { status = 302, to = "/offers" }
"#,
    ) else {
        return;
    };

    let answer = get(&server.address, "/promo/x");
    assert_eq!(answer.status, 302, "{answer:?}");
    let cache = answer
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("cache-control"))
        .map(|(_, value)| value.clone());
    assert_eq!(
        cache.as_deref(),
        Some("no-store"),
        "a temporary redirect must not be cached"
    );
}

#[test]
fn a_path_token_carries_the_request_onto_the_new_prefix() {
    // `{path}` is the request's own path-and-query, substituted verbatim. That is what makes "move
    // everything under /old to /new, keeping the rest of the URL" expressible without a regex, and
    // it must carry the query too or a redirect silently drops parameters.
    let Some(server) = redirect_server(
        r#"
[[server.routes]]
path_prefix = "/old"
redirect = { status = 308, to = "/new{path}" }
"#,
    ) else {
        return;
    };

    let answer = get(&server.address, "/old/a/b?x=1&y=2");
    assert_eq!(answer.status, 308, "{answer:?}");
    let location = answer
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("location"))
        .map(|(_, value)| value.clone());
    assert_eq!(
        location.as_deref(),
        Some("/new/old/a/b?x=1&y=2"),
        "the token is the whole path, and the query travels with it"
    );
}

#[test]
fn a_redirect_leaves_a_path_outside_its_prefix_alone() {
    // The negative control for all three above: without it, a route table that redirected everything
    // would satisfy every assertion so far.
    let Some(server) = redirect_server(
        r#"
[[server.routes]]
path_prefix = "/old"
redirect = { status = 301, to = "/new{path}" }
"#,
    ) else {
        return;
    };

    let answer = get(&server.address, "/assets/app.css");
    assert_eq!(
        answer.status, 200,
        "a path outside the redirect's prefix must still be served: {answer:?}"
    );
}

#[test]
fn the_rest_token_drops_the_prefix_being_retired() {
    // The migration the documentation advertises, and the reason `{rest}` exists: `{path}` keeps the
    // prefix, so `/blog/a/b` would land on `/news/blog/a/b` — the old prefix preserved inside the new
    // URL. `{rest}` is the same route, one prefix over.
    let Some(server) = redirect_server(
        r#"
[[server.routes]]
path_prefix = "/blog"
redirect = { status = 308, to = "/news{rest}" }
"#,
    ) else {
        return;
    };

    let answer = get(&server.address, "/blog/a/b?x=1&y=2");
    assert_eq!(answer.status, 308, "{answer:?}");
    let location = answer
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("location"))
        .map(|(_, value)| value.clone());
    assert_eq!(
        location.as_deref(),
        Some("/news/a/b?x=1&y=2"),
        "the prefix is subtracted, the separator and the query travel with the rest"
    );

    // The prefix itself, with nothing after it: no doubled slash, no empty path.
    let answer = get(&server.address, "/blog");
    let location = answer
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("location"))
        .map(|(_, value)| value.clone());
    assert_eq!(location.as_deref(), Some("/news"), "{answer:?}");
}

#[test]
fn the_query_token_carries_the_parameters_to_another_path() {
    // `{query}` is the part after `?`, verbatim. It is what makes "send this old form to the new one,
    // keeping what the client typed" expressible without a capture group — and without a decoder,
    // which is what keeps the token from being a policy per request.
    let Some(server) = redirect_server(
        r#"
[[server.routes]]
path_prefix = "/search"
redirect = { status = 302, to = "/find?{query}" }
"#,
    ) else {
        return;
    };

    let answer = get(&server.address, "/search?q=rust&page=2");
    assert_eq!(answer.status, 302, "{answer:?}");
    let location = answer
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("location"))
        .map(|(_, value)| value.clone());
    assert_eq!(
        location.as_deref(),
        Some("/find?q=rust&page=2"),
        "the query travels verbatim, including a parameter the server never parses"
    );

    // A `?` with nothing after it is not the same as no `?`: the token is what the client sent.
    let answer = get(&server.address, "/search");
    let location = answer
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("location"))
        .map(|(_, value)| value.clone());
    assert_eq!(location.as_deref(), Some("/find?"), "{answer:?}");
}

// ------------------------------------------------------------ a route's own root
//
// A route that states `root` serves its subtree from that directory while scripts still resolve
// against the site's. These tests pin the two halves that matter: the file is served from the mount,
// and the site's own document root is *not* consulted for that prefix — a route root is a mount, not a
// fall-through.

#[test]
fn a_route_root_serves_files_from_outside_the_document_root() {
    let site_root = static_root("mount-site");
    let mount = static_root("mount-files");
    // A file the mount holds and the site's own root does not, so a 200 can only be the mount's.
    std::fs::write(mount.join("report.pdf"), b"%PDF-1.7 mount").expect("write into the mount");

    let Some(server) = mounted_server(
        r#"
[[server.routes]]
path_prefix = "/downloads"
root = {mount}
policy = "static"
"#,
        &site_root,
        &mount,
    ) else {
        return;
    };

    let answer = get(&server.address, "/downloads/report.pdf");
    assert_eq!(
        answer.status, 200,
        "a route root is served, not the site's document root: {answer:?}"
    );
    assert_eq!(answer.text(), "%PDF-1.7 mount");

    // And the same file is *not* reachable without the prefix: the mount is a subtree, not a second
    // document root.
    let outside = get(&server.address, "/report.pdf");
    assert_ne!(
        outside.status, 200,
        "the mount must not be reachable outside its prefix: {outside:?}"
    );

    // The site's own root keeps working beside it.
    let own = get(&server.address, "/assets/app.css");
    assert_eq!(own.status, 200, "{own:?}");

    let _ = std::fs::remove_dir_all(&site_root);
    let _ = std::fs::remove_dir_all(&mount);
}

#[test]
fn a_route_root_never_executes_or_serves_a_script() {
    // The source guard is the site's, and it is checked before the mount is: a `.php` under a route
    // root goes to the backend, exactly like one under the site's root. Otherwise a mount would be a
    // way to publish the source of a script somebody dropped there.
    let site_root = static_root("mount-guard-site");
    let mount = static_root("mount-guard-files");
    std::fs::write(mount.join("leak.php"), "<?php echo 'SECRET-SOURCE';").expect("write a script");

    let Some(server) = mounted_server(
        r#"
[[server.routes]]
path_prefix = "/downloads"
root = {mount}
policy = "static"
"#,
        &site_root,
        &mount,
    ) else {
        return;
    };

    let answer = get(&server.address, "/downloads/leak.php");
    assert_ne!(answer.status, 200, "{answer:?}");
    assert!(
        !answer.text().contains("SECRET-SOURCE"),
        "a script must never be served from disk, wherever the root points"
    );

    // A `..` under the mount is refused by the same rule the site's root uses.
    let escape = get(&server.address, "/downloads/../../etc/passwd");
    assert_ne!(escape.status, 200, "{escape:?}");

    let _ = std::fs::remove_dir_all(&site_root);
    let _ = std::fs::remove_dir_all(&mount);
}

//
// `[server].trace_context` decides one thing: **what the backend receives.** These tests are about
// that, through a real origin, because the header is written by the listener and a unit test of
// `Observability` cannot show that the value it renders is the value that goes out. The
// configuration file is parsed rather than the enum being called directly, so the key's spelling is
// exercised too.

#[test]
fn extract_relays_the_clients_header_untouched() {
    // The default, and the behaviour that predates the key: our client's header is what the origin
    // sees. Asserted as *equality with the client's value*, which is what makes a sibling span
    // rather than a child, and is why `propagate` has to be opt-in.
    let Some((server, _origin)) = trace_server("extract") else {
        return;
    };
    assert_eq!(get_with_trace(&server.address, CLIENT_TRACE), CLIENT_TRACE);
}

#[test]
fn propagate_replaces_the_header_with_this_servers_span() {
    // **The whole point of the key.** The trace id is the caller's, the span id is not — a
    // replacement that kept both would make two hops claim to be one span, and one that changed
    // both would break the trace across this hop.
    let Some((server, _origin)) = trace_server("propagate") else {
        return;
    };
    let seen = get_with_trace(&server.address, CLIENT_TRACE);
    assert_eq!(
        &seen[3..35],
        "aaaaaaaabbbbbbbbccccccccdddddddd",
        "the caller's trace must be continued: {seen}"
    );
    assert_ne!(
        &seen[36..52],
        "1111111111111111",
        "the origin was handed the caller's span id, so its spans would be siblings: {seen}"
    );
    assert_eq!(
        seen.len(),
        55,
        "the value must be a valid traceparent: {seen}"
    );
    assert!(
        seen.ends_with("-01"),
        "the caller's sampling decision must be respected: {seen}"
    );
}

#[test]
fn inject_writes_a_header_where_the_client_sent_none() {
    // The half that does not read. Without it, an origin reached by a request that carried no
    // `traceparent` would have no context at all, and `propagate` would be silently absent for
    // exactly the traffic this server itself originates.
    let Some((server, _origin)) = trace_server("inject") else {
        return;
    };
    let answer = exchange(
        &server.address,
        b"GET / HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n",
    );
    let seen = answer.text().trim().to_string();
    assert_eq!(seen.len(), 55, "a header must be written anyway: {seen:?}");
    assert!(
        seen.starts_with("00-"),
        "the value must be a valid traceparent: {seen}"
    );
    // **Sampled, because a request with no inbound context is a root.** The default sampler is
    // OTel's `ParentBased(root=AlwaysOn)`, so this is the flag a backend is told to act on and the
    // flag the exporter writes into the span it keeps. Reporting `-00` here was the bug that made a
    // standalone deployment export nothing while `[telemetry]` looked configured.
    assert!(
        seen.ends_with("-01"),
        "a root must be recorded, so the header must say so: {seen}"
    );
}

#[test]
fn ignore_does_not_participate_but_does_not_strip_the_header_either() {
    // **`ignore` is "do not participate", not "strip".** A `traceparent` is an ordinary request
    // header, and a proxy that deleted one under a tracing setting would be breaking a correlation
    // its client set up, for a reason of its own. So the origin still sees the client's value; what
    // `ignore` changes is that this server neither continues the trace nor writes a header of its
    // own — which is observable in the *exported span's trace id*, and is asserted in
    // `volucer-observe`'s unit tests rather than here, because there is nothing at the wire to see.
    //
    // Still worth pinning: it is the assertion that `ignore` did not quietly become a strip list,
    // which would be a behaviour change for every deployment behind a client that traces.
    let Some((server, _origin)) = trace_server("ignore") else {
        return;
    };
    assert_eq!(get_with_trace(&server.address, CLIENT_TRACE), CLIENT_TRACE);
}

/// The caller's `sampled` flag reaches the backend **on the wire**, which is where a backend reads
/// it from.
///
/// The distinction this pins is the one the whole sampler exists for: an explicit `-00` is a caller
/// asking not to be recorded, and it must survive the hop; an absent header is a *root*, which the
/// default records. An implementation that flattened both to one answer would pass one half of this
/// test whichever answer it picked.
#[test]
fn the_sampled_flag_is_relayed_and_a_root_is_recorded() {
    const UNSAMPLED: &str = "00-aaaaaaaabbbbbbbbccccccccdddddddd-1111111111111111-00";

    let Some((server, _origin)) = trace_server("propagate") else {
        return;
    };
    // An explicit `-00` is honoured: this is nginx's `otel_trace $otel_parent_sampled`, and it is
    // what stops a proxy spending a tracing budget somebody upstream already declined to spend.
    let dropped = get_with_trace(&server.address, UNSAMPLED);
    assert_eq!(&dropped[3..35], "aaaaaaaabbbbbbbbccccccccdddddddd");
    assert!(
        dropped.ends_with("-00"),
        "the caller declined to be recorded, so the backend must be told: {dropped}"
    );

    // And a request with no context at all is a root, which the default sampler records.
    let answer = exchange(
        &server.address,
        b"GET / HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n",
    );
    let root = answer.text().trim().to_string();
    assert!(
        root.ends_with("-01"),
        "a root must be recorded, or a standalone deployment exports nothing: {root}"
    );
}

/// `always` overrides a caller's `-00`, and says so on the header.
///
/// The point of asserting the header rather than the export: the backend reads the header, so a
/// server that exported the span and told the backend `-00` would produce exactly the orphaned
/// parent span the default exists to prevent.
#[test]
fn always_records_a_trace_the_caller_declined_and_says_so_on_the_wire() {
    const UNSAMPLED: &str = "00-aaaaaaaabbbbbbbbccccccccdddddddd-1111111111111111-00";

    let Some((server, _origin)) = trace_server_with("propagate", volucer_observe::Sampler::Always)
    else {
        return;
    };
    let seen = get_with_trace(&server.address, UNSAMPLED);
    assert_eq!(&seen[3..35], "aaaaaaaabbbbbbbbccccccccdddddddd");
    assert!(
        seen.ends_with("-01"),
        "always must flip the flag it exports, or the backend drops a trace we kept: {seen}"
    );
}

/// A ratio writes the flag its decision reached, for both outcomes.
///
/// Run over several requests with **different trace ids**, because the decision is a function of the
/// trace id alone: reusing one caller would produce one decision repeated, which says nothing about
/// the mechanism. Both outcomes are required to appear, which is the property that distinguishes a
/// ratio from `always` and from a sampler that drops everything.
#[test]
fn a_ratio_writes_the_flag_its_decision_reached() {
    let Some((server, _origin)) = trace_server_with(
        "propagate",
        volucer_observe::Sampler::ratio(0.5).expect("a ratio"),
    ) else {
        return;
    };
    let mut kept = 0;
    let mut dropped = 0;
    for step in 0u8..24 {
        // A distinct trace id per request, spread across the whole 56-bit sampling space: the
        // sampler reads the low seven bytes, so writing the step *into* those bytes puts each
        // request at a different point in the range. Ids clustered low would all land on the same
        // side of the threshold and the test would say nothing.
        let mut bytes = [0xeeu8; 16];
        bytes[0] = 0x11;
        // The low 56 bits, with the step in the top byte of that window and a low byte that varies
        // too, so no two requests share a decision by accident.
        bytes[9] = step.wrapping_mul(11);
        bytes[15] = step.wrapping_mul(7).wrapping_add(1);
        let caller = format!(
            "00-{}-2222222222222222-01",
            bytes
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        );
        let seen = get_with_trace(&server.address, &caller);
        assert_eq!(seen.len(), 55, "{seen}");
        assert_eq!(
            &seen[3..35],
            &caller[3..35],
            "the trace must be continued, or the ratio was not applied to this caller's id"
        );
        if seen.ends_with("-01") {
            kept += 1;
        } else {
            dropped += 1;
        }
    }
    // A generous band on purpose: this is a deterministic hash over 24 trace ids, so the split is a
    // property of those ids and not of the ratio. What must hold is that both answers occur — a
    // constant sampler cannot produce both.
    assert!(kept > 0, "0.5 dropped every trace");
    assert!(dropped > 0, "0.5 kept every trace");
}

#[test]
fn an_origin_that_grants_services_is_handed_the_address_and_a_token_as_headers() {
    // The HTTP half of the call plane. A FastCGI application reads `VOLUCER_RPC` from its CGI
    // environment; an origin reads a header, and the *grant* is one declaration either way — which is
    // what this asserts rather than the header names alone.
    let Some((server, _origin)) = call_plane_server(true) else {
        return;
    };
    let answer = exchange(
        &server.address,
        b"GET / HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(answer.status, 200, "{answer:?}");
    let body = answer.text().trim().to_string();
    let mut parts = body.split('|');
    let address = parts.next().unwrap_or_default();
    let token = parts.next().unwrap_or_default();
    assert_eq!(
        address, "127.0.0.1:6001",
        "the deployment's own [rpc].listen reaches the origin: {body}"
    );
    assert_eq!(
        token.len(),
        32,
        "and a token beside it, thirty-two hex characters: {body}"
    );
}

#[test]
fn an_origin_that_grants_nothing_is_handed_neither_header() {
    // The absence is the security rule, and it is asserted through the *same* listener that hands the
    // other backend both — so a listener that injected unconditionally would pass the test above and
    // fail this one.
    let Some((server, _origin)) = call_plane_server(false) else {
        return;
    };
    let answer = exchange(
        &server.address,
        b"GET / HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(answer.status, 200, "{answer:?}");
    assert_eq!(
        answer.text().trim(),
        "-|-",
        "a backend with an empty services list is handed nothing at all"
    );
}

#[test]
fn a_clients_token_header_cannot_survive_to_the_origin() {
    // **The one place the two transports differ, and the difference is a hazard rather than a
    // symmetry.** A CGI variable named `VOLUCER_RPC` cannot collide with a client's header, because
    // a header arrives as `HTTP_VOLUCER_RPC`. Here the names *are* header names, and
    // `prepare_request` forwards a client's `X-Volucer-Rpc-Token` verbatim — so without the strip an
    // origin trusting the header would trust whatever a public caller sent.
    //
    // The grant is real, so the injection happens and the token is this server's; what must not
    // happen is the client's value arriving instead of it or beside it.
    let Some((server, _origin)) = call_plane_server(true) else {
        return;
    };
    let answer = exchange(
        &server.address,
        b"GET / HTTP/1.1\r\nHost: example.test\r\n\
          x-volucer-rpc-token: 00000000000000000000000000000000\r\n\
          x-volucer-rpc: 127.0.0.1:1\r\n\
          Connection: close\r\n\r\n",
    );
    assert_eq!(answer.status, 200, "{answer:?}");
    let body = answer.text().trim().to_string();
    let mut parts = body.split('|');
    let address = parts.next().unwrap_or_default();
    let token = parts.next().unwrap_or_default();
    assert_eq!(
        address, "127.0.0.1:6001",
        "the address the origin sees is the deployment's, not the caller's: {body}"
    );
    assert_ne!(
        token, "00000000000000000000000000000000",
        "the caller's token must not survive to the origin: {body}"
    );
    assert_eq!(
        token.len(),
        32,
        "the origin received this server's token: {body}"
    );
}

// ------------------------------------------------------------ relayed responses

#[test]
fn a_response_above_the_threshold_is_chunked_rather_than_length_delimited() {
    // The property `hyper` derives from the body's size hint: a relayed body has no length, so the
    // response is framed with `Transfer-Encoding: chunked` and carries no `Content-Length`. A response
    // that declared a length would have to be buffered, which is the thing this avoids.
    let body: &'static [u8] = Box::leak(vec![b'r'; 64 * 1024].into_boxed_slice());
    let head: &'static str = "Status: 200 OK\r\nContent-Type: text/plain\r\n\r\n";
    let Some(server) = streaming_server(head, body, 8192, 4096) else {
        return;
    };

    let served = get(&server.address, "/export");
    assert_eq!(served.status, 200, "{served:?}");
    assert_eq!(
        served.body.len(),
        64 * 1024,
        "every relayed byte arrived, and the connection was not closed early"
    );
    assert!(
        served.body.iter().all(|byte| *byte == b'r'),
        "the bytes are the application's, in order"
    );
    let header = |name: &str| {
        served
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    };
    assert!(
        header("content-length").is_none(),
        "a relayed response cannot know its length: {served:?}"
    );
    assert_eq!(
        header("transfer-encoding").as_deref(),
        Some("chunked"),
        "so hyper frames it as chunked: {served:?}"
    );
}

#[test]
fn a_response_below_the_threshold_keeps_its_length_and_is_never_chunked() {
    // The other half of the same decision, and the one that matters for every ordinary page: a small
    // response is buffered, so it declares a length, and compression is still available for it.
    let body: &'static [u8] = Box::leak(vec![b's'; 512].into_boxed_slice());
    let head: &'static str = "Status: 200 OK\r\nContent-Type: text/plain\r\n\r\n";
    let Some(server) = streaming_server(head, body, 256, 65536) else {
        return;
    };

    let served = get(&server.address, "/page");
    assert_eq!(served.status, 200, "{served:?}");
    assert_eq!(served.body.len(), 512);
    let header = |name: &str| {
        served
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    };
    assert_eq!(
        header("content-length").as_deref(),
        Some("512"),
        "a buffered response still declares its length: {served:?}"
    );
    assert!(
        header("transfer-encoding").is_none(),
        "and is therefore not chunked: {served:?}"
    );
}

#[test]
fn a_threshold_of_zero_buffers_everything_as_before() {
    // The escape hatch has to actually work: `stream_threshold_bytes = 0` is how an operator says "I
    // would rather have compression and a declared length than unbounded downloads".
    let body: &'static [u8] = Box::leak(vec![b'z'; 64 * 1024].into_boxed_slice());
    let head: &'static str = "Status: 200 OK\r\nContent-Type: text/plain\r\n\r\n";
    let Some(server) = streaming_server(head, body, 8192, 0) else {
        return;
    };

    let served = get(&server.address, "/export");
    assert_eq!(served.status, 200, "{served:?}");
    assert_eq!(served.body.len(), 64 * 1024);
    let header = |name: &str| {
        served
            .headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    };
    assert_eq!(
        header("content-length").as_deref(),
        Some("65536"),
        "with relaying off, even a large response is buffered and measured: {served:?}"
    );
}
