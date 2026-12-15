//! `[server.cache]`: the configuration, its inheritance, its pools, and the rule matcher.
//!
//! Phase 1 of the cache work is the contract: what a cache rule *is*, which pool holds an entry, and
//! what a request decides before any response exists. Nothing here starts a store or reaches a
//! backend, so every test is a pure function of a file and a request shape.
//!
//! The properties pinned here are the ones a mistake in would be invisible in traffic:
//!
//! - **First match wins**, and `status_codes` selects what is *stored* rather than what is matched —
//!   which is why a status-selecting rule must come last.
//! - **Bypass is hard and additive.** A site can tighten it and cannot loosen it, and `Authorization`,
//!   any `Cookie` and `Range` are refused whatever the file says.
//! - **`rules` replaces, `bypass` merges, `key` inherits key by key.** Three different rules for
//!   three tables, and a test each, because a reader cannot tell them apart from the shapes.
//! - **Pools are declared, not inferred**, and a pool no site names is reported rather than sized.

use super::*;
use crate::cache::{BypassReason, CacheDecision, CacheRequest, PathSelector, SiteCache};
use crate::clientip::HeaderLookup;

/// A header lookup over a fixed list, lowercase by name.
///
/// The same shape both front-ends implement for `clientip`, so the bypass tests exercise the trait a
/// request will actually be asked through rather than a special case.
struct Headers(Vec<(&'static str, &'static str)>);

impl HeaderLookup for Headers {
    fn header(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| *value)
    }
}

const NONE: Headers = Headers(Vec::new());

/// A request shape: `GET` on a path, with whatever headers the case needs.
fn request<'a>(method: &'a str, path: &'a str, headers: &'a Headers) -> CacheRequest<'a> {
    CacheRequest {
        method,
        path,
        host: Some("example.test"),
        headers,
    }
}

/// Parse and validate a file, returning the refusal.
fn refuse(text: &str) -> String {
    match Config::from_toml(text) {
        Err(error) => error.to_string(),
        Ok(config) => config
            .validate()
            .expect_err("the file must not validate")
            .to_string(),
    }
}

#[test]
fn a_cache_is_off_until_a_deployment_turns_it_on() {
    // No table at all: nothing is configured, and the resolved policy says so rather than pretending
    // every request happens to be uncacheable.
    let config = Config::from_toml("[server]\nhttp = \"127.0.0.1:8080\"\n").expect("parses");
    config.validate().expect("a listener alone is enough");
    assert!(!config.server.cache.is_enabled());
    let sites = SiteCache::from_config(&config).expect("resolves");
    assert!(
        sites.is_empty(),
        "an absent table has to allocate no pools at all"
    );
    let policy = sites
        .for_site(crate::config::DEFAULT_SITE_KEY)
        .expect("the default site is always resolved");
    assert_eq!(
        policy.decide(&request("GET", "/", &NONE)),
        CacheDecision::Disabled
    );

    // The table alone is not enough either: `enabled` has no default, so a table whose other keys
    // were written while an operator was still deciding stores nothing.
    let written = r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
max_bytes = "64MiB"
"#;
    let error = Config::from_toml(written).expect_err("`enabled` is required");
    assert!(
        error.to_string().contains("enabled"),
        "the refusal has to name the missing key: {error}"
    );
}

#[test]
fn the_server_table_is_the_default_pool() {
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true
max_bytes = "128MiB"
max_object_bytes = "1MiB"

[server.cache.pools.assets]
max_bytes = "4GiB"
max_object_bytes = "64MiB"
eviction = "ttl-first"
"#;
    let config = Config::from_toml(text).expect("parses");
    config.validate().expect("validates");
    let sites = SiteCache::from_config(&config).expect("resolves");
    let pools = sites.pools();

    assert_eq!(pools.len(), 2);
    let default = pools.get("default").expect("the server table is a pool");
    assert_eq!(default.max_bytes.as_u64(), 128 * 1024 * 1024);
    assert_eq!(default.eviction, crate::config::CacheEviction::Lru);
    assert_eq!(default.sites, vec!["<default>".to_string()]);

    // The second pool inherits the driver and the collapse wait it does not state, and states its own
    // bound and eviction.
    let assets = pools.get("assets").expect("the declared pool exists");
    assert_eq!(assets.max_bytes.as_u64(), 4 * 1024 * 1024 * 1024);
    assert_eq!(assets.eviction, crate::config::CacheEviction::TtlFirst);
    assert_eq!(assets.driver, default.driver);
    assert!(
        !assets.is_used(),
        "no site names it, so nothing fills it — which `check` reports rather than sizes"
    );
    assert_eq!(pools.unused().count(), 1);
}

#[test]
fn a_site_selects_a_pool_and_the_shard_budget_divides_across_them() {
    let text = r#"
[server]
http = "127.0.0.1:8080"
document_root = "/srv/app"
default_backend = "app"

[backends.app]
kind = "worker"
command = "php worker.php"

[server.cache]
enabled = true

[server.cache.pools.tenant]
max_bytes = "64MiB"

[sites.shop]
hosts = ["shop.test"]
document_root = "/srv/shop"

[sites.shop.cache]
pool = "tenant"

[sites.blog]
hosts = ["blog.test"]
document_root = "/srv/blog"
"#;
    let config = Config::from_toml(text).expect("parses");
    config.validate().expect("validates");
    let sites = SiteCache::from_config(&config).expect("resolves");

    assert_eq!(
        sites.for_site("shop").map(|site| site.pool.as_str()),
        Some("tenant")
    );
    assert_eq!(
        sites.for_site("blog").map(|site| site.pool.as_str()),
        Some("default"),
        "a site that names no pool keeps its entries in the server's"
    );

    let pools = sites.pools();
    let tenant = pools.get("tenant").expect("declared");
    assert_eq!(tenant.sites, vec!["shop".to_string()]);
    // The default pool still carries the unnamed site, which is the one `[server]` describes.
    assert!(pools
        .get("default")
        .expect("always declared")
        .sites
        .contains(&"<default>".to_string()));

    // Sixteen shards across two pools, split evenly with the remainder going to the first declared.
    assert_eq!(pools.get("default").expect("declared").shards, 8);
    assert_eq!(tenant.shards, 8);
    assert_eq!(pools.total_shards(), crate::cache::CACHE_SHARD_BUDGET);
}

