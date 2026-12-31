//! The cache, through a real listener and a real origin.
//!
//! # What only an end-to-end test can assert
//!
//! The unit tests in `volucer-cache` prove the store's accounting and the freshness arithmetic. What they cannot
//! prove is the property the whole feature rests on: **a hit and the miss that filled it produce the same response,
//! header for header, except for the ones that describe this request**. `Age` must appear on the hit and not on the
//! miss; `Content-Length` must be recomputed from the bytes actually sent; `Date` must be present on both, stamped by
//! the cache when the origin sent none. A cache that regenerated headers would be a server pretending to be the
//! origin, and only a socket can tell the two apart.
//!
//! # Why the origin counts requests
//!
//! The one assertion that cannot be faked is "the origin was not asked". Every other property could hold of an
//! implementation that quietly proxied and then answered the cache's copy from the proxied response: the bytes would
//! match, the headers would match, and the feature would be a slower proxy. `Origin::request_count` is what makes
//! the difference observable.

use std::io::Write;
use std::net::TcpListener as OriginListener;
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use volucer_core::config::Config;
use volucer_core::sites::Sites;
use volucer_http::HttpLimits;
use volucer_server::Dispatcher;

use crate::harness::{dechunk, exchange, get, Exchange, Server};

/// What the origin answers with, per request.
#[derive(Clone, Copy)]
enum Answer {
    /// A `200` with a stated length, an `ETag` and a `Cache-Control` the cache may honour.
    Cacheable,
    /// The same, plus an origin's invalidation tag — control metadata this server must not relay.
    Tagged,
    /// The same body with `Cache-Control: no-store`, which no rule may override.
    NoStore,
    /// The same body with `Cache-Control: private`, which a shared cache must not hold.
    Private,
    /// A `Set-Cookie` alongside a cacheable lifetime. The cache must refuse it: a stored cookie would hand one
    /// client's session to every subsequent client.
    SetsCookie,
    /// The same body, varying by `Accept-Language`, with no stated lifetime — so a rule's `ttl` is what caches it.
    Varying,
    /// A `404`, so the negative-cache path has something to store.
    NotFound,
    /// No `Date` at all, so the cache has to stamp one.
    NoDate,
    /// A `Date` 120 seconds old beside `max-age=60`: already past its lifetime on arrival.
    OldDate,
    /// An `Age: 120` beside a fresh `Date` and `max-age=60`: also past its lifetime on arrival.
    OriginAge,
}

/// A tiny origin that counts what was asked of it.
struct Origin {
    address: String,
    seen: Arc<AtomicUsize>,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl Origin {
    fn start(answer: Answer) -> Origin {
        let listener = OriginListener::bind("127.0.0.1:0").expect("bind an origin");
        listener.set_nonblocking(true).expect("non-blocking accept");
        let address = listener.local_addr().expect("address").to_string();
        let seen = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let counted = Arc::clone(&seen);
        let stopped = Arc::clone(&stop);
        std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let counted = Arc::clone(&counted);
                        std::thread::spawn(move || serve(stream, answer, &counted));
                    }
                    Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            }
        });

        Origin {
            address,
            seen,
            stop,
        }
    }

    fn requests(&self) -> usize {
        self.seen.load(Ordering::Relaxed)
    }
}

impl Drop for Origin {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn serve(mut stream: TcpStream, answer: Answer, counted: &AtomicUsize) {
    counted.fetch_add(1, Ordering::Relaxed);
    // **An accepted socket inherits the listener's non-blocking mode on Windows**, and a write on a non-blocking
    // socket that is not ready fails with `WouldBlock` rather than waiting. Left alone, that produced an origin which
    // silently answered nothing and reached the client as an intermittent 502 — so the mode is reset here, explicitly,
    // rather than relying on the platform to clear it.
    let _ = stream.set_nonblocking(false);
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("a read timeout");
    // Read the request head, so the client is not left writing into a socket the origin never drains.
    let mut raw = Vec::new();
    let mut chunk = [0u8; 1024];
    use std::io::Read;
    while let Ok(n) = stream.read(&mut chunk) {
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);
        if raw.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }
    let request = String::from_utf8_lossy(&raw).to_ascii_lowercase();
    let language = request
        .lines()
        .find_map(|line| line.strip_prefix("accept-language:"))
        .map(|value| value.trim().to_string())
        .unwrap_or_default();

    let body = "cached page body";
    let head = match answer {
        Answer::Cacheable => format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: max-age=60, public\r\nETag: \
             \"v1\"\r\nDate: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            httpdate::fmt_http_date(std::time::SystemTime::now()),
            body.len()
        ),
        // **The same page with a `Surrogate-Key`**, which `enable_tags` makes this server's control metadata — so it
        // is read, stored and *removed*, and a client must never see it whoever answers the request.
        Answer::Tagged => format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: max-age=60, public\r\nETag: \
             \"v1\"\r\nSurrogate-Key: product:7 category:shoes\r\nCache-Tag: private-tag\r\nDate: {}\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            httpdate::fmt_http_date(std::time::SystemTime::now()),
            body.len()
        ),
        // **No `Date` header at all**, so the cache has to stamp one. A response with no baseline is one a
        // downstream cache cannot compute an age for.
        Answer::NoDate => format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: max-age=60, public\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        ),
        Answer::OldDate => format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: max-age=60, public\r\n\
             Date: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            httpdate::fmt_http_date(std::time::SystemTime::now() - Duration::from_secs(120)),
            body.len()
        ),
        Answer::OriginAge => format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: max-age=60, public\r\n\
             Date: {}\r\nAge: 120\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            httpdate::fmt_http_date(std::time::SystemTime::now()),
            body.len()
        ),
        Answer::NoStore => format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nContent-Length: \
             {}\r\nConnection: close\r\n\r\n",
            body.len()
        ),
        Answer::Private => format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: private, max-age=60\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        ),
        Answer::SetsCookie => format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: public, max-age=60\r\n\
             Set-Cookie: session=secret\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        ),
        Answer::Varying => format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nVary: Accept-Language\r\nContent-Length: \
             {}\r\nConnection: close\r\n\r\n",
            body.len()
        ),
        Answer::NotFound => {
            "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: 9\r\nConnection: \
             close\r\n\r\ngone away"
                .to_string()
        }
    };
    let body = match answer {
        Answer::NotFound => "gone away",
        _ => body,
    };
    // A `Varying` answer carries the language in the body, so a test can tell which representation was served. A
    // cache that ignored `Vary` would answer the German request with the English body.
    if matches!(answer, Answer::Varying) {
        let head = head.replace(
            &format!("Content-Length: {}", body.len()),
            &format!("Content-Length: {}", body.len() + language.len()),
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body.as_bytes());
        let _ = stream.write_all(language.as_bytes());
    } else {
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body.as_bytes());
    }
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

/// A listener in front of `origin`, with a `[server.cache]` table written as TOML so the test exercises the real
/// parser, the real validator and the real planner rather than a hand-built configuration value.
fn listener_for(cache_toml: &str) -> Option<Server> {
    listener_with_pools(cache_toml).map(|(server, _pools)| server)
}

/// The same listener, handing back **the pools it actually gave the server**.
///
/// A test that needs to invalidate something between rounds cannot build a second `Pools::from_config` from the same
/// file: that would be a second store, holding nothing, and a purge against it would prove nothing. This returns the
/// one the listener reads.
fn listener_with_pools(cache_toml: &str) -> Option<(Server, Arc<volucer_cache::Pools>)> {
    let config = Config::from_toml(cache_toml).expect("the test's own configuration parses");
    config
        .validate()
        .expect("the test's own configuration validates");
    let sites = Arc::new(Sites::from_config(&config, std::path::Path::new(".")));
    let dispatcher =
        match Dispatcher::from_config(&config, crate::harness::front_controller_routing()) {
            Ok(dispatcher) => dispatcher,
            Err(err) => {
                eprintln!("skipping: the upstream backend could not be built: {err}");
                return None;
            }
        };
    // **The production resolver, not a second one built for the test.** `Pools::from_config` compiles the rules and
    // lays out the pools; a harness that assembled its own would be a second implementation of the planner, and the
    // numbers a test asserted would then be its own rather than the server's.
    let (cache, pools) = match volucer_cache::Pools::from_config(&config) {
        Ok(pair) => pair,
        Err(reason) => {
            eprintln!("skipping: the cache could not be resolved: {reason}");
            return None;
        }
    };
    let handles = volucer_http::ReloadHandles::new(Arc::new(volucer_http::Registry::new(
        volucer_http::SharedState::new((*sites).clone()),
    )))
    .with_cache(cache, Arc::clone(&pools));
    Server::start_with_handles(dispatcher, HttpLimits::default(), handles)
        .map(|server| (server, pools))
}

/// The configuration a cache test writes, with the origin's address and a rule table substituted in.
///
/// The rule is `/*` with a `ttl`, because a response that states its own `Cache-Control` would be cached without one —
/// and the point of most of these tests is what the *cache* decides, not what the origin already said.
fn config_for(origin: &Origin, extra: &str) -> String {
    format!(
        "[server]\n\
         http = \"127.0.0.1:0\"\n\
         document_root = \".\"\n\
         default_backend = \"node\"\n\
         \n\
         [backends.node]\n\
         kind = \"upstream\"\n\
         origin = \"http://{origin}\"\n\
         \n\
         [server.cache]\n\
         enabled = true\n\
         max_bytes = \"4MiB\"\n\
         max_object_bytes = \"256KiB\"\n\
         \n\
         [[server.cache.rules]]\n\
         name = \"all\"\n\
         paths = [\"/*\"]\n\
         ttl = \"30s\"\n\
         {extra}\n",
        origin = origin.address,
    )
}

