//! The DNS-01 order driver against a hermetic mock ACME server: directory, nonce, account
//! creation with EAB JWS verification, order, dns-01 challenge, finalize, certificate download,
//! hook contract and cache handoff. No network beyond loopback and no real CA.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::prelude::{Engine, BASE64_URL_SAFE_NO_PAD};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{CONTENT_TYPE, LOCATION};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use sha2::{Digest, Sha256};
use volucer_acme::{
    load_cached_dns01_pem, Authority, CertificateSink, Dns01Engine, DnsHook, ExternalAccount,
};
use x509_parser::certification_request::X509CertificationRequest;
use x509_parser::prelude::FromDer;

type Resp = Response<Full<Bytes>>;

#[derive(Debug, Default)]
struct Recorder {
    installed: Mutex<Vec<(Vec<u8>, Vec<String>)>>,
}

impl CertificateSink for Recorder {
    fn install(&self, pem: &[u8], domains: &[String]) -> Result<(), volucer_acme::AcmeError> {
        self.installed
            .lock()
            .expect("lock")
            .push((pem.to_vec(), domains.to_vec()));
        Ok(())
    }
}

#[derive(Debug)]
struct OrderRecord {
    id: u64,
    identifiers: Vec<String>,
    authz_ids: Vec<u64>,
    finalized: bool,
    cert_pem: Option<String>,
}

#[derive(Debug)]
struct AuthzRecord {
    domain: String,
    wildcard: bool,
    challenge_id: u64,
    status: &'static str,
}

#[derive(Debug)]
struct ChallengeRecord {
    id: u64,
    authz_id: u64,
    token: String,
    status: &'static str,
}

#[derive(Debug)]
struct MockState {
    nonce: u64,
    account_creates: u32,
    orders_created: u32,
    eab_required: bool,
    eab_verified: bool,
    fail_validation: bool,
    order_identifiers: Vec<Vec<String>>,
    next_order: u64,
    next_authz: u64,
    next_challenge: u64,
    orders: HashMap<u64, OrderRecord>,
    authzs: HashMap<u64, AuthzRecord>,
    challenges: HashMap<u64, ChallengeRecord>,
}

impl MockState {
    fn new(eab_required: bool, fail_validation: bool) -> Self {
        MockState {
            nonce: 0,
            account_creates: 0,
            orders_created: 0,
            eab_required,
            eab_verified: false,
            fail_validation,
            order_identifiers: Vec::new(),
            next_order: 1,
            next_authz: 1,
            next_challenge: 1,
            orders: HashMap::new(),
            authzs: HashMap::new(),
            challenges: HashMap::new(),
        }
    }

    fn take_nonce(&mut self) -> String {
        self.nonce += 1;
        format!("nonce-{}", self.nonce)
    }
}

fn response(
    nonce: String,
    status: StatusCode,
    content_type: &'static str,
    body: Vec<u8>,
    location: Option<String>,
) -> Resp {
    let mut builder = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, content_type)
        .header("replay-nonce", nonce);
    if let Some(location) = location {
        builder = builder.header(LOCATION, location);
    }
    builder
        .body(Full::new(Bytes::from(body)))
        .expect("response builds")
}

fn json_response(
    nonce: String,
    status: StatusCode,
    value: serde_json::Value,
    location: Option<String>,
) -> Resp {
    response(
        nonce,
        status,
        "application/json",
        serde_json::to_vec(&value).expect("json"),
        location,
    )
}

fn problem_response(nonce: String, status: StatusCode, kind: &str, detail: &str) -> Resp {
    let body = serde_json::json!({
        "type": kind,
        "detail": detail,
        "status": status.as_u16(),
    });
    response(
        nonce,
        status,
        "application/problem+json",
        serde_json::to_vec(&body).expect("json"),
        None,
    )
}

fn decode_b64u(value: &str) -> Result<Vec<u8>, String> {
    BASE64_URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|err| format!("not base64url: {err}"))
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    const BLOCK: usize = 64;
    let mut key_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let digest = Sha256::digest(key);
        key_block[..32].copy_from_slice(&digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    let mut outer = Sha256::new();
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for index in 0..BLOCK {
        ipad[index] ^= key_block[index];
        opad[index] ^= key_block[index];
    }
    inner.update(ipad);
    inner.update(data);
    outer.update(opad);
    outer.update(inner.finalize());
    outer.finalize().to_vec()
}