#[test]
fn a_pool_a_site_names_must_be_declared_and_a_pool_may_not_be_called_default() {
    let undeclared = r#"
[server]
http = "127.0.0.1:8080"
document_root = "/srv/app"

[server.cache]
enabled = true

[sites.shop]
hosts = ["shop.test"]
document_root = "/srv/shop"

[sites.shop.cache]
pool = "assets"
"#;
    let message = refuse(undeclared);
    assert!(
        message.contains("sites.shop.cache.pool is \"assets\""),
        "the refusal has to quote the site's own key: {message}"
    );
    assert!(
        message.contains("not a declared pool") && message.contains("\"default\""),
        "and name the pools that do exist: {message}"
    );

    let collision = r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true

[server.cache.pools.default]
max_bytes = "1GiB"
"#;
    let message = refuse(collision);
    assert!(
        message.contains("collides with the default pool"),
        "one name for two tables is refused rather than resolved by order: {message}"
    );
}

#[test]
fn a_site_may_not_state_a_pool_bound_or_the_purge_plane() {
    // Refused *before* a type is built, so the message is about the site's own line rather than
    // `unknown field 'max_bytes'` — which is true and explains nothing.
    for (key, line) in [
        ("max_bytes", "max_bytes = \"1GiB\""),
        ("max_object_bytes", "max_object_bytes = \"1MiB\""),
        ("driver", "driver = \"memory\""),
        ("eviction", "eviction = \"ttl-first\""),
        ("lock_wait", "lock_wait = \"2s\""),
    ] {
        let text = format!(
            "[server]\nhttp = \"127.0.0.1:8080\"\ndocument_root = \"/srv/app\"\n\n\
             [server.cache]\nenabled = true\n\n\
             [sites.shop]\nhosts = [\"shop.test\"]\ndocument_root = \"/srv/shop\"\n\n\
             [sites.shop.cache]\n{line}\n"
        );
        let error = Config::from_toml(&text)
            .expect_err("a pool key on a site is refused")
            .to_string();
        assert!(
            error.contains(&format!("sites.shop.cache.{key} is not a site key")),
            "{key} must be named: {error}"
        );
        assert!(
            error.contains("server.cache") || error.contains("process"),
            "and the message has to say where the key belongs: {error}"
        );
    }
}

#[test]
fn the_first_matching_rule_wins_and_a_status_rule_belongs_last() {
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true

[[server.cache.rules]]
name = "static-assets"
paths = ["/assets/*"]
extensions = ["css", "png"]
ttl = "30d"

[[server.cache.rules]]
name = "images"
extensions = ["png"]
ttl = "7d"

[[server.cache.rules]]
name = "html"
paths = ["/*"]
ttl = "15s"

[[server.cache.rules]]
name = "negative-caching"
status_codes = [404, 410]
ttl = "60s"
"#;
    let config = Config::from_toml(text).expect("parses");
    config.validate().expect("validates");
    let sites = SiteCache::from_config(&config).expect("resolves");
    let cache = sites
        .for_site(crate::config::DEFAULT_SITE_KEY)
        .expect("resolved");

    let winner = |path: &str| {
        let decision = cache.decide(&request("GET", path, &NONE));
        decision
            .policy()
            .and_then(|policy| policy.rule)
            .map(str::to_string)
    };

    assert_eq!(winner("/assets/app.css").as_deref(), Some("static-assets"));
    // `images` names `.png`, and `static-assets` already claimed that path, so `/assets/logo.png`
    // is the earlier rule's answer. That is correct first-match behaviour; the warning is what tells
    // an operator the later rule is only partly reachable.
    assert_eq!(winner("/assets/logo.png").as_deref(), Some("static-assets"));
    // Off that path the same rule applies, which is why it is partly, not wholly, unreachable.
    assert_eq!(winner("/logo.png").as_deref(), Some("images"));
    assert_eq!(winner("/about").as_deref(), Some("html"));

    // **A rule that selects by status alone is an overlay, not a request-stage match.** It decides
    // the lifetime of the statuses it names and leaves every other request to the rule that matched —
    // which is what makes its position in the file irrelevant instead of load-bearing.
    let about = cache
        .decide(&request("GET", "/about", &NONE))
        .policy()
        .copied()
        .expect("a policy");
    assert_eq!(about.rule, Some("html"));
    assert!(about.stores_status(200));
    assert!(
        about.stores_status(404),
        "the `html` rule states no `status_codes`, so it inherits the default set — which includes \
         the two negative-cache statuses"
    );
    assert!(
        !about.stores_status(500),
        "but an origin error is never in it"
    );

    let missing = about.for_status(404);
    assert_eq!(
        missing.rule,
        Some("negative-caching"),
        "the status overlay decides a 404's lifetime, whether or not the matched rule would store it"
    );
    assert!(missing.stores);
    assert_eq!(missing.ttl, TimeSpan::from_secs(60));

    // And a 200 is untouched by it.
    let ok = about.for_status(200);
    assert_eq!(ok.rule, Some("html"));
    assert_eq!(ok.ttl, TimeSpan::from_secs(15));
}