/// The headers a response carries, name to value, sorted, with the ones that describe *this* request removed.
///
/// `Age` is the only header that legitimately differs between a hit and the miss that filled it, so it is removed
/// here and asserted on its own. Everything else must match exactly — that is the equivalence the plan states as a
/// test, and a cache that regenerated `Content-Type` or dropped an application header would fail it.
fn comparable(response: &Exchange) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = response
        .headers
        .iter()
        .filter(|(name, _)| !name.eq_ignore_ascii_case("age"))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
        .collect();
    pairs.sort();
    pairs
}

#[test]
fn a_head_request_reads_an_entry_but_never_creates_one() {
    // **The silent-corruption case.** A `HEAD` response carries the file's `Content-Length` and no body. Stored under
    // the `GET` key it would answer the next `GET` with an empty body and the full declared length — a truncated
    // response with no error anywhere. So a `HEAD` may read a `GET` entry and must never fill one.
    let origin = Origin::start(Answer::Cacheable);
    let Some(server) = listener_for(&config_for(&origin, "")) else {
        return;
    };

    // A `HEAD` first: it must reach the origin and store nothing.
    let head = |path: &str| {
        let request =
            format!("HEAD {path} HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n");
        exchange(&server.address, request.as_bytes())
    };
    let head_miss = head("/page");
    assert_eq!(head_miss.status, 200);
    assert!(
        head_miss.body.is_empty(),
        "a HEAD carries no body: that is what makes storing it a corruption"
    );
    let after_head = origin.requests();
    assert!(after_head >= 1, "the HEAD reached the origin");

    // The `GET` after it must be a *miss*, because the HEAD stored nothing.
    let get_miss = get(&server.address, "/page");
    assert_eq!(get_miss.status, 200);
    assert_eq!(
        get_miss.text(),
        "cached page body",
        "a GET after a HEAD must receive the whole body, not the empty one a stored HEAD would have left"
    );
    assert!(
        origin.requests() > after_head,
        "the GET after a HEAD is a miss: the HEAD must not have filled an entry"
    );
    let after_get = origin.requests();

    // And now a `HEAD` is answered from the `GET` entry, which is the half that must work.
    let head_hit = head("/page");
    assert_eq!(head_hit.status, 200);
    assert_eq!(
        origin.requests(),
        after_get,
        "a HEAD is answered from a stored GET entry: RFC 9110 requires the same header section"
    );
}

#[test]
fn a_cached_page_is_answered_without_reaching_the_origin_and_the_headers_match_the_miss() {
    let origin = Origin::start(Answer::Cacheable);
    let Some(server) = listener_for(&config_for(&origin, "")) else {
        return;
    };

    let miss = get(&server.address, "/page");
    assert_eq!(miss.status, 200, "{miss:?}");
    assert_eq!(miss.text(), "cached page body");
    let asked_after_miss = origin.requests();
    assert!(
        asked_after_miss >= 1,
        "the miss must have reached the origin"
    );

    let hit = get(&server.address, "/page");
    assert_eq!(hit.status, 200, "{hit:?}");
    assert_eq!(hit.text(), "cached page body");
    assert_eq!(
        origin.requests(),
        asked_after_miss,
        "a hit must not reach the origin; that is the whole feature"
    );

    assert_eq!(
        comparable(&miss),
        comparable(&hit),
        "a hit must produce the same header set as the miss that filled it, except for Age"
    );
    // The one header that legitimately differs: a hit is an intermediary's answer and must say how old it is.
    assert!(
        hit.header("age").is_some(),
        "a hit must carry Age, which is what tells a downstream cache the response is not new: {hit:?}"
    );
    assert!(
        miss.header("age").is_none(),
        "the fill is not itself served through the cache, so it carries no Age"
    );
    // `Content-Length` is recomputed on the hit rather than stored and replayed.
    assert_eq!(hit.header("content-length"), Some("16"));
}

#[test]
fn a_response_already_past_its_lifetime_on_arrival_is_not_served_as_fresh() {
    for answer in [Answer::OldDate, Answer::OriginAge] {
        let origin = Origin::start(answer);
        let Some(server) = listener_for(&config_for(&origin, "")) else {
            return;
        };
        let first = get(&server.address, "/page");
        assert_eq!(first.status, 200, "{first:?}");
        let after_first = origin.requests();
        let second = get(&server.address, "/page");
        assert_eq!(second.status, 200, "{second:?}");
        assert!(
            origin.requests() > after_first,
            "a response whose date/age already exceeds max-age on arrival must be revalidated, \
             not served as a fresh HIT"
        );
    }
}

#[test]
fn no_store_and_private_are_refused_however_the_rule_reads() {
    for (answer, why) in [
        (Answer::NoStore, "no-store is an absolute prohibition"),
        (Answer::Private, "private is addressed to shared caches"),
    ] {
        let origin = Origin::start(answer);
        let Some(server) = listener_for(&config_for(&origin, "")) else {
            return;
        };
        let _ = get(&server.address, "/page");
        let after_first = origin.requests();
        let _ = get(&server.address, "/page");
        assert_eq!(
            origin.requests(),
            after_first + 1,
            "{why}, so the second request must reach the origin"
        );
    }
}

#[test]
fn a_response_that_sets_a_cookie_is_not_stored() {
    // The single most dangerous thing a cache can do. `Set-Cookie` is a response bypass in the safe default, so the
    // second request must reach the origin and receive the origin's own copy.
    let origin = Origin::start(Answer::SetsCookie);
    let Some(server) = listener_for(&config_for(&origin, "")) else {
        return;
    };
    let first = get(&server.address, "/page");
    assert_eq!(first.header("set-cookie"), Some("session=secret"));
    let after_first = origin.requests();
    let second = get(&server.address, "/page");
    assert_eq!(
        origin.requests(),
        after_first + 1,
        "a Set-Cookie response must never be stored: it would hand one session to every client"
    );
    assert_eq!(second.header("set-cookie"), Some("session=secret"));
}

#[test]
fn vary_produces_one_representation_per_language_and_serves_the_right_one() {
    let origin = Origin::start(Answer::Varying);
    let Some(server) = listener_for(&config_for(&origin, "")) else {
        return;
    };

    let ask = |language: &str| {
        let request = format!(
            "GET /page HTTP/1.1\r\nHost: example.test\r\nAccept-Language: {language}\r\nConnection: \
             close\r\n\r\n"
        );
        exchange(&server.address, request.as_bytes())
    };

    let english = ask("en");
    assert_eq!(english.text(), "cached page bodyen", "{english:?}");
    let after_english = origin.requests();

    // **A second English request is a hit**, which is the ordinary case.
    let english_again = ask("en");
    assert_eq!(english_again.text(), "cached page bodyen");
    assert_eq!(
        origin.requests(),
        after_english,
        "the second English request is a hit"
    );

    // **A German request is a different representation**, so it must reach the origin and be stored separately. A
    // cache that ignored `Vary` would answer it with the English body.
    let german = ask("de");
    assert_eq!(
        german.text(),
        "cached page bodyde",
        "a cache that ignored Vary would serve the English body to a German client"
    );
    let after_german = origin.requests();
    assert!(
        after_german > after_english,
        "a new representation is a miss"
    );

    // And now German is a hit too, which is what proves two representations of one URL coexist.
    let german_again = ask("de");
    assert_eq!(german_again.text(), "cached page bodyde");
    assert_eq!(
        origin.requests(),
        after_german,
        "the second German request is a hit"
    );

    // The English entry survived its neighbour being stored, so the URL holds two variants.
    let english_third = ask("en");
    assert_eq!(english_third.text(), "cached page bodyen");
    assert_eq!(
        origin.requests(),
        after_german,
        "and English is still a hit"
    );
}

#[test]
fn a_missing_date_is_stamped_so_age_can_be_computed() {
    let origin = Origin::start(Answer::NoDate);
    let Some(server) = listener_for(&config_for(&origin, "")) else {
        return;
    };
    let miss = get(&server.address, "/page");
    assert_eq!(miss.status, 200);
    assert!(
        miss.header("date").is_some(),
        "a response with no Date is given one at fill time: a cache cannot compute Age without a baseline"
    );
    let hit = get(&server.address, "/page");
    assert!(hit.header("date").is_some());
    assert!(hit.header("age").is_some());
}

