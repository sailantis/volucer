//! `volucer check`: validate configuration and report what it resolves to.
//
//! Every line this prints answers a question the file cannot — what a listener actually
//! binds, which backend a site reaches, what an inherited setting resolved to — so the
//! output is the resolved configuration rather than a restatement of the TOML.

use crate::runtime::sampler_of;

use crate::resolution::{
    absolute_document_root, certificate_lifetime, print_hsts, resolve_document_root,
    resolve_error_pages, resolve_sendfile, resolve_tls_path, resolved_server_tls,
    resolved_site_tls, server_tls_is_generated, status_ranges,
};
use crate::*;

/// `check` validates configuration and reports the PHP binaries found here.
pub(crate) fn check(
    source: &Source,
    document_root_flag: Option<&Path>,
    front_controller_flag: Option<&str>,
    extra_php_dirs: &[PathBuf],
) -> Result<(), ServerError> {
    let (config, files) = source.load_with_files()?;

    // The same resolution `serve` performs, so this reports the deployment that
    // would actually start rather than the one written in the file.
    let document_root = absolute_document_root(&resolve_document_root(document_root_flag, &config));
    let front_controller = config
        .server
        .resolve_front_controller(front_controller_flag);
    // Where relative paths resolve: the file's directory, or the working directory for a fileless
    // deployment. Taken once, from the same helper `serve` uses, so the two cannot disagree about
    // which certificate `check` inspected.
    let config_dir = source.dir();

    // The *source* rather than a path, because a deployment with no file has no path to print —
    // and "which of these two is my server running" is the first question a `check` report has to
    // answer when the same binary can be started either way.
    println!("configuration: {}", source.describe());
    // Only when there is more than one file. A single-file deployment's report is unchanged — and
    // the list is exactly what an operator needs when an edit to the file they opened keeps being
    // overridden: the files after the first are the ones read *before* it.
    if files.len() > 1 {
        println!("  files (in merge order; later wins):");
        for (position, file) in files.iter().enumerate() {
            if position == files.len() - 1 {
                println!("    {} (this file)", file.display());
            } else {
                println!("    {}", file.display());
            }
        }
    }
    println!("  listeners:");
    match &config.server.http {
        Some(http) => println!("    http:    {http}"),
        None => println!("    http:    (disabled)"),
    }
    match &config.server.https {
        Some(https) => println!("    https:   {https}"),
        None => println!("    https:   (disabled)"),
    }
    match &config.server.fastcgi {
        Some(fcgi) => println!("    fastcgi: {fcgi}"),
        None => println!("    fastcgi: (disabled)"),
    }
    // Printed beside the listeners because it is a property of them rather than of a backend, and
    // because the value an operator most needs to see is the one they did *not* write: a deployment
    // with no key has a 32 MiB limit that appears nowhere in its file.
    println!(
        "    max body: {} ({} MiB; bounds both front-ends, not an upstream)",
        config.server.max_body_bytes(),
        config.server.max_body_bytes() / (1024 * 1024)
    );
    // Printed for the same reason the body limit is: a value with no key in the file should still
    // be visible to an operator, and this one is a *contract with the supervisor* rather than with
    // a client — a budget longer than `TimeoutStopSec` is a stop that will not finish.
    println!(
        "    shutdown: {} ms drain budget (0 = do not wait; must be under the supervisor's kill timeout)",
        config.server.shutdown_timeout().as_millis()
    );
    // **Printed for the same two reasons, and it is the one number that decides whether a 1 GB
    // download is possible at all.** A deployment with no key has a 1 MiB threshold that appears
    // nowhere in its file, and an operator reading it can tell instantly whether their export will
    // be buffered.
    match config.server.stream_threshold_bytes() {
        0 => println!(
            "    stream above:     never (every CGI answer is buffered; an origin's unmeasured \
             answer still streams, because it has no length to stop at)"
        ),
        threshold => println!(
            "    stream above:     {threshold} bytes ({} KiB; larger CGI responses are relayed \
             uncompressed, with no Content-Length; a larger measured origin answer is passed \
             through as it arrives)",
            threshold / 1024
        ),
    }
    // Compression, printed with the two *conditional* facts beside it rather than as one line.
    // "enabled" alone is not enough to know what it covers now: an origin's answer is only
    // compressible when the origin measured it, so a deployment that turns this on for a Next
    // application and sees nothing change has two keys to look at instead of one.
    {
        let compression = config.server.compression();
        if compression.enabled {
            let settings = volucer_http::compress::Settings::from(&compression);
            let encodings: Vec<&str> = settings
                .encodings
                .iter()
                .flatten()
                .map(|encoding| encoding.as_str())
                .collect();
            println!(
                "    compression:      {}, level {}, min {} (covers a CGI answer and a measured origin answer{})",
                if encodings.is_empty() {
                    "enabled but offers nothing".to_string()
                } else {
                    encodings.join(", ")
                },
                settings.level,
                settings.min_length,
                if config.server.stream_threshold_bytes() == 0 {
                    " of any size"
                } else {
                    " under the threshold"
                }
            );
        } else {
            println!("    compression:      off");
        }
    }
    // And the connection ceiling, for the same reason: it used to exist only as a flag, so a
    // deployment driven by a file could not see that the value was 512 rather than its own.
    println!(
        "    max connections:  {}{}",
        config.server.max_connections(),
        if config.server.max_connections() == 0 {
            " (no ceiling)"
        } else {
            ""
        }
    );
    println!(
        "    max per ip:       {}{}",
        config.server.max_connections_per_ip(),
        if config.server.max_connections_per_ip() == 0 {
            " (no per-IP ceiling)"
        } else {
            ""
        }
    );
    // The client-facing timeouts, printed with their defaults resolved for the same reason the
    // body limit is: a deployment that wrote none of them still has values that decide when a
    // stalled client is disconnected.
    println!(
        "    client timeouts:  header read {} ms, body gap {} ms, send {} ms, HTTP/2 keepalive {} ms / {} ms timeout (interval \"0s\" disables pings)",
        config.server.header_read_timeout().as_millis(),
        config.server.body_read_timeout().as_millis(),
        config.server.send_timeout().as_millis(),
        config.server.http2_keepalive_interval().as_millis(),
        config.server.http2_keepalive_timeout().as_millis(),
    );
    match config.server.proxy_protocol {
        true => {
            println!(
                "    proxy protocol:   on (a PROXY v1/v2 header is required on every TCP http/https connection)"
            );
            if config.server.proxy.is_none() {
                println!(
                    "      warning: [server.proxy] is not configured, so the proxy's forwarded \
                     headers will not be read (REMOTE_ADDR is the PROXY source)"
                );
            }
        }
        false => println!("    proxy protocol:   off"),
    }
    println!(
        "    http threads:     {}",
        match config.server.threads() {
            Some(threads) => threads.to_string(),
            // The default is resolved here the same way `serve` resolves it, so the report says
            // what will run rather than leaving the operator to apply the rule themselves.
            // `TOKIO_WORKER_THREADS` is named when it is what is in force, because tokio reads the
            // variable directly and its value is not this function's to parse.
            None => match std::env::var_os("TOKIO_WORKER_THREADS") {
                Some(value) => format!(
                    "TOKIO_WORKER_THREADS={} (environment; no [server] threads)",
                    value.to_string_lossy()
                ),
                None => format!(
                    "{} (default: half of {} available cores)",
                    config.server.threads_for().unwrap_or(1),
                    std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
                ),
            },
        }
    );

    // The rate limit, or the absence of one stated out loud. The *absence* is what this prints in
    // the off case rather than printing nothing, because "no limit" and "a limit I configured
    // wrongly" look identical from a deployment's behaviour and only one of them is intended.
    match config.server.rate_limit.as_ref() {
        Some(limit) => {
            let limiter = config
                .server
                .rate_limiter()
                .map_err(volucer_core::Error::Config)?
                .expect("a stated table builds a policy");
            println!("    rate limit:");
            println!(
                "      key:      {}",
                match limiter.key() {
                    volucer_core::KeyMode::Ip => {
                        "ip (the address [server.proxy] resolves)".to_string()
                    }
                    volucer_core::KeyMode::Global =>
                        "global (one bucket for the process)".to_string(),
                    volucer_core::KeyMode::Header => format!(
                        "header {:?} -- not an authenticated identity; a client chooses it",
                        limiter.header().unwrap_or_default()
                    ),
                }
            );
            println!(
                "      rate:     {:.4} request(s)/second ({} per {} ms), burst {}",
                limiter.per_second(),
                limit.rate,
                limit.interval,
                limiter.burst()
            );
            println!(
                "      entries:  {} (a full table of depleted buckets refuses new callers with a \
                 429)",
                limiter.max_entries()
            );
        }
        None => println!("    rate limit: none (server.rate_limit is unset; nothing is throttled)"),
    }

    // The two header-policy answers, printed together because they are read together: one decides
    // whether a client's own address header survives, the other names headers no client may set.
    // A deployment that changes neither sees no line at all, which is what "nothing changed for
    // me" should look like.
    if let Some(proxy) = &config.server.proxy {
        if !proxy.trusted_subnets.is_empty() || proxy.forwarded_for != Default::default() {
            println!("    proxy headers:");
            println!("      forwarded_for:   {}", proxy.forwarded_for.describe());
            println!(
                "      trusted_headers: {}",
                if proxy.trusted_headers.is_empty() {
                    "the defaults (Forwarded, then the X-Forwarded-For family)".to_string()
                } else {
                    proxy.trusted_headers.join(", ")
                }
            );
        }
    }
    let mut any_stripped = false;
    for (name, backend) in &config.backends {
        let headers = config.server.stripped_headers(backend);
        if headers.is_empty() {
            continue;
        }
        if !any_stripped {
            println!("    stripped headers:");
            any_stripped = true;
        }
        println!("      {name}: {}", headers.join(", "));
    }

    // The per-site and per-route limits, which are **additive** to the one above rather than a
    // replacement for it. Printed only when one exists, because the ordinary deployment has none and
    // a line restating "no site states a limit" on every check is noise.
    //
    // Printed as resolved policies rather than as their tables, for the reason the process limit is:
    // what matters is the rate a request will actually face, and a table's `burst` default is not
    // visible in the file.
    let limits = volucer_core::RouteLimits::from_sites(&volucer_core::Sites::from_config_with(
        &config,
        &document_root,
        front_controller_flag,
    ))
    .map_err(volucer_core::Error::Config)?;
    if !limits.is_empty() {
        println!(
            "    route and site limits: {} (each is additive to the one above; a route's own \
             limit replaces its site's for the requests it selects)",
            limits.len()
        );
        for described in limits.describe() {
            println!("      {described}");
        }
    }

    // The access list. Printed in the off case as well, for the same reason the rate limit is: "no
    // list" and "a list I wrote wrongly" look identical from a client's behaviour, and only one of
    // them is intended.
    match config.server.access.as_ref() {
        Some(access) => {
            let policy = config
                .server
                .access_policy()
                .map_err(volucer_core::Error::Config)?
                .expect("a stated table builds a policy");
            println!("    access list:");
            println!(
                "      default:  {} (an address no rule matched)",
                policy.default_action()
            );
            if policy.is_empty() {
                println!("      rules:    none -- the default decides every request");
            } else {
                println!("      rules:    first match decides, top to bottom");
                for (index, rule) in policy.rules().iter().enumerate() {
                    println!(
                        "        {:>2}. {}  {}",
                        index + 1,
                        rule.action(),
                        rule.spec()
                    );
                }
            }
            if !access.rules.is_empty() && config.server.proxy.is_none() {
                // The pair that has to be read together: the list is applied to the address
                // `[server.proxy]` resolves, so with no proxy table it sees the socket peer. Behind
                // nginx that is nginx, and every client shares its verdict.
                println!(
                    "      note:     no [server.proxy] table, so this list sees the socket peer -- \
                     behind a reverse proxy that is the proxy, and every client gets its verdict"
                );
            }
        }
        None => {
            println!("    access list: none (server.access is unset; every address is admitted)")
        }
    }

    // The sendfile allow-list. Printed in the off case too, because "a backend cannot send a file"
    // and "a root I wrote wrongly" both look like a 403 from the application's side.
    match config.server.sendfile.as_ref() {
        Some(_) => match resolve_sendfile(&config, &config_dir) {
            Ok(Some(policy)) => {
                println!("    sendfile:");
                println!(
                    "      roots:    {} (a backend may serve a file from inside one of these)",
                    policy.roots().len()
                );
                for root in policy.roots() {
                    println!("        {}", root.display());
                }
                println!(
                    "      note:     server.document_root is NOT a root -- an application's own \
                     sources are not publishable by naming them"
                );
            }
            Ok(None) => println!("    sendfile: none"),
            // Refused at startup rather than reported, so this is a `check` that is about to fail;
            // printed first because the reason is the useful part.
            Err(reason) => println!("    sendfile: {reason}"),
        },
        None => println!(
            "    sendfile: none (server.sendfile is unset; X-Sendfile is refused rather than \
             honoured)"
        ),
    }

    // TLS, and which paths were actually resolved. The resolution is printed rather than
    // assumed because a certificate path is the one setting whose *file* the reader cannot
    // see from the config: `certs/a.crt` is relative to this file, not to wherever the
    // process started.
    //
    // A pair left out prints `(generated)` rather than nothing: it is a configuration an operator
    // chose, and the difference between "I forgot the certificate" and "it will be generated until
    // ACME issues" is the difference between a bug report and the intended behaviour.
    let generated_tls = server_tls_is_generated(&config);
    match (resolved_server_tls(&config, &config_dir), generated_tls) {
        (Some(server_tls), _) => {
            let tls = config
                .server
                .tls
                .as_ref()
                .expect("resolved implies present");
            println!("  tls:");
            println!("    certificate:      {}", server_tls.certificate.display());
            println!("    key:              {}", server_tls.key.display());
            println!(
                "    min version:      {}",
                match tls.min_version {
                    MinTlsVersion::V1_2 => "1.2",
                    MinTlsVersion::V1_3 => "1.3",
                }
            );
            println!("    alpn:             {}", tls.alpn.join(", "));
            print_client_cert_tls(tls, &config_dir);
            if tls.plain {
                println!(
                    "    plain:            true (cleartext and TLS share the http port — \
                     accept it knowingly)"
                );
            } else {
                println!("    plain:            false");
            }
            if config.server.redirect_to_https {
                println!("    redirect_to_https: true");
            }
        }
        (None, true) => {
            let tls = config
                .server
                .tls
                .as_ref()
                .expect("generated implies present");
            println!("  tls:");
            println!(
                "    certificate:      (generated in memory: no pair is named, so a self-signed \
                 placeholder is made for the names this deployment answers to and replaced when \
                 ACME issues)"
            );
            println!(
                "    min version:      {}",
                match tls.min_version {
                    MinTlsVersion::V1_2 => "1.2",
                    MinTlsVersion::V1_3 => "1.3",
                }
            );
            println!("    alpn:             {}", tls.alpn.join(", "));
            print_client_cert_tls(tls, &config_dir);
            if config.server.redirect_to_https {
                println!("    redirect_to_https: true");
            }
        }
        (None, false) => println!("  tls:              (disabled)"),
    }
    // HTTP/3, printed beside the TLS block because it is the same certificate answering a different
    // protocol — and its `alpn:` line names `h3` explicitly rather than leaving it implied. Without
    // that, "negotiated over TCP" and "served over UDP" are the same line and a reader cannot tell
    // which of the two a deployment actually does.
    match &config.server.http3 {
        Some(http3) => {
            println!("  http3:");
            println!("    listen:           {} (udp)", http3.listen);
            println!("    alpn:             h3 (fixed by the protocol; not [server.tls].alpn)");
            println!("    max connections:  {}", http3.max_connections);
            println!("    idle timeout:     {} ms", http3.idle_timeout);
            println!(
                "    max field section: {} bytes{}",
                http3.max_field_section_size,
                if http3.max_field_section_size
                    == volucer_core::config::DEFAULT_HTTP3_MAX_FIELD_SECTION_SIZE
                {
                    " (default)"
                } else {
                    " (configured)"
                }
            );
            println!(
                "    alt-svc:          h3=\":<bound port>\"; ma={} (sent over TLS only)",
                http3.alt_svc_max_age.as_secs()
            );
        }
        None => println!("  http3:            (disabled)"),
    }
    // A site's certificate is printed only when the site states one, for the same reason the
    // site table prints only stated keys: listing the inherited value per site would read as
    // though every site had been configured with it.
    for (name, site_tls) in resolved_site_tls(&config, &config_dir) {
        println!("    site {name}:        {}", site_tls.certificate.display());
    }

    // ACME, when configured. Printed even when the cache is empty, because that is a state an
    // operator has to be able to tell apart from a deployment whose issuance is working: silence
    // is the failure mode here, so what `check` can say is which authority, which names, and
    // whether a certificate for them is already cached.
    match &config.server.acme {
        Some(acme) => {
            println!("  acme:");
            println!("    enabled:          {}", acme.enabled);
            if !acme.enabled {
                println!(
                    "      DISABLED:       settings only; nothing is ordered. Every site that \
                     inherits them still issues."
                );
            }
            print_acme_authority(&acme.resolved_authority());
            println!("    challenge:        {}", acme.challenge.as_str());
            print_acme_challenge(
                acme.challenge,
                acme.dns_hook.as_ref(),
                false,
                acme.eab.as_ref(),
                false,
                &config_dir,
            );
            match (acme.domains.is_empty(), acme.enabled) {
                // The empty list is legal only here, so it is explained rather than printed as a
                // blank — an operator who turned the table off and one who forgot `domains` would
                // otherwise see the same output for opposite situations.
                (true, false) => {
                    println!("    domains:          (none: a disabled table issues for nothing)")
                }
                (true, true) => println!("    domains:          (none)"),
                (false, _) => println!("    domains:          {}", acme.domains.join(", ")),
            }
            match acme.contact.is_empty() {
                true => println!(
                    "    contact:          (none: the CA has no way to warn you that renewals are \
                     failing)"
                ),
                false => println!("    contact:          {}", acme.contact.join(", ")),
            }
            let cache = resolve_tls_path(&acme.cache, &config_dir);
            println!("    cache:            {}", cache.display());
            // The cached certificate is *hashed* by the crate, so the file name is not derivable
            // here — what can be said is whether the directory has anything in it, which is the
            // question an operator actually has: has this deployment ever issued?
            let cached = has_cached_certificate(&cache);
            println!(
                "      issued before:  {}",
                match cached {
                    true => "yes (a cached certificate exists, so a restart will not re-issue)",
                    false => "no (the first start will place an order)",
                }
            );

            // The days left on each certificate this deployment serves. Reported whenever ACME is
            // configured, because the *question* — is anything about to expire — is the same
            // whether or not issuance is working, and expiry is this feature's only symptom.
            if let Some(server_tls) = resolved_server_tls(&config, &config_dir) {
                if let Some(lifetime) = certificate_lifetime(&server_tls.certificate) {
                    println!("      {}", lifetime.report("serving certificate"));
                }
            }
            for (name, site_tls) in resolved_site_tls(&config, &config_dir) {
                if let Some(lifetime) = certificate_lifetime(&site_tls.certificate) {
                    println!(
                        "      {}",
                        lifetime.report(&format!("site {name} certificate"))
                    );
                }
            }
        }
        None => println!("  acme:             (disabled)"),
    }

    // Each site's own table, reported with everything it *inherits* made explicit. A site that omits
    // `authority`, `contact` or `cache` gets the deployment's, and printing only what the file says
    // would leave the reader unable to tell "inherited staging" from "defaulted staging" — the same
    // reason the site table prints only keys a site states, one layer down.
    for (name, site) in &config.sites {
        let Some(site_acme) = &site.acme else {
            continue;
        };
        let challenge = site_acme.resolved_challenge(&config.server.acme);
        let (names, dropped) = site_acme.resolve_domains(&site.hosts, challenge);
        let authority = site_acme.resolved_authority(&config.server.acme);
        let resolved_hook = site_acme.resolved_dns_hook(&config.server.acme);
        let resolved_eab = site_acme.resolved_eab(&config.server.acme);
        println!("  acme ({name}):");
        println!("    enabled:          {}", site_acme.issues());
        if !site_acme.issues() {
            println!(
                "      DISABLED:       this site orders nothing and is served by the \
                 deployment's certificate"
            );
        }
        print_acme_authority(&authority);
        println!("    challenge:        {}", challenge.as_str());
        print_acme_challenge(
            challenge,
            resolved_hook,
            site_acme.dns_hook.is_none() && resolved_hook.is_some(),
            resolved_eab,
            site_acme.eab.is_none() && resolved_eab.is_some(),
            &config_dir,
        );
        println!(
            "    domains:          {}{}",
            names.join(", "),
            match site_acme.domains.is_empty() {
                true => " (derived from this site's hosts)",
                false => "",
            }
        );
        if site_acme.domains.is_empty() && !dropped.is_empty() {
            println!(
                "      wildcards left out: {} — {}, so this site answers to {} that the \
                 certificate will not cover",
                dropped.join(", "),
                match challenge {
                    volucer_core::config::AcmeChallenge::Dns01 =>
                        "only a bare `*.` wildcard can be issued with dns-01",
                    volucer_core::config::AcmeChallenge::TlsAlpn01 =>
                        "a wildcard needs challenge = \"dns-01\" and a dns_hook",
                },
                match dropped.len() {
                    1 => "a name",
                    _ => "names",
                }
            );
        }
        let contact = site_acme.resolved_contact(&config.server.acme);
        match contact.is_empty() {
            true => println!(
                "    contact:          (none: the CA has no way to warn you that renewals are failing)"
            ),
            false => println!("    contact:          {}", contact.join(", ")),
        }
        let cache = resolve_tls_path(&site_acme.resolved_cache(&config.server.acme), &config_dir);
        println!("    cache:            {}", cache.display());
        if site_acme.issues() {
            println!(
                "      issued before:  {}",
                match has_cached_certificate(&cache) {
                    true => "yes (a cached certificate exists, so a restart will not re-issue)",
                    false => "no (the first start will place an order)",
                }
            );
        }
    }

    println!("  document root: {}", document_root.display());
    println!(
        "    exists:           {}",
        match (document_root.exists(), document_root.is_dir()) {
            (false, _) => "no",
            (true, true) => "yes",
            (true, false) => "no (it is a file, not a directory)",
        }
    );
    match &front_controller {
        Some(front) => {
            println!("    front controller: {front}");
            let script = document_root.join(front);
            println!(
                "      present:        {}",
                if script.is_file() { "yes" } else { "NO" }
            );
        }
        None => println!("    front controller: (none: only real .php files)"),
    }
    // Printed only when it was configured, and as the normalised list: an operator who wrote
    // `".py"` should see that the server compares `py`, and one who wrote nothing should not have
    // to read a line describing the default. The list decides three things at once — routing, the
    // static layer's source guard, and `skip_stat` — so it is worth being able to see.
    let server_extensions = config.server.script_extensions();
    if !server_extensions.is_default() {
        println!(
            "    script extensions: {}",
            server_extensions.as_slice().join(", ")
        );
    }

    println!("  backends:");
    if config.backends.is_empty() {
        println!("    (none)");
    }
    // Printed because an inferred default is otherwise invisible: the file has no
    // `default_backend`, `check` exits zero, and the only way to know which backend answers an
    // unrouted request would be to read this program's source. Spelled out only when it *was*
    // inferred, so a file that states one reads exactly as it did before.
    if let Some(inferred) = config.inferred_default_backend() {
        println!(
            "    default_backend: {inferred} (inferred — it is the only backend; write \
             `default_backend = \"{inferred}\"` to state it, which several backends require)"
        );
    }
    for (name, backend) in &config.backends {
        let default = if config.implied_backend(config.server.default_backend.as_deref())
            == Some(name.as_str())
        {
            " (default)"
        } else {
            ""
        };
        println!("    {name}: {}{default}", backend.kind().replace('_', "-"));
        println!(
            "      per-request reset: {}",
            backend.request_scope().describe()
        );
        // What this backend's application may call, spelled as the file spells it. Printed for every
        // kind rather than only for those that reach `[rpc]`, because a `worker`'s grants are the
        // same list and were previously invisible in `check`: the one question a `services` key
        // raises — "did my narrow grant reach the method I meant" — could only be answered by
        // reading the source.
        let services = services_of(backend);
        if services.is_empty() {
            println!("      services:          none (this backend may call nothing)");
        } else {
            println!("      services:          {}", services.join(", "));
            // The expansions, so a narrow grant can be compared with what the application will
            // actually be able to do. A namespace-wide name covers a set, and the set is the thing
            // an operator is deciding about when they write one.
            let expanded = expand_services(services);
            if expanded != *services {
                println!("      expands to:        {}", expanded.join(", "));
            }
        }
        // Printed for an upstream, and **only when it was set**, because it changes what the origin
        // is told the request is for on an HTTP/2 hop and nothing else in this report would reveal
        // it. An operator who set it wants to see that it reached the client; one who did not should
        // not have to read a line restating the default.
        if let volucer_core::config::BackendConfig::Upstream(upstream) = backend {
            if upstream.preserve_host {
                println!(
                    "      preserve host:     yes (:authority carries the client's name on an \
                     HTTP/2 hop; `Host` already does on HTTP/1.1)"
                );
            }
            // The one hop fact that decides whether a proxied WebSocket can exist at all, printed
            // only when it was turned off: `true` is the default and saying nothing about it is the
            // ordinary report. An operator who set `http2 = false` is looking for this line — it is
            // the answer to "did my key reach the handshake".
            if upstream.tls.as_ref().is_some_and(|tls| !tls.http2()) {
                println!(
                    "      http/2:            no (ALPN offers `http/1.1` alone, and every \
                     ordinary request to this origin is HTTP/1.1 too)"
                );
            }
            // The certificate this hop presents, only when one is named: an https origin that
            // requires mutual TLS refuses every connection without it, and the path as written is
            // the one the client opens.
            if let Some(certificate) = upstream
                .tls
                .as_ref()
                .and_then(|tls| tls.certificate.as_ref())
            {
                println!(
                    "      client cert:       {} (and its private key, presented to an https \
                     origin that asks for one)",
                    certificate.display()
                );
            }
            // **The blue/green pair, printed whole**, because a `check` that reported only the active
            // side would leave the successor's command and address unread — and those are exactly what
            // a cut-over will run. The substituted command is what the roll actually executes, so
            // printing the template would be printing something the process never sees.
            if upstream.is_pool() {
                println!(
                    "      origins:           {} in a pool (strategy: {})",
                    upstream.pool_origins().len(),
                    upstream.strategy().as_str()
                );
                for (index, origin) in upstream.pool_origins().iter().enumerate() {
                    println!("        #{}:              {origin}", index + 1);
                }
                let health = upstream.health_policy();
                println!(
                    "      health:            passive: eject after {} consecutive failures \
                     (5xx, connect error or timeout) for {} ms, then one half-open trial",
                    health.failure_threshold,
                    health.cooldown.as_millis()
                );
            } else if upstream.is_pair() {
                println!(
                    "      blue/green:        pair, {} active at startup (a switch moves traffic; \
                     `active` is startup-only)",
                    upstream.active()
                );
                for side in upstream.sides() {
                    let origin = upstream
                        .origin_of(side.side)
                        .and_then(std::result::Result::ok);
                    println!(
                        "        {}:{}",
                        side.side,
                        if side.side == upstream.active() {
                            " (active)"
                        } else {
                            ""
                        }
                    );
                    println!("          origin:        {}", side.origin);
                    match (&side.command, origin) {
                        (Some(_), Some(origin)) => match side.command_with(&origin) {
                            Ok(Some(command)) => {
                                println!("          command:       {command}")
                            }
                            Ok(None) => {}
                            // `Config::validate` refuses a placeholder it cannot substitute, so this
                            // is the built-by-hand path; reporting it is better than a silent gap.
                            Err(reason) => println!("          command:       unusable — {reason}"),
                        },
                        (Some(command), _) => println!("          command:       {command}"),
                        (None, _) => println!(
                            "          command:       none (the origin is somebody else's process)"
                        ),
                    }
                    if let Some(reload) = &side.reload {
                        // **`{pid}` is printed as written, because there is no process yet.** `check`
                        // runs against a file, and the pid a roll substitutes is the one the supervisor
                        // starts later — so substituting a placeholder here would be inventing a number.
                        // Saying where it comes from is the honest version.
                        println!(
                            "          reload:        {reload} (bounded by {} ms; a roll runs this \
                             instead of cutting over{})",
                            side.reload_timeout.as_millis(),
                            if reload.contains(volucer_core::config::UPSTREAM_PID_PLACEHOLDER) {
                                ", with `{pid}` replaced by the process it starts"
                            } else {
                                ""
                            }
                        );
                    } else {
                        println!(
                            "          reload:        none (a roll cuts over to the other side)"
                        );
                    }
                }
            } else if upstream.active.is_some() {
                // A single-origin backend with an `active` key is refused by validation; reaching here
                // means a configuration built by hand. Named rather than silently ignored.
                println!(
                    "      blue/green:        no pair, but `active` is set — this has no effect"
                );
            } else if upstream.reload.is_some() {
                // A single origin with a hand-over command: the one thing about this backend that a
                // `reload` report would otherwise not mention, because there is no side loop to print
                // it in. The template is printed as written because there is no process yet.
                let reload = upstream.reload.as_deref().unwrap_or_default();
                let timeout = upstream
                    .reload_timeout
                    .filter(|span| !span.is_zero())
                    .map(|span| span.as_millis())
                    .unwrap_or_else(|| {
                        volucer_core::config::UpstreamSideConfig::default_reload_timeout()
                            .as_millis()
                            .try_into()
                            .unwrap_or(u64::MAX)
                    });
                println!(
                    "      reload:            {reload} (bounded by {timeout} ms; a roll runs this \
                     instead of restarting the origin{})",
                    if reload.contains(volucer_core::config::UPSTREAM_PID_PLACEHOLDER) {
                        ", with `{pid}` replaced by the process it starts"
                    } else {
                        ""
                    }
                );
            }
        }
        // Concurrency, because it is the first thing an operator tunes and the one place where
        // the answer differs between kinds for a reason that is invisible in the configuration.
        // `external` has no `workers` key at all, and saying so is more useful than leaving the
        // absence to be noticed.
        println!("      concurrency:       {}", backend.concurrency());
        if let volucer_core::config::BackendConfig::EmbeddedPrefork(embedded) = backend {
            println!(
                "      processes:         {} forked worker(s), one NTS interpreter each",
                embedded.processes
            );
            println!(
                "      workers:           the HTTP front-end runs inside each worker; there is no \
                 transport hop"
            );
            println!(
                "      cache:             {}",
                if !config.server.cache.is_enabled() {
                    "disabled".to_string()
                } else if config.server.cache.scope().is_shared() {
                    if config.server.cache.driver.is_disk() {
                        "shared (one index over the cache files, one region every worker maps)"
                            .to_string()
                    } else {
                        "shared (one region every worker maps)".to_string()
                    }
                } else {
                    "per worker (one cache per worker process)".to_string()
                }
            );
        }
        // The request deadline, because thirty seconds is a limit no file states and a sixty-second
        // report would hit it. Printed only for the two kinds whose deadline is applied by a pool
        // volucer owns — `external` prints its resolved value below, where the reason it needs one
        // more than the others is worth saying, and an `upstream` deadline is new enough that its
        // absence is the ordinary case.
        let timeout = backend.request_timeout();
        if matches!(
            backend,
            volucer_core::config::BackendConfig::Worker(_)
                | volucer_core::config::BackendConfig::SpawnCgi(_)
        ) {
            println!(
                "      request timeout:   {} ms{}",
                timeout.map_or_else(
                    || volucer_core::TimeSpan::from_secs(30).as_millis(),
                    volucer_core::TimeSpan::as_millis
                ),
                if timeout.is_some() {
                    ""
                } else {
                    " (the default; a request that outlasts it is killed and answered 502)"
                }
            );
        }
        // An `upstream` deadline bounds a different thing and so reads differently: this server does
        // not kill the origin, it stops waiting for it. Saying so is the difference between an
        // operator expecting a restarted process and one expecting a 504.
        if let volucer_core::config::BackendConfig::Upstream(upstream) = backend {
            println!(
                "      request timeout:   {}",
                match upstream.request_timeout() {
                    Some(timeout) => format!(
                        "{} ms to the response head (a slower origin is answered 504; the body is \
                         not bounded)",
                        timeout.as_millis()
                    ),
                    None => "none (an origin that accepts a connection and never answers holds it)"
                        .to_string(),
                }
            );
            if let Some(idle) = upstream.stream_idle_timeout() {
                println!(
                    "      body idle timeout: {} ms (an origin that stops sending mid-body is \
                     abandoned; server-sent events need this unset)",
                    idle.as_millis()
                );
            }
        }
        // The relay is the one thing an operator has to look at for an `attach` backend, and it
        // is the one thing volucer does not own: nothing in this process started it, so "is it
        // there" is a question for `preflight` rather than for `check`. Printing the address is
        // what makes the two processes' relationship visible in one line.
        if let volucer_core::config::BackendConfig::Attach(attach) = backend {
            // `relay()` is what the pool will actually dial — the configuration's value, or the
            // one `VOLUCER_RELAY_SOCKET` supplies — and printing the *resolved* address is the
            // point of this line: an omission plus a variable in the operator's shell is exactly
            // the case where "what the file says" and "what will be dialled" differ.
            let relay = attach
                .relay()
                .map(|relay| relay.into_owned())
                .unwrap_or_else(|reason| format!("<unresolved: {reason}>"));
            println!("      relay:             {}", relay.trim());
            println!("      connections:       {}", attach.workers);
        }
        // And for `external`, the address, for the same reason: it is the other process's socket,
        // nobody in this one created it, and an operator reading `check` should be able to see
        // which php-fpm this backend is actually pointed at — plus the two things that decide
        // whether the far side will keep up.
        if let volucer_core::config::BackendConfig::External(external) = backend {
            // **A pair prints both sides rather than one `socket`**, because that is the whole
            // configuration and the two addresses are what an operator has to check against `php-fpm`
            // and against their own systemd units. Printed before the two shared numbers, so the
            // reader meets "where" before "how much".
            if external.is_pair() {
                println!(
                    "      blue/green:        pair, {} active at startup (a switch moves traffic; \
                     `active` is startup-only)",
                    external.active()
                );
                let any_side_reloads = external.sides().iter().any(|side| side.reloads());
                for side in external.sides() {
                    let marker = if side.side == external.active() {
                        ": (active)"
                    } else {
                        ":"
                    };
                    println!("        {}{marker}", side.side);
                    println!("          socket:      {}", side.socket.trim());
                    // **The pair's answer, not this side's.** A roll gates on "does *any* side
                    // reload" and runs the *active* side's command, so telling a reader "none, a
                    // roll cuts over" for a reload-less side of a mixed pair would be wrong twice
                    // over — the roll runs the other side's command and never cuts over.
                    print_external_reload(
                        side.reload.as_deref(),
                        side.reload_timeout,
                        if any_side_reloads {
                            "a roll of this pair runs the active side's `reload`"
                        } else {
                            "a roll cuts over to the other side"
                        },
                    );
                }
            } else {
                println!("      socket:            {}", external.socket.trim());
                print_external_reload(
                    external.reload.as_deref(),
                    external
                        .sides()
                        .first()
                        .map_or(std::time::Duration::from_secs(30), |side| {
                            side.reload_timeout
                        }),
                    "a roll reports this backend as unmanaged",
                );
            }
            println!(
                "      max connections:   {}",
                match external.max_connections {
                    Some(max) => format!("{max} (requests beyond it wait, across both sides)"),
                    None => "none (one connection per request in flight)".to_string(),
                }
            );
            // The deadline, and it is worth a line here more than on the pools volucer starts: a
            // wrong `request_timeout_ms` on this backend is the only thing that ends a request
            // php-fpm accepted and never answered, and there is no killed process to notice it by.
            // Resolved through the same method `serve` uses, so `check` cannot print a default that
            // the running server does not apply.
            println!(
                "      request timeout:   {}",
                match external.request_timeout(name) {
                    Ok(timeout) => format!("{} ms", timeout.as_millis()),
                    // Unreachable in practice — `validate` refuses a zero and this runs after it —
                    // but printed as the refusal rather than as a plausible number, because a
                    // `check` that guessed would be wrong in the one case somebody reads it.
                    Err(reason) => format!("<refused: {reason}>"),
                }
            );
            // What the far side says about itself, when it says anything. This is the only
            // place volucer asks: a human is waiting, a round trip to a socket the operator
            // just named is what they asked for, and the answer is printed rather than acted
            // on. `serve` never queries it — see `ExternalConfig` for why a gauge that
            // php-fpm answers with an empty result is not something to trust on the accept path.
            //
            // **The active side only**, because that is the pool a request reaches; asking both would
            // be a second round trip for a number the operator can get by switching.
            print_advertised_capacity(external);
        }
        // A socket-transport worker backend prints *where*, because the transport is invisible on
        // the wire: a pool on the wrong one answers every request with a 200, only slower. The
        // resolved form is printed — `unix:…<slot>.sock` — rather than the prefix, because the
        // prefix is what the file says and the operator already has the file.
        if let volucer_core::config::BackendConfig::Worker(worker) = backend {
            if !worker.transport.is_pipe() {
                println!(
                    "      transport:         {} on {}",
                    worker.transport,
                    match &worker.socket {
                        Some(prefix) => {
                            format!("{}<slot>.sock", prefix.trim_end_matches(".sock"))
                        }
                        None => "a loopback ephemeral port".to_string(),
                    }
                );
            }
        }
        // And a `spawn_cgi` backend prints how its slots are started and how wide each is.
        //
        // Both lines answer questions the file alone cannot. `driver` says which of the two
        // spawn shapes is in use, because a reader cannot tell from `binary`/`command` whether
        // `children` or `concurrency` is the one in force. The prefork line exists because
        // `workers` alone stopped being the process count when `children` did: `workers ×
        // (children + 1)` is what the machine will run, and a reader tuning memory needs that
        // number rather than the two factors to multiply themselves.
        if let volucer_core::config::BackendConfig::SpawnCgi(cgi) = backend {
            if cgi.is_php_cgi() {
                println!("      driver:            php-cgi (binary)");
                // The resolved path, not the configured string: with a bare `php-cgi` the two
                // differ, and "which php-cgi will run" is the question this line answers — the
                // same rule the `command` driver's `program` line follows.
                if let Some(configured) = &cgi.binary {
                    let resolved = volucer_core::php::resolve_cgi_binary(configured);
                    if resolved == *configured {
                        println!("      program:           {}", resolved.display());
                    } else {
                        println!(
                            "      program:           {} (from binary {:?})",
                            resolved.display(),
                            configured
                        );
                    }
                }
            } else {
                println!("      driver:            command");
                println!(
                    "      program:           {}",
                    cgi.command.as_deref().unwrap_or("(none)").trim()
                );
                println!(
                    "      concurrency:       {} per slot",
                    cgi.slot_concurrency()
                );
                // What the program will actually be told, when the command asks to be told.
                //
                // The line above states the number the pool admits; this one states the number
                // the *program* receives, and they are the same by construction — which is the
                // whole reason the placeholder exists. Printing it is what makes the `0` case
                // visible: a file with no `concurrency` key and a command with `{concurrency}`
                // resolves to `1`, not to `0`, and an operator who wrote neither number should
                // be able to see that from `check` rather than from the program's behaviour.
                // `{address}` is left as written because it is the one value the pool decides
                // per slot, and inventing a slot number here would be a different address from
                // the one `serve` binds.
                if let Some(command) = &cgi.command {
                    if command.contains(volucer_core::config::FCGI_CONCURRENCY_PLACEHOLDER) {
                        println!(
                            "      command resolves:  {}",
                            command.replace(
                                volucer_core::config::FCGI_CONCURRENCY_PLACEHOLDER,
                                &cgi.slot_concurrency().to_string()
                            )
                        );
                    }
                }
                if let Some(dir) = &cgi.working_dir {
                    println!("      working dir:       {}", dir.display());
                }
            }
            // The host total, spelled as the multiplication that produces it.
            //
            // This is the line the file cannot answer. `workers` and `concurrency` are two
            // numbers one row apart, and the process count is their product — for a `command`
            // backend because the pool starts that program once per slot and the program forks
            // its own concurrency, for php-cgi because `children` is added to the master. An
            // operator sizing memory, file descriptors or a container's `pids_limit` needs the
            // product, so printing it (and the working) turns a fact that lived only in the
            // documentation into something `check` states about *this* deployment.
            //
            // It also replaces the separate prefork line that used to sit here. That line said
            // the same arithmetic for php-cgi only, which left the `command` driver — the one
            // whose `concurrency` is easiest to misread as a total — with no total at all.
            let (processes, working) = cgi.process_count();
            println!("      processes:         {processes} ({working})");
        }
        // A `kind = "upstream"` backend was reported here as "not served yet" for exactly one
        // commit — the one that built the client before any listener could reach it — and that line
        // went away with the same commit that added the request path below it. Both existed so that
        // `check` could not answer "configuration OK" for a kind `serve` refused, and both were
        // removed together for the same reason.
        //
        // What *is* printed is the merged environment's variable **names**, because they are the
        // half an operator can act on and the values are the half that must not reach a terminal
        // they later paste into a ticket. Printing nothing would hide the case this feature exists
        // for: a key set once in `[server.env]` and inherited by four processes, where "did it
        // reach this backend" is a question the file alone cannot answer.
        let names = backend_env_names(&config.server, backend);
        if !names.is_empty() {
            println!(
                "      env:               {} (values not printed)",
                names.join(", ")
            );
        }
        // The gRPC grants, so the one setting that decides whether a call reaches a worker at all is
        // visible without reading the file. `any` is spelled out rather than shown as an empty list,
        // because the two are very different answers that would otherwise look identical here.
        if let Some(grants) = config.grpc_grants(name) {
            if grants.is_any() {
                println!("      grpc:              any service (grpc_serve_any)");
            } else if !grants.is_empty() {
                println!("      grpc:              {}", grants.names().join(", "));
                // Where the names came from, when they were not written in this file. A directory
                // is the one entry that can grant services nobody meant to grant — a vendored SDK
                // or another team's `.proto` sharing the tree — so the count is printed beside the
                // source and an operator can compare it against what they expect to implement.
                let entries = config.grpc_proto(name);
                if !entries.is_empty() {
                    println!(
                        "      grpc from:         {} service(s) from grpc_proto: {}",
                        grants.names().len(),
                        entries
                            .iter()
                            .map(|entry| entry.display().to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
            }
        }
    }

    // The KV storages, with a file store's *resolved* directory. The resolved value is the one that
    // matters: `path = "kv"` is relative to the configuration file, and an operator reading `check`
    // needs to see where the files will actually be before a directory appears in the wrong place.
    if !config.kv.is_empty() {
        println!("  kv:");
        for (name, storage) in &config.kv {
            match storage {
                volucer_core::config::KvStorageConfig::File(file) => {
                    let resolved = volucer_core::config::resolve_kv_path(&file.path, &config_dir);
                    println!("    {name}: file, {}", resolved.display());
                    println!(
                        "      bound:            {} MiB, counted from what is already there",
                        file.max_bytes / (1024 * 1024)
                    );
                }
                other => println!("    {name}: {}", other.driver()),
            }
        }
    }

    // A route is printed as the three matchers it can state, with `skip_stat` where it
    // applies — the saving is real and an operator should be able to see where the
    // router is still checking the filesystem and where it has stopped.
    let print_route = |route: &volucer_core::config::RouteConfig,
                       interprets_path: bool,
                       extensions: &volucer_core::ScriptExtensions,
                       indent: &str| {
        let host = route.host.as_deref().unwrap_or("*");
        let prefix = route.path_prefix.as_deref().unwrap_or("*");
        let suffix = route.path_suffix.as_deref().unwrap_or("*");
        // A route with no backend is a files-only location, and saying so is the point: it
        // explains why a missing file there is a 404 rather than a dispatch. A redirect reaches no
        // backend at all, so naming one would be a line that does nothing — the validator refuses it,
        // and this prints the answer rather than a misleading `-> (files only)`.
        if route.redirect.is_some() {
            // Printed below, with the expanded target.
        } else {
            match &route.backend {
                Some(backend) => println!("{indent}{host}{prefix}{suffix} -> {backend}"),
                None => println!("{indent}{host}{prefix}{suffix} -> (files only: no backend)"),
            }
        }
        // Only what the route *states*, which is the same rule the site table uses: printing
        // `all` under every route would make the table read as though every route had been
        // configured with it.
        if route.policy != volucer_core::config::RoutePolicy::All {
            println!("{indent}  policy: {}", route.policy.as_str());
        }
        // A root stands in for the site's for this subtree, so printing it under the route says what
        // the request path will actually use. Without it, a mount is invisible in `check` and the
        // operator reads the site's document root above as though it applied everywhere.
        if let Some(root) = &route.root {
            println!("{indent}  root: {}", root.display());
        }
        if let Some(listing) = route.directory_listing {
            println!("{indent}  directory listing: {listing}");
        }
        // What a redirect will actually send, expanded with a plausible request: the token is not
        // obvious from the template alone, and printing it is cheaper than a `curl -I` on a live host.
        if let Some(redirect) = &route.redirect {
            // The example path is deliberately *under* the route's own prefix when it states one, so
            // the expansion shows what `{rest}` subtracts rather than leaving the operator to work it
            // out. A route with no prefix gets a neutral path, which is also the only shape that can
            // reach a `path_suffix` route.
            let example = match route.path_prefix.as_deref() {
                Some(prefix) => format!("{}/example?q=1", prefix.trim_end_matches('/')),
                None => "/example?q=1".to_string(),
            };
            println!(
                "{indent}{host}{prefix}{suffix} -> {} {example} => {}",
                redirect.status,
                redirect.location_for(&example, route.path_prefix.as_deref())
            );
        }
        if volucer_core::config::skip_stat(route, interprets_path, extensions) {
            println!("{indent}  stat: skipped (the pattern proves the extension)");
        }
        // The rewrite, shown as a worked example for the same reason a redirect's expansion is: the
        // subtraction is not obvious from two keys, and printing it is cheaper than a `curl` against
        // a live host. Deliberately a *request under the prefix*, so what is printed is what the
        // backend will actually be asked for.
        if route.strip_prefix {
            if let Some(prefix) = route.path_prefix.as_deref() {
                let example = format!("{}/api/send?q=1", prefix.trim_end_matches('/'));
                let rewritten = volucer_core::config::strip_route_prefix(&example, Some(prefix))
                    .unwrap_or_else(|| example.clone());
                println!("{indent}  strip_prefix: {example} => {rewritten}");
            }
        }
    };
    // Whether the backend reads the path as a file to execute. A worker does not, and neither does
    // an upstream — so both skip the router's `stat`, which is why this asks the question that way
    // round rather than asking "is it a worker". A name that selects nothing is treated as
    // interpreting the path: a backend that is not there cannot vouch for the safety of skipping.
    let interprets_path = |name: &str| {
        config
            .backends
            .get(name)
            .is_none_or(volucer_core::config::BackendConfig::interprets_path)
    };
    // The list a route's `skip_stat` is judged against. `check` asks the site table for it rather
    // than reading `[server]` directly, so a site that widened the list is reported against the
    // list that site will actually route with.
    let sites =
        volucer_core::Sites::from_config_with(&config, &document_root, front_controller_flag);

    // The `Strict-Transport-Security` policy, and where it applies. The *resolved* value is printed
    // rather than the keys as written, because a site that inherits is the ordinary case and an
    // operator asking "what header do my names' clients actually get" cannot answer it from the
    // file alone — the same reason the site table prints what it inherits one layer down.
    print_hsts(&config, &sites);

    // Resolved once, and from the same table everything below reports, so a page that `serve` will
    // read is the page `check` names.
    let resolved_error_pages = resolve_error_pages(&sites, &config_dir);

    println!("  routes:");
    if config.server.routes.is_empty() {
        println!("    (none: every request goes to the default backend)");
    }
    let default_extensions = sites.default_site().script_extensions.clone();
    for route in &config.server.routes {
        print_route(
            route,
            route.backend.as_deref().is_some_and(interprets_path),
            &default_extensions,
            "    ",
        );
    }

    print_basic_auth(&config, &sites);
    print_forward_auth(&config, &sites);
    print_path_access(&config, &sites);

    println!("  sites:");
    if config.sites.is_empty() {
        println!("    (none: [server] describes the only site)");
    }
    // Only what a site *states* is printed here. A key it does not state is the server's,
    // already printed above, and repeating it per site would make the table read as
    // though every site had been configured with the same values.
    for (name, site) in &config.sites {
        // The name, and what the site is reachable by. An address-only site has no hosts, and
        // printing an empty list would read as a mistake rather than as the nginx `default_server`
        // shape it is — so the two halves are printed together.
        let mut reachable = Vec::new();
        if !site.hosts.is_empty() {
            reachable.push(site.hosts.join(", "));
        }
        if !site.addresses.is_empty() {
            reachable.push(format!("addresses {}", site.addresses.join(", ")));
        }
        println!("    {name}: {}", reachable.join(" @ "));
        println!("      document root:    {}", site.document_root.display());
        if let Some(protocols) = &site.protocols {
            println!(
                "      protocols:        {}",
                protocols
                    .iter()
                    .map(|protocol| protocol.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        if let Some(controller) = &site.front_controller {
            match controller.as_path() {
                Some(path) => println!("      front controller: {path}"),
                None => println!("      front controller: (none: only real .php files are served)"),
            }
        }
        if let Some(serve_only) = site.serve_only {
            println!("      serve only:       {serve_only}");
        }
        // Only a site that *states* the key is printed here, following this block's rule. The
        // resolved value for every site is printed by `print_hsts` and by the redirect line
        // below it, which is where "what will actually happen" is answered.
        if let Some(redirect) = site.redirect_to_https {
            println!("      redirect to https: {redirect}");
        }
        if let Some(hsts) = &site.hsts {
            // The **resolved** value, not this table alone: a site that states one directive
            // keeps the server's others, so printing the table as written would understate what
            // a client actually receives — and this line exists to answer exactly that.
            let resolved = sites.named().get(name).and_then(|site| site.hsts.as_ref());
            println!(
                "      hsts:             {}",
                match resolved {
                    Some(policy) => policy.header_value(),
                    None if !hsts.is_enabled() => "off".to_string(),
                    None => "(no policy: max_age_s is unset)".to_string(),
                }
            );
        }
        if let Some(extensions) = sites.named().get(name) {
            if !extensions.script_extensions.is_default() {
                println!(
                    "      script extensions: {}",
                    extensions.script_extensions.as_slice().join(", ")
                );
            }
        }
        if let Some(routes) = &site.routes {
            println!("      routes:");
            // The site's own list, resolved from the same table `serve` builds, so `check`
            // reports the `stat` decision the request path will actually make.
            let extensions = sites
                .named()
                .get(name)
                .map(|resolved| &resolved.script_extensions)
                .unwrap_or(&default_extensions);
            for route in routes {
                print_route(
                    route,
                    route.backend.as_deref().is_some_and(interprets_path),
                    extensions,
                    "        ",
                );
            }
        }
        if let Some(backend) = &site.default_backend {
            println!("      default backend:  {backend}");
        }
    }

    println!("  static files:");
    println!("    {}", config.server.serve_only);
    if !config.sites.is_empty() {
        println!(
            "    this is the default site's setting; a site that states serve_only overrides it"
        );
    }
    // The layer the file configured, and then the one the document roots can use. Both are
    // printed when they differ, because a setting that is not in force is exactly what an
    // operator runs `check` to find out.
    let suppressed = sites.suppressed_static_layer();
    if config.server.statics().enabled {
        println!("    enabled for the HTTP listener");
        println!(
            "      precompressed:   {}",
            if config.server.statics().precompressed {
                "yes (.br, then .gz)"
            } else {
                "no"
            }
        );
        let server_statics = config.server.statics();
        println!(
            "      directory index: {}",
            if server_statics.directory_index {
                format!(
                    "{} (first existing, with a redirect from the bare path)",
                    server_statics.index_files.join(", ")
                )
            } else {
                "no".to_string()
            }
        );
        println!(
            "      directory listing: {}",
            if server_statics.directory_listing {
                format!(
                    "yes ({}, directories with no index serve a generated listing)",
                    server_statics.directory_listing_format.as_str()
                )
            } else {
                "no".to_string()
            }
        );
        println!("      cache-control:   {}", server_statics.cache_control);
    } else {
        println!("    (disabled: every request goes to a backend)");
    }
    // After the settings it overrides, so the block reads top to bottom: what the file says,
    // and then where it does not apply.
    for site in &suppressed {
        println!(
            "    {}: off, though the file enables it — {} holds no asset a file could be served \
             from",
            site.name,
            site.document_root.display()
        );
    }

    // The extension lists, with the decision each one makes. Printed only when a deployment wrote
    // one: an unconfigured layer has nothing to report, and a line per site saying "none" is the
    // noise `check` exists to avoid.
    //
    // The *deny*/*skip*/*only* words are the ones the request path uses, so `check` and a log line
    // cannot name the same policy differently.
    for site in sites.every() {
        let policy = site.static_files.extension_policy();
        if policy.is_inert() {
            continue;
        }
        println!("    {}: extensions", site.name);
        if !policy.deny.is_empty() {
            println!(
                "      deny:            {} (403, the backend is not consulted)",
                names(&policy.deny)
            );
        }
        if !policy.skip.is_empty() {
            println!(
                "      skip:            {} (handed to the backend)",
                names(&policy.skip)
            );
        }
        if let Some(only) = &policy.only {
            if !only.is_empty() {
                println!(
                    "      only:            {} (everything else goes to the backend)",
                    names(only)
                );
            }
        }
    }

    // Operator-defined MIME types, as resolved per site: a site inherits the server's entries and
    // overrides the ones it names, so printing the resolved map answers "what will this file get?"
    // for each host rather than asking the operator to overlay two tables mentally.
    for site in sites.every() {
        if site.static_files.mime_types.is_empty() {
            continue;
        }
        println!("    {}: mime types", site.name);
        for (extension, value) in &site.static_files.mime_types {
            println!("      .{extension}: {value}");
        }
    }

    // Per-site directory settings, printed when they differ from the server's resolved values.
    let default_static = sites.default_site().static_files.clone();
    for site in sites.every() {
        if site.static_files.index_files != default_static.index_files {
            println!(
                "    {}: index files: {}",
                site.name,
                site.static_files.index_files.join(", ")
            );
        }
        if site.static_files.directory_listing != default_static.directory_listing
            || site.static_files.directory_listing_format != default_static.directory_listing_format
        {
            println!(
                "    {}: directory listing: {}",
                site.name,
                if site.static_files.directory_listing {
                    format!(
                        "yes ({})",
                        site.static_files.directory_listing_format.as_str()
                    )
                } else {
                    "no".to_string()
                }
            );
        }
    }

    // The HTTP cache: the pools it will allocate, and each site's resolved policy.
    //
    // Printed as *resolved* values rather than as the tables written, for the reason the site table is:
    // a rule that states no lifetime inherits one, and a site that states no rules uses the
    // deployment's. An operator asking "what will happen to a `404` on this host" cannot answer it from
    // the file alone.
    //
    // Nothing here prints a URL, a tag or an entry: `check` describes the *configuration*, and the
    // cache's own state is the status listener's business.
    let cache =
        volucer_core::SiteCache::from_config(&config).map_err(volucer_core::Error::Config)?;
    println!("  cache:");
    if cache.is_empty() {
        println!(
            "    (disabled: server.cache.enabled is false or the table is absent; nothing is \
             stored, and no request is delayed)"
        );
    } else {
        let pools = cache.pools();
        println!(
            "    enabled: {} pool(s), {} shard(s) in total",
            pools.len(),
            pools.total_shards()
        );
        for pool in pools.iter() {
            let assigned = if pool.sites.is_empty() {
                "no site names it".to_string()
            } else {
                pool.sites.join(", ")
            };
            println!(
                "    pool {}: {}, {} max object, {} shard(s), eviction {}",
                pool.name,
                human_bytes(pool.max_bytes.as_u64()),
                human_bytes(pool.max_object_bytes.as_u64()),
                pool.shards,
                pool.eviction.as_str()
            );
            println!("      driver:          {}", pool.driver.as_str());
            println!(
                "      scope:           {} ({})",
                pool.scope.as_str(),
                if pool.scope.is_shared() {
                    if pool.driver.is_disk() {
                        "one shared index over the cache files, mapped by every worker"
                    } else {
                        "one shared-memory region every worker maps"
                    }
                } else {
                    "one cache per worker process"
                }
            );
            if let Some(path) = &pool.path {
                let resolved = volucer_core::config::resolve_cache_path(path, &config_dir);
                println!("      path:            {}", resolved.display());
            }
            println!("      sites:           {assigned}");
            if !pool.is_used() {
                let what = if pool.driver.is_disk() {
                    "disk space and metadata nothing will fill"
                } else {
                    "memory nothing will fill"
                };
                println!(
                    "      UNUSED:          no site selects this pool, so its bound is {what}"
                );
            }
        }
    }

    for (name, policy) in cache.iter() {
        // With no pool at all the block above already said caching is off, so a per-site row would
        // only restate it once per host — and `cache.iter()` always has an entry, because the
        // unnamed site is resolved whether or not a table was written.
        if cache.is_empty() {
            continue;
        }
        println!("    {name}:");
        if !policy.enabled {
            println!("      enabled:         no (server.cache is on, but this site turned it off)");
            continue;
        }
        println!("      pool:            {}", policy.pool);
        println!(
            "      default ttl:     {} (a response whose origin states no lifetime)",
            policy.default_ttl
        );
        println!(
            "      negative ttl:    {}",
            match policy.negative_ttl {
                Some(ttl) => ttl.to_string(),
                None => "(none: a 404 is stored only if the origin states a lifetime)".to_string(),
            }
        );
        println!("      max ttl:         {}", policy.max_ttl);
        println!(
            "      stale:           {} while revalidating, {} if the origin fails",
            policy.stale_while_revalidate, policy.stale_if_error
        );
        // The collapse bound, which is the one cache setting that can *delay* a request: a caller reads it here when
        // the question is "why did a miss take as long as the slowest request to the same page".
        println!(
            "      collapse wait:   {} (a request waits this long for another's fill, then asks the origin itself)",
            cache
                .pools()
                .get(&policy.pool)
                .map_or_else(|| "(no pool)".to_string(), |pool| pool.lock_wait.to_string()),
        );
        println!(
            "      origin headers:  {}",
            if policy.respect_origin_headers {
                "respected (s-maxage/max-age wins up to max ttl)"
            } else {
                "ignored (a rule's ttl decides)"
            }
        );
        println!(
            "      static files:    {}",
            if policy.allow_static {
                "cached (allow_static is on)"
            } else {
                "not cached (allow_static is off, and the filesystem path is unchanged)"
            }
        );
        println!(
            "      diagnostic:      {}",
            if policy.diagnostic {
                "X-Volucer-Cache is written on every response (diagnostic = true)"
            } else {
                "off (no response says whether it was cached)"
            }
        );
        // **The invalidation story, printed because it is what an operator cannot see otherwise.** A tag that is
        // never read, or a purge route that was never granted, is a feature that looks configured and does nothing —
        // the failure mode this whole command exists to make audible.
        println!(
            "      tags:            {}",
            if policy.enable_tags {
                "Surrogate-Key / Cache-Tag are read and stripped before the client \
                 (purge.enable_tags = true)"
            } else {
                "off (an origin's Surrogate-Key is passed through and cannot be purged by)"
            }
        );
        println!(
            "      purge routes:    {}",
            match granted_cache_routes(&config) {
                None => {
                    "none (add cache.read / cache.purge / cache.ban to [status] allow)".to_string()
                }
                Some(routes) => routes,
            }
        );
        // **What a purge does, printed because it is the setting an operator changes and then misreads.** A purge
        // that removes an entry and one that marks it stale look identical from the answer (`matched: n`); the
        // difference is whether the next request pays the origin. Reading the mode here is what makes the two
        // distinguishable before a deploy needs to.
        println!(
            "      purge mode:      {} (what a purge does when the request states no mode)",
            if config.server.cache.purge.soft_purge {
                "soft — the entry is marked stale and the next request revalidates it"
            } else {
                "hard — the entry is removed, so the next request is a miss"
            }
        );
        // **Where an invalidation reaches, printed because it is the one cache setting an operator cannot see
        // from a hit ratio.** A `local` epoch is correct for one node and silently narrow for two, and the
        // difference only shows up as a page that came back — so the window is stated beside it.
        println!(
            "      invalidation:    {}",
            if config.server.cache.epoch.driver.is_shared() {
                format!(
                    "shared — a purge reaches every instance within {} (entries stay on this node)",
                    config.server.cache.epoch.refresh
                )
            } else {
                "local — a purge reaches this process only; purge every instance, or set \
                 [server.cache.epoch] driver = \"redis\""
                    .to_string()
            }
        );
        // **What a deploy does to the cache, printed beside the invalidation line** because it is the other
        // setting an operator cannot infer from traffic: a site whose `on_roll` is `none` keeps serving pages
        // from before a deploy until `max_ttl`, and nothing about that looks like a fault until something is
        // wrong with it. Printed only when it is set, so the common deployment is not told about a no-op.
        if config.server.cache.purge.on_roll.invalidates() {
            println!(
                "      on roll:         {} — a completed roll (`SIGUSR2` or `workers restart`) invalidates the cache{}",
                config.server.cache.purge.on_roll.as_str(),
                if config.server.cache.purge.on_roll == volucer_core::config::CacheOnRoll::Stale {
                    ", marking every entry for revalidation"
                } else {
                    ", emptying every pool"
                }
            );
        }
        let mut key = Vec::new();
        key.push(if policy.key.include_host {
            "host"
        } else {
            "no host"
        });
        key.push(if policy.key.include_scheme {
            "scheme"
        } else {
            "no scheme"
        });
        let query = if policy.key.query_sort {
            "sorted query"
        } else {
            "raw query"
        };
        key.push(query);
        println!("      key:             {}", key.join(", "));
        if !policy.key.query_ignore.is_empty() {
            println!(
                "      ignored params:  {}",
                policy.key.query_ignore.join(", ")
            );
        }
        if !policy.key.vary_headers.is_empty() {
            println!(
                "      vary headers:    {}",
                policy.key.vary_headers.join(", ")
            );
        }

        let bypass = &policy.bypass;
        let mut bypassed = vec!["any cookie".to_string()];
        let mut headers: Vec<String> = vec!["Authorization".to_string(), "Range".to_string()];
        headers.extend(bypass.header_names().iter().cloned());
        bypassed.push(headers.join(", "));
        let statuses: Vec<String> = bypass.refused_statuses().map(|s| s.to_string()).collect();
        if !statuses.is_empty() {
            bypassed.push(format!("status {}", statuses.join(", ")));
        }
        println!("      bypass on:       {}", bypassed.join("; "));
        let patterns: Vec<String> = bypass.path_patterns().collect();
        if !patterns.is_empty() {
            println!("      bypass paths:    {}", patterns.join(", "));
        }

        if policy.rules.is_empty() {
            println!("      rules:           (none: the scalars above are the whole policy)");
        } else {
            println!("      rules, first match wins:");
            for rule in &policy.rules {
                let mut selectors = Vec::new();
                let paths: Vec<String> = rule.path_patterns().collect();
                if !paths.is_empty() {
                    selectors.push(format!("paths {}", paths.join(", ")));
                }
                if let Some(extensions) = rule.extensions() {
                    selectors.push(format!("extensions {}", names(extensions)));
                }
                if !rule.hosts().is_empty() {
                    selectors.push(format!("hosts {}", rule.hosts().join(", ")));
                }
                if !rule
                    .methods()
                    .iter()
                    .eq(volucer_core::cache::CACHED_METHODS)
                {
                    selectors.push(format!("methods {}", rule.methods().join(", ")));
                }
                let selector = if rule.is_status_only() {
                    "by response status".to_string()
                } else if selectors.is_empty() {
                    "every request".to_string()
                } else {
                    selectors.join("; ")
                };
                let statuses = rule.statuses();
                let statuses = if statuses == volucer_core::cache::DEFAULT_STATUSES {
                    "default statuses".to_string()
                } else {
                    format!(
                        "statuses {}",
                        statuses
                            .iter()
                            .map(u16::to_string)
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                // **The lifetime this rule actually gets, not only the one it states.** A rule that names no `ttl`
                // inherits the site's `default_ttl` (or a status overlay's), and "inherited" alone leaves an operator
                // to work out which number that is from a different line of the report — while the whole reason they
                // are reading this is to know what a response will live for. Both are printed: the inherited value is
                // the answer, and naming where it came from is what makes a surprise traceable to the right key.
                let effective_policy = rule.policy(policy);
                let effective = effective_policy.ttl;
                let lifetime = match rule.ttl() {
                    Some(ttl) => ttl.to_string(),
                    None => format!("{effective} (inherited)"),
                };
                let browser = effective_policy
                    .browser_ttl
                    .map(|ttl| {
                        format!(
                            ", browser max-age {}s{}",
                            ttl.as_duration().as_secs(),
                            if effective_policy.immutable {
                                ", immutable"
                            } else {
                                ""
                            }
                        )
                    })
                    .unwrap_or_default();
                // **A rule that overrides `respect_origin_headers` is worth a word, because the pool line above
                // states the pool's answer and a reader would take it for this rule's.** The two differ on purpose:
                // the pool's default is to obey an origin's `Cache-Control`, and a rule that says otherwise is
                // usually a benchmark or a static asset whose lifetime the file's owner is asserting. Saying so is
                // the difference between a surprising `ttl` and a stated one.
                let origin = match rule.respect_origin_headers() {
                    Some(false) => ", origin headers ignored",
                    Some(true) => ", origin headers respected",
                    None => "",
                };
                println!(
                    "        {}: {selector}, ttl {lifetime}, {statuses}{origin}{browser}",
                    rule.name
                );
                if let Some(description) = &rule.description {
                    println!("          {description}");
                }
            }
        }
        for shadowed in policy.unreachable_rules() {
            println!(
                "      UNREACHABLE:     rule {} can never match anything rule {} does not",
                shadowed.name, shadowed.shadowed_by
            );
        }
    }

    //
    // Resolved here rather than only in `serve`, so an unknown name in `backends` is reported by the
    // command whose job is to answer "would this file work" — a `serve` that refused alone would
    // leave `check` claiming a deployment was fine.
    match crate::resolution::resolve_reloads(
        &sites,
        &config_dir,
        &config
            .backends
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
    ) {
        Ok(plans) if plans.is_empty() => {}
        Ok(plans) => {
            println!("  reload on change:");
            for plan in plans {
                println!(
                    "    {}: every {}ms, {}",
                    plan.site,
                    plan.interval.as_millis(),
                    plan.on_change.as_str()
                );
                for dir in &plan.plan.dirs {
                    let state = if dir.is_dir() {
                        ""
                    } else {
                        "  (does not exist yet)"
                    };
                    println!("      dir:             {}{state}", dir.display());
                }
                println!("      patterns:        {}", names(&plan.plan.patterns));
                if !plan.plan.recursive {
                    println!("      recursive:       no (this directory only)");
                }
                if !plan.plan.ignore.is_empty() {
                    println!("      ignore:          {}", plan.plan.ignore.join(", "));
                }
                println!("      rolls:           {}", plan.backends.join(", "));
            }
        }
        // A refusal, not a printed note: `backends` is checked against the deployment's real names
        // and a typo has to fail the command that answers "would this file work", exactly as an
        // unknown backend in a route does.
        Err(reason) => return Err(ServerError::Listener { reason }),
    }

    // The error pages, per site, with the wildcard keys already expanded to the statuses they
    // answer — a missing file called out, because a page that does not exist falls back to the
    // plain-text body at request time, which is a deployment answering a bare status where it had
    // written a page. That is the silent-reader rule: a key an operator sets that no command
    // reports is a key they cannot confirm.
    //
    // Printed per site rather than once because the whole point of the per-site key is that one
    // site can differ. A site whose resolved table equals the default's is skipped, so the report
    // reads as "what differs" rather than repeating the same five lines under every name.
    let default_pages = resolved_error_pages.get(volucer_http::DEFAULT_SITE_KEY);
    let mut printed_header = false;
    for (name, pages) in &resolved_error_pages {
        let inherited = name != volucer_http::DEFAULT_SITE_KEY && Some(pages) == default_pages;
        if pages.is_empty() || inherited {
            continue;
        }
        if !printed_header {
            println!("  error pages:");
            printed_header = true;
        }
        let label = if name == volucer_http::DEFAULT_SITE_KEY {
            "    "
        } else {
            println!("    site {name}:");
            "      "
        };
        // Expanded, so what is printed is what a client gets: `4xx` appears as the statuses it
        // answers rather than as the wildcard that was written — but as *ranges*, because a class
        // is a hundred codes and printing them one by one buries every other line of the report.
        let mut grouped: std::collections::BTreeMap<&PathBuf, Vec<u16>> =
            std::collections::BTreeMap::new();
        for (status, path) in pages {
            grouped.entry(path).or_default().push(*status);
        }
        for (path, statuses) in grouped {
            println!(
                "{label}{}: {} {}",
                status_ranges(&statuses),
                path.display(),
                if path.is_file() {
                    ""
                } else {
                    "(MISSING — the plain-text page is sent instead)"
                }
            );
        }
    }

    let mut dirs = extra_php_dirs.to_vec();
    dirs.extend(php::default_search_dirs());
    let found = php::discover(&dirs)?;

    // The access log, reported as the *path this deployment will actually use* rather than the one
    // written in the file — the same rule the certificate paths follow, and the reason
    // `resolve_access_log_path` is shared with `serve` instead of reimplemented here. The
    // silent-reader rule from the upstream step applies: a key a deployment sets that no command
    // reports is a key an operator cannot confirm.
    match &config.server.access_log {
        Some(log) => {
            let resolved = resolve_access_log_path(&log.path, &config_dir);
            let to_stdout = volucer_core::config::is_stdout_log(&resolved);
            println!("  access log:");
            println!(
                "    path:   {}",
                if to_stdout {
                    "- (the process's stdout; a container's log driver reads it, and the process \
                     keeps the handle so a rotation cannot detach it)"
                        .to_string()
                } else {
                    resolved.display().to_string()
                }
            );
            println!(
                "    format: {}",
                match log.format {
                    AccessLogFormat::Combined => "combined (nginx's shape, plus two timings)",
                    AccessLogFormat::Json => "json (one object per line)",
                    AccessLogFormat::Custom => "custom (the template below)",
                }
            );
            if let Some(template) = &log.template {
                println!("    template: {template}");
            }
            println!(
                "    request id: {}",
                match log.request_id_header.trim() {
                    "" => "always generated (adoption off)".to_string(),
                    name => format!("adopt and echo {name}"),
                }
            );
            if let Some(capacity) = log.queue_capacity {
                println!(
                    "    batching: queued up to {capacity} record(s), written in batches by a \
                     background thread (dropped and counted when the queue is full)"
                );
            }
            // Reported rather than warned about, because serving without an access log is a valid
            // outcome and the runtime already says so once — this is the *pre-start* answer, which
            // is what `check` is for.
            //
            // Skipped for stdout: `-` has no parent that could be missing, and `Path::new("-")`'s
            // parent is the empty path, which the check below would have to special-case anyway.
            if !to_stdout {
                if let Some(parent) = resolved.parent() {
                    if !parent.as_os_str().is_empty() && !parent.is_dir() {
                        println!(
                            "    note:   {} does not exist; requests will be served without an \
                             access log until it does",
                            parent.display()
                        );
                    }
                }
            }
            // Printed because it is the one thing a deployment must do *after* configuring a log,
            // and because the alternative is finding out during an incident that `logrotate` detached
            // the log silently. The path and format above are restart-only; the reopen is not.
            //
            // Not for stdout: a stream has no name to reopen, so a rotation cannot detach it and
            // there is nothing to do. Saying "send SIGHUP" would be an instruction that changes
            // nothing.
            if to_stdout {
                println!(
                    "    rotate: nothing to do — stdout has no path, so a rotation cannot detach \
                     it; the container runtime's own log driver rotates what it captured"
                );
            } else {
                println!(
                    "    rotate: send SIGHUP (or `systemctl reload`) after logrotate renames the \
                     file — volucer closes and reopens it, so the new file is the one written"
                );
            }
        }
        None => println!("  access log: none (server.access_log is unset)"),
    }

    // Per-site access logs: a table replaces the server log as a whole, `false` disables it, and
    // absence inherits. Printed only when a site states one, so an ordinary deployment's report is
    // unchanged; the path resolves by the same helper `serve` uses.
    let site_logs: Vec<(&String, &volucer_core::config::AccessLogSetting)> = config
        .sites
        .iter()
        .filter_map(|(name, site)| site.access_log.as_ref().map(|log| (name, log)))
        .collect();
    if !site_logs.is_empty() {
        println!("  site access logs:");
        for (name, setting) in site_logs {
            match setting {
                volucer_core::config::TableOrOff::Off => {
                    println!("    {name}: disabled (false: requests to this site are not logged)");
                }
                volucer_core::config::TableOrOff::Table(log) => {
                    let resolved = resolve_access_log_path(&log.path, &config_dir);
                    let to_stdout = volucer_core::config::is_stdout_log(&resolved);
                    println!(
                        "    {name}: {}",
                        if to_stdout {
                            "- (stdout)".to_string()
                        } else {
                            resolved.display().to_string()
                        }
                    );
                    println!(
                        "      format: {}",
                        match log.format {
                            AccessLogFormat::Combined => "combined",
                            AccessLogFormat::Json => "json",
                            AccessLogFormat::Custom => "custom",
                        }
                    );
                    if let Some(template) = &log.template {
                        println!("      template: {template}");
                    }
                    println!(
                        "      request id: {}",
                        match log.request_id_header.trim() {
                            "" => "always generated (adoption off)".to_string(),
                            header => format!("adopt and echo {header}"),
                        }
                    );
                    if let Some(capacity) = log.queue_capacity {
                        println!(
                            "      batching: queued up to {capacity} record(s), written in batches"
                        );
                    }
                }
            }
        }
    }
    // Sites that excluded themselves from the OTLP log export. Printed only when a site states
    // one, like the per-site access log report above.
    let otlp_log_exclusions: Vec<&str> = config
        .sites
        .iter()
        .filter(|(_, site)| site.otlp_logs == Some(false))
        .map(|(name, _)| name.as_str())
        .collect();
    if !otlp_log_exclusions.is_empty() {
        println!(
            "  site otlp logs: excluded for {} (otlp_logs = false)",
            otlp_log_exclusions.join(", ")
        );
    }
    // Trace propagation, printed from the configured value rather than from a constant, so an
    // operator can confirm the decision without reading the source. `extract` and `propagate` both
    // read an inbound `traceparent` and continue it; `inject` and `propagate` both replace what the
    // backend receives with this server's context. A missing or malformed inbound header starts a
    // new unsampled trace rather than failing the request, under every value.
    println!(
        "  trace context: {} (inbound {})",
        config.server.trace_context.as_str(),
        match config.server.trace_context.extracts() {
            true => "traceparent is read and continued",
            false => "traceparent is ignored",
        }
    );
    println!(
        "    backend:     {}",
        match config.server.trace_context.injects() {
            true => "receives this server's traceparent, so its spans are children of its span",
            false => "receives the client's traceparent unchanged, so its spans are siblings",
        }
    );
    // The exporter, and the endpoint as written, which is the key a misconfiguration hides in — the
    // silent-reader rule again. Note it is reported even when the endpoint cannot be dialled:
    // `check` reports what was configured, and `serve` reports whether the exporter started.
    match &config.telemetry {
        Some(telemetry) => {
            println!("  telemetry:");
            println!("    endpoint:     {}", telemetry.endpoint);
            println!("    service.name: {}", telemetry.service_name);
            println!(
                "    batching:     {} span(s), or every {} ms",
                telemetry.batch_size, telemetry.interval
            );
            // Printed from the configured value rather than from a constant, so an operator can
            // confirm the decision without reading the source. Sampling is the key that decides
            // *what leaves this process*, and a deployment that thinks it is tracing everything
            // while exporting a tenth of it is the mistake this line exists to prevent.
            println!(
                "    sampling:     {} — exports {}",
                telemetry.sample.as_str(),
                match (telemetry.sample, telemetry.sample_ratio) {
                    (volucer_core::config::SampleMode::Ratio, Some(ratio)) =>
                        format!("{ratio} of traces, chosen by the trace id"),
                    _ => sampler_of(telemetry).describe(),
                }
            );
            println!("    timeout:      {} ms per export", telemetry.timeout);
            match &telemetry.metrics {
                Some(metrics) => println!(
                    "    metrics:      pushed every {} ms to /v1/metrics",
                    metrics.interval
                ),
                None => println!("    metrics:      not pushed (traces only)"),
            }
            match &telemetry.logs {
                Some(logs) => println!(
                    "    logs:         exported to /v1/logs — {}, {}",
                    match logs.sample_ratio {
                        Some(ratio) => format!("sample_ratio {ratio}"),
                        None => "all records".to_string(),
                    },
                    match logs.status_min {
                        Some(status) => format!("status_min {status}"),
                        None => "all statuses".to_string(),
                    }
                ),
                None => println!("    logs:         not exported"),
            }
            if !telemetry.headers.is_empty() {
                // Names only. A value here is a credential — the same rule the Redis URLs follow —
                // and printing one would put a secret in a diagnostic an operator pastes into a
                // ticket.
                let names: Vec<&str> = telemetry.headers.keys().map(String::as_str).collect();
                println!("    headers:      {} (values redacted)", names.join(", "));
            }
        }
        None => println!("  telemetry: none (telemetry is unset)"),
    }

    // The call plane. Printed in both cases, for the reason the status block below is: a deployment
    // whose FastCGI application "cannot reach the cache" is a question about whether this listener
    // exists and what each backend was granted, and a report that printed nothing when `[rpc]` was
    // absent would leave the operator unable to tell "not configured" from "not reported".
    match &config.rpc {
        Some(rpc) => {
            println!("  rpc: {}", rpc.listen);
            println!(
                "    idle timeout:     {} s, {} s per call",
                rpc.idle_timeout, rpc.call_timeout
            );
            println!(
                "    connections:      {}",
                match rpc.max_connections {
                    Some(limit) => format!("at most {limit}"),
                    None => "uncapped".to_string(),
                }
            );
            // What each backend may reach, which is the same list its workers get. By name rather
            // than as a count, because "3 services" is not something an operator can compare with a
            // file, and the whole failure mode this line prevents is a grant that disagrees with
            // what the application tries to call.
            for (backend, services) in config.rpc_grants() {
                println!("    {backend}: {}", services.join(", "));
            }
        }
        None if config.serves_rpc() => {
            // Unreachable in a validated configuration — `Config::validate` refuses a grant with no
            // listener — but printed rather than assumed, because `check` also runs against a file
            // that failed validation, and there the line is the explanation.
            println!(
                "  rpc: none, but {} grants services (validation refuses this)",
                config
                    .rpc_grants()
                    .keys()
                    .map(|name| format!("backends.{name}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        None => println!("  rpc: none (no FastCGI application can reach the call plane)"),
    }

    // The status listener and the routes on it that mutate. Printed in both cases rather than only
    // when configured: the *absence* of a mutation surface is the fact an operator auditing this
    // deployment wants, and a report that printed nothing when `workers.reset` was ungranted would
    // leave them unable to tell "not configured" from "not reported".
    match &config.status {
        Some(status) => {
            println!("  status:           {}", status.listen);
            let has = |method: &str| {
                status
                    .allow
                    .as_ref()
                    .is_some_and(|allow| allow.iter().any(|m| m == method))
            };
            // Built from the grant rather than from a table of the eight combinations, because the
            // number of combinations is now three independent bits and a table that enumerated them
            // would be a list to forget a row in. The order is the order an operator learns them.
            let mut served = Vec::new();
            if has("workers.list") {
                served.push("GET /workers");
            }
            if has("workers.reset") {
                served.push("POST /workers/{index}/reset");
            }
            if has("workers.restart") {
                served.push("POST /workers/restart");
            }
            let routes = if served.is_empty() {
                "none ([status] allow is absent, so the routes do not exist)".to_string()
            } else {
                let mut line = if status.basic_auth.is_some() {
                    format!("{} (behind [status.basic_auth])", served.join(" and "))
                } else {
                    format!("{} (no authentication)", served.join(" and "))
                };
                // Worth its own note: the list is how a caller learns an index, so a grant of the
                // reset alone is a route whose documentation cannot be followed.
                if !has("workers.list") && has("workers.reset") {
                    line.push_str(
                        ", and the list that names an index is not served — reset takes the index \
                         from worker order, which is not something an operator should guess",
                    );
                }
                line
            };
            println!("    worker routes:    {routes}");
            println!(
                "    metrics:          {}",
                match &status.metrics {
                    Some(metrics) =>
                        format!("{} on this listener at {}", metrics.path, status.listen),
                    None => "disabled ([status.metrics] is absent)".to_string(),
                }
            );
            println!(
                "    dashboard:        {}",
                match &status.dashboard {
                    Some(dashboard) => format!(
                        "{} on this listener at {}{}",
                        dashboard.path,
                        status.listen,
                        if status.basic_auth.is_some() {
                            " (behind [status.basic_auth])"
                        } else {
                            " (no authentication)"
                        }
                    ),
                    None => "disabled ([status.dashboard] is absent)".to_string(),
                }
            );
            // Hashes stay out of this report, as they do for `[server.basic_auth]`; the user names
            // and the scope are what an operator checks the policy against.
            println!(
                "    basic_auth:       {}",
                match &status.basic_auth {
                    Some(auth) => {
                        let mut line = format!("realm {:?}", auth.realm);
                        if !auth.users.is_empty() {
                            let names: Vec<&str> = auth.users.keys().map(String::as_str).collect();
                            line.push_str(&format!(", users {}", names.join(", ")));
                        }
                        if let Some(file) = &auth.users_file {
                            line.push_str(&format!(", plus {}", file.display()));
                        }
                        if !auth.paths.is_empty() {
                            line.push_str(&format!(", paths {}", auth.paths.join(", ")));
                        }
                        if !auth.except.is_empty() {
                            line.push_str(&format!(", except {}", auth.except.join(", ")));
                        }
                        line
                    }
                    None =>
                        "none (every route is open to whoever can reach the listener)".to_string(),
                }
            );
            println!(
                "    tls:              {}",
                match &status.tls {
                    Some(tls) => format!(
                        "certificate {}, key {}",
                        tls.certificate.display(),
                        tls.key.display()
                    ),
                    None => "off (plain HTTP on this listener)".to_string(),
                }
            );
        }
        None => {
            println!("  status:           (disabled: no /health, no /ready, no /metrics, and no worker routes)")
        }
    }

    println!("  PHP binaries:");
    if found.is_empty() {
        println!("    (none found)");
    }
    for entry in &found {
        let binary = &entry.binary;
        let below_floor = binary.version.as_str() < volucer_server::MINIMUM_PHP_VERSION;
        println!(
            "    {:<4} PHP {} {:<8} {}{}",
            entry.role,
            binary.version,
            binary.flavour(),
            binary.path.display(),
            if below_floor {
                "  (below the worker floor; worker mode needs 8.2+)"
            } else {
                ""
            }
        );
    }

    // Warnings, not errors: every one of these is a normal intermediate state on
    // the way to a working deployment, and refusing to report anything else
    // because the root is not there yet would be the wrong trade.
    let warnings = volucer_core::preflight::inspect_with_front_controller(
        &config,
        &document_root,
        source.path.as_deref(),
        front_controller_flag,
    );
    if !warnings.is_empty() {
        println!("  warnings:");
        for warning in &warnings {
            println!("    - {}", warning.message);
            if let Some(hint) = &warning.hint {
                println!("      {hint}");
            }
        }
    }

    // A package that does not describe itself, checked here because this is the one command whose
    // job is to answer "would this deployment work". The configuration's own warnings can say a
    // module file is missing; only the loader can say the module it found is not the interpreter the
    // manifest claims — which is the failure that installs cleanly and breaks a page later.
    //
    // **An inconsistent package is not a warning.** Every preflight warning above is a legitimate
    // intermediate state on the way to a working deployment; a package whose manifest disagrees with
    // its own binary is not, and reporting it under a closing "configuration OK" would let a CI step
    // that checks the exit code pass a deployment that cannot serve.
    let package_problems = inspect_packages(&config, Some(&config_dir));
    if !package_problems.is_empty() {
        println!("  packages:");
        for problem in &package_problems {
            println!("    - {problem}");
        }
        return Err(ServerError::Misconfigured {
            backend: "package".to_string(),
            reason: format!(
                "{} package problem(s) above; the deployment would start and then answer with an \
                 interpreter nobody chose, or not answer at all",
                package_problems.len()
            ),
        });
    }

    println!("configuration OK");
    Ok(())
}

/// Verify every `embedded_language` package a configuration names.
///
/// Loads each module, so the numbers in a manifest or in `expect_*` are compared against what the
/// binary actually is rather than against each other. Only packages whose manifest is beside the
/// module are verified: a configuration that names a bare `.so` with no `plugin.toml` is a valid
/// deployment, it simply has nothing to cross-check, and inventing a complaint about that would make
/// every hand-assembled install look broken.
#[allow(dead_code)]
fn inspect_packages(config: &volucer_core::Config, config_dir: Option<&Path>) -> Vec<String> {
    let mut problems = Vec::new();
    let base = config_dir.unwrap_or(Path::new("."));
    let mut checked: std::collections::BTreeSet<std::path::PathBuf> =
        std::collections::BTreeSet::new();
    for (name, backend) in &config.backends {
        let module = match backend {
            volucer_core::config::BackendConfig::EmbeddedLanguage(embedded) => {
                match config.engine_settings_for_language(name, embedded) {
                    Ok(settings) => settings.module_path(base),
                    Err(reason) => {
                        problems.push(format!("backends.{name}: {reason}"));
                        continue;
                    }
                }
            }
            volucer_core::config::BackendConfig::EmbeddedPrefork(embedded) => {
                match config.engine_settings_for_prefork(name, embedded) {
                    Ok(settings) => settings.module_path(base),
                    Err(reason) => {
                        problems.push(format!("backends.{name}: {reason}"));
                        continue;
                    }
                }
            }
            _ => continue,
        };
        // A shared `[modules.<name>]` is one package; verify it once rather than once per backend.
        if !checked.insert(module.clone()) {
            continue;
        }
        let Some(dir) = module.parent() else {
            continue;
        };
        // The manifest is optional, and this command must not manufacture an error for a package
        // that never had one. See the doc comment above.
        if !dir.join(volucer_module::MANIFEST_NAME).is_file() {
            continue;
        }
        match volucer_module::verify(dir) {
            Ok(report) => {
                for problem in report.problems {
                    problems.push(format!("backends.{name}: {problem}"));
                }
            }
            Err(err) => problems.push(format!("backends.{name}: {dir:?}: {err}")),
        }
    }
    problems
}

/// One extension list as a comma-separated string, with the leading dots restored.
///
/// A free function because both the static-layer block and the `[reload]` block print one, and a
/// diagnostic that rendered the same list two ways would be the drift this whole file exists to
/// prevent.
fn names(list: &volucer_core::Extensions) -> String {
    list.suffixes().join(", ")
}

/// The cache-control routes `[status] allow` opens, or `None` when it opens none.
///
/// A one-line summary rather than a flag each, because the useful question is "can I purge at all", and the answer
/// that a deployment has no cache routes is the one an operator needs to read before wondering why their `POST`
/// returns 404.
fn granted_cache_routes(config: &volucer_core::config::Config) -> Option<String> {
    let allow = config.status.as_ref()?.allow.as_ref()?;
    let granted: Vec<&str> = allow
        .iter()
        .map(String::as_str)
        .filter(|name| matches!(*name, "cache.read" | "cache.purge" | "cache.ban"))
        .collect();
    if granted.is_empty() {
        return None;
    }
    Some(granted.join(", "))
}

/// A byte bound in the largest unit that divides it, for the cache report.///
/// The same rendering `volucer check` uses for a stream threshold: a bound an operator wrote as
/// `"256MiB"` should be readable back as `256 MiB` rather than as `268435456`, because the number in
/// the file is what they will compare against. The exact integer is printed beside it by
/// [`human_bytes`]'s callers where the precision matters, which for a cache bound it does not.
pub(crate) fn human_bytes(bytes: u64) -> String {
    const UNITS: [(&str, u64); 4] = [
        ("GiB", 1024 * 1024 * 1024),
        ("MiB", 1024 * 1024),
        ("KiB", 1024),
        ("bytes", 1),
    ];
    for (unit, size) in UNITS {
        if bytes >= size && bytes.is_multiple_of(size) {
            return format!("{} {unit}", bytes / size);
        }
    }
    for (unit, size) in UNITS {
        if bytes >= size {
            return format!("{:.1} {unit}", bytes as f64 / size as f64);
        }
    }
    "0 bytes".to_string()
}

/// One backend's `services` list, whichever kind it is.
///
/// A free function because `check` prints this for every kind and the list lives in a different field
/// on each — the same reason [`backend_env_names`] exists rather than a method.
fn services_of(backend: &volucer_core::config::BackendConfig) -> &[String] {
    use volucer_core::config::BackendConfig;
    match backend {
        BackendConfig::Worker(worker) => &worker.services,
        BackendConfig::Attach(attach) => &attach.services,
        BackendConfig::External(external) => &external.services,
        BackendConfig::SpawnCgi(cgi) => &cgi.services,
        BackendConfig::Upstream(upstream) => &upstream.services,
        // Both embedded kinds reach the call plane over `[rpc]`, so their grants are printed like
        // any other backend's.
        BackendConfig::EmbeddedLanguage(embedded) => &embedded.services,
        BackendConfig::EmbeddedPrefork(embedded) => &embedded.services,
    }
}

/// What each `services` entry actually permits, method by method.
///
/// Printed after the raw list whenever the two differ, which is whenever a namespace-wide or
/// storage-wide name was used: `"workers"` is one word covering two methods, and the two are exactly
/// what an operator is deciding about when they write it. A narrow grant expands to itself, so the
/// line is absent and the display stays quiet for the common case.
fn expand_services(services: &[String]) -> Vec<String> {
    use volucer_core::config::{Grant, Method};

    let mut expanded: Vec<String> = Vec::new();
    for service in services {
        let Some(grant) = Grant::parse(service) else {
            expanded.push(service.clone());
            continue;
        };
        match &grant {
            // `"workers"` — every method the namespace has.
            Grant::Namespace { namespace } => {
                let methods: Vec<String> = Method::namespace_wide(namespace)
                    .map(|method| method.name.to_string())
                    .collect();
                if methods.is_empty() {
                    expanded.push(service.clone());
                } else {
                    expanded.extend(methods);
                }
            }
            // `"kv.cache"` — every verb, on that storage. The verbs are shared, so they come from
            // the constant rather than from a per-storage table that does not exist.
            Grant::Storage { storage } => {
                expanded.extend(
                    volucer_core::config::KV_VERBS
                        .iter()
                        .map(|verb| format!("kv.{storage}.{verb}")),
                );
            }
            Grant::Method { .. } | Grant::StorageMethod { .. } => expanded.push(service.clone()),
        }
    }
    // A `services` list cannot repeat a name — validation refuses a duplicate — but an expansion can
    // arrive at one twice, e.g. `["workers", "workers.list"]`.
    expanded.sort();
    expanded.dedup();
    expanded
}

/// The variable names a backend's processes receive: `[server.env]` merged with its own `env`.
///
/// Names only, deliberately. The values are the half that must not be printed — an operator pastes
/// `check` output into a ticket — and the names are the half that answers the question the file
/// cannot: *which* processes inherited the baseline. Sorted, because a `BTreeMap` already is and
/// because a stable order is what makes two runs diffable.
fn backend_env_names(
    server: &volucer_core::config::ServerConfig,
    backend: &volucer_core::config::BackendConfig,
) -> Vec<String> {
    let own = match backend {
        volucer_core::config::BackendConfig::Worker(worker) => &worker.env,
        volucer_core::config::BackendConfig::SpawnCgi(cgi) => &cgi.env,
        volucer_core::config::BackendConfig::Upstream(upstream) => &upstream.env,
        // It runs in *this* process, so it inherits this process's environment and the merge is not
        // hypothetical: an operator's `env` entries really do reach `getenv()` inside the interpreter.
        volucer_core::config::BackendConfig::EmbeddedLanguage(embedded) => &embedded.env,
        volucer_core::config::BackendConfig::EmbeddedPrefork(embedded) => &embedded.env,
        // Neither starts a process here, so neither receives the baseline — see
        // `ServerConfig::env`.
        volucer_core::config::BackendConfig::Attach(_)
        | volucer_core::config::BackendConfig::External(_) => return Vec::new(),
    };
    // Owned rather than borrowed: the merge produces a new map, so a `&str` into it could not
    // outlive this call.
    server.env_for(own).into_keys().collect()
}

/// The `reload` line for an `external` backend or one of its sides.
///
/// **No `{pid}` suffix here, deliberately**: unlike an `upstream` side, volucer did not start this
/// server and has no pid to substitute. A command that named one was already refused by validation, so
/// the sentence says what a roll does instead rather than warning about a key that cannot be written.
fn print_external_reload(reload: Option<&str>, timeout: std::time::Duration, otherwise: &str) {
    match reload.filter(|command| !command.trim().is_empty()) {
        Some(command) => println!(
            "          reload:      {command} (bounded by {} ms; a roll runs this)",
            timeout.as_millis()
        ),
        None => println!("          reload:      none ({otherwise})"),
    }
}

/// Ask an already-running FastCGI server what it says about its own capacity.
///
/// `FCGI_GET_VALUES` is the protocol's own channel for this, and the two PHP servers behave
/// differently enough that the answer is worth printing rather than assuming — measured:
/// a preforking `php-cgi` answers `FCGI_MAX_CONNS=4` for `PHP_FCGI_CHILDREN=4`, and `php-fpm`
/// answers with an empty result even though `fpm_php.c` fills the same variables in.
///
/// **Only called from `check`.** It is a round trip to a socket the operator named, with a
/// short timeout, made once while a human waits. `serve` never calls it: php-fpm only answers
/// after a child has been forked to serve the connection (1.5 s after start on the bench host),
/// so on the accept path this would trade a reliable queue for an unreliable gauge. The two
/// numbers are reported, never acted on.
///
/// **The active side of a pair**, because that is the pool a request reaches. Asking both would be a
/// second round trip for a number an operator can get by switching.
fn print_advertised_capacity(external: &volucer_core::config::ExternalConfig) {
    use std::time::Duration;

    let socket = external
        .socket_of(external.active())
        .unwrap_or(external.socket.as_str());
    let Ok(endpoint) = volucer_fcgi::Endpoint::parse(socket) else {
        return;
    };
    let mut client = match volucer_fcgi::Client::connect(&endpoint, Some(Duration::from_secs(2))) {
        Ok(client) => client,
        // Not a warning: `preflight` already reports an unreachable socket, and `check` is not
        // the place to say it twice in two different ways.
        Err(_) => return,
    };

    let mut reported = Vec::new();
    for name in [&b"FCGI_MAX_CONNS"[..], &b"FCGI_MAX_REQS"[..]] {
        match client.get_values([name]) {
            Ok(values) => {
                for (key, value) in values {
                    if !value.is_empty() {
                        reported.push(format!(
                            "{}={}",
                            String::from_utf8_lossy(&key),
                            String::from_utf8_lossy(&value)
                        ));
                    }
                }
            }
            Err(_) => continue,
        }
    }

    if reported.is_empty() {
        println!(
            "      advertised:        nothing (the server answers GET_VALUES with an empty result)"
        );
    } else {
        println!("      advertised:        {}", reported.join(", "));
    }
}

/// Which sites ask for a password, and who may give one.
///
/// The paths are printed as written and the users as resolved, `users_file` included. A hash is never
/// printed.
fn print_basic_auth(config: &volucer_core::config::Config, sites: &volucer_core::Sites) {
    let tables = site_tables(config, sites, config.server.basic_auth.as_ref(), |site| {
        site.basic_auth.as_ref()
    });
    let protected: Vec<_> = tables
        .into_iter()
        .filter_map(|(site, table)| Some((&site.name, site.basic_auth.as_ref()?, table)))
        .collect();
    if protected.is_empty() {
        println!("  basic auth: none (no password is asked for anywhere)");
        return;
    }

    println!("  basic auth:");
    for (name, auth, table) in protected {
        println!("    {name}: realm {:?}", auth.realm());
        println!(
            "      users:  {}",
            auth.user_names().collect::<Vec<_>>().join(", ")
        );
        println!("      paths:  {}", listed_paths(&table.paths));
        if !table.except.is_empty() {
            println!("      except: {}", table.except.join(", "));
        }
    }
}

/// `[server.tls]`'s client-certificate settings, when any are set.
fn print_client_cert_tls(tls: &volucer_core::config::TlsConfig, config_dir: &std::path::Path) {
    if let Some(client_ca) = &tls.client_ca {
        println!(
            "    client_ca:        {} (presented client certificates are verified against it)",
            resolve_tls_path(client_ca, config_dir).display()
        );
        println!(
            "    require_client_cert: {}",
            if tls.require_client_cert {
                "true (a handshake without a verified certificate fails)"
            } else {
                "false (a certificate is verified when offered, not required)"
            }
        );
    }
}

/// Which sites ask an external auth service, where it is and which paths are checked.
fn print_forward_auth(config: &volucer_core::config::Config, sites: &volucer_core::Sites) {
    let tables = site_tables(config, sites, config.server.forward_auth.as_ref(), |site| {
        site.forward_auth.as_ref()
    });
    let checked: Vec<_> = tables
        .into_iter()
        .filter_map(|(site, table)| Some((&site.name, site.forward_auth.as_ref()?, table)))
        .collect();
    if checked.is_empty() {
        println!("  forward auth: none (no external auth service is asked)");
        return;
    }

    println!("  forward auth:");
    for (name, auth, table) in checked {
        let origin = match auth.origin() {
            volucer_core::config::OriginSpec::Network {
                scheme, host, port, ..
            } => format!("{scheme}://{host}:{port}"),
            #[cfg(unix)]
            volucer_core::config::OriginSpec::Socket { path, .. } => {
                format!("unix:{}", path.display())
            }
        };
        println!("    {name}: {origin}{}", auth.path());
        println!("      timeout:  {} ms", auth.timeout().as_millis());
        println!("      paths:    {}", listed_paths(&table.paths));
        if !table.except.is_empty() {
            println!("      except:   {}", table.except.join(", "));
        }
        if !auth.copy_headers().is_empty() {
            println!("      copy_headers: {}", auth.copy_headers().join(", "));
        }
        if let Some(user) = auth.user_header() {
            println!("      user_header:  {user}");
        }
    }
}

/// Which addresses each site admits to which paths.
fn print_path_access(config: &volucer_core::config::Config, sites: &volucer_core::Sites) {
    let tables = site_tables(config, sites, config.server.path_access.as_ref(), |site| {
        site.path_access.as_ref()
    });
    if tables.is_empty() {
        println!("  path access: none (no path is restricted by address)");
        return;
    }

    println!("  path access:");
    for (site, table) in tables {
        println!("    {}:", site.name);
        for rule in &table.rules {
            println!("      {} {}", rule.action, rule.range);
        }
        println!("      otherwise: {}", table.default);
        println!("      satisfy:   {}", table.satisfy);
        println!("      paths:     {}", listed_paths(&table.paths));
        if !table.except.is_empty() {
            println!("      except:    {}", table.except.join(", "));
        }
    }
}

/// Every site with the table it serves under, for a key that `[server]` gives and a site replaces
/// or turns off.
fn site_tables<'a, T>(
    config: &'a volucer_core::config::Config,
    sites: &'a volucer_core::Sites,
    server: Option<&'a volucer_core::config::TableOrOff<T>>,
    own: impl Fn(
        &'a volucer_core::config::SiteConfig,
    ) -> Option<&'a volucer_core::config::TableOrOff<T>>,
) -> Vec<(&'a volucer_core::ResolvedSite, &'a T)> {
    use volucer_core::config::TableOrOff;

    let default = std::iter::once((sites.default_site(), server));
    let named = sites.named().iter().map(|(name, site)| {
        let own = config.sites.get(name).and_then(&own);
        (site, own.or(server))
    });
    default
        .chain(named)
        .filter_map(|(site, setting)| match setting {
            Some(TableOrOff::Table(table)) => Some((site, &**table)),
            _ => None,
        })
        .collect()
}

fn listed_paths(paths: &[String]) -> String {
    if paths.is_empty() {
        "every path".to_string()
    } else {
        paths.join(", ")
    }
}

/// Print an ACME authority line, with the production warning only for the Let's Encrypt production
/// endpoint — a custom directory is not Let's Encrypt and carries a different CA's rate limits,
/// which this server does not know.
/// Whether a cache directory holds any certificate this deployment could have issued: either
/// `rustls-acme`'s `cached_cert_` files or the DNS-01 driver's `dns01-cert-` files.
fn has_cached_certificate(cache: &Path) -> bool {
    std::fs::read_dir(cache)
        .map(|entries| {
            entries.filter_map(Result::ok).any(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with("cached_cert_") || name.starts_with("dns01-cert-")
            })
        })
        .unwrap_or(false)
}

/// Print the resolved DNS-01 hook and EAB settings for a challenge, marking inherited values.
///
/// Only shown for `dns-01`: beside `tls-alpn-01` neither exists (validation refuses them), and
/// printing two "(none)" lines for the ordinary deployment would bury the values that matter.
/// The EAB key itself is never printed — only the `kid`, and the key file's path or that the key
/// is inline.
fn print_acme_challenge(
    challenge: volucer_core::config::AcmeChallenge,
    hook: Option<&volucer_core::config::DnsHookConfig>,
    hook_inherited: bool,
    eab: Option<&volucer_core::config::EabConfig>,
    eab_inherited: bool,
    config_dir: &Path,
) {
    if !challenge.is_dns01() {
        return;
    }
    match hook {
        Some(hook) => {
            println!(
                "    dns_hook:         {}{}",
                hook.command,
                if hook_inherited { " (inherited)" } else { "" }
            );
            println!("    dns_hook timeout: {}", hook.timeout);
        }
        None => println!("    dns_hook:         (missing)"),
    }
    match eab {
        Some(eab) => {
            println!(
                "    eab kid:          {}{}",
                eab.kid,
                if eab_inherited { " (inherited)" } else { "" }
            );
            match &eab.hmac_key_file {
                Some(path) => println!(
                    "    eab key file:     {}",
                    resolve_tls_path(path, config_dir).display()
                ),
                None => println!("    eab key:          (inline, redacted)"),
            }
        }
        None => println!("    eab:              (none)"),
    }
}

fn print_acme_authority(authority: &volucer_core::config::ResolvedAcmeAuthority) {
    match authority {
        volucer_core::config::ResolvedAcmeAuthority::Named(named) => {
            println!("    authority:        {}", named.as_str());
            if *named == volucer_core::config::Authority::Production {
                println!("      PRODUCTION:     real certificates, against per-week rate limits");
            }
        }
        volucer_core::config::ResolvedAcmeAuthority::Directory(directory) => {
            println!("    authority:        custom ACME directory");
            println!("    directory:        {directory}");
        }
    }
}