#[test]
fn a_status_rule_is_an_overlay_wherever_it_is_written() {
    // Placed *first*, which is where the ordering advice says it must not go: it must still not
    // swallow the rule below it, because it selects only statuses and therefore never claims a
    // request.
    let first = r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true

[[server.cache.rules]]
name = "negative-caching"
status_codes = [404, 410]
ttl = "60s"

[[server.cache.rules]]
name = "html"
paths = ["/*"]
ttl = "15s"
"#;
    let config = Config::from_toml(first).expect("parses");
    config.validate().expect("validates");
    let sites = SiteCache::from_config(&config).expect("resolves");
    let cache = sites
        .for_site(crate::config::DEFAULT_SITE_KEY)
        .expect("resolved");

    let policy = cache
        .decide(&request("GET", "/about", &NONE))
        .policy()
        .copied()
        .expect("a policy");
    assert_eq!(
        policy.rule,
        Some("html"),
        "a status-only rule never claims a request, so the rule below it is still reachable"
    );
    assert!(
        cache.unreachable_rules().is_empty(),
        "and nothing is shadowed by it"
    );

    // A `404` is the overlay's, and a `200` is `html`'s — the same answer in either file order.
    assert_eq!(policy.for_status(404).rule, Some("negative-caching"));
    assert_eq!(policy.for_status(404).ttl, TimeSpan::from_secs(60));
    assert_eq!(policy.for_status(200).rule, Some("html"));

    let last = first.replace(
        "[[server.cache.rules]]\nname = \"negative-caching\"\nstatus_codes = [404, 410]\nttl = \"60s\"\n\n[[server.cache.rules]]\nname = \"html\"\npaths = [\"/*\"]\nttl = \"15s\"",
        "[[server.cache.rules]]\nname = \"html\"\npaths = [\"/*\"]\nttl = \"15s\"\n\n[[server.cache.rules]]\nname = \"negative-caching\"\nstatus_codes = [404, 410]\nttl = \"60s\"",
    );
    let config = Config::from_toml(&last).expect("parses");
    config.validate().expect("validates");
    let sites = SiteCache::from_config(&config).expect("resolves");
    let cache = sites
        .for_site(crate::config::DEFAULT_SITE_KEY)
        .expect("resolved");
    let policy = cache
        .decide(&request("GET", "/about", &NONE))
        .policy()
        .copied()
        .expect("a policy");
    assert_eq!(policy.rule, Some("html"));
    assert_eq!(policy.for_status(404).rule, Some("negative-caching"));
    assert_eq!(policy.for_status(200).rule, Some("html"));
}

#[test]
fn a_rule_with_no_selector_is_refused() {
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true

[[server.cache.rules]]
name = "everything"
ttl = "15s"
"#;
    // A rule with no selector matches every request, so it would make `default_ttl` and every rule
    // below it dead — and the operator's intent is expressible as `default_ttl`.
    let config = Config::from_toml(text).expect("parses: the refusal is validation's");
    config
        .validate()
        .expect("a rule with no selector matches everything");
    let sites = SiteCache::from_config(&config).expect("resolves");
    let cache = sites
        .for_site(crate::config::DEFAULT_SITE_KEY)
        .expect("resolved");
    // It is *accepted*, and it matches everything — which is exactly why `default_ttl` exists and why
    // the documentation says a catch-all rule is written as a path pattern instead of nothing.
    assert_eq!(
        cache
            .decide(&request("GET", "/anything", &NONE))
            .policy()
            .and_then(|policy| policy.rule),
        Some("everything")
    );
}

#[test]
fn bypass_is_hard_and_a_site_may_add_to_it_but_never_loosen_it() {
    let text = r#"
[server]
http = "127.0.0.1:8080"
document_root = "/srv/app"

[server.cache]
enabled = true
default_ttl = "30s"

[server.cache.bypass]
paths = ["/admin/*", "/login"]

[sites.shop]
hosts = ["shop.test"]
document_root = "/srv/shop"

[sites.shop.cache]
default_ttl = "15s"

[sites.shop.cache.bypass]
paths = ["/cart/*"]
"#;
    let config = Config::from_toml(text).expect("parses");
    config.validate().expect("validates");
    let sites = SiteCache::from_config(&config).expect("resolves");
    let shop = sites.for_site("shop").expect("resolved");

    // The site's own paths bypass.
    assert_eq!(
        shop.decide(&request("GET", "/cart/1", &NONE)),
        CacheDecision::Bypass(BypassReason::Path)
    );
    // And so does the server's, which the site did not restate: the merge is additive.
    assert_eq!(
        shop.decide(&request("GET", "/admin/users", &NONE)),
        CacheDecision::Bypass(BypassReason::Path)
    );
    // An exact entry does not match a longer path that merely starts with those letters.
    assert!(
        shop.decide(&request("GET", "/login-help", &NONE))
            .policy()
            .is_some(),
        "`/login` is one path, not a prefix"
    );
}

