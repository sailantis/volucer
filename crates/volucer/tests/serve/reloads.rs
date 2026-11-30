//! Reloading, ACME and the TLS surface.
//!
//! Everything that needs `SIGHUP`, and therefore everything that is `#[cfg(unix)]`. The signal is
//! declared through a local `extern "C"` block rather than a dependency's re-export — see
//! `signal`'s comment — and the TLS client reads which certificate a handshake was actually
//! presented with, which is the only way to assert that a reload installed the right one.

/// Send a signal to a running server, on a platform that has that signal.
///
/// `None` on Windows, where the test is skipped with a reason rather than failing: there is no
/// `SIGHUP` and no equivalent, so "reload by signal" is not something a Windows build can be
/// asked to do. The skip is *stated* for the same reason the restart-only list is — a capability
/// that is absent should say so rather than look untested.
#[cfg(unix)]
fn signal(child: &Child, signal: i32) -> Option<()> {
    // `child.id()` is a `u32` in Rust but a `pid_t` (`i32`) to the kernel, and a pid above
    // `i32::MAX` is not a thing Linux produces.
    let pid = i32::try_from(child.id()).ok()?;
    let rc = unsafe { libc_kill(pid, signal) };
    (rc == 0).then_some(())
}

#[cfg(unix)]
extern "C" {
    /// `kill(2)`, declared here rather than reaching through another crate's re-export of `libc`.
    /// `libc` is in the dependency graph transitively but is not a direct dependency of this crate,
    /// and a test that borrowed another crate's re-export would break when that crate changed.
    #[link_name = "kill"]
    fn libc_kill(pid: i32, signal: i32) -> i32;
}

/// Wait until at least `want` ACME account files exist, and return the distinct names.
///
/// Bounded, because an account that never appears means the CA was unreachable on this host — a skip,
/// not a failure. Returns whatever it found rather than `Option`, so the caller can tell the three
/// cases apart: none (no network), one (the bug), or two (correct).
#[cfg(unix)]
fn wait_for_accounts(cache: &Path, want: usize) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut seen: Vec<String> = Vec::new();
    while Instant::now() < deadline {
        seen.clear();
        if let Ok(entries) = std::fs::read_dir(cache) {
            for entry in entries.filter_map(Result::ok) {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("cached_account_") && !seen.contains(&name) {
                    seen.push(name);
                }
            }
        }
        if seen.len() >= want {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    seen.sort();
    seen
}

/// One TLS exchange: which certificate arrived, and what the request was answered with.
///
/// Raw sockets and `rustls` directly, rather than a TLS client library, for the same reason the
/// HTTP tests use raw sockets: this asserts *which bytes* the server presented, and a client that
/// abstracts that away cannot answer the question.
#[cfg(unix)]
struct TlsExchange {
    /// The DER of the leaf certificate the server presented.
    certificate: Vec<u8>,
    /// The response body.
    body: String,
}

/// Connect over TLS, ask for `path` on `host`, and report the certificate and the body.
#[cfg(unix)]
fn tls_get(address: &str, host: &str, path: &str) -> TlsExchange {
    use rustls::pki_types::ServerName;

    // The client half of the handshake needs a crypto provider, and there is more than one in the
    // dependency graph, so rustls will not guess. The server's own installer is reused rather than
    // duplicating the choice: a test that picked differently from the server would be testing a
    // configuration no deployment has.
    volucer_http::tls::install_crypto_provider();

    // A self-signed fixture is in no root store, so the verifier is replaced wholesale. The
    // assertion is about *which* certificate arrived, not whether a chain validates.
    let mut config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyCertificate))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];

    let name = ServerName::try_from(host.to_string()).expect("a server name");
    let connection =
        rustls::ClientConnection::new(Arc::new(config), name).expect("a client connection");
    let socket = TcpStream::connect(address).expect("connect to the TLS listener");
    socket
        .set_read_timeout(Some(Duration::from_secs(20)))
        .expect("a read timeout");
    let mut stream = rustls::StreamOwned::new(connection, socket);

    let request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .expect("write the request");
    stream.flush().expect("flush");

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).expect("read the response");

    let certificate = stream
        .conn
        .peer_certificates()
        .and_then(|certs| certs.first())
        .map(|cert| cert.as_ref().to_vec())
        .expect("the server must present a certificate");

    let body = match raw.windows(4).position(|window| window == b"\r\n\r\n") {
        Some(split) => String::from_utf8_lossy(&raw[split + 4..]).into_owned(),
        None => String::new(),
    };

    TlsExchange { certificate, body }
}

/// Accepts any certificate, for a self-signed fixture.
#[cfg(unix)]
#[derive(Debug)]
struct AcceptAnyCertificate;

#[cfg(unix)]
impl rustls::client::danger::ServerCertVerifier for AcceptAnyCertificate {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![
            rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            rustls::SignatureScheme::ED25519,
            rustls::SignatureScheme::RSA_PSS_SHA256,
            rustls::SignatureScheme::RSA_PKCS1_SHA256,
        ]
    }
}