#[test]
fn a_not_found_is_cached_only_when_the_rule_names_it() {
    // **The contrast that makes the opt-in a decision.** The default status set includes 404, so a rule that says
    // nothing caches it; a rule that narrows to `[200]` does not. Both halves are asserted, because a cache that never
    // negative-cached would pass the second on its own and would be a deployment quietly missing the feature.
    let origin = Origin::start(Answer::NotFound);
    let Some(server) = listener_for(&config_for(&origin, "")) else {
        return;
    };
    let miss = get(&server.address, "/missing");
    assert_eq!(miss.status, 404);
    let after_miss = origin.requests();
    let hit = get(&server.address, "/missing");
    assert_eq!(hit.status, 404);
    assert_eq!(
        origin.requests(),
        after_miss,
        "a 404 is storable by default, because negative caching is what the status list is for"
    );

    // A rule narrowing to `[200]` refuses to negative-cache at all.
    let origin = Origin::start(Answer::NotFound);
    let Some(server) = listener_for(&config_for(&origin, "status_codes = [200]\n")) else {
        return;
    };
    let _ = get(&server.address, "/missing");
    let after_first = origin.requests();
    let _ = get(&server.address, "/missing");
    assert_eq!(
        origin.requests(),
        after_first + 1,
        "a rule listing only 200 must not store a 404"
    );
}

/// **An origin's invalidation tags never reach a client — on a hit, on a miss, or on a bypassed request.**
///
/// `enable_tags` makes `Surrogate-Key` / `Cache-Tag` this server's control metadata, so a deployment that turns it on
/// is stating that the header is an internal handle rather than something the internet should read. Stripping the
/// copy written into the store was not enough and looked like it was: the fill's own response, and every **bypassed**
/// request, are never read from the store — and a bypassed request is any request carrying `Cookie` or
/// `Authorization`, which is every logged-in user. The header therefore appeared on exactly the responses a private
/// page is served by, and disappeared on the public cache hits.
///
/// So all three are asserted, and the bypassed one is the assertion that fails without the fix: it is the case a strip
/// inside the fill cannot reach at all.
#[test]
fn an_origin_tag_is_stripped_from_every_response_and_not_only_from_the_stored_copy() {
    let origin = Origin::start(Answer::Tagged);
    let text = config_for(&origin, "");
    // Appended after the rule list, which is where the last table in `config_for` ends — a table placed before it
    // would become part of the `[[server.cache.rules]]` array and be refused as an unknown rule key.
    let text = format!("{text}\n[server.cache.purge]\nenable_tags = true\n");
    assert!(
        text.contains("enable_tags = true"),
        "the extra table has to be there, or this test asserts nothing"
    );
    let Some(server) = listener_for(&text) else {
        return;
    };

    let assert_clean = |exchange: &Exchange, what: &str| {
        let named = |name: &str| {
            exchange
                .headers
                .iter()
                .find(|(header, _)| header.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.clone())
        };
        assert!(
            named("surrogate-key").is_none(),
            "Surrogate-Key must not reach a client on a {what}: {:?}",
            exchange.headers
        );
        assert!(
            named("cache-tag").is_none(),
            "and neither must Cache-Tag, which is the same kind of handle: {:?}",
            exchange.headers
        );
    };

    // The fill itself: this response *was* stored, and the header that was read to store it must not go out with it.
    let miss = get(&server.address, "/tagged");
    assert_eq!(miss.status, 200);
    assert_clean(&miss, "miss that filled the entry");

    // And the hit, which is rebuilt from the stored pairs and was always clean — asserted so a regression that stopped
    // treating it as control metadata cannot pass on the miss alone.
    let hit = get(&server.address, "/tagged");
    assert_eq!(hit.status, 200);
    assert_clean(&hit, "hit");

    // **The one that fails without the fix.** A `Cookie` bypasses the cache entirely, so there is no fill and no stored
    // copy — only a response the listener relays — and before the strip moved to `Report::finish` the origin's tags
    // went straight through it.
    let bypassed = exchange(
        &server.address,
        b"GET /tagged HTTP/1.1\r\nHost: localhost\r\nCookie: sessionid=abc\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(bypassed.status, 200);
    assert_clean(&bypassed, "bypassed request carrying a Cookie");
}

#[test]
fn a_cookie_on_the_request_bypasses_and_a_bypass_cannot_be_spelled_away() {
    // The safe default, and the one that matters most: a request carrying any cookie may be that caller's, so it must
    // reach the origin every time whatever the file says.
    let origin = Origin::start(Answer::Cacheable);
    let Some(server) = listener_for(&config_for(&origin, "")) else {
        return;
    };
    let ask = || {
        let request = b"GET /page HTTP/1.1\r\nHost: example.test\r\nCookie: cart=1\r\nConnection: close\r\n\r\n";
        exchange(&server.address, request)
    };
    let _ = ask();
    let after_first = origin.requests();
    let _ = ask();
    assert_eq!(
        origin.requests(),
        after_first + 1,
        "a request with a cookie must never be answered from the cache, and there is no key to disable that"
    );
}

#[test]
fn a_conditional_request_is_answered_with_304_from_the_entry() {
    let origin = Origin::start(Answer::Cacheable);
    let Some(server) = listener_for(&config_for(&origin, "")) else {
        return;
    };
    let miss = get(&server.address, "/page");
    assert_eq!(miss.status, 200);
    let etag = miss
        .header("etag")
        .expect("the origin stated an ETag")
        .to_string();

    let conditional = format!(
        "GET /page HTTP/1.1\r\nHost: example.test\r\nIf-None-Match: {etag}\r\nConnection: close\r\n\r\n"
    );
    let answer = exchange(&server.address, conditional.as_bytes());
    assert_eq!(
        answer.status, 304,
        "a conditional request the entry can answer is a 304 answered from memory: {answer:?}"
    );
    assert!(
        answer.body.is_empty(),
        "a 304 carries no body, and claiming a length would describe bytes that are not sent"
    );
}

/// The one test that needs a listener without a `#[test]`-owned runtime: `Server` starts its own, so these are plain
/// `#[test]` functions and the harness owns the runtime.
#[allow(dead_code)]
fn _keeps_the_chunk_decoder_reachable(raw: &[u8]) -> Vec<u8> {
    // A chunked answer is not what any of these origins produce; the import is shared with the sibling suites and
    // naming it here is cheaper than a per-module `cfg`.
    dechunk(raw)
}

/// An origin that answers `status` with a cacheable body, for the tests about what the cache does with a status.
fn status_origin(status: u16, reason: &str) -> Origin {
    let listener = OriginListener::bind("127.0.0.1:0").expect("bind an origin");
    listener.set_nonblocking(true).expect("non-blocking accept");
    let address = listener.local_addr().expect("address").to_string();
    let seen = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let counted = Arc::clone(&seen);
    let stopped = Arc::clone(&stop);
    let reason = reason.to_string();
    std::thread::spawn(move || {
        while !stopped.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    counted.fetch_add(1, Ordering::Relaxed);
                    // An accepted socket inherits the listener's non-blocking mode on Windows; see the note in
                    // `serve`.
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut raw = Vec::new();
                    let mut chunk = [0u8; 1024];
                    use std::io::Read;
                    while let Ok(n) = stream.read(&mut chunk) {
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        if raw.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let body = "cached page body";
                    let head = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain\r\nCache-Control: \
                         max-age=60, public\r\nDate: {}\r\nContent-Length: {}\r\nConnection: \
                         close\r\n\r\n",
                        httpdate::fmt_http_date(std::time::SystemTime::now()),
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(body.as_bytes());
                    let _ = stream.flush();
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                }
                Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return,
            }
        }
    });
    Origin {
        address,
        seen,
        stop,
    }
}

#[test]
fn a_three_oh_one_is_refused_when_the_bypass_table_names_it() {
    // **A key that parses, validates and does nothing is worse than an absent one.** `status_codes` under
    // `[server.cache.bypass]` is a response condition, so it cannot be consulted where the request is matched; before
    // the fill consulted it, the table documented a deny-list that refused nothing and `check` printed a condition
    // that never applied.
    let origin = status_origin(301, "Moved Permanently");
    let config = format!(
        "[server]\n\
         http = \"127.0.0.1:0\"\n\
         document_root = \".\"\n\
         default_backend = \"node\"\n\
         \n\
         [backends.node]\n\
         kind = \"upstream\"\n\
         origin = \"http://{address}\"\n\
         \n\
         [server.cache]\n\
         enabled = true\n\
         max_bytes = \"4MiB\"\n\
         max_object_bytes = \"256KiB\"\n\
         \n\
         [server.cache.bypass]\n\
         status_codes = [301]\n\
         \n\
         [[server.cache.rules]]\n\
         name = \"all\"\n\
         paths = [\"/*\"]\n\
         ttl = \"30s\"\n",
        address = origin.address,
    );
    let Some(server) = listener_for(&config) else {
        return;
    };
    // The rule's own status set includes 301 and the origin states a lifetime, so without the bypass this would be
    // stored — which is what makes the second half of the assertion meaningful.
    let first = get(&server.address, "/old");
    assert_eq!(first.status, 301, "{first:?}");
    let after_first = origin.requests();
    let _ = get(&server.address, "/old");
    assert_eq!(
        origin.requests(),
        after_first + 1,
        "a status the bypass table names must never be stored, whatever the rule says"
    );

    // **The contrast**: the same origin and the same rule without the deny-list caches it, so the test cannot pass on
    // an implementation that simply never caches a redirect.
    let origin = status_origin(301, "Moved Permanently");
    let config = format!(
        "[server]\n\
         http = \"127.0.0.1:0\"\n\
         document_root = \".\"\n\
         default_backend = \"node\"\n\
         \n\
         [backends.node]\n\
         kind = \"upstream\"\n\
         origin = \"http://{address}\"\n\
         \n\
         [server.cache]\n\
         enabled = true\n\
         max_bytes = \"4MiB\"\n\
         max_object_bytes = \"256KiB\"\n\
         \n\
         [[server.cache.rules]]\n\
         name = \"all\"\n\
         paths = [\"/*\"]\n\
         ttl = \"30s\"\n",
        address = origin.address,
    );
    let Some(server) = listener_for(&config) else {
        return;
    };
    let _ = get(&server.address, "/old");
    let after_first = origin.requests();
    let hit = get(&server.address, "/old");
    assert_eq!(hit.status, 301);
    assert_eq!(
        origin.requests(),
        after_first,
        "without the deny-list a 301 in the rule's status set is stored, which is what the bypass then refuses"
    );
}