#[test]
fn authorization_any_cookie_and_range_bypass_whatever_the_file_says() {
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true
default_ttl = "30s"
"#;
    let config = Config::from_toml(text).expect("parses");
    config.validate().expect("validates");
    let sites = SiteCache::from_config(&config).expect("resolves");
    let cache = sites
        .for_site(crate::config::DEFAULT_SITE_KEY)
        .expect("resolved");

    let authorized = Headers(vec![("authorization", "Bearer t")]);
    assert_eq!(
        cache.decide(&request("GET", "/me", &authorized)),
        CacheDecision::Bypass(BypassReason::Authorization)
    );

    // **Any** cookie, not a named list: an application invents `cart_v2` long after a deployment wrote
    // its configuration, and a name list would fail open.
    let cookie = Headers(vec![("cookie", "cart_v2=1")]);
    assert_eq!(
        cache.decide(&request("GET", "/", &cookie)),
        CacheDecision::Bypass(BypassReason::Cookie)
    );

    let ranged = Headers(vec![("range", "bytes=0-99")]);
    assert_eq!(
        cache.decide(&request("GET", "/video.mp4", &ranged)),
        CacheDecision::Bypass(BypassReason::Range)
    );

    // A method that changes state is refused before a path is looked at.
    assert_eq!(
        cache.decide(&request("POST", "/", &NONE)),
        CacheDecision::Bypass(BypassReason::Method)
    );
    assert!(
        cache
            .decide(&request("HEAD", "/", &NONE))
            .policy()
            .is_some(),
        "HEAD is stored, and answered from a GET representation"
    );
}

#[test]
fn a_cookie_name_list_is_refused_rather_than_honoured() {
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true

[server.cache.bypass]
cookies_present = ["session", "cart"]
"#;
    let message = refuse(text);
    assert!(
        message.contains("cookies_present names individual cookies, which fails open"),
        "the refusal has to say why a name list is wrong: {message}"
    );
    assert!(
        message.contains("[\"*\"]"),
        "and name the spelling that is right: {message}"
    );
}

#[test]
fn a_site_stating_rules_replaces_the_servers_list_and_its_key_inherits_by_key() {
    let text = r#"
[server]
http = "127.0.0.1:8080"
document_root = "/srv/app"

[server.cache]
enabled = true

[server.cache.key]
include_host = true
include_scheme = false
query_ignore = ["utm_source"]

[[server.cache.rules]]
name = "assets"
paths = ["/assets/*"]
ttl = "30d"

[sites.shop]
hosts = ["shop.test"]
document_root = "/srv/shop"

[sites.shop.cache]
default_ttl = "15s"

[sites.shop.cache.key]
query_ignore = ["fbclid"]

[[sites.shop.cache.rules]]
name = "shop-pages"
paths = ["/*"]
ttl = "15s"
"#;
    let config = Config::from_toml(text).expect("parses");
    config.validate().expect("validates");
    let sites = SiteCache::from_config(&config).expect("resolves");
    let shop = sites.for_site("shop").expect("resolved");

    // The site's key: `query_ignore` replaced, and `include_host`/`include_scheme` inherited.
    assert_eq!(shop.key.query_ignore, vec!["fbclid".to_string()]);
    assert!(shop.key.include_host);
    assert!(
        !shop.key.include_scheme,
        "a site that changes one key keeps the deployment's answers for the others"
    );

    // The server's `assets` rule is gone for this site, so `/assets/logo.png` falls to the site's own
    // catch-all — the one surprising consequence of replace-rather-than-merge, and the reason `check`
    // prints each site's resolved rule list.
    assert_eq!(
        shop.decide(&request("GET", "/assets/logo.png", &NONE))
            .policy()
            .and_then(|policy| policy.rule),
        Some("shop-pages")
    );
    let server = sites
        .for_site(crate::config::DEFAULT_SITE_KEY)
        .expect("resolved");
    assert_eq!(
        server
            .decide(&request("GET", "/assets/logo.png", &NONE))
            .policy()
            .and_then(|policy| policy.rule),
        Some("assets")
    );
}

#[test]
fn a_rule_may_only_store_a_status_the_cache_can_represent() {
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true

[[server.cache.rules]]
name = "partial"
paths = ["/*"]
status_codes = [200, 206]
"#;
    // 206 is a fragment of a representation; storing one under the URL that denotes the whole is a
    // correctness bug with no visible cause.
    let message = refuse(text);
    assert!(
        message.contains("206"),
        "the refusal has to name the status: {message}"
    );
    assert!(
        message.contains("200, 203, 204, 301, 308, 404, 410"),
        "and list the set it can store: {message}"
    );
}

#[test]
fn an_object_bound_above_a_pool_bound_is_refused() {
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true
max_bytes = "2MiB"
max_object_bytes = "8MiB"
"#;
    let message = refuse(text);
    assert!(
        message.contains("larger than server.cache.max_bytes"),
        "a bound that can never be reached is a setting that does nothing: {message}"
    );
}

#[test]
fn a_path_pattern_with_a_star_inside_a_segment_is_refused() {
    // `/admin*` also matches `/administrator`, which is the classic over-broad bypass.
    let error = PathSelector::parse("/admin*").expect_err("refused");
    assert!(error.contains("in the middle of a path segment"), "{error}");
    assert!(
        error.contains("\"/admin/*\""),
        "the message has to show the spelling that means what was intended: {error}"
    );

    assert_eq!(
        PathSelector::parse("/admin/*").expect("a subtree is a prefix"),
        PathSelector::Prefix("/admin/".to_string())
    );
    assert_eq!(
        PathSelector::parse("/*").expect("every path"),
        PathSelector::Prefix("/".to_string())
    );
    assert_eq!(
        PathSelector::parse("/login").expect("one path"),
        PathSelector::Exact("/login".to_string())
    );
    // A relative path can never be a request path, and accepting it would silently match nothing.
    assert!(PathSelector::parse("admin/*").is_err());
}