struct ParsedJws {
    protected: serde_json::Value,
    payload: serde_json::Value,
}

fn parse_jws(body: &[u8], expected_url: &str) -> Result<ParsedJws, String> {
    let envelope: serde_json::Value =
        serde_json::from_slice(body).map_err(|err| format!("JWS envelope is not JSON: {err}"))?;
    let protected_b64 = envelope["protected"]
        .as_str()
        .ok_or_else(|| "JWS has no protected header".to_string())?;
    let protected_bytes = decode_b64u(protected_b64)?;
    let protected: serde_json::Value = serde_json::from_slice(&protected_bytes)
        .map_err(|err| format!("JWS protected header is not JSON: {err}"))?;
    if protected["url"].as_str() != Some(expected_url) {
        return Err(format!(
            "JWS url {:?} does not match {expected_url}",
            protected["url"]
        ));
    }
    if protected["nonce"].as_str().is_none_or(str::is_empty) {
        return Err("JWS has no nonce".to_string());
    }
    if envelope["signature"].as_str().is_none_or(str::is_empty) {
        return Err("JWS has no signature".to_string());
    }
    let payload_b64 = envelope["payload"]
        .as_str()
        .ok_or_else(|| "JWS has no payload".to_string())?;
    let payload = if payload_b64.is_empty() {
        serde_json::Value::Null
    } else {
        let bytes = decode_b64u(payload_b64)?;
        serde_json::from_slice(&bytes).map_err(|err| format!("JWS payload is not JSON: {err}"))?
    };
    Ok(ParsedJws { protected, payload })
}

fn verify_eab(
    eab: &serde_json::Value,
    base: &str,
    expected_kid: &str,
    key: &[u8],
) -> Result<(), String> {
    let protected_b64 = eab["protected"]
        .as_str()
        .ok_or_else(|| "EAB has no protected header".to_string())?;
    let payload_b64 = eab["payload"]
        .as_str()
        .ok_or_else(|| "EAB has no payload".to_string())?;
    let signature_b64 = eab["signature"]
        .as_str()
        .ok_or_else(|| "EAB has no signature".to_string())?;
    let protected: serde_json::Value =
        serde_json::from_slice(&decode_b64u(protected_b64)?).map_err(|err| err.to_string())?;
    if protected["alg"].as_str() != Some("HS256") {
        return Err(format!("EAB alg is {:?}, expected HS256", protected["alg"]));
    }
    if protected["kid"].as_str() != Some(expected_kid) {
        return Err(format!(
            "EAB kid is {:?}, expected {expected_kid}",
            protected["kid"]
        ));
    }
    let new_account_url = format!("{base}/new-account");
    if protected["url"].as_str() != Some(new_account_url.as_str()) {
        return Err(format!(
            "EAB url is {:?}, expected {new_account_url}",
            protected["url"]
        ));
    }
    let payload_bytes = decode_b64u(payload_b64)?;
    let jwk: serde_json::Value = serde_json::from_slice(&payload_bytes)
        .map_err(|err| format!("EAB payload is not a JWK: {err}"))?;
    if jwk.get("kty").is_none() {
        return Err("EAB payload is not a JWK".to_string());
    }
    let signing_input = format!("{protected_b64}.{payload_b64}");
    let expected = hmac_sha256(key, signing_input.as_bytes());
    let signature = decode_b64u(signature_b64)?;
    if signature != expected {
        return Err("EAB HMAC signature does not verify".to_string());
    }
    Ok(())
}

fn order_json(state: &MockState, order_id: u64, base: &str, processing: bool) -> serde_json::Value {
    let order = &state.orders[&order_id];
    let any_invalid = order
        .authz_ids
        .iter()
        .any(|id| state.authzs[id].status == "invalid");
    let all_valid = order
        .authz_ids
        .iter()
        .all(|id| state.authzs[id].status == "valid");
    let status = if order.finalized {
        if processing {
            "processing"
        } else {
            "valid"
        }
    } else if any_invalid {
        "invalid"
    } else if all_valid {
        "ready"
    } else {
        "pending"
    };
    let mut value = serde_json::json!({
        "status": status,
        "authorizations": order
            .authz_ids
            .iter()
            .map(|id| format!("{base}/authz/{id}"))
            .collect::<Vec<_>>(),
        "finalize": format!("{base}/finalize/{}", order.id),
    });
    if status == "invalid" {
        value["error"] = serde_json::json!({
            "type": "urn:ietf:params:acme:error:unauthorized",
            "detail": "mock validation failed",
            "status": 400,
        });
    }
    if status == "valid" && !processing {
        value["certificate"] = serde_json::json!(format!("{base}/cert/{}", order.id));
    }
    value
}