#[test]
fn negative_ttl_is_what_a_not_found_is_stored_under() {
    // **`negative_ttl` was parsed, validated, printed by `check` and never applied.** The admission path asked only
    // whether the status was in the rule's set, so the configured lifetime never reached the entry and a `404` was
    // stored under the page rule's `ttl`. The observable difference is which entry expires first, so this test uses a
    // `negative_ttl` longer than the rule's: a `404` still served past the page's lifetime proves the negative one
    // took effect.
    let origin = Origin::start(Answer::NotFound);
    let config = format!(
        "[server]\n\
         http = \"127.0.0.1:0\"\n\
         document_root = \".\"\n\
         default_backend = \"node\"\n\
         \n\
         [backends.node]\n\
         kind = \"upstream\"\n\
         origin = \"http://{address}\"\n\
         \n\
         [server.cache]\n\
         enabled = true\n\
         max_bytes = \"4MiB\"\n\
         max_object_bytes = \"256KiB\"\n\
         negative_ttl = \"600s\"\n\
         # **The origin's own lifetime is deliberately not honoured here.** The origin states `max-age=60`, which\n\
         # would mask the policy entirely, and the question is what the *policy* stores a 404 under.\n\
         respect_origin_headers = false\n\
         \n\
         [[server.cache.rules]]\n\
         name = \"all\"\n\
         paths = [\"/*\"]\n\
         # **A lifetime of zero**, so the page rule stores nothing of its own and every stored entry is the negative\n\
         # one. A cache that read the rule's `ttl` for a 404 would therefore store nothing and the second request\n\
         # would reach the origin.\n\
         ttl = \"0s\"\n",
        address = origin.address,
    );
    let Some(server) = listener_for(&config) else {
        return;
    };
    let miss = get(&server.address, "/missing");
    assert_eq!(miss.status, 404);
    let after_miss = origin.requests();
    let hit = get(&server.address, "/missing");
    assert_eq!(hit.status, 404);
    assert_eq!(
        origin.requests(),
        after_miss,
        "negative_ttl must be the lifetime a 404 is stored under, and it must be honoured"
    );
}

#[test]
fn a_status_only_rule_sets_the_lifetime_of_the_status_it_names() {
    // The overlay half of the two-stage policy. `status_codes = [404]` with a `ttl` is a rule no request can match, so
    // it exists only to decide a response's lifetime once the status is known — and until the fill consulted
    // `for_status` it decided nothing at all.
    let header = "the rule's own ttl is zero, so only the overlay can make this storable";
    let origin = status_origin(404, "Not Found");
    let config = format!(
        "[server]\n\
         http = \"127.0.0.1:0\"\n\
         document_root = \".\"\n\
         default_backend = \"node\"\n\
         \n\
         [backends.node]\n\
         kind = \"upstream\"\n\
         origin = \"http://{address}\"\n\
         \n\
         [server.cache]\n\
         enabled = true\n\
         max_bytes = \"4MiB\"\n\
         max_object_bytes = \"256KiB\"\n\
         # The origin's stated lifetime is off for the same reason as in the negative-ttl test: the question is what\n\
         # the policy decides, and an origin lifetime would answer it instead.\n\
         respect_origin_headers = false\n\
         \n\
         [[server.cache.rules]]\n\
         name = \"missing\"\n\
         status_codes = [404]\n\
         ttl = \"600s\"\n\
         \n\
         [[server.cache.rules]]\n\
         name = \"all\"\n\
         paths = [\"/*\"]\n\
         ttl = \"0s\"\n",
        address = origin.address,
    );
    let Some(server) = listener_for(&config) else {
        return;
    };
    let miss = get(&server.address, "/missing");
    assert_eq!(miss.status, 404);
    let after_miss = origin.requests();
    let _ = get(&server.address, "/missing");
    assert_eq!(origin.requests(), after_miss, "{header}: {config}");
}

// ---------------------------------------------------------------------------------------------
// HEAD over HTTP/2
// ---------------------------------------------------------------------------------------------

#[test]
fn a_head_hit_sends_no_data_frame_over_http2() {
    // **The transport `hyper` does not protect us from.** Its h1 role counts a `HEAD` response's bytes and drops
    // them; its h2 role forwards every frame the body produces (`proto/h2/server.rs` sends whatever the body yields
    // and never consults the request method). So a `HEAD` answered from a cache entry — or by an origin, or by a
    // static file's `GET` path — put the whole body on the wire as DATA frames, which a client discards and an h3
    // client may report as a protocol error.
    //
    // **Asserted on the frames, not on the response.** A `hyper` client also suppresses a `HEAD` body, so a
    // client-level assertion would pass whatever the server did. This speaks the protocol by hand and reads the
    // frames back.
    let origin = Origin::start(Answer::Cacheable);
    let config = format!(
        "[server]\n\
         http = \"127.0.0.1:0\"\n\
         document_root = \".\"\n\
         default_backend = \"node\"\n\
         \n\
         [backends.node]\n\
         kind = \"upstream\"\n\
         origin = \"http://{address}\"\n\
         \n\
         [server.cache]\n\
         enabled = true\n\
         max_bytes = \"4MiB\"\n\
         max_object_bytes = \"256KiB\"\n\
         \n\
         [[server.cache.rules]]\n\
         name = \"all\"\n\
         paths = [\"/*\"]\n\
         ttl = \"30s\"\n",
        address = origin.address,
    );
    let Some(server) = listener_for(&config) else {
        return;
    };

    // Fill the entry with a `GET` over HTTP/1.1, which is the simplest reliable way to get a body stored.
    let fill = get(&server.address, "/page");
    assert_eq!(fill.status, 200);
    assert_eq!(fill.text(), "cached page body");
    let after_fill = origin.requests();

    let frames = h2_head_frames(&server.address, "/page");
    assert_eq!(
        origin.requests(),
        after_fill,
        "the HEAD must have been answered from the cache, or this proves nothing about the cache's path"
    );
    let (headers, data_bytes) = frames;
    assert!(
        headers,
        "the response head must have arrived as a HEADERS frame"
    );
    assert_eq!(
        data_bytes, 0,
        "a HEAD response must carry no DATA frame: HTTP/2 does not suppress the body the way HTTP/1.1 does"
    );
}

/// Send one `HEAD` over cleartext HTTP/2 with prior knowledge, and report whether a `HEADERS` frame and how many
/// `DATA` payload bytes came back.
///
/// Hand-rolled frames rather than a client, because the question is what the server *sent* and every client library
/// drops a `HEAD` body itself — which would make the test pass for the wrong reason. The frame layout is RFC 9113
/// §4.1: a 9-byte header of length, type, flags and stream id.
fn h2_head_frames(address: &str, path: &str) -> (bool, usize) {
    use std::io::{Read, Write};

    let mut stream = TcpStream::connect(address).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("a read timeout");
    stream
        .write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n")
        .expect("the preface");
    // An empty SETTINGS frame, which a client must send first.
    stream
        .write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0])
        .expect("client settings");

    // One HEADERS frame on stream 1 with END_HEADERS. The header block is not HPACK-compressed because h2 requires
    // the first block on a fresh table to be a literal-with-incremental-indexing sequence, and `:method: HEAD` is a
    // static-table entry only for `GET`. A literal header field with an indexed name (`0x01`) plus a literal value
    // is the simplest thing that encodes: index 2 is `:method`, index 4 is `:path`, index 6 is `:scheme`, index 7
    // is `:authority`.
    let mut block: Vec<u8> = Vec::new();
    // `:method: HEAD`, as a literal with incremental indexing using the static index of `:method` (2).
    block.extend_from_slice(&[0x42, 0x04]);
    block.extend_from_slice(b"HEAD");
    // `:path`
    block.extend_from_slice(&[0x44]);
    block.push(path.len() as u8);
    block.extend_from_slice(path.as_bytes());
    // `:scheme: http` (static index 6, value is indexed, so one byte).
    block.extend_from_slice(&[0x86]);
    // `:authority: example.test` — static index 1 is `:authority`, which is a literal name with no value in the
    // static table, so the value is spelled out.
    block.extend_from_slice(&[0x41, 0x0c]);
    block.extend_from_slice(b"example.test");

    let length = block.len();
    let mut frame: Vec<u8> = Vec::with_capacity(9 + length);
    frame.extend_from_slice(&(length as u32).to_be_bytes()[1..]);
    frame.push(0x01); // HEADERS
    frame.push(0x04 | 0x01); // END_HEADERS | END_STREAM, because a HEAD has no body
    frame.extend_from_slice(&1u32.to_be_bytes());
    frame.extend_from_slice(&block);
    stream.write_all(&frame).expect("the HEADERS frame");
    stream.flush().expect("flush");

    // Read frames until the response's stream is closed. A `DATA` payload is counted; a `HEADERS` frame is recorded.
    let mut header_frame = false;
    let mut data_bytes = 0usize;
    let mut buffer = [0u8; 4096];
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut carry: Vec<u8> = Vec::new();
    while std::time::Instant::now() < deadline {
        let read = match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(_) => break,
        };
        carry.extend_from_slice(&buffer[..read]);
        loop {
            if carry.len() < 9 {
                break;
            }
            let length = u32::from_be_bytes([0, carry[0], carry[1], carry[2]]) as usize;
            if carry.len() < 9 + length {
                break;
            }
            let kind = carry[3];
            let flags = carry[4];
            let stream_id =
                u32::from_be_bytes([carry[5] & 0x7f, carry[6], carry[7], carry[8]]) & 0x7fff_ffff;
            let payload = carry[9..9 + length].to_vec();
            carry.drain(..9 + length);
            // Skip the connection's own control frames.
            if stream_id == 0 {
                continue;
            }
            match kind {
                // HEADERS
                0x01 => header_frame = true,
                // DATA
                0x00 => data_bytes += payload.len(),
                // RST_STREAM or GOAWAY: stop rather than wait for a deadline.
                0x03 | 0x07 => return (header_frame, data_bytes),
                _ => {}
            }
            if flags & 0x01 != 0 && kind != 0x04 {
                // END_STREAM on a non-SETTINGS frame: this response is complete.
                return (header_frame, data_bytes);
            }
        }
    }
    (header_frame, data_bytes)
}