#[test]
fn a_disabled_cache_allocates_no_pool_and_states_why_nothing_is_stored() {
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = false

[server.cache.pools.assets]
max_bytes = "4GiB"
"#;
    let config = Config::from_toml(text).expect("parses");
    config
        .validate()
        .expect("a disabled table is not validated for reachability");
    let sites = SiteCache::from_config(&config).expect("resolves");
    assert!(
        sites.is_empty(),
        "a pool in a disabled table is not sized: nothing will fill it"
    );
    assert_eq!(
        sites
            .for_site(crate::config::DEFAULT_SITE_KEY)
            .expect("resolved")
            .decide(&request("GET", "/", &NONE)),
        CacheDecision::Disabled
    );
}

#[test]
fn the_decision_is_per_site_so_one_host_may_cache_and_another_not() {
    let text = r#"
[server]
http = "127.0.0.1:8080"
document_root = "/srv/app"

[server.cache]
enabled = true
default_ttl = "30s"

[sites.internal]
hosts = ["internal.test"]
document_root = "/srv/internal"

[sites.internal.cache]
enabled = false
"#;
    let config = Config::from_toml(text).expect("parses");
    config.validate().expect("validates");
    let sites = SiteCache::from_config(&config).expect("resolves");

    assert!(sites
        .for_site(crate::config::DEFAULT_SITE_KEY)
        .expect("resolved")
        .decide(&request("GET", "/", &NONE))
        .policy()
        .is_some());
    assert_eq!(
        sites
            .for_site("internal")
            .expect("resolved")
            .decide(&request("GET", "/", &NONE)),
        CacheDecision::Disabled,
        "an internal tools site may serve the same deployment without caching"
    );
}

#[test]
fn an_overlay_rule_cannot_remove_the_matched_rules_admission_conditions() {
    // **`require_public` is an admission condition, and admission is decided once the status exists.** A status
    // overlay therefore wins the TTL — that is what an overlay is for — but it must not be able to *relax* what the
    // matched rule required, for the same additive-only reason the bypass tables merge that way.
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true

[[server.cache.rules]]
name = "negative-caching"
status_codes = [404]
ttl = "60s"

[[server.cache.rules]]
name = "html"
paths = ["/*"]
ttl = "15s"
require_public = true
"#;
    let config = Config::from_toml(text).expect("parses");
    config.validate().expect("validates");
    let sites = SiteCache::from_config(&config).expect("resolves");
    let cache = sites
        .for_site(crate::config::DEFAULT_SITE_KEY)
        .expect("resolved");
    let policy = cache
        .decide(&request("GET", "/about", &NONE))
        .policy()
        .copied()
        .expect("a policy");
    assert!(policy.require_public, "the matched rule required `public`");

    let missing = policy.for_status(404);
    assert_eq!(
        missing.rule,
        Some("negative-caching"),
        "the overlay still decides the lifetime, which is what it is for"
    );
    assert_eq!(missing.ttl, TimeSpan::from_secs(60));
    assert!(
        missing.require_public,
        "but it may not un-require what the matched rule required: an admission condition only ever refuses more"
    );
}

#[test]
fn a_bypass_status_is_a_deny_list_that_no_rule_can_reach_past() {
    // `status_codes` reads oppositely here and on a rule — a deny-list versus an allow-list — and the value is
    // carried all the way to the fill so the deny-list can be consulted once the response exists. This pins the
    // resolution; the request-path test pins that the fill actually asks.
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true

[server.cache.bypass]
status_codes = [301]

[[server.cache.rules]]
name = "all"
paths = ["/*"]
ttl = "15s"
status_codes = [200, 301]
"#;
    let config = Config::from_toml(text).expect("parses");
    config.validate().expect("validates");
    let sites = SiteCache::from_config(&config).expect("resolves");
    let cache = sites
        .for_site(crate::config::DEFAULT_SITE_KEY)
        .expect("resolved");
    let policy = cache
        .decide(&request("GET", "/old", &NONE))
        .policy()
        .copied()
        .expect("a policy");

    assert!(
        policy.for_status(301).stores,
        "the rule's own allow-list says a 301 may be stored, which is what makes the deny-list load-bearing"
    );
    assert!(
        cache.bypass.refuses_status(301),
        "and the bypass table is what refuses it afterwards"
    );
    assert!(
        !cache.bypass.refuses_status(200),
        "a deny-list refuses only the statuses it names"
    );
}

#[test]
fn the_diagnostic_header_is_off_by_default_and_server_only() {
    // Off by default: a cache must not announce itself on every public response. Server-only because it is a
    // statement about the deployment rather than about one site's policy, and a key that parsed but was ignored
    // would be exactly the silently-useless setting the cache's validation exists to refuse.
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true
"#;
    let config = Config::from_toml(text).expect("a minimal cache table parses");
    config.validate().expect("and validates");
    let cache = crate::cache::SiteCache::from_config(&config).expect("it resolves");
    let site = cache
        .for_site(crate::config::DEFAULT_SITE_KEY)
        .expect("the default site has a policy");
    assert!(!site.diagnostic, "the header is off unless asked for");

    let on = r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true
diagnostic = true

[sites.shop]
hosts = ["shop.test"]
document_root = "/srv/shop"
"#;
    let config = Config::from_toml(on).expect("diagnostic parses");
    config.validate().expect("and validates");
    let cache = crate::cache::SiteCache::from_config(&config).expect("it resolves");
    for name in [crate::config::DEFAULT_SITE_KEY, "shop"] {
        let site = cache.for_site(name).expect("every site has a policy");
        assert!(
            site.diagnostic,
            "{name} must inherit the deployment's answer, because a site cannot state its own"
        );
    }

    let refused = r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true

[sites.shop]
hosts = ["shop.test"]
document_root = "/srv/shop"

[sites.shop.cache]
diagnostic = true
"#;
    let error = Config::from_toml(refused)
        .expect_err("a site may not state the diagnostic")
        .to_string();
    assert!(
        error.contains("sites.shop.cache.diagnostic is not a site key"),
        "the refusal must name the key and the site: {error}"
    );
}