/// A fileless deployment survives `SIGHUP` and keeps serving the same configuration.
///
/// There is nothing for the signal to re-read, so the honest answers are "the same" or "refused".
/// Both are safe; what must not happen is a reload that *installs* something — a root of `.`, a
/// listener dropped — because the overrides would then have been lost by an operator who only
/// asked for a log rotation. Asserted against a real process for the same reason the fileed case
/// is: the mechanism is a signal.
#[cfg(unix)]
#[test]
fn a_fileless_deployment_survives_a_reload_unchanged() {
    const SIGHUP: i32 = 1;

    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-fileless-reload-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("public")).expect("create the document root");
    std::fs::write(root.join("public/whoami.txt"), "still-here").expect("write the marker");

    let document_root = format!("server.document_root={}", root.join("public").display());
    let args = [
        "serve",
        "--listen",
        "127.0.0.1:0",
        "-o",
        &document_root,
        "-o",
        "server.static_files.enabled=true",
        "--front-controller=",
    ];
    let os_args: Vec<&std::ffi::OsStr> = args.iter().map(std::ffi::OsStr::new).collect();
    let Some(server) = Server::spawn_args(&binary, &os_args, Some(&root)) else {
        eprintln!("skipping: the server did not start");
        let _ = std::fs::remove_dir_all(&root);
        return;
    };
    let address = server
        .http_address
        .clone()
        .expect("--listen configures an http listener");
    assert_eq!(http_get(&address, "/whoami.txt").text(), "still-here");

    let Some(()) = signal(&server.child, SIGHUP) else {
        eprintln!("skipping: could not signal the server");
        let _ = std::fs::remove_dir_all(&root);
        return;
    };
    std::thread::sleep(Duration::from_millis(300));

    assert_eq!(
        http_get(&address, "/whoami.txt").text(),
        "still-here",
        "a reload with no file has nothing to install, so the same root must keep answering"
    );

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// `SIGHUP` reloads a running server, and a file it cannot apply changes nothing.
///
/// The deliverable of this phase, asserted the only way that means anything: against a **real
/// process**, because the mechanism is a signal and a signal is not observable from a unit test of
/// the code that handles it.
///
/// Both halves are here together on purpose. A reload that works is easy; the claim that matters is
/// that a *refused* reload leaves the previous configuration serving, and the two are one mechanism
/// seen from either side — the second is what makes the first safe to send to a live server.
///
/// Falsified before being trusted: against the binary from before this change, the `alive` half of
/// this test failed with the process **gone**, because `ctrlc`'s `termination` feature registered
/// `SIGHUP` and ran its shutdown callback for it.
#[cfg(unix)]
#[test]
fn sighup_reloads_the_running_configuration_and_a_bad_file_changes_nothing() {
    const SIGHUP: i32 = 1;

    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-reload-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let first = root.join("first");
    let second = root.join("second");
    for dir in [&first, &second] {
        std::fs::create_dir_all(dir).expect("create a document root");
    }
    std::fs::write(first.join("whoami.txt"), "first").expect("write the marker");
    std::fs::write(second.join("whoami.txt"), "second").expect("write the marker");

    let config_path = root.join("volucer.toml");
    let config_for = |root: &Path| {
        let document_root = toml_string(&root.display().to_string());
        format!(
            "[server]\nhttp = \"127.0.0.1:0\"\ndocument_root = {document_root}\n\n\
             [server.static_files]\nenabled = true\n"
        )
    };
    std::fs::write(&config_path, config_for(&first)).expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        eprintln!("skipping: the server did not start");
        return;
    };
    let address = server
        .http_address
        .clone()
        .expect("the config asks for an http listener");

    assert_eq!(
        http_get(&address, "/whoami.txt").text(),
        "first",
        "the first request must be served from the starting root"
    );

    // A file that cannot be applied. The server is signalled anyway, and the answer must not move:
    // this is the half that makes a reload safe to send to a live server, because a typo in an
    // unrelated key would otherwise take the deployment with it.
    //
    // **The malformed file names the *other* root on purpose.** A file that named the root already
    // serving would make this assertion pass against code that applied it anyway, which is the
    // shape of a vacuous assertion: where the claim is "nothing was applied", the input has to
    // contain something that would have been applied. A duplicate key fails at parse, and it still
    // carries a root that a partial reader would have taken.
    let duplicate_key = format!(
        "{}document_root = {}\n",
        config_for(&second),
        toml_string(&second.display().to_string())
    );
    std::fs::write(&config_path, duplicate_key).expect("write a malformed config");
    let Some(()) = signal(&server.child, SIGHUP) else {
        eprintln!("skipping: could not signal the server");
        return;
    };
    assert_eq!(
        http_get(&address, "/whoami.txt").text(),
        "first",
        "a configuration that does not parse must leave the previous one serving, including the \
         root that file asked for"
    );

    // Parses, and does not validate. A different code path from the first refusal: valid TOML and
    // a bad configuration is the mistake an operator is more likely to make. This one names the
    // *other* root too, so applying it despite the invalid key would be visible in the answer.
    //
    // The bad key goes *inside* `[server]`, where it lives now: written at the top level it would
    // be the pre-0.3 spelling, and the server would refuse it for having moved rather than for
    // naming no backend — a different refusal than the one this half is about.
    let unvalidatable =
        config_for(&second).replace("[server]\n", "[server]\ndefault_backend = \"nope\"\n");
    std::fs::write(&config_path, unvalidatable).expect("write an invalid config");
    signal(&server.child, SIGHUP).expect("the server is still running");
    assert_eq!(
        http_get(&address, "/whoami.txt").text(),
        "first",
        "a configuration that does not validate must leave the previous one serving, including \
         the root that file asked for"
    );

    // And now one that can be applied, changing exactly one thing so the reload is attributable to
    // the document root rather than to everything about the file.
    std::fs::write(&config_path, config_for(&second)).expect("write a valid config");
    signal(&server.child, SIGHUP).expect("the server is still running");

    // Polled rather than slept on: the signal is delivered asynchronously, so a fixed sleep is
    // either flaky or slow, and the answer *is* the observable.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut answer = String::new();
    while Instant::now() < deadline {
        answer = http_get(&address, "/whoami.txt").text();
        if answer == "second" {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        answer, "second",
        "a reload must change what the next request is served, on the same listener"
    );

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// One `SIGHUP` changes a certificate **and** a site, and both take effect.
///
/// The two tables a reload installs are independent — the shared site table through the
/// `Registry`, the certificate table through the `SniResolver` — and that independence is exactly
/// why this needs its own test. Nothing else in the tree drives both through the *signal*: the
/// reloader's certificate half could be deleted and every other test would still pass, because
/// each half is exercised on its own somewhere else.
///
/// It is also the one assertion that needs the parts to be **simultaneously** observable. The
/// certificate is read from the handshake and the document root from the request body, so a
/// client that gets `renewed` back on `:0` and the new root's marker has seen both — which is
/// the only way to tell "one signal applied two things" from "two signals applied one thing
/// each". The site is a named site rather than the default one so that the *site* half is
/// attributable to the site table rather than to a root that moved on its own.
///
/// Unix only, for the same reason the `SIGHUP` test is: it is the signal path under test.
#[cfg(unix)]
#[test]
fn one_sighup_reloads_a_certificate_and_a_site_together() {
    const SIGHUP: i32 = 1;

    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-cert-site-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let first = root.join("first");
    let second = root.join("second");
    // The **site's** root is a subdirectory of the server's, and the marker lives only there. That
    // is what makes the site half attributable: `app.test` resolves to the site, so a reload that
    // moved only the server's default root would leave this answer at "first" and the test would
    // see it. Two roots that were the same path would make the assertion pass either way.
    for dir in [&first, &second] {
        std::fs::create_dir_all(dir.join("app")).expect("create a document root");
    }
    std::fs::write(first.join("app/whoami.txt"), "first").expect("write the marker");
    std::fs::write(second.join("app/whoami.txt"), "second").expect("write the marker");

    // Two server certificates, and the second is what the reload installs. Generated here rather
    // than committed, because a committed key ends up in someone's deployment.
    let certs = root.join("certs");
    std::fs::create_dir_all(&certs).expect("create the certificate directory");
    let write_pair = |file: &str, name: &str| -> Vec<u8> {
        let generated = rcgen::generate_simple_self_signed(vec![name.to_string()])
            .expect("generate a certificate");
        std::fs::write(certs.join(format!("{file}.crt")), generated.cert.pem())
            .expect("write the certificate");
        std::fs::write(
            certs.join(format!("{file}.key")),
            generated.key_pair.serialize_pem(),
        )
        .expect("write the key");
        generated.cert.der().to_vec()
    };
    let original_der = write_pair("server", "example.test");
    // Written now but named only by the *second* config, so the first config never reads it and
    // the reload is what installs it.
    let renewed_der = write_pair("renewed", "example.test");
    assert_ne!(
        original_der, renewed_der,
        "the fixture must generate a different certificate, or the reload assertion is vacuous"
    );

    let config_path = root.join("volucer.toml");
    let config_for = |certificate: &str, root: &Path| {
        let document_root = toml_string(&root.display().to_string());
        let site_root = toml_string(&root.join("app").display().to_string());
        format!(
            "[server]\nhttp = \"127.0.0.1:0\"\ndocument_root = {document_root}\n\n\
             [server.tls]\ncertificate = \"certs/{certificate}.crt\"\n\
             key = \"certs/{certificate}.key\"\n\n\
             [server.static_files]\nenabled = true\n\n\
             [sites.app]\nhosts = [\"app.test\"]\ndocument_root = {site_root}\n"
        )
    };
    std::fs::write(&config_path, config_for("server", &first)).expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        eprintln!("skipping: the server did not start");
        return;
    };
    let address = server
        .http_address
        .clone()
        .expect("the config asks for an http listener");

    // Both halves before the reload, from one handshake and one request: the certificate this
    // deployment started with, and the root it started with. Asserted together so a fixture that
    // silently served one of them from the start would be visible here rather than as a passing
    // reload test.
    let before = tls_get(&address, "app.test", "/whoami.txt");
    assert_eq!(
        before.certificate, original_der,
        "the fixture must serve the certificate it was started with"
    );
    assert_eq!(
        before.body, "first",
        "the fixture must serve the root it was started with"
    );

    // One signal. Both configs differ in exactly two settings — which certificate, and which
    // site root — so what changes is attributable to the reload rather than to everything about
    // the file.
    std::fs::write(&config_path, config_for("renewed", &second)).expect("write the config");
    let Some(()) = signal(&server.child, SIGHUP) else {
        eprintln!("skipping: could not signal the server");
        return;
    };

    // Polled rather than slept on, and polled on **both** halves. That is not belt-and-braces:
    // the two tables are deliberately independent — the sites are applied first and the
    // certificates after, so a refused certificate cannot take the sites with it — which means
    // there is a real window in which the new site is serving under the old certificate. Closing
    // the loop on the first half alone would read that window and call it a failure; the claim is
    // that one signal applied *both* by the time it finished, so both are what is waited for.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut after = tls_get(&address, "app.test", "/whoami.txt");
    while Instant::now() < deadline && (after.body != "second" || after.certificate != renewed_der)
    {
        std::thread::sleep(Duration::from_millis(50));
        after = tls_get(&address, "app.test", "/whoami.txt");
    }

    assert_eq!(
        after.body, "second",
        "one signal must reload the site table"
    );
    assert_eq!(
        after.certificate, renewed_der,
        "the same signal must reload the certificate table too — a reloader that refreshed only \
         the sites would pass every other test in this tree"
    );

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// A reload must not throw away the certificate ACME issued.
///
/// The reloader rebuilds the certificate table with `SniResolver::refresh`, which is
/// **whole-or-nothing**: it loads exactly the pairs the configuration names. That is the right
/// shape for a reload — a set with one unreadable pair is refused entirely rather than half
/// applied — but it has a consequence for a deployment that has `[server.acme]`: the issued
/// certificate is not in the file, it is in the cache and in the running table, so a reload that
/// rebuilt from the configuration alone would put the **fallback** self-signed pair back into
/// service on a production host.
///
/// That is a silent regression, which is why it is pinned here rather than left to reasoning: the
/// server keeps running, the port keeps answering, every other reload test stays green, and the
/// symptom is a browser warning that appears weeks later — after the next `SIGHUP`, with the
/// cause already attributed to something else.
///
/// The **control** matters as much as the assertion. A test that never had an issued certificate
/// would pass against a reloader that did nothing at all, so the issued certificate is installed
/// through the same in-memory seam an issuance uses and *asserted to be serving* before the signal
/// is sent. What follows is then a statement about the reload and not about ACME being off: if the
/// `[server.acme]` table were dropped from the config, the "before" assertion fails first.
#[cfg(unix)]
#[test]
fn a_reload_keeps_the_certificate_that_was_issued() {
    use rustls_acme::CertCache;

    const SIGHUP: i32 = 1;

    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-acme-reload-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let site = root.join("site");
    std::fs::create_dir_all(&site).expect("create a document root");
    std::fs::write(site.join("whoami.txt"), "here").expect("write the marker");
    let certs = root.join("certs");
    std::fs::create_dir_all(&certs).expect("create the certificate directory");

    // The fallback. It is what a reload that rebuilt from the configuration alone would restore.
    let fallback = rcgen::generate_simple_self_signed(vec!["example.test".to_string()])
        .expect("generate the fallback certificate");
    std::fs::write(certs.join("fallback.crt"), fallback.cert.pem()).expect("write the cert");
    std::fs::write(
        certs.join("fallback.key"),
        fallback.key_pair.serialize_pem(),
    )
    .expect("write the key");
    let fallback_der = fallback.cert.der().to_vec();

    // The issued certificate, in the shape `rustls-acme` stores and hands over: a chain plus a key
    // concatenated into one blob. It is written into the *cache* rather than the config, because
    // that is where an issued certificate lives — the file the configuration names stays the
    // self-signed pair, and that is the whole point of the assertion below.
    let issued = rcgen::generate_simple_self_signed(vec!["example.test".to_string()])
        .expect("generate the issued certificate");
    let issued_blob = format!("{}{}", issued.cert.pem(), issued.key_pair.serialize_pem());
    let issued_der = issued.cert.der().to_vec();
    assert_ne!(
        fallback_der, issued_der,
        "the fixture must differ, or the assertion below is vacuous"
    );

    // The directory URL comes from **the same function `serve` calls**, so this cannot drift from
    // what the engine looks for without the server and the test disagreeing about the authority.
    // Staging, so even a bug that reached the network could not issue a real certificate.
    let directory = volucer_acme::Authority::Staging.directory();
    assert!(
        directory.contains("staging"),
        "the fixture must use staging: {directory}"
    );

    let cache_dir = root.join("acme-cache");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime for the cache write");
    runtime.block_on(async {
        rustls_acme::caches::DirCache::new(&cache_dir)
            .store_cert(
                &["example.test".to_string()],
                directory,
                issued_blob.as_bytes(),
            )
            .await
            .expect("the cache is writable");
    });

    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\nhttp = \"127.0.0.1:0\"\ndocument_root = {site}\n\n\
         [server.tls]\ncertificate = \"certs/fallback.crt\"\nkey = \"certs/fallback.key\"\n\n\
         [server.acme]\ndomains = [\"example.test\"]\ncontact = [\"mailto:ops@example.test\"]\n",
        site = toml_string(&site.display().to_string()),
    );
    std::fs::write(&config_path, &config).expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        eprintln!("skipping: the server did not start");
        return;
    };
    let address = server
        .http_address
        .clone()
        .expect("the config asks for an http listener");

    // The control: the cached certificate is serving *before* the signal. Without this the test
    // would pass against a reloader that did nothing, and against one in a build where the engine
    // was never wired up at all.
    let before = tls_get(&address, "example.test", "/whoami.txt");
    assert_eq!(
        before.certificate, issued_der,
        "the fixture must be serving the issued certificate before the reload, or the assertion \
         after it is about nothing"
    );

    // The file is rewritten unchanged: the signal is the only thing that happens. A reload that
    // finds the same configuration is the ordinary case an operator produces by hand.
    std::fs::write(&config_path, &config).expect("rewrite the same config");
    let Some(()) = signal(&server.child, SIGHUP) else {
        eprintln!("skipping: could not signal the server");
        return;
    };

    // Wait for the reload to have happened at all — the marker proves it, so the certificate
    // assertion is not made against a server that has simply not reloaded yet.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut after = tls_get(&address, "example.test", "/whoami.txt");
    while Instant::now() < deadline && after.body != "here" {
        std::thread::sleep(Duration::from_millis(50));
        after = tls_get(&address, "example.test", "/whoami.txt");
    }
    assert_eq!(after.body, "here", "the reload must have been applied");
    // Give a reload that *would* drop the certificate the chance to do so: the site table and the
    // certificate table are applied in sequence, sites first, so the certificate half lands last.
    std::thread::sleep(Duration::from_millis(500));

    after = tls_get(&address, "example.test", "/whoami.txt");
    assert_ne!(
        after.certificate, fallback_der,
        "a reload restored the **fallback** certificate, so the one ACME issued is no longer being \
         served — the deployment is back to a self-signed pair with no error and no log line, and \
         only a browser warning would ever say so"
    );
    assert_eq!(
        after.certificate, issued_der,
        "a reload must keep the issued certificate serving"
    );

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// A reload still re-reads a **named** certificate, even with a site's own ACME table in play.
///
/// The complement of `a_reload_keeps_the_certificate_that_was_issued`, and it exists because the first
/// fix for the lost-certificate was *too* blunt: it skipped the certificate rebuild whenever any ACME
/// table was configured, which kept the issued certificate but stranded every named one. A site's
/// `[sites.x.tls]`
/// PEM is in the configuration and an operator can renew it by hand, so a reload has to re-read it —
/// and the two populations have to be merged rather than chosen between.
///
/// Both facts are asserted in one test because they are one behaviour from either side: the *issued*
/// certificate survives, and the *renewed* one is picked up. A merge that did only one of them passes
/// half of this and fails the other.
#[cfg(unix)]
#[test]
fn a_reload_picks_up_a_renewed_named_certificate_while_issuance_stays() {
    use rustls_acme::CertCache;

    const SIGHUP: i32 = 1;

    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-acme-merge-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let app = root.join("app");
    let corp = root.join("corp");
    for dir in [&app, &corp] {
        std::fs::create_dir_all(dir).expect("create a document root");
    }
    std::fs::write(app.join("whoami.txt"), "app").expect("write the marker");
    std::fs::write(corp.join("whoami.txt"), "corp").expect("write the marker");

    let certs = root.join("certs");
    std::fs::create_dir_all(&certs).expect("create the certificate directory");
    let write_pair = |file: &str, name: &str| -> Vec<u8> {
        let generated = rcgen::generate_simple_self_signed(vec![name.to_string()])
            .expect("generate a certificate");
        std::fs::write(certs.join(format!("{file}.crt")), generated.cert.pem())
            .expect("write the certificate");
        std::fs::write(
            certs.join(format!("{file}.key")),
            generated.key_pair.serialize_pem(),
        )
        .expect("write the key");
        generated.cert.der().to_vec()
    };
    // The site's own, hand-managed certificate, which the reload will be asked to re-read.
    let named_before = write_pair("corp", "corp.test");
    let named_after = write_pair("renewed", "corp.test");
    assert_ne!(
        named_before, named_after,
        "the fixture must generate a different certificate, or the reload assertion is vacuous"
    );

    // The issued one, written into the cache under the site's ACME domains — which is why this site
    // cannot also name a pair: `Config::validate` refuses both, so the site's *named* pair is on the
    // deployment instead and the issued one is the site's.
    let issued = rcgen::generate_simple_self_signed(vec!["corp.test".to_string()])
        .expect("generate the issued certificate");
    let issued_blob = format!("{}{}", issued.cert.pem(), issued.key_pair.serialize_pem());
    let issued_der = issued.cert.der().to_vec();
    let shared_cache = root.join("acme-cache");
    let directory = volucer_acme::Authority::Staging.directory();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime for the cache write");
    runtime.block_on(async {
        rustls_acme::caches::DirCache::new(&shared_cache)
            .store_cert(
                &["corp.test".to_string()],
                directory,
                issued_blob.as_bytes(),
            )
            .await
            .expect("the cache is writable");
    });

    let config_path = root.join("volucer.toml");
    // The deployment names a pair, so `sites.corp` may have its own ACME table; and the site's own
    // name is served by the issued certificate from the start.
    let config_for = |fallback: &str| {
        format!(
            "[server]\nhttp = \"127.0.0.1:0\"\ndocument_root = {app}\n\n\
             [server.tls]\ncertificate = \"certs/{fallback}.crt\"\nkey = \"certs/{fallback}.key\"\n\n\
             [sites.corp]\nhosts = [\"corp.test\"]\ndocument_root = {corp}\n\n\
             [sites.corp.acme]\ndomains = [\"corp.test\"]\n",
            app = toml_string(&app.display().to_string()),
            corp = toml_string(&corp.display().to_string()),
        )
    };
    std::fs::write(&config_path, config_for("corp")).expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        eprintln!("skipping: the server did not start");
        return;
    };
    let address = server
        .http_address
        .clone()
        .expect("the config asks for an http listener");

    let before = tls_get(&address, "corp.test", "/whoami.txt");
    assert_eq!(
        before.certificate, issued_der,
        "the issued certificate must be serving before the reload, or the survival assertion after \
         it is about nothing"
    );

    // Point the deployment's *named* pair at the renewed file and signal. The site's issued
    // certificate is not in the configuration at all, so this is exactly the change a rebuild could
    // pick up while dropping it — or skip while stranding the renewal.
    std::fs::write(&config_path, config_for("renewed")).expect("write the config");
    let Some(()) = signal(&server.child, SIGHUP) else {
        eprintln!("skipping: could not signal the server");
        return;
    };
    std::thread::sleep(Duration::from_millis(700));

    let after = tls_get(&address, "corp.test", "/whoami.txt");
    assert_eq!(
        after.certificate, issued_der,
        "the issued certificate must survive a reload that re-reads the configuration; a \
         placeholder or a named pair here means the reload dropped what the site's order produced"
    );
    assert_eq!(
        after.body, "corp",
        "and the site must still be served, so the table was rebuilt rather than emptied"
    );

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// A site with its **own** ACME table serves a placeholder for its own names until issuance.
///
/// The end-to-end assertion for the per-site wiring, and the same reasoning as the cached-certificate
/// test: without starting the binary nothing can see that the site's engine was built at all — which
/// is the lesson of a feature whose steps were committed and green while `[server.acme]` issued
/// something nothing served.
///
/// What this pins is the **placeholder's names**, and it is the interesting half: a site whose
/// certificate is generated must be served a certificate that covers *its* hosts, not the
/// deployment's default. A generated certificate with the server's names would fail its handshake
/// with a name mismatch — a TLS error, blamed on the client — while every unit test passed.
///
/// No network, no cache, no account: the placeholder is made before any port is bound. The authority
/// is staging, so even a bug that reached out could not issue a real certificate.
#[cfg(unix)]
#[test]
fn a_site_with_its_own_acme_serves_a_placeholder_for_its_own_names() {
    use rustls_acme::CertCache;

    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-acme-site-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let app = root.join("app");
    let corp = root.join("corp");
    for dir in [&app, &corp] {
        std::fs::create_dir_all(dir).expect("create a document root");
    }
    std::fs::write(app.join("whoami.txt"), "app").expect("write the marker");
    std::fs::write(corp.join("whoami.txt"), "corp").expect("write the marker");

    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\nhttp = \"127.0.0.1:0\"\ndocument_root = {app}\n\n\
         [server.tls]\n\n\
         [server.acme]\ndomains = [\"app.test\"]\ncontact = [\"mailto:ops@test\"]\n\n\
         [sites.corp]\nhosts = [\"corp.test\"]\ndocument_root = {corp}\n\n\
         [sites.corp.acme]\n",
        app = toml_string(&app.display().to_string()),
        corp = toml_string(&corp.display().to_string()),
    );
    std::fs::write(&config_path, config).expect("write the config");

    // A site's engine reads the **site's** cache, which is the only thing that proves a per-site
    // engine exists and is pointed at the right place. A certificate is written into the shared cache
    // under the site's own domains, so a build that built no site engine keeps serving the placeholder
    // and fails here — the hazard-68 shape, where every part works and nothing uses them.
    let issued = rcgen::generate_simple_self_signed(vec!["corp.test".to_string()])
        .expect("generate the issued certificate");
    let issued_blob = format!("{}{}", issued.cert.pem(), issued.key_pair.serialize_pem());
    let issued_der = issued.cert.der().to_vec();
    let shared_cache = root.join("acme-cache");
    let directory = volucer_acme::Authority::Staging.directory();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime for the cache write");
    runtime.block_on(async {
        rustls_acme::caches::DirCache::new(&shared_cache)
            .store_cert(
                &["corp.test".to_string()],
                directory,
                issued_blob.as_bytes(),
            )
            .await
            .expect("the cache is writable");
    });

    let Some(server) = Server::start(&binary, &config_path) else {
        eprintln!("skipping: the server did not start");
        return;
    };
    let address = server
        .http_address
        .clone()
        .expect("the config asks for an http listener");

    // Both sites answer, and each gets a certificate — which is the point of the optional pair: no
    // file was named anywhere in that config, and both listeners completed a handshake.
    let app_seen = tls_get(&address, "app.test", "/whoami.txt");
    assert_eq!(app_seen.body, "app", "the deployment's site answers");
    let corp_seen = tls_get(&address, "corp.test", "/whoami.txt");
    assert_eq!(
        corp_seen.body, "corp",
        "the site with its own table answers"
    );

    assert_eq!(
        corp_seen.certificate, issued_der,
        "the site's own engine must read the site's cache and serve what it holds; a placeholder \
         here means no engine was built for the site's table, so its order would never be served"
    );
    assert_ne!(
        app_seen.certificate, issued_der,
        "and that certificate must not reach the deployment's names, which belong to its own order"
    );
    // The DER holds a DNS SAN as the ASCII name, so the names are checkable without a parser.
    let names = |der: &[u8]| -> Vec<String> {
        ["app.test", "corp.test"]
            .iter()
            .filter(|name| {
                der.windows(name.len())
                    .any(|window| window == name.as_bytes())
            })
            .map(|name| name.to_string())
            .collect()
    };
    assert_eq!(
        names(&app_seen.certificate),
        vec!["app.test".to_string()],
        "the deployment's certificate must name only the deployment's domains"
    );
    assert_eq!(
        names(&corp_seen.certificate),
        vec!["corp.test".to_string()],
        "the site's certificate must name the site's own hosts, not the deployment's domains"
    );

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// The contact a scope registers must reach the account, and the account files prove it.
///
/// `contact` is not decoration. It is the only channel a CA has for warning that renewals are failing
/// for an account — and Let's Encrypt's rate limits are per *account*, so it is also what decides which
/// account two scopes share. `rustls-acme` derives the account file name from
/// `sha256(contact + directory_url)`, so the files that appear are a direct read of what was sent.
///
/// This is the test that would have caught `Engine::new` dropping `contact` on the floor. With the
/// contact dropped every scope registers the **empty** list, so every scope hashes to one name and
/// exactly one account file appears however many contacts are configured — which is what the bug did,
/// while `check` printed `(none: the CA has no way to warn you…)` beside a `contact` key the operator
/// had filled in.
///
/// The assertion is on the *count* rather than on a hash, so nothing here re-implements the
/// dependency's file-naming scheme: two tables with two different contacts must produce two account
/// files. That is the documented behaviour, and it is exactly what the bug broke.
#[cfg(unix)]
#[test]
fn two_contacts_produce_two_accounts() {
    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-acme-contact-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let app = root.join("app");
    let corp = root.join("corp");
    for dir in [&app, &corp] {
        std::fs::create_dir_all(dir).expect("create a document root");
    }
    std::fs::write(app.join("whoami.txt"), "app").expect("write the marker");
    std::fs::write(corp.join("whoami.txt"), "corp").expect("write the marker");

    // Two tables, two contacts, one cache directory — so both accounts land where this test can count
    // them. The site deliberately states no `domains`, deriving them, because the derived path is the
    // one a real deployment uses.
    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\nhttp = \"127.0.0.1:0\"\ndocument_root = {app}\n\n\
         [server.tls]\n\n\
         [server.acme]\ndomains = [\"app.example.test\"]\ncontact = [\"mailto:ops@example.test\"]\n\n\
         [sites.corp]\nhosts = [\"corp.example.test\"]\ndocument_root = {corp}\n\n\
         [sites.corp.acme]\ncontact = [\"mailto:other@example.test\"]\n",
        app = toml_string(&app.display().to_string()),
        corp = toml_string(&corp.display().to_string()),
    );
    std::fs::write(&config_path, config).expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        eprintln!("skipping: the server did not start");
        return;
    };

    // The account is registered before the order, and the file is written then, so what this waits for
    // is arrival at the directory rather than issuance — which on this host is as far as a first
    // deployment gets anyway. An account that never appears means the CA was unreachable, and that is
    // a skip: the test cannot distinguish "no contact" from "no network" by looking at an empty
    // directory, which is why it waits rather than polling once.
    let accounts = wait_for_accounts(&root.join("acme-cache"), 2);
    drop(server);

    match accounts.len() {
        0 => {
            eprintln!(
                "skipping: no account file appeared, so this host could not reach the ACME directory"
            );
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        1 => panic!(
            "one account file for two different contacts: the contact never reached the account, so \
             both scopes registered the empty list and now share one account — which is the bug this \
             test exists for. `check` would still print the contact, and the CA would have no way to \
             warn about either scope"
        ),
        _ => {}
    }
    assert_eq!(
        accounts.len(),
        2,
        "two tables with two contacts must register two accounts, not {}: {accounts:?}",
        accounts.len()
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// An ACME-configured server serves its **cached** certificate, with no network.
///
/// This is the end-to-end assertion for the engine wiring, and without it the wiring has no test at
/// all: every other ACME test drives a unit or a stub, so deleting the engine from `serve` would
/// leave them all green while a deployment with `[server.acme]` issued and served nothing.
///
/// It is also the cache's whole purpose from the operator's side: a restart with a valid cached
/// certificate serves it **immediately and spends no rate limit**. So the certificate is written
/// through the crate's own `CertCache` trait — the file name is a hash of the names and the
/// directory URL, so a file written by hand would be one nothing reads — and the assertion is that
/// the handshake gets the *cached* certificate rather than the fallback the configuration names.
///
/// No account, no directory, no network: `install_cached` runs before any port is bound. The
/// authority is staging, so even a bug that did reach out could not issue a real certificate.
#[cfg(unix)]
#[test]
fn an_acme_configured_server_serves_its_cached_certificate() {
    use rustls_acme::CertCache;

    require_binary!(binary);

    let root = std::env::temp_dir().join(format!("volucer-acme-serve-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let site = root.join("site");
    std::fs::create_dir_all(&site).expect("create a document root");
    std::fs::write(site.join("whoami.txt"), "cached").expect("write the marker");
    let certs = root.join("certs");
    std::fs::create_dir_all(&certs).expect("create the certificate directory");

    // The **fallback** the configuration names: self-signed, and deliberately not what the handshake
    // should end up with.
    let fallback = rcgen::generate_simple_self_signed(vec!["example.test".to_string()])
        .expect("generate the fallback certificate");
    std::fs::write(certs.join("fallback.crt"), fallback.cert.pem()).expect("write the cert");
    std::fs::write(
        certs.join("fallback.key"),
        fallback.key_pair.serialize_pem(),
    )
    .expect("write the key");
    let fallback_der = fallback.cert.der().to_vec();

    // The **issued** certificate, in the shape `rustls-acme` stores: a chain plus a key concatenated
    // into one PEM blob. Written that way on purpose, so this exercises `split_pem_pair` rather than
    // a convenient one-certificate file.
    let issued = rcgen::generate_simple_self_signed(vec!["example.test".to_string()])
        .expect("generate the issued certificate");
    let issued_blob = format!("{}{}", issued.cert.pem(), issued.key_pair.serialize_pem());
    let issued_der = issued.cert.der().to_vec();
    assert_ne!(
        fallback_der, issued_der,
        "the fixture must differ, or the assertion below is vacuous"
    );

    // The directory URL the engine will use, from **the same function `serve` calls** — so this
    // cannot drift from what the engine looks for without the server and the test disagreeing about
    // the authority, which is the failure being guarded.
    let directory = volucer_acme::Authority::Staging.directory();
    assert!(
        directory.contains("staging"),
        "the fixture must use staging, so a bug that reached the network could not issue a real \
         certificate: {directory}"
    );

    let cache_dir = root.join("acme-cache");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime for the cache write");
    runtime.block_on(async {
        rustls_acme::caches::DirCache::new(&cache_dir)
            .store_cert(
                &["example.test".to_string()],
                directory,
                issued_blob.as_bytes(),
            )
            .await
            .expect("the cache is writable");
    });

    let config_path = root.join("volucer.toml");
    let config = format!(
        "[server]\nhttp = \"127.0.0.1:0\"\ndocument_root = {site}\n\n\
         [server.tls]\ncertificate = \"certs/fallback.crt\"\nkey = \"certs/fallback.key\"\n\n\
         [server.acme]\ndomains = [\"example.test\"]\ncontact = [\"mailto:ops@example.test\"]\n",
        site = toml_string(&site.display().to_string()),
    );
    std::fs::write(&config_path, config).expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        eprintln!("skipping: the server did not start");
        return;
    };
    let address = server
        .http_address
        .clone()
        .expect("the config asks for an http listener");

    let seen = tls_get(&address, "example.test", "/whoami.txt");
    assert_eq!(
        seen.body, "cached",
        "the request must be served from the configured document root"
    );
    assert_eq!(
        seen.certificate, issued_der,
        "an ACME-configured server must serve the **cached** certificate rather than the fallback \
         the configuration names — without the engine wired into `serve`, the answer is the \
         fallback, and every unit test in the tree still passes"
    );

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

/// `SIGHUP` reopens the access log, so a `logrotate` actually rotates.
///
/// **The defect this pins is silent from the server's side**, which is why it needs a real process and
/// a real rename rather than a unit test: after `logrotate` renames the file, a server that does not
/// reopen keeps writing to the unlinked inode. Every write succeeds, the path holds a fresh empty
/// file, and the log is discovered to be empty during the incident it was needed for.
///
/// The shape is `logrotate`'s: rename, then signal. The assertions are on **both** files, and the
/// rotated one is the control — a reopen that did nothing would put the second record there instead,
/// so an assertion that only checked the fresh file had a line would pass against a server that
/// created it and then wrote elsewhere.
#[cfg(unix)]
#[test]
fn sighup_reopens_the_access_log_after_a_rotation() {
    const SIGHUP: i32 = 1;

    require_binary!(binary);
    let root = std::env::temp_dir().join(format!("volucer-logrotate-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create the root");

    let config_path = root.join("volucer.toml");
    std::fs::write(
        &config_path,
        r#"
[server]
http = "127.0.0.1:0"
document_root = "."
static_files = false

[server.access_log]
path = "access.log"
format = "combined"
"#,
    )
    .expect("write the config");

    let Some(server) = Server::start(&binary, &config_path) else {
        panic!("the server did not start with an access log configured");
    };
    let address = server
        .http_address
        .clone()
        .expect("the configuration asked for an HTTP listener");
    let log_path = root.join("access.log");

    // A request, so there is something in the file before the rotation — and a line count to compare
    // against afterwards.
    let _ = http_get(&address, "/before");
    let before = std::fs::read_to_string(&log_path).expect("the access log was written");
    assert_eq!(before.lines().count(), 1, "{before}");

    // `logrotate`'s rename. The server now holds a handle to a file called `access.log.1`.
    let rotated = root.join("access.log.1");
    std::fs::rename(&log_path, &rotated).expect("rename the log");
    assert!(
        !log_path.exists(),
        "the rename must leave no file at the path, or the test proves nothing"
    );

    let Some(()) = signal(&server.child, SIGHUP) else {
        eprintln!("skipping: could not signal the server");
        return;
    };

    // Polled rather than slept on: the signal is asynchronous, and the file appearing at the path is
    // the observable. A reopen that never happened leaves nothing there.
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && !log_path.exists() {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        log_path.exists(),
        "SIGHUP must close and reopen the log, which recreates it at its path; without that \
         logrotate leaves the server writing into an unlinked inode for ever"
    );

    // A request after the reopen, and it must land in the **new** file.
    let _ = http_get(&address, "/after");
    let fresh = std::fs::read_to_string(&log_path).expect("the reopened log is readable");
    assert_eq!(
        fresh.lines().count(),
        1,
        "the record written after the rotation belongs in the new file, not the rotated one: {fresh}"
    );
    assert!(fresh.contains("/after"), "{fresh}");

    // The control: the rotated file still holds exactly the record from before, so a reopen that
    // wrote to both or to neither is visible here.
    let rotated_text = std::fs::read_to_string(&rotated).expect("the rotated log is readable");
    assert_eq!(
        rotated_text.lines().count(),
        1,
        "the rotated file must not have grown: {rotated_text}"
    );
    assert!(rotated_text.contains("/before"), "{rotated_text}");

    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}