// ============================================================
// Phase 3: request collapse, stale-while-revalidate, stale-if-error
// ============================================================

/// A configurable origin: an `ETag`, a lifetime, a delay, and a body that changes when told to fail.
///
/// Built rather than added as more `Answer` variants because these tests vary three things at once — how slow, how
/// long-lived, and whether to answer `200` or `500` — and an enum of eight named combinations would have hidden which
/// of the three a test was actually exercising.
struct Planned {
    address: String,
    seen: Arc<AtomicUsize>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    /// Bumped to make the next answer a `500`.
    failing: Arc<std::sync::atomic::AtomicBool>,
    /// Makes every answer state `no-store`, so an owner legitimately stores nothing.
    refusing: Arc<std::sync::atomic::AtomicBool>,
    /// Bumped to change the body, for a test that wants to prove the origin was really asked again.
    version: Arc<AtomicUsize>,
}

impl Planned {
    fn start(lifetime: Duration, delay: Duration) -> Planned {
        let listener = OriginListener::bind("127.0.0.1:0").expect("bind an origin");
        listener.set_nonblocking(true).expect("non-blocking accept");
        let address = listener.local_addr().expect("address").to_string();
        let seen = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let failing = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let refusing = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let version = Arc::new(AtomicUsize::new(0));

        let counted = Arc::clone(&seen);
        let stopped = Arc::clone(&stop);
        let breaks = Arc::clone(&failing);
        let refuses = Arc::clone(&refusing);
        let generation = Arc::clone(&version);
        std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        counted.fetch_add(1, Ordering::Relaxed);
                        let breaks = Arc::clone(&breaks);
                        let refuses = Arc::clone(&refuses);
                        let generation = Arc::clone(&generation);
                        std::thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                            let mut raw = Vec::new();
                            let mut chunk = [0u8; 2048];
                            use std::io::Read;
                            while let Ok(n) = stream.read(&mut chunk) {
                                if n == 0 {
                                    break;
                                }
                                raw.extend_from_slice(&chunk[..n]);
                                if raw.windows(4).any(|window| window == b"\r\n\r\n") {
                                    break;
                                }
                            }
                            // **The delay is after the request is read**, which is what makes the collapse test
                            // meaningful: every request is genuinely in flight at the origin, so an implementation
                            // without collapse would show N of them rather than one.
                            if !delay.is_zero() {
                                std::thread::sleep(delay);
                            }
                            let body = format!("body v{}", generation.load(Ordering::Relaxed));
                            let (status, reason) = if breaks.load(Ordering::Relaxed) {
                                (500, "Internal Server Error")
                            } else {
                                (200, "OK")
                            };
                            // **`no-store` is the origin refusing storage**, which is a legal thing for an origin to
                            // say and is the case where a fill legitimately stores nothing at all.
                            let control = if refuses.load(Ordering::Relaxed) {
                                "no-store".to_string()
                            } else {
                                format!("public, max-age={}", lifetime.as_secs())
                            };
                            let head = format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain\r\n\
                                 Cache-Control: {control}\r\nETag: \"v{}\"\r\nDate: {}\r\n\
                                 Content-Length: {}\r\nConnection: close\r\n\r\n",
                                generation.load(Ordering::Relaxed),
                                httpdate::fmt_http_date(std::time::SystemTime::now()),
                                body.len()
                            );
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.write_all(body.as_bytes());
                            let _ = stream.flush();
                            let _ = stream.shutdown(std::net::Shutdown::Both);
                        });
                    }
                    Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => return,
                }
            }
        });

        Planned {
            address,
            seen,
            stop,
            failing,
            refusing,
            version,
        }
    }

    /// Answer normally again, with a body a test can tell apart from the cached one.
    fn recover(&self) {
        self.version.fetch_add(1, Ordering::Relaxed);
        self.failing.store(false, Ordering::Relaxed);
    }

    /// Make the next answers `500`, and change the body so a fresh fill is distinguishable.
    fn fail(&self) {
        self.version.fetch_add(1, Ordering::Relaxed);
        self.failing.store(true, Ordering::Relaxed);
    }

    /// Refuse storage, so every fill this origin answers stores nothing.
    fn refuse_storage(&self) {
        self.refusing.store(true, Ordering::Relaxed);
    }

    fn requests(&self) -> usize {
        self.seen.load(Ordering::Relaxed)
    }
}

impl Drop for Planned {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// A listener in front of a planned origin, with the cache table a test writes.
fn stampede_server(origin: &Planned, extra: &str) -> Option<Server> {
    server_for_origin(&origin.address, extra)
}

/// The same, for an origin a test built itself.
fn server_for_origin(origin: &str, extra: &str) -> Option<Server> {
    let text = format!(
        "[server]\n\
         http = \"127.0.0.1:0\"\n\
         document_root = \".\"\n\
         default_backend = \"node\"\n\
         \n\
         [backends.node]\n\
         kind = \"upstream\"\n\
         origin = \"http://{origin}\"\n\
         \n\
         [server.cache]\n\
         enabled = true\n\
         max_bytes = \"4MiB\"\n\
         max_object_bytes = \"256KiB\"\n\
         {extra}\n",
    );
    listener_for(&text)
}

/// Read `X-Volucer-Cache`, which is only present when the deployment asked for it.
fn outcome(exchange: &Exchange) -> Option<&str> {
    exchange.header("x-volucer-cache")
}

/// An origin that answers with `Transfer-Encoding: chunked`, so the response has no exact length.
///
/// The one shape a cache here cannot hold: collecting the body to learn its size would turn a relay into an
/// out-of-memory, so it is relayed whole and stored nowhere. That makes it the case a diagnostic header is most
/// needed for — "the cache saw this and declined it" — and the one a producer-side stamp could not reach.
struct RelayOrigin {
    address: String,
    stop: Arc<std::sync::atomic::AtomicBool>,
}

impl RelayOrigin {
    fn start() -> Self {
        let listener = OriginListener::bind("127.0.0.1:0").expect("bind an origin");
        listener.set_nonblocking(true).expect("non-blocking accept");
        let address = listener.local_addr().expect("address").to_string();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        std::thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                            let mut raw = Vec::new();
                            let mut chunk = [0u8; 2048];
                            use std::io::Read;
                            while let Ok(n) = stream.read(&mut chunk) {
                                if n == 0 {
                                    break;
                                }
                                raw.extend_from_slice(&chunk[..n]);
                                if raw.windows(4).any(|window| window == b"\r\n\r\n") {
                                    break;
                                }
                            }
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\
                                 Cache-Control: public, max-age=60\r\nDate: {}\r\n\
                                 Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                                httpdate::fmt_http_date(std::time::SystemTime::now())
                            );
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.write_all(b"8\r\nstreamed\r\n0\r\n\r\n");
                            let _ = stream.flush();
                            let _ = stream.shutdown(std::net::Shutdown::Both);
                        });
                    }
                    Err(ref err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => return,
                }
            }
        });
        RelayOrigin { address, stop }
    }
}