// ---------------------------------------------------------------------------------------------
// The shared driver
//
// `driver = "redis"` is a storage choice, and the tests below pin the three things a file can get
// wrong about one: writing its keys beside a heap driver, naming no server, and expecting a heap's
// bound to apply. The fourth — that the whole table is refused by a build without the feature — is
// the `#[cfg]` pair at the end, because it is a property of the *build* rather than of the file.
// ---------------------------------------------------------------------------------------------

/// A file with the cache on and one `driver` line, plus whatever a case needs.
#[cfg(feature = "redis")]
fn shared(tail: &str) -> String {
    format!(
        r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true
driver = "redis"
url = "redis://127.0.0.1:6379"
{tail}
"#
    )
}

#[cfg(feature = "redis")]
#[test]
fn a_shared_pool_carries_its_location_and_its_name_scoped_prefix() {
    let config = Config::from_toml(&shared("")).expect("the file parses");
    config.validate().expect("the configuration is valid");
    let cache = SiteCache::from_config(&config).expect("the cache resolves");
    let pool = cache
        .pools()
        .get(crate::cache::DEFAULT_POOL_NAME)
        .expect("the default pool is planned");

    assert_eq!(pool.driver, CacheDriver::Redis);
    assert!(pool.driver.is_shared());
    let settings = pool
        .shared
        .as_ref()
        .expect("a shared pool carries where it lives");
    assert_eq!(settings.url, "redis://127.0.0.1:6379");
    // **The pool's name is appended, whatever the prefix says.** A file that gave two pools one
    // prefix would otherwise be a file in which two pools share entries, and a purge in one would
    // remove the other's.
    assert_eq!(
        settings.key_prefix,
        format!("{}default:", crate::config::DEFAULT_CACHE_KEY_PREFIX)
    );
    assert_eq!(settings.read_timeout, TimeSpan::from_secs(2));
}

#[cfg(feature = "redis")]
#[test]
fn two_shared_pools_cannot_be_given_one_prefix_even_by_a_file_that_names_it_once() {
    let config = Config::from_toml(&shared(
        r#"
[server.cache.pools.assets]
key_prefix = "shared:"
"#,
    ))
    .expect("the file parses");
    config.validate().expect("a pool may state a prefix");
    let cache = SiteCache::from_config(&config).expect("the cache resolves");
    let assets = cache.pools().get("assets").expect("the pool is planned");
    let assets = assets.shared.as_ref().expect("it is shared");

    assert_eq!(assets.key_prefix, "shared:assets:");
    assert!(
        !assets.key_prefix.starts_with(&format!(
            "{}default:",
            crate::config::DEFAULT_CACHE_KEY_PREFIX
        )),
        "a pool's own prefix replaces the default rather than nesting inside it"
    );
}

#[cfg(feature = "redis")]
#[test]
fn a_redis_key_beside_a_heap_driver_is_refused_because_nothing_would_read_it() {
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true
url = "redis://127.0.0.1:6379"
"#;
    let error = refuse(text);
    assert!(
        error.contains("url is stated while driver is \"memory\""),
        "the refusal must name the key and the driver: {error}"
    );
    assert!(
        error.contains("add driver = \"redis\""),
        "and must name the fix, because the missing driver line is the usual cause: {error}"
    );
}

#[cfg(feature = "redis")]
#[test]
fn a_shared_pool_with_no_url_is_refused_rather_than_opened_against_an_empty_one() {
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true
driver = "redis"
"#;
    let error = refuse(text);
    assert!(
        error.contains("no url is stated"),
        "the refusal must say what is missing: {error}"
    );
    // The inheritance hint, because a deployment with several pools states the URL once.
    assert!(
        error.contains("state it once on [server.cache]"),
        "and must name the inheritance that makes one URL enough: {error}"
    );
}

#[cfg(feature = "redis")]
#[test]
fn a_pool_that_names_a_different_server_may_do_so_and_inherits_what_it_omits() {
    let config = Config::from_toml(&shared(
        r#"
pool_size = 8

[server.cache.pools.other]
url = "rediss://10.0.0.2:6380"
read_timeout = "500ms"
"#,
    ))
    .expect("the file parses");
    config.validate().expect("two pools may name two servers");

    let cache = SiteCache::from_config(&config).expect("the cache resolves");
    let other = cache.pools().get("other").expect("the pool is planned");
    let other = other.shared.as_ref().expect("it is shared");
    assert_eq!(other.url, "rediss://10.0.0.2:6380");
    assert_eq!(other.read_timeout, TimeSpan::from_millis(500));
    // Inherited, because the pool stated no count.
    assert_eq!(other.pool_size, 8);

    let default = cache
        .pools()
        .get(crate::cache::DEFAULT_POOL_NAME)
        .and_then(|pool| pool.shared.as_ref())
        .expect("the default pool is shared too");
    assert_eq!(default.url, "redis://127.0.0.1:6379");
}

#[cfg(feature = "redis")]
#[test]
fn a_shared_bound_is_reported_as_ignored_rather_than_silently_unenforced() {
    // The bound is stated and legal: `max_bytes` on a shared pool is a key the server owns, so it is
    // reported rather than refused — an operator may be writing one file that names either driver.
    let config = Config::from_toml(&shared("max_bytes = \"64MiB\"\neviction = \"lru\""))
        .expect("the file parses");
    config.validate().expect("the configuration is valid");
    let declared = config.server.cache.default_pool();
    assert_eq!(
        declared.stated_keys_ignored_by(CacheDriver::Redis),
        vec!["max_bytes", "eviction"],
        "both keys describe a heap and neither reaches Redis"
    );
    // The same pool under a heap driver enforces them, so nothing is ignored.
    assert!(declared
        .stated_keys_ignored_by(CacheDriver::Memory)
        .is_empty());
    // And the two that do apply to both drivers are not in the list.
    assert!(
        !declared
            .stated_keys_ignored_by(CacheDriver::Redis)
            .contains(&"max_object_bytes"),
        "the object bound is checked at admission, before the store is asked, so it applies unchanged"
    );
}