fn authz_json(state: &MockState, authz_id: u64, base: &str) -> serde_json::Value {
    let authz = &state.authzs[&authz_id];
    let challenge = &state.challenges[&authz.challenge_id];
    let mut challenge_json = serde_json::json!({
        "type": "dns-01",
        "url": format!("{base}/chall/{}", challenge.id),
        "token": challenge.token,
        "status": challenge.status,
    });
    if challenge.status == "invalid" {
        challenge_json["error"] = serde_json::json!({
            "type": "urn:ietf:params:acme:error:unauthorized",
            "detail": "mock validation failed",
            "status": 400,
        });
    }
    serde_json::json!({
        "identifier": { "type": "dns", "value": authz.domain },
        "status": authz.status,
        "wildcard": authz.wildcard,
        "challenges": [challenge_json],
    })
}

fn handle_post(path: &str, body: &[u8], state: &Arc<Mutex<MockState>>, base: &str) -> Resp {
    let parsed = match parse_jws(body, &format!("{base}{path}")) {
        Ok(parsed) => parsed,
        Err(detail) => {
            let nonce = state.lock().expect("lock").take_nonce();
            return problem_response(
                nonce,
                StatusCode::BAD_REQUEST,
                "urn:ietf:params:acme:error:malformed",
                &detail,
            );
        }
    };

    let mut guard = state.lock().expect("lock");
    let nonce = guard.take_nonce();
    match path {
        "/new-account" => {
            if parsed.protected.get("jwk").is_none() {
                return problem_response(
                    nonce,
                    StatusCode::BAD_REQUEST,
                    "urn:ietf:params:acme:error:malformed",
                    "newAccount JWS has no jwk",
                );
            }
            if guard.eab_required {
                let Some(eab) = parsed.payload.get("externalAccountBinding") else {
                    return problem_response(
                        nonce,
                        StatusCode::BAD_REQUEST,
                        "urn:ietf:params:acme:error:externalAccountRequired",
                        "this CA requires external account binding",
                    );
                };
                if let Err(detail) = verify_eab(eab, base, "kid-1", &[1, 2, 3, 4]) {
                    return problem_response(
                        nonce,
                        StatusCode::BAD_REQUEST,
                        "urn:ietf:params:acme:error:unauthorized",
                        &detail,
                    );
                }
                guard.eab_verified = true;
            }
            guard.account_creates += 1;
            json_response(
                nonce,
                StatusCode::CREATED,
                serde_json::json!({ "status": "valid" }),
                Some(format!("{base}/acct/1")),
            )
        }
        "/new-order" => {
            if parsed.protected.get("kid").is_none() {
                return problem_response(
                    nonce,
                    StatusCode::BAD_REQUEST,
                    "urn:ietf:params:acme:error:malformed",
                    "newOrder JWS has no kid",
                );
            }
            let Some(identifiers) = parsed.payload["identifiers"].as_array() else {
                return problem_response(
                    nonce,
                    StatusCode::BAD_REQUEST,
                    "urn:ietf:params:acme:error:malformed",
                    "newOrder has no identifiers",
                );
            };
            let mut values = Vec::new();
            let mut authz_ids = Vec::new();
            for identifier in identifiers {
                if identifier["type"].as_str() != Some("dns") {
                    return problem_response(
                        nonce,
                        StatusCode::BAD_REQUEST,
                        "urn:ietf:params:acme:error:unsupportedIdentifier",
                        "only DNS identifiers are supported by the mock",
                    );
                }
                let raw = identifier["value"].as_str().unwrap_or_default().to_string();
                values.push(raw.clone());
                let (domain, wildcard) = match raw.strip_prefix("*.") {
                    Some(base_name) => (base_name.to_string(), true),
                    None => (raw, false),
                };
                let authz_id = guard.next_authz;
                guard.next_authz += 1;
                let challenge_id = guard.next_challenge;
                guard.next_challenge += 1;
                let challenge_token = format!("token-{challenge_id}");
                guard.authzs.insert(
                    authz_id,
                    AuthzRecord {
                        domain,
                        wildcard,
                        challenge_id,
                        status: "pending",
                    },
                );
                guard.challenges.insert(
                    challenge_id,
                    ChallengeRecord {
                        id: challenge_id,
                        authz_id,
                        token: challenge_token,
                        status: "pending",
                    },
                );
                authz_ids.push(authz_id);
            }
            let order_id = guard.next_order;
            guard.next_order += 1;
            guard.orders_created += 1;
            guard.order_identifiers.push(values.clone());
            guard.orders.insert(
                order_id,
                OrderRecord {
                    id: order_id,
                    identifiers: values,
                    authz_ids,
                    finalized: false,
                    cert_pem: None,
                },
            );
            let body = order_json(&guard, order_id, base, false);
            json_response(
                nonce,
                StatusCode::CREATED,
                body,
                Some(format!("{base}/order/{order_id}")),
            )
        }
        other => {
            if let Some(rest) = other.strip_prefix("/order/") {
                let Ok(order_id) = rest.parse::<u64>() else {
                    return problem_response(
                        nonce,
                        StatusCode::NOT_FOUND,
                        "urn:ietf:params:acme:error:malformed",
                        "unknown order",
                    );
                };
                if !guard.orders.contains_key(&order_id) {
                    return problem_response(
                        nonce,
                        StatusCode::NOT_FOUND,
                        "urn:ietf:params:acme:error:malformed",
                        "unknown order",
                    );
                }
                let body = order_json(&guard, order_id, base, false);
                json_response(nonce, StatusCode::OK, body, None)
            } else if let Some(rest) = other.strip_prefix("/authz/") {
                let Ok(authz_id) = rest.parse::<u64>() else {
                    return problem_response(
                        nonce,
                        StatusCode::NOT_FOUND,
                        "urn:ietf:params:acme:error:malformed",
                        "unknown authorization",
                    );
                };
                if !guard.authzs.contains_key(&authz_id) {
                    return problem_response(
                        nonce,
                        StatusCode::NOT_FOUND,
                        "urn:ietf:params:acme:error:malformed",
                        "unknown authorization",
                    );
                }
                let body = authz_json(&guard, authz_id, base);
                json_response(nonce, StatusCode::OK, body, None)
            } else if let Some(rest) = other.strip_prefix("/chall/") {
                let Ok(challenge_id) = rest.parse::<u64>() else {
                    return problem_response(
                        nonce,
                        StatusCode::NOT_FOUND,
                        "urn:ietf:params:acme:error:malformed",
                        "unknown challenge",
                    );
                };
                let Some(challenge) = guard.challenges.get(&challenge_id) else {
                    return problem_response(
                        nonce,
                        StatusCode::NOT_FOUND,
                        "urn:ietf:params:acme:error:malformed",
                        "unknown challenge",
                    );
                };
                let token = challenge.token.clone();
                let authz_id = challenge.authz_id;
                let failed = guard.fail_validation;
                if let Some(challenge) = guard.challenges.get_mut(&challenge_id) {
                    challenge.status = if failed { "invalid" } else { "valid" };
                }
                if let Some(authz) = guard.authzs.get_mut(&authz_id) {
                    authz.status = if failed { "invalid" } else { "valid" };
                }
                let mut body = serde_json::json!({
                    "type": "dns-01",
                    "url": format!("{base}/chall/{challenge_id}"),
                    "token": token,
                    "status": if failed { "invalid" } else { "valid" },
                });
                if failed {
                    body["error"] = serde_json::json!({
                        "type": "urn:ietf:params:acme:error:unauthorized",
                        "detail": "mock validation failed",
                        "status": 400,
                    });
                }
                json_response(nonce, StatusCode::OK, body, None)
            } else if let Some(rest) = other.strip_prefix("/finalize/") {
                let Ok(order_id) = rest.parse::<u64>() else {
                    return problem_response(
                        nonce,
                        StatusCode::NOT_FOUND,
                        "urn:ietf:params:acme:error:malformed",
                        "unknown order",
                    );
                };
                if !guard.orders.contains_key(&order_id) {
                    return problem_response(
                        nonce,
                        StatusCode::NOT_FOUND,
                        "urn:ietf:params:acme:error:malformed",
                        "unknown order",
                    );
                }
                let Some(csr) = parsed.payload["csr"].as_str() else {
                    return problem_response(
                        nonce,
                        StatusCode::BAD_REQUEST,
                        "urn:ietf:params:acme:error:malformed",
                        "finalize has no csr",
                    );
                };
                let csr_der = match decode_b64u(csr) {
                    Ok(der) => der,
                    Err(detail) => {
                        return problem_response(
                            nonce,
                            StatusCode::BAD_REQUEST,
                            "urn:ietf:params:acme:error:malformed",
                            &detail,
                        )
                    }
                };
                if X509CertificationRequest::from_der(&csr_der).is_err() {
                    return problem_response(
                        nonce,
                        StatusCode::BAD_REQUEST,
                        "urn:ietf:params:acme:error:badCSR",
                        "the CSR does not parse",
                    );
                }
                let order = guard.orders.get_mut(&order_id).expect("checked");
                let params = match rcgen::CertificateParams::new(order.identifiers.clone()) {
                    Ok(params) => params,
                    Err(err) => {
                        return problem_response(
                            nonce,
                            StatusCode::BAD_REQUEST,
                            "urn:ietf:params:acme:error:badCSR",
                            &err.to_string(),
                        )
                    }
                };
                let key = match rcgen::KeyPair::generate() {
                    Ok(key) => key,
                    Err(err) => {
                        return problem_response(
                            nonce,
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "urn:ietf:params:acme:error:serverInternal",
                            &err.to_string(),
                        )
                    }
                };
                let certificate = match params.self_signed(&key) {
                    Ok(certificate) => certificate,
                    Err(err) => {
                        return problem_response(
                            nonce,
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "urn:ietf:params:acme:error:serverInternal",
                            &err.to_string(),
                        )
                    }
                };
                order.finalized = true;
                order.cert_pem = Some(certificate.pem());
                let body = order_json(&guard, order_id, base, true);
                json_response(nonce, StatusCode::OK, body, None)
            } else if let Some(rest) = other.strip_prefix("/cert/") {
                let Ok(order_id) = rest.parse::<u64>() else {
                    return problem_response(
                        nonce,
                        StatusCode::NOT_FOUND,
                        "urn:ietf:params:acme:error:malformed",
                        "unknown certificate",
                    );
                };
                let Some(pem) = guard.orders.get(&order_id).and_then(|o| o.cert_pem.clone()) else {
                    return problem_response(
                        nonce,
                        StatusCode::NOT_FOUND,
                        "urn:ietf:params:acme:error:malformed",
                        "unknown certificate",
                    );
                };
                response(
                    nonce,
                    StatusCode::OK,
                    "application/pem-certificate-chain",
                    pem.into_bytes(),
                    None,
                )
            } else {
                problem_response(
                    nonce,
                    StatusCode::NOT_FOUND,
                    "urn:ietf:params:acme:error:malformed",
                    &format!("unknown endpoint {other}"),
                )
            }
        }
    }
}