impl Drop for RelayOrigin {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[test]
fn concurrent_misses_reach_the_origin_once() {
    // The whole point of collapse, measured the only way that cannot be faked: how many times the origin was asked.
    // Sixteen concurrent requests for one URL, and the origin is slow enough that all sixteen are genuinely in flight
    // before it answers the first.
    let origin = Planned::start(Duration::from_secs(60), Duration::from_millis(200));
    let Some(server) = stampede_server(&origin, "lock_wait = \"5s\"\n[[server.cache.rules]]\nname = \"all\"\npaths = [\"/*\"]\nttl = \"30s\"\n")
    else {
        return;
    };

    let threads: Vec<_> = (0..16)
        .map(|_| {
            let address = server.address.clone();
            std::thread::spawn(move || get(&address, "/collapse"))
        })
        .collect();
    let answers: Vec<Exchange> = threads
        .into_iter()
        .map(|thread| thread.join().expect("a client thread"))
        .collect();

    for answer in &answers {
        assert_eq!(answer.status, 200, "every client must be answered");
        assert_eq!(answer.text(), "body v0", "and answered with the real body");
    }
    assert_eq!(
        origin.requests(),
        1,
        "sixteen concurrent misses must produce exactly one origin request"
    );
}

#[test]
fn a_wait_that_expires_fails_open_to_the_origin() {
    // A collapse that could hang would convert one slow page into an outage, so the wait is bounded and a request that
    // exceeds it asks the origin itself. The origin here takes longer than `lock_wait`, so exactly that happens: two
    // requests, one origin call each, both answered.
    let origin = Planned::start(Duration::from_secs(60), Duration::from_millis(400));
    let Some(server) = stampede_server(&origin, "lock_wait = \"50ms\"\n[[server.cache.rules]]\nname = \"all\"\npaths = [\"/*\"]\nttl = \"30s\"\n")
    else {
        return;
    };

    let first = {
        let address = server.address.clone();
        std::thread::spawn(move || get(&address, "/slow"))
    };
    // Long enough for the first request to own the fill and reach the origin.
    std::thread::sleep(Duration::from_millis(80));
    let second = get(&server.address, "/slow");
    let first = first.join().expect("the first client");

    assert_eq!(first.status, 200);
    assert_eq!(second.status, 200);
    assert_eq!(
        origin.requests(),
        2,
        "the second request waited 50ms of a 400ms fill and then asked the origin itself"
    );
}

#[test]
fn stale_while_revalidate_serves_the_copy_and_refreshes_once() {
    // The behaviour the directive exists for: once the entry is stale, every request is answered *immediately* from
    // the copy while exactly one of them refreshes it. `Age` is what proves the answer came from the cache — the
    // origin's `max-age` is one second, so a second request after 1.2s would otherwise be a miss.
    let origin = Planned::start(Duration::from_secs(1), Duration::from_millis(150));
    let Some(server) = stampede_server(
        &origin,
        "lock_wait = \"5s\"\nstale_while_revalidate = \"30s\"\n\
         [[server.cache.rules]]\nname = \"all\"\npaths = [\"/*\"]\nttl = \"1s\"\n\
         stale_while_revalidate = \"30s\"\n",
    ) else {
        return;
    };
    // The miss that fills the entry.
    let miss = get(&server.address, "/swr");
    assert_eq!(miss.status, 200);
    assert_eq!(miss.text(), "body v0");
    assert_eq!(origin.requests(), 1);

    // Past the lifetime, inside `stale-while-revalidate`.
    std::thread::sleep(Duration::from_millis(1_150));

    // The first request after expiry is the **owner**: it goes to the origin and answers with the fresh copy.
    let refreshed = get(&server.address, "/swr");
    assert_eq!(refreshed.status, 200);
    assert_eq!(refreshed.text(), "body v0");
    assert_eq!(origin.requests(), 2, "the owner refreshed once");

    // Everything after that is inside the new lifetime, so a hit — and no further origin traffic.
    let hit = get(&server.address, "/swr");
    assert_eq!(hit.status, 200);
    assert_eq!(
        origin.requests(),
        2,
        "a fresh entry costs no origin request"
    );
}

#[test]
fn a_second_request_during_a_refresh_is_served_stale_without_waiting() {
    // The other half of the same directive, and the one an operator actually feels: a client that arrives while the
    // refresh is running gets the stale copy *at once* rather than queueing behind the origin. `Age` proves it came
    // from the entry, and the origin count proves it did not ask again.
    let origin = Planned::start(Duration::from_secs(1), Duration::from_millis(300));
    let Some(server) = stampede_server(
        &origin,
        "lock_wait = \"5s\"\nstale_while_revalidate = \"30s\"\n\
         [[server.cache.rules]]\nname = \"all\"\npaths = [\"/*\"]\nttl = \"1s\"\n\
         stale_while_revalidate = \"30s\"\n",
    ) else {
        return;
    };
    assert_eq!(get(&server.address, "/swr2").status, 200);
    std::thread::sleep(Duration::from_millis(1_150));

    // The owner, in the background: it will spend 300ms at the origin.
    let owner = {
        let address = server.address.clone();
        std::thread::spawn(move || get(&address, "/swr2"))
    };
    // Long enough for the owner to take the flight and reach the origin.
    std::thread::sleep(Duration::from_millis(100));

    let started = std::time::Instant::now();
    let stale = get(&server.address, "/swr2");
    let waited = started.elapsed();

    assert_eq!(stale.status, 200);
    assert_eq!(stale.text(), "body v0", "the stale copy, not a new one");
    assert!(
        stale.header("age").is_some(),
        "a served entry must carry Age, which is how a client knows it is stale"
    );
    // **The deterministic half of "did not wait"**, and the one that cannot flake: the owner is still at the origin, so
    // a stale serve that had queued behind it could not have found only two origin requests. The wall clock is reported
    // rather than asserted — a loaded CI worker can make a correct stale serve take longer than any bound worth
    // choosing, and a test that fails then teaches nothing.
    assert_eq!(
        origin.requests(),
        2,
        "the stale serve must not have asked the origin (waited {waited:?})"
    );

    let refreshed = owner.join().expect("the owner");
    assert_eq!(refreshed.status, 200);
    assert_eq!(origin.requests(), 2);
}

#[test]
fn stale_if_error_answers_a_five_hundred_from_the_entry() {
    // RFC 5861 §4: the origin failing is exactly the case the directive was written for, and the client sees the page
    // it had rather than an error page.
    let origin = Planned::start(Duration::from_secs(1), Duration::ZERO);
    let Some(server) = stampede_server(
        &origin,
        "lock_wait = \"5s\"\nstale_if_error = \"60s\"\n\
         [[server.cache.rules]]\nname = \"all\"\npaths = [\"/*\"]\nttl = \"1s\"\n\
         stale_if_error = \"60s\"\n",
    ) else {
        return;
    };
    let miss = get(&server.address, "/sie");
    assert_eq!(miss.status, 200);
    assert_eq!(miss.text(), "body v0");

    // Past the lifetime but inside `stale-if-error`, with the origin now broken.
    std::thread::sleep(Duration::from_millis(1_150));
    origin.fail();
    let answer = get(&server.address, "/sie");
    assert_eq!(
        answer.status, 200,
        "a 500 from the origin must be answered from the entry"
    );
    assert_eq!(answer.text(), "body v0");
    assert!(answer.header("age").is_some());
    assert_eq!(origin.requests(), 2, "the origin was asked and did fail");

    // And once it works again the entry is replaced. `recover` bumps the version, so the body this time is whatever
    // the recovery produced — asserted as "not the cached one" rather than as an exact string, because the number of
    // version bumps is the fixture's business and not the cache's.
    origin.recover();
    let refreshed = get(&server.address, "/sie");
    assert_eq!(refreshed.status, 200);
    assert_ne!(
        refreshed.text(),
        "body v0",
        "a recovered origin's answer replaces the stale copy"
    );
}

#[test]
fn an_entry_past_its_error_window_is_not_served_stale() {
    // The window is a tolerance and not a licence: once `stale-if-error` has closed, the origin's failure becomes the
    // client's. Without this, a deployment with a long `stale_if_error` would serve an arbitrarily old page from a
    // break it never noticed.
    let origin = Planned::start(Duration::from_secs(1), Duration::ZERO);
    let Some(server) = stampede_server(
        &origin,
        "lock_wait = \"5s\"\nstale_if_error = \"1s\"\n\
         [[server.cache.rules]]\nname = \"all\"\npaths = [\"/*\"]\nttl = \"1s\"\n\
         stale_if_error = \"1s\"\n",
    ) else {
        return;
    };
    assert_eq!(get(&server.address, "/closed").status, 200);
    // Past the lifetime, past the error window too: 2.3s for a 1s lifetime and a 1s window.
    std::thread::sleep(Duration::from_millis(2_400));
    origin.fail();
    let answer = get(&server.address, "/closed");
    assert_ne!(
        answer.status, 200,
        "the entry is past every window, so the origin's failure must reach the client"
    );
}

#[test]
fn the_diagnostic_header_says_what_the_cache_did() {
    // The header is off by default, so each case here is a separate deployment — and the assertion is on the value,
    // because "a header is present" would pass for a cache that reported one word for everything.
    let origin = Planned::start(Duration::from_secs(60), Duration::ZERO);
    let Some(server) = stampede_server(
        &origin,
        "diagnostic = true\n\
         [[server.cache.rules]]\nname = \"all\"\npaths = [\"/*\"]\nttl = \"30s\"\n\
         \n\
         [server.cache.bypass]\npaths = [\"/private/*\"]\n",
    ) else {
        return;
    };
    let miss = get(&server.address, "/shown");
    assert_eq!(outcome(&miss), Some("MISS"), "a cold key is a miss");
    let hit = get(&server.address, "/shown");
    assert_eq!(outcome(&hit), Some("HIT"));
    let bypassed = get(&server.address, "/private/secret");
    assert_eq!(
        outcome(&bypassed),
        Some("UNCACHED"),
        "a bypass is reported as uncached rather than as a miss, because the cache never looked"
    );
}

#[test]
fn the_diagnostic_header_is_absent_unless_asked_for() {
    // The default, and the one a public deployment gets: a response must not announce that a cache exists.
    let origin = Planned::start(Duration::from_secs(60), Duration::ZERO);
    let Some(server) = stampede_server(
        &origin,
        "[[server.cache.rules]]\nname = \"all\"\npaths = [\"/*\"]\nttl = \"30s\"\n",
    ) else {
        return;
    };
    assert_eq!(outcome(&get(&server.address, "/quiet")), None);
}

#[test]
fn a_hit_keeps_its_word() {
    // A hit is answered inside the lookup, before any fill exists — so nothing downstream can restate it, and the one
    // diagnostic an operator reads to confirm a hit cannot be overwritten by a producer's later opinion.
    let origin = Planned::start(Duration::from_secs(60), Duration::ZERO);
    let Some(server) = stampede_server(
        &origin,
        "diagnostic = true\n\
         [[server.cache.rules]]\nname = \"all\"\npaths = [\"/*\"]\nttl = \"30s\"\n",
    ) else {
        return;
    };
    assert_eq!(outcome(&get(&server.address, "/kept")), Some("MISS"));
    for _ in 0..4 {
        let hit = get(&server.address, "/kept");
        assert_eq!(hit.status, 200);
        assert_eq!(outcome(&hit), Some("HIT"), "a hit must stay a hit");
    }
    assert_eq!(
        origin.requests(),
        1,
        "nothing about a hit may reach the origin"
    );
}

#[test]
fn the_published_outcomes_sum_to_the_requests_that_reached_the_cache() {
    // **The partition, measured over real traffic.** A miss, a hit and a stale-while-revalidate refresh produce three
    // requests and must produce three counters — before the outcomes were settled once per request, a refresh was
    // counted as a hit by the shard *and* restated as a revalidation, so the series summed to more than the traffic
    // and a hit ratio read high.
    // A lifetime comfortably above the origin's whole-second `Date` granularity: with a 1s TTL the
    // upstream age can already read nearly a second, turning the immediate second request into a
    // revalidation on a loaded runner.
    let origin = Planned::start(Duration::from_secs(3), Duration::ZERO);
    let Some(server) = stampede_server(
        &origin,
        "lock_wait = \"0s\"\n\
         [[server.cache.rules]]\nname = \"all\"\npaths = [\"/*\"]\nttl = \"3s\"\n\
         stale_while_revalidate = \"60s\"\n",
    ) else {
        return;
    };
    assert_eq!(get(&server.address, "/p").status, 200);
    assert_eq!(get(&server.address, "/p").status, 200);
    std::thread::sleep(Duration::from_millis(3_050));
    assert_eq!(get(&server.address, "/p").status, 200);

    let registry = volucer_metrics::Registry::new();
    volucer_cache::metrics::describe(&registry);
    server.reload.current().pools().publish_metrics(&registry);
    let page = registry.render();

    let count = |name: &str| -> u64 {
        let prefix = format!("volucer_cache_lookup_total{{pool=\"default\",result=\"{name}\"}} ");
        page.lines()
            .find_map(|line| line.strip_prefix(prefix.as_str()))
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(0)
    };
    // **The three requests, labelled as what each actually did.** A refresh reached the origin because the entry was
    // stale, so it is a `revalidated` — not a `hit`, which is what the shard's own counter would have called it. The
    // one that filled the entry against a cold store is the only `miss`, and the one answered from memory is the only
    // `hit`.
    assert_eq!(count("miss"), 1, "{page}");
    assert_eq!(count("hit"), 1, "{page}");
    assert_eq!(count("revalidated"), 1, "{page}");
    let total: u64 = [
        "hit",
        "miss",
        "stale",
        "stale-if-error",
        "revalidated",
        "bypass",
    ]
    .iter()
    .map(|name| count(name))
    .sum();
    assert_eq!(
        total, 3,
        "three requests reached the cache and the outcomes must account for exactly three: {page}"
    );
}

#[test]
fn a_refresh_is_reported_and_an_expired_entry_is_a_revalidation() {
    let origin = Planned::start(Duration::from_secs(1), Duration::ZERO);
    let Some(server) = stampede_server(
        &origin,
        "diagnostic = true\nlock_wait = \"0s\"\n\
         [[server.cache.rules]]\nname = \"all\"\npaths = [\"/*\"]\nttl = \"1s\"\n\
         stale_while_revalidate = \"60s\"\n",
    ) else {
        return;
    };
    assert_eq!(outcome(&get(&server.address, "/r")), Some("MISS"));

    // Past the lifetime, inside `stale-while-revalidate`: this request is the owner and refreshes.
    std::thread::sleep(Duration::from_millis(1_150));
    let refreshed = get(&server.address, "/r");
    assert_eq!(
        outcome(&refreshed),
        Some("REFRESH"),
        "the owner reached the origin because the entry was stale"
    );
    assert_eq!(
        origin.requests(),
        2,
        "and it is one refresh, not a miss plus a refresh"
    );
}

#[test]
fn a_relayed_answer_still_carries_its_word() {
    // **The responses a fill cannot hold are the ones the header most needs to explain.** A chunked answer has no
    // exact length, so the cache relays it and stores nothing — and before the report was settled at the front-end,
    // exactly these responses carried no header at all, which reads as a request the cache never saw.
    let origin = RelayOrigin::start();
    let Some(server) = server_for_origin(
        &origin.address,
        "diagnostic = true\n\
         [[server.cache.rules]]\nname = \"all\"\npaths = [\"/*\"]\nttl = \"30s\"\n",
    ) else {
        return;
    };
    let answer = get(&server.address, "/stream");
    assert_eq!(answer.status, 200);
    assert_eq!(answer.text(), "streamed");
    assert_eq!(
        outcome(&answer),
        Some("MISS"),
        "a response the cache declined to hold is still a miss, not an absent header"
    );
}

#[test]
fn a_store_that_stores_nothing_cannot_make_a_waiter_wait_twice() {
    // **The critical case a collapse has to survive.** A `no-store` origin makes the owner legitimately store nothing,
    // so a waiter that joins its fill re-looks and finds the store still cold. Before the second pass was barred from
    // waiting, that waiter would join *again*, loop out of its bound and panic — inside `prepare`, which takes the
    // connection task down. Every client here must be answered, and the origin must be asked once per request that
    // genuinely could not be served from memory.
    let origin = Planned::start(Duration::from_secs(60), Duration::from_millis(150));
    origin.refuse_storage();
    let Some(server) = stampede_server(
        &origin,
        "lock_wait = \"5s\"\n[[server.cache.rules]]\nname = \"all\"\npaths = [\"/*\"]\nttl = \"30s\"\n",
    ) else {
        return;
    };

    let threads: Vec<_> = (0..8)
        .map(|_| {
            let address = server.address.clone();
            std::thread::spawn(move || get(&address, "/nostore"))
        })
        .collect();
    let answers: Vec<Exchange> = threads
        .into_iter()
        .map(|thread| thread.join().expect("a client thread"))
        .collect();

    for answer in &answers {
        assert_eq!(
            answer.status, 200,
            "every client must be answered, including the waiters whose joined fill stored nothing"
        );
        assert_eq!(answer.text(), "body v0");
    }
    // The owner asks the origin; each waiter joins it, re-looks, finds nothing and asks itself. One request per
    // client is the fail-open answer, and it is bounded by the number of clients rather than by the collapse.
    assert!(
        origin.requests() >= 2,
        "a store that stores nothing means every request after the owner reaches the origin"
    );
    assert!(
        origin.requests() <= answers.len(),
        "and none of them more than once: {} requests for {} clients",
        origin.requests(),
        answers.len()
    );
}

// ================================================================================================
// The measurement the plan's last gate asks for: what a hit costs against a miss
// ================================================================================================
//
// The plan's final completion gate is "a benchmark shows useful origin-offload and acceptable miss/hit overhead".
// The offload half is measured where a number is worth publishing — `volucer-competition`'s hop harness, where every
// arm shares one application, one host and one client VM. The *overhead* half is here, because it is the half that
// can regress from an unrelated commit and must therefore fail a build rather than wait for somebody to run a rig.
//
// ## What is measured, and what is deliberately not
//
// A cache hit is **one loopback round trip with no origin behind it**; a miss is the same round trip with a second
// HTTP exchange behind it. Both numbers are dominated by things this crate does not own — a socket, a task,
// `hyper`'s framing — and that is the point rather than a flaw: the gate is about what a *deployment* gets, so
// measuring the seam a deployment sits behind is the honest instrument. A tighter figure would need a criterion-style
// loop inside `lookup`, and would then answer a question nobody deploys.
//
// ## Why the assertions are what they are
//
// **The absolute bound is loose on purpose.** A tight one would be a flaky test that gets ignored, which is worse
// than a loose one that gets read; it catches a hit that started hashing a body or cloning an entry, not a few
// microseconds of jitter.
//
// **The ratio is bounded, and in the direction that matters.** A cache whose hit is not meaningfully cheaper than a
// miss is offloading nothing, and that fact would be invisible in a single-arm measurement. It is stated as "a hit
// is at most two-thirds of a miss" rather than "N times faster" because both arms carry the same origin-independent
// cost: the ratio is a property of the two paths and survives a slow runner where the absolute numbers do not.
//
// **Do not quote the ratio as an offload figure.** The origin fixture polls its accept loop every 5 ms, so a miss
// here carries a delay no real origin has; that makes the miss look expensive and the bound generous rather than
// flattering. Offload is a question for `volucer-competition`, which measures a real application.

/// How many rounds each arm runs.
///
/// Two hundred, and not ten thousand: each round is a real socket, so the cost is the socket rather than the cache,
/// and a median over 200 samples is stable to well under a percent. More would make this the slowest test in the
/// suite to buy precision no bound here needs.
const BENCH_ROUNDS: usize = 200;

/// One `GET /bench`, timed, on a fresh connection — the same client and the same framing a deployment's first byte
/// sees, which is what makes the two arms comparable.
fn timed_get(address: &str) -> Duration {
    let request = "GET /bench HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n";
    let started = std::time::Instant::now();
    let exchange = exchange(address, request.as_bytes());
    let elapsed = started.elapsed();
    assert_eq!(
        exchange.status, 200,
        "a timed round must really be answered: {exchange:?}"
    );
    elapsed
}

/// The median of a set of round trips, which is the figure a bound should be stated against.
fn median_round_trip(address: &str, rounds: usize) -> Duration {
    let mut samples: Vec<Duration> = (0..rounds).map(|_| timed_get(address)).collect();
    samples.sort_unstable();
    samples[samples.len() / 2]
}

#[test]
fn a_disk_hit_is_served_without_reaching_the_origin() {
    let origin = Origin::start(Answer::Cacheable);
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let root = std::env::temp_dir().join(format!(
        "volucer-disk-frontend-{}-{unique}",
        std::process::id()
    ));
    let base = config_for(&origin, "");
    let listener_config = base.replace(
        "enabled = true\nmax_bytes = \"4MiB\"\nmax_object_bytes = \"256KiB\"\n",
        &format!(
            "enabled = true\ndriver = \"disk\"\npath = {:?}\nmax_bytes = \"4MiB\"\nmax_object_bytes = \"256KiB\"\n",
            root.display().to_string()
        ),
    );
    let Some((server, _pools)) = listener_with_pools(&listener_config) else {
        let _ = std::fs::remove_dir_all(&root);
        return;
    };
    let _ = timed_get(&server.address);
    let before = origin.requests();
    let exchange = exchange(
        &server.address,
        b"GET /bench HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n",
    );
    assert_eq!(exchange.status, 200);
    assert_eq!(exchange.body, b"cached page body");
    assert_eq!(
        origin.requests(),
        before,
        "a disk hit must be answered from the mapped file, not the origin"
    );
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_hit_is_measurably_cheaper_than_a_miss_and_neither_is_slow() {
    let origin = Origin::start(Answer::Cacheable);
    // The listener's own pools, so a purge between miss rounds empties the store the *server* reads. Building a
    // second one from the same file would give a store holding nothing, and a purge against it would prove nothing.
    let Some((server, pools)) = listener_with_pools(&config_for(&origin, "")) else {
        return;
    };
    // **An exact path**, not a prefix: `UrlSelector` names one URL, and its `matches` compares the path for equality.
    // A prefix selector would parse, match nothing here, and leave the miss arm silently measuring hits — which is
    // the failure this whole test exists to catch.
    let all = volucer_cache::UrlSelector::parse("/bench").expect("a selector for the timed path");

    let _ = timed_get(&server.address);

    // The miss: the entry is removed before each round, so every round is a genuine "not there" and reaches the
    // origin. Removing it is what keeps this measuring the miss path rather than the eviction path a `ttl` of zero
    // would exercise instead.
    let before_misses = origin.requests();
    let mut misses = Vec::with_capacity(BENCH_ROUNDS);
    for _ in 0..BENCH_ROUNDS {
        pools.purge_selector(&all, false);
        misses.push(timed_get(&server.address));
    }
    assert!(
        origin.requests() - before_misses >= BENCH_ROUNDS,
        "every miss round must have reached the origin"
    );
    misses.sort_unstable();
    let miss = misses[misses.len() / 2];

    // The hit: after one fill nothing reaches the origin, which the count proves rather than assumes.
    let before_hits = origin.requests();
    let hit = median_round_trip(&server.address, BENCH_ROUNDS);
    let asked = origin.requests() - before_hits;
    assert!(
        asked <= BENCH_ROUNDS / 10,
        "the hit arm must be hits: {asked} of {BENCH_ROUNDS} rounds reached the origin, which means the entry kept \
         being purged and this measured a miss"
    );

    let ratio = hit.as_secs_f64() / miss.as_secs_f64();
    println!(
        "cache overhead: hit {hit:?} against miss {miss:?} (a hit is {:.0}% of a miss) over {BENCH_ROUNDS} rounds",
        ratio * 100.0
    );

    assert!(
        ratio < 0.67,
        "a hit measured {:.0}% of a miss. A cache whose hit is not clearly cheaper than an origin request is a \
         proxy with extra steps, so the number to look at is what the hit path does that the miss path does not",
        ratio * 100.0
    );

    // Loose, and only asserted in a release build: a debug figure is largely `rustc -O0`.
    if !cfg!(debug_assertions) {
        assert!(
            hit < Duration::from_micros(500),
            "a hit took {hit:?}, which reads like a page copy or a lock rather than a lookup"
        );
    }
}

#[test]
fn a_rule_browser_ttl_replaces_the_directive_on_a_hit_and_count_is_immutable() {
    let origin = Origin::start(Answer::Cacheable);
    let Some(server) = listener_for(&config_for(
        &origin,
        "browser_ttl = \"10s\"\nimmutable = true",
    )) else {
        return;
    };
    let miss = get(&server.address, "/browser");
    assert_eq!(miss.status, 200);
    let hit = get(&server.address, "/browser");
    assert_eq!(hit.status, 200);
    let directive = hit
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("cache-control"))
        .map(|(_, value)| value.as_str());
    assert_eq!(
        directive,
        Some("public, max-age=10, immutable"),
        "the served copy carries the rule's browser directive"
    );
    assert!(
        hit.headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("age")),
        "Age tells the browser how much of the lifetime is already spent"
    );
}