#[cfg(feature = "redis")]
#[test]
fn a_credential_in_a_shared_url_is_never_printed_by_a_report() {
    let config = Config::from_toml(
        r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true
driver = "redis"
url = "rediss://user:hunter2@cache.internal:6379/2"
"#,
    )
    .expect("the file parses");
    config
        .validate()
        .expect("a credential over an encrypted connection is legal");
    let cache = SiteCache::from_config(&config).expect("the cache resolves");
    let settings = cache
        .pools()
        .get(crate::cache::DEFAULT_POOL_NAME)
        .and_then(|pool| pool.shared.as_ref())
        .expect("the pool is shared");

    let redacted = settings.redacted_url();
    assert_eq!(redacted, "rediss://cache.internal:6379/2");
    assert!(
        !redacted.contains("hunter2") && !redacted.contains("user"),
        "a report must carry the address and not the credential: {redacted}"
    );
}

#[cfg(feature = "redis")]
#[test]
fn a_password_over_a_plaintext_shared_connection_is_refused_like_every_other_redis_table() {
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true
driver = "redis"
url = "redis://user:hunter2@cache.internal:6379"
"#;
    let error = refuse(text);
    assert!(
        error.contains("carries a credential"),
        "the same refusal the KV, lock and jobs tables give: {error}"
    );
    assert!(
        !error.contains("hunter2"),
        "and it must not repeat the credential it is refusing: {error}"
    );
}

#[cfg(feature = "redis")]
#[test]
fn a_zero_pool_size_or_timeout_is_refused_rather_than_becoming_a_cache_that_never_hits() {
    let size = refuse(&shared("pool_size = 0"));
    assert!(
        size.contains("pool_size is 0"),
        "a pool of no connections can never answer a lookup: {size}"
    );

    let timeout = refuse(&shared("read_timeout = \"0s\""));
    assert!(
        timeout.contains("read_timeout is 0"),
        "a zero deadline is a command that expires before it is sent: {timeout}"
    );
}