async fn handle(req: Request<Incoming>, state: Arc<Mutex<MockState>>, base: String) -> Resp {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    match (method, path.as_str()) {
        (Method::GET, "/dir") => {
            let nonce = state.lock().expect("lock").take_nonce();
            json_response(
                nonce,
                StatusCode::OK,
                serde_json::json!({
                    "newNonce": format!("{base}/nonce"),
                    "newAccount": format!("{base}/new-account"),
                    "newOrder": format!("{base}/new-order"),
                }),
                None,
            )
        }
        (Method::HEAD, "/nonce") | (Method::GET, "/nonce") => {
            let nonce = state.lock().expect("lock").take_nonce();
            response(
                nonce.clone(),
                StatusCode::OK,
                "application/octet-stream",
                Vec::new(),
                None,
            )
        }
        (Method::POST, other) => {
            let body = match req.into_body().collect().await {
                Ok(collected) => collected.to_bytes(),
                Err(err) => {
                    let nonce = state.lock().expect("lock").take_nonce();
                    return problem_response(
                        nonce,
                        StatusCode::BAD_REQUEST,
                        "urn:ietf:params:acme:error:malformed",
                        &err.to_string(),
                    );
                }
            };
            handle_post(other, &body, &state, &base)
        }
        _ => {
            let nonce = state.lock().expect("lock").take_nonce();
            problem_response(
                nonce,
                StatusCode::NOT_FOUND,
                "urn:ietf:params:acme:error:malformed",
                "unknown endpoint",
            )
        }
    }
}