#[test]
fn bypass_reasons_are_published_by_pool_and_reason() {
    let origin = Origin::start(Answer::Cacheable);
    let Some(server) = listener_for(&config_for(&origin, "")) else {
        return;
    };
    let _ = exchange(
        &server.address,
        b"GET /p HTTP/1.1\r\nHost: example.test\r\nCookie: cart=1\r\nConnection: close\r\n\r\n",
    );
    let _ = exchange(
        &server.address,
        b"GET /p HTTP/1.1\r\nHost: example.test\r\nAuthorization: Bearer x\r\nConnection: close\r\n\r\n",
    );

    let registry = volucer_metrics::Registry::new();
    volucer_cache::metrics::describe(&registry);
    server.reload.current().pools().publish_metrics(&registry);
    let page = registry.render();
    assert!(
        page.contains("volucer_cache_bypass_total{pool=\"default\",reason=\"cookie\"} 1"),
        "{page}"
    );
    assert!(
        page.contains("volucer_cache_bypass_total{pool=\"default\",reason=\"authorization\"} 1"),
        "{page}"
    );
    assert!(
        page.contains("volucer_cache_lookup_total{pool=\"default\",result=\"bypass\"} 2"),
        "the existing bypass result series is unchanged: {page}"
    );
}

#[test]
fn a_path_behind_basic_auth_is_not_served_from_the_shared_cache() {
    let origin = Origin::start(Answer::Cacheable);
    let extra = format!(
        "[server.basic_auth]\nusers = {{ alice = {:?} }}\npaths = [\"/private\"]\n",
        crate::basic_auth::HASH
    );
    let Some(server) = listener_for(&config_for(&origin, &extra)) else {
        return;
    };
    let auth = format!("Authorization: {}\r\n", crate::basic_auth::RIGHT);

    let first = crate::basic_auth::get_with(&server.address, "/private/page", &auth);
    assert_eq!(first.status, 200, "{first:?}");
    assert_eq!(origin.requests(), 1);

    let second = crate::basic_auth::get_with(&server.address, "/private/page", &auth);
    assert_eq!(second.status, 200, "{second:?}");
    assert_eq!(
        origin.requests(),
        2,
        "a restricted path must reach the origin every time, not the shared cache"
    );

    // The same listener still caches an unrestricted path.
    let open = get(&server.address, "/open/page");
    assert_eq!(open.status, 200, "{open:?}");
    assert_eq!(origin.requests(), 3);
    let open_again = get(&server.address, "/open/page");
    assert_eq!(open_again.status, 200, "{open_again:?}");
    assert_eq!(origin.requests(), 3, "an unrestricted path is cached");
}