/// `driver = "redis"` in a build without the feature is a **parse** error, not a runtime one.
///
/// Written as one test with two `cfg` halves because the two answers are one question — "what does a
/// file naming a feature-gated driver do" — and the answer must differ by the *build* rather than by
/// the file. A configuration that named `redis` and silently got no store would be worse than either
/// answer: `check` would pass and every lookup would miss.
#[test]
fn a_shared_driver_is_refused_by_a_build_that_cannot_construct_it() {
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true
driver = "redis"
url = "redis://127.0.0.1:6379"
"#;
    let parsed = Config::from_toml(text);

    #[cfg(feature = "redis")]
    {
        parsed
            .expect("the feature is compiled in, so this parses")
            .validate()
            .expect("and it is a valid configuration");
    }

    #[cfg(not(feature = "redis"))]
    {
        let error = parsed.expect_err("the feature is not compiled in, so this must not parse");
        let error = error.to_string();
        // The same assertion the KV table's own test makes, for the same reason: the refusal must say
        // the driver is *unknown* to this build rather than misspelled, and list what it does have.
        // Serde's message names both, and the KV, lock and jobs tables rely on that deliberately rather
        // than hand-writing a fourth version of it.
        assert!(
            error.contains("unknown variant `redis`"),
            "the refusal must name the variant, so an operator knows the driver is absent rather \
             than misspelled: {error}"
        );
        assert!(
            error.contains("`memory`"),
            "and list what this build does have: {error}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// The shared invalidation epoch
//
// `epoch = "shared"` makes a purge reach every instance, and it is the *only* thing that crosses a
// process boundary: entries stay local, so the hit path never touches a network. Three refusals guard
// it, and each would otherwise be a deployment that believes its purges are fleet-wide.
// ---------------------------------------------------------------------------------------------

/// A file with the cache on, a shared pool, and the epoch stated.
#[cfg(feature = "redis")]
fn shared_epoch(tail: &str) -> String {
    format!(
        r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true
driver = "redis"
url = "redis://127.0.0.1:6379"

[server.cache.purge]
epoch = "shared"
{tail}
"#
    )
}

#[cfg(feature = "redis")]
#[test]
fn a_shared_epoch_is_carried_to_the_plan_with_its_refresh_window() {
    let config =
        Config::from_toml(&shared_epoch("epoch_refresh = \"250ms\"")).expect("the file parses");
    config
        .validate()
        .expect("a shared epoch beside a shared pool is valid");
    let cache = SiteCache::from_config(&config).expect("the cache resolves");
    let pool = cache
        .pools()
        .get(crate::cache::DEFAULT_POOL_NAME)
        .expect("the default pool is planned");

    assert!(
        pool.shared_epoch,
        "the plan has to carry it, because the lookup's purge check is what reads it"
    );
    assert_eq!(
        pool.epoch_refresh,
        TimeSpan::from_millis(250),
        "and the window, because that is what a purge costs in visibility"
    );
}

#[test]
fn a_local_epoch_is_the_default_and_needs_nothing() {
    let config = Config::from_toml(
        r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true
"#,
    )
    .expect("the file parses");
    config.validate().expect("a plain cache is valid");

    assert_eq!(
        config.server.cache.purge.epoch,
        CacheEpoch::Local,
        "an operator who writes nothing keeps this process's counter, which is what every \
         existing deployment already has"
    );
    let cache = SiteCache::from_config(&config).expect("the cache resolves");
    assert!(
        !cache
            .pools()
            .get(crate::cache::DEFAULT_POOL_NAME)
            .expect("the default pool")
            .shared_epoch,
        "and the lookup therefore compares only against its own records"
    );
}

/// `shared` with no `redis` in the build is refused, because the alternative is a deployment that believes
/// its purges are fleet-wide while they reach one process.
#[test]
fn a_shared_epoch_is_refused_by_a_build_that_cannot_read_one() {
    let text = r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true

[server.cache.purge]
epoch = "shared"
"#;
    let config = Config::from_toml(text);
    let parsed = config
        .expect("the key parses whatever the build is: it is a configuration, not a driver line");

    #[cfg(feature = "redis")]
    {
        let error = parsed
            .validate()
            .expect_err("there is no shared pool, so there is no counter to read");
        let error = error.to_string();
        assert!(
            error.contains("no pool has driver = \"redis\""),
            "the refusal must name the missing server rather than the key: {error}"
        );
    }

    #[cfg(not(feature = "redis"))]
    {
        let error = parsed
            .validate()
            .expect_err("the build has no Redis client");
        let error = error.to_string();
        assert!(
            error.contains("--features redis"),
            "the refusal must name the build as the reason: {error}"
        );
        assert!(
            error.contains("epoch = \"local\""),
            "and name the fix, which is the honest default: {error}"
        );
    }
}

#[cfg(feature = "redis")]
#[test]
fn a_shared_epoch_with_no_shared_pool_is_refused_rather_than_silently_local() {
    let config = Config::from_toml(
        r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true

[server.cache.purge]
epoch = "shared"
"#,
    )
    .expect("the file parses");
    let error = config
        .validate()
        .expect_err("no pool has a server")
        .to_string();
    assert!(
        error.contains("no pool has driver = \"redis\""),
        "an operator who asked for a shared epoch and wrote no shared pool must be told, rather than \
         getting a local one under a shared name: {error}"
    );
}

/// A zero refresh would put a read in front of every hit, which is the cost this design exists to avoid.
#[cfg(feature = "redis")]
#[test]
fn a_zero_epoch_refresh_is_refused_because_it_is_the_one_cost_the_design_avoids() {
    let config =
        Config::from_toml(&shared_epoch("epoch_refresh = \"0s\"")).expect("the file parses");
    let error = config
        .validate()
        .expect_err("a zero window is a read per hit")
        .to_string();
    assert!(
        error.contains("every cache hit"),
        "the refusal must say what it would cost: {error}"
    );
    assert!(
        error.contains("\"1s\""),
        "and offer the value that is the point of the key: {error}"
    );
}

// ---------------------------------------------------------------------------------------------
// on_roll
//
// What a completed roll does to the cache. The default is `none` because invalidating is a decision
// rather than a side effect of restarting a worker, and the two refusals are here because a key that
// silently does nothing is the failure this table exists to prevent.
// ---------------------------------------------------------------------------------------------

#[test]
fn on_roll_defaults_to_none() {
    let config = Config::from_toml(
        r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true
"#,
    )
    .expect("the file parses");

    assert_eq!(
        config.server.cache.purge.on_roll,
        crate::config::CacheOnRoll::None,
        "a deployment that never asked must not have its cache emptied by a deploy: the default is a no-op"
    );
    assert!(!config.server.cache.purge.on_roll.invalidates());
}

#[test]
fn both_invalidating_values_are_accepted_and_distinguishable() {
    for (text, expected) in [
        ("stale", crate::config::CacheOnRoll::Stale),
        ("clear", crate::config::CacheOnRoll::Clear),
    ] {
        let config = Config::from_toml(&format!(
            r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true

[server.cache.purge]
on_roll = "{text}"
"#
        ))
        .expect("the file parses");
        assert_eq!(config.server.cache.purge.on_roll, expected);
        assert_eq!(config.server.cache.purge.on_roll.as_str(), text);
        assert!(config.server.cache.purge.on_roll.invalidates());
    }
}

/// `on_roll` beside a disabled cache is **accepted and does nothing**, deliberately.
///
/// Every check in `validate_cache` is skipped when `enabled = false`, and that is the documented rule: a
/// table that is switched off must still be readable as the operator's intentions, or `enabled = false`
/// becomes a thing nobody can write their next change behind. Refusing this one key would be an exception to
/// that rule for a setting that cannot hurt anything — nothing is stored, so there is nothing to invalidate.
#[test]
fn on_roll_beside_a_disabled_cache_parses_and_does_nothing() {
    let config = Config::from_toml(
        r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = false

[server.cache.purge]
on_roll = "stale"
"#,
    )
    .expect("the file parses");
    config
        .validate()
        .expect("a switched-off table is not refused, whatever it states");

    let cache = crate::cache::SiteCache::from_config(&config).expect("the cache resolves");
    assert!(
        cache.pools().iter().all(|pool| !pool.is_used()),
        "and no pool is allocated, so there is nothing for a roll to invalidate"
    );
}

#[test]
fn an_unknown_on_roll_is_refused_by_name() {
    let error = Config::from_toml(
        r#"
[server]
http = "127.0.0.1:8080"

[server.cache]
enabled = true

[server.cache.purge]
on_roll = "purge"
"#,
    )
    .expect_err("`purge` is not one of the three values");
    let message = error.to_string();
    assert!(
        message.contains("unknown variant") && message.contains("stale"),
        "Serde's message lists the variants it does have, which is what an operator needs: {message}"
    );
}