async fn start_mock(eab_required: bool, fail_validation: bool) -> (String, Arc<Mutex<MockState>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock");
    let addr: SocketAddr = listener.local_addr().expect("local addr");
    let base = format!("http://{addr}");
    let state = Arc::new(Mutex::new(MockState::new(eab_required, fail_validation)));
    let task_state = Arc::clone(&state);
    let task_base = base.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let state = Arc::clone(&task_state);
            let base = task_base.clone();
            tokio::spawn(async move {
                let service = service_fn(move |req| {
                    let state = Arc::clone(&state);
                    let base = base.clone();
                    async move { Ok::<_, Infallible>(handle(req, state, base).await) }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (base, state)
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("volucer-dns01-it-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn quote(path: &Path) -> String {
    let text = path.display().to_string();
    if text.contains(' ') {
        format!("\"{text}\"")
    } else {
        text
    }
}

fn write_hook(dir: &Path, log: &Path) -> DnsHook {
    let command = {
        #[cfg(windows)]
        {
            let script = dir.join("hook.cmd");
            std::fs::write(
                &script,
                "@echo off\r\necho %VOLUCER_ACME_ACTION% %VOLUCER_ACME_DOMAIN% %VOLUCER_ACME_TXT_NAME% %VOLUCER_ACME_TXT_VALUE%>>\"%~1\"\r\n",
            )
            .expect("write hook");
            format!("cmd /C {} {}", quote(&script), quote(log))
        }
        #[cfg(not(windows))]
        {
            let script = dir.join("hook.sh");
            std::fs::write(
                &script,
                "#!/bin/sh\nprintf '%s %s %s %s\\n' \"$VOLUCER_ACME_ACTION\" \"$VOLUCER_ACME_DOMAIN\" \"$VOLUCER_ACME_TXT_NAME\" \"$VOLUCER_ACME_TXT_VALUE\" >> \"$1\"\n",
            )
            .expect("write hook");
            format!("sh {} {}", quote(&script), quote(log))
        }
    };
    DnsHook::parse(&command, Duration::from_secs(5)).expect("hook parses")
}

fn hook_lines(log: &Path) -> Vec<String> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .map(|line| line.trim_end().to_string())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dns01_order_validates_with_eab_wildcards_hooks_and_a_reusable_cache() {
    let (base, state) = start_mock(true, false).await;
    let dir = temp_dir("success");
    let cache = dir.join("cache");
    let log = dir.join("hook.log");
    let hook = write_hook(&dir, &log);
    let authority = Authority::Directory(format!("{base}/dir"));
    let domains = vec!["example.com".to_string(), "*.example.com".to_string()];
    let recorder = Arc::new(Recorder::default());
    let sink: Arc<dyn CertificateSink> = recorder.clone();

    let engine = Dns01Engine::new(
        domains.clone(),
        authority.clone(),
        &cache,
        vec!["mailto:ops@example.com".to_string()],
        hook.clone(),
        Some(ExternalAccount::new("kid-1", vec![1, 2, 3, 4])),
        sink,
    )
    .expect("engine builds");

    let bundle = tokio::time::timeout(Duration::from_secs(15), engine.issue())
        .await
        .expect("the order must finish within the test timeout")
        .expect("the dns-01 order succeeds");

    let bundle_text = String::from_utf8_lossy(&bundle);
    assert!(bundle_text.contains("-----BEGIN CERTIFICATE-----"));
    assert!(bundle_text.contains("-----BEGIN PRIVATE KEY-----"));

    {
        let state = state.lock().expect("lock");
        assert_eq!(state.account_creates, 1);
        assert!(
            state.eab_verified,
            "the mock verified the EAB JWS signature"
        );
        assert_eq!(state.orders_created, 1);
        assert_eq!(
            state.order_identifiers,
            vec![domains.clone()],
            "the order carried the apex and the wildcard"
        );
    }

    let lines = hook_lines(&log);
    assert_eq!(lines.len(), 4, "two creates and two deletes: {lines:?}");
    let fields: Vec<Vec<&str>> = lines.iter().map(|l| l.split(' ').collect()).collect();
    assert_eq!(fields[0][0], "create");
    assert_eq!(fields[1][0], "create");
    assert_eq!(fields[2][0], "delete");
    assert_eq!(fields[3][0], "delete");
    for field in &fields {
        assert_eq!(field.len(), 4, "action domain name value: {field:?}");
        assert_eq!(field[1], "example.com", "the wildcard is stripped");
        assert_eq!(field[2], "_acme-challenge.example.com");
        assert!(!field[3].is_empty());
    }
    assert_ne!(
        fields[0][3], fields[1][3],
        "each authorization has its own key authorization"
    );
    assert_eq!(fields[0][3], fields[3][3], "delete reuses the create value");
    assert_eq!(fields[1][3], fields[2][3], "delete reuses the create value");

    let cached = load_cached_dns01_pem(&cache, &domains, &authority)
        .await
        .expect("cache read")
        .expect("a cached certificate exists");
    assert_eq!(cached, bundle);
    let names: Vec<String> = std::fs::read_dir(&cache)
        .expect("cache dir")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        names
            .iter()
            .any(|name| name.starts_with("dns01-account-") && name.ends_with(".json")),
        "{names:?}"
    );
    assert!(
        names
            .iter()
            .any(|name| name.starts_with("dns01-cert-") && name.ends_with(".pem")),
        "{names:?}"
    );

    {
        let installed = recorder.installed.lock().expect("lock");
        assert_eq!(installed.len(), 1);
        assert_eq!(installed[0].0, bundle);
        assert_eq!(installed[0].1, domains);
    }

    // A second engine with the same cache restores the account (no second new-account request),
    // installs the cached certificate, and reuses the account for the next order.
    let recorder2 = Arc::new(Recorder::default());
    let sink2: Arc<dyn CertificateSink> = recorder2.clone();
    let engine2 = Dns01Engine::new(
        domains.clone(),
        authority.clone(),
        &cache,
        vec!["mailto:ops@example.com".to_string()],
        hook.clone(),
        Some(ExternalAccount::new("kid-1", vec![1, 2, 3, 4])),
        sink2,
    )
    .expect("second engine builds");
    assert!(engine2.install_cached(), "the cache installs on start");
    tokio::time::timeout(Duration::from_secs(15), engine2.issue())
        .await
        .expect("second order finishes")
        .expect("second order succeeds");
    let state = state.lock().expect("lock");
    assert_eq!(
        state.account_creates, 1,
        "account credentials are restored from the cache"
    );
    assert_eq!(state.orders_created, 2);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_validation_still_publishes_no_cache_and_runs_the_delete_hook() {
    let (base, _state) = start_mock(false, true).await;
    let dir = temp_dir("failure");
    let cache = dir.join("cache");
    let log = dir.join("hook.log");
    let hook = write_hook(&dir, &log);
    let recorder = Arc::new(Recorder::default());
    let sink: Arc<dyn CertificateSink> = recorder.clone();
    let domains = vec!["example.com".to_string()];

    let engine = Dns01Engine::new(
        domains.clone(),
        Authority::Directory(format!("{base}/dir")),
        &cache,
        vec!["mailto:ops@example.com".to_string()],
        hook,
        None,
        sink,
    )
    .expect("engine builds");

    let err = tokio::time::timeout(Duration::from_secs(15), engine.issue())
        .await
        .expect("the order must finish within the test timeout")
        .expect_err("the mock rejects the validation");
    assert!(
        err.to_string().contains("mock validation failed"),
        "the CA's error is reported: {err}"
    );

    let lines = hook_lines(&log);
    assert_eq!(
        lines.len(),
        2,
        "the create ran, and the delete ran despite the failed validation: {lines:?}"
    );
    assert!(lines[0].starts_with("create example.com _acme-challenge.example.com "));
    assert!(lines[1].starts_with("delete example.com _acme-challenge.example.com "));
    assert_eq!(
        lines[0].split(' ').nth(3),
        lines[1].split(' ').nth(3),
        "the delete uses the value that was published"
    );

    let cached = load_cached_dns01_pem(
        &cache,
        &domains,
        &Authority::Directory(format!("{base}/dir")),
    )
    .await
    .expect("cache read");
    assert!(
        cached.is_none(),
        "a failed order must not write a certificate to the cache"
    );
    assert!(
        recorder.installed.lock().expect("lock").is_empty(),
        "nothing was installed"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
