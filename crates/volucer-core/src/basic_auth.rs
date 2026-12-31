//! HTTP Basic authentication: who may pass a site's `[basic_auth]` table.
//!
//! # What a request costs
//!
//! A password hash is deliberately slow, and a browser sends the password with **every** request. So
//! a credential that has been verified once is remembered (as a digest, for the life of this
//! configuration generation), requests that arrive together with one new credential share a single
//! verification, and every *verification* spends a token from a per-client bucket. The bucket is what
//! makes guessing slow; the cache is what makes it invisible to someone who knows the password.
//!
//! # Where it runs
//!
//! [`BasicAuth::begin`] is cheap and never hashes. When it answers [`AuthStep::Verify`], the caller
//! runs [`Attempt::verify`] somewhere it may block.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::IpAddr;
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use argon2::password_hash::phc::PasswordHash;
use argon2::{Argon2, PasswordHasher, PasswordVerifier};
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use base64::engine::DecodePaddingMode;
use base64::Engine;
use sha2::{Digest, Sha256};

use crate::pathscope::PathScope;
use crate::ratelimit::{Identity, RateLimitPolicy, Verdict};
use crate::script::ScriptExtensions;

/// The costliest bcrypt hash accepted. Cost doubles the work at each step; 16 is already seconds.
const MAX_BCRYPT_COST: u32 = 16;
/// The most memory an argon2id hash may ask for, in KiB, and the most passes and lanes.
const MAX_ARGON2_MEMORY_KIB: u32 = 256 * 1024;
const MAX_ARGON2_PASSES: u32 = 16;
const MAX_ARGON2_LANES: u32 = 16;
/// A longer `Authorization` header is not a password somebody typed.
const MAX_HEADER_BYTES: usize = 4096;
/// Verified credentials remembered per policy before the cache starts over.
const MAX_REMEMBERED: usize = 1024;

/// Browsers pad and some clients do not.
const BASE64: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// Which hash format to write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashAlgorithm {
    Bcrypt,
    Argon2id,
}

/// Hash a password into the form `users` and `users_file` accept.
pub fn hash_password(password: &[u8], algorithm: HashAlgorithm) -> Result<String, String> {
    match algorithm {
        HashAlgorithm::Bcrypt => {
            // bcrypt reads 72 bytes. Refused here rather than silently truncated, since the person
            // choosing the password is the one who can act on it.
            bcrypt::non_truncating_hash(password, bcrypt::DEFAULT_COST).map_err(|err| {
                format!("bcrypt accepts at most 71 bytes; use --argon2id for longer ({err})")
            })
        }
        HashAlgorithm::Argon2id => Argon2::default()
            .hash_password_with_salt(password, &argon2::password_hash::generate_salt())
            .map(|hash| hash.to_string())
            .map_err(|err| format!("argon2id: {err}")),
    }
}

/// Whether `hash` is a format this server verifies, at a cost it is willing to pay.
pub fn check_hash(hash: &str) -> Result<(), String> {
    if ["$2a$", "$2b$", "$2y$"]
        .iter()
        .any(|prefix| hash.starts_with(prefix))
    {
        let parts: bcrypt::HashParts = hash
            .parse()
            .map_err(|_| "this is not a complete bcrypt hash".to_string())?;
        let cost = parts.get_cost();
        if !(4..=MAX_BCRYPT_COST).contains(&cost) {
            return Err(format!(
                "bcrypt cost {cost} is outside 4..={MAX_BCRYPT_COST}"
            ));
        }
        return Ok(());
    }
    if hash.starts_with("$argon2id$") {
        let parsed = PasswordHash::new(hash)
            .map_err(|_| "this is not a complete argon2id hash".to_string())?;
        let params = argon2::Params::try_from(&parsed)
            .map_err(|err| format!("argon2id parameters: {err}"))?;
        if parsed.hash.is_none() || parsed.salt.is_none() {
            return Err("this is not a complete argon2id hash".to_string());
        }
        if params.m_cost() > MAX_ARGON2_MEMORY_KIB
            || params.t_cost() > MAX_ARGON2_PASSES
            || params.p_cost() > MAX_ARGON2_LANES
        {
            return Err(format!(
                "argon2id parameters are above m={MAX_ARGON2_MEMORY_KIB},t={MAX_ARGON2_PASSES},\
                 p={MAX_ARGON2_LANES}"
            ));
        }
        return Ok(());
    }
    Err(
        "only bcrypt ($2a$, $2b$, $2y$) and argon2id hashes are accepted; `volucer hash-password` \
         writes one, as does `htpasswd -B`"
            .to_string(),
    )
}

/// The cost parameters that determine how long verifying one hash takes.
fn timing_shape(hash: &str) -> Option<String> {
    if ["$2a$", "$2b$", "$2y$"]
        .iter()
        .any(|prefix| hash.starts_with(prefix))
    {
        let parts: bcrypt::HashParts = hash.parse().ok()?;
        return Some(format!("bcrypt:{}", parts.get_cost()));
    }
    if hash.starts_with("$argon2id$") {
        let parsed = PasswordHash::new(hash).ok()?;
        let params = argon2::Params::try_from(&parsed).ok()?;
        return Some(format!(
            "argon2id:{}:{}:{}",
            params.m_cost(),
            params.t_cost(),
            params.p_cost()
        ));
    }
    None
}

/// Whether `name` can be sent in a Basic credential.
pub fn check_user_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("a user name is empty".to_string());
    }
    if name.contains(':') || name.chars().any(char::is_control) {
        return Err(format!(
            "user name {name:?} contains `:` or a control character"
        ));
    }
    Ok(())
}

/// The users in an htpasswd-style file: one `name:hash` per line, `#` comments and blanks ignored.
///
/// A line that is not understood is an error rather than skipped, and the message names the line but
/// never repeats it: it is a password hash, or a password somebody pasted by mistake.
pub fn parse_users_file(text: &str) -> Result<BTreeMap<String, String>, String> {
    let mut users = BTreeMap::new();
    for (index, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let number = index + 1;
        let (name, hash) = line
            .split_once(':')
            .ok_or_else(|| format!("line {number} is not `name:hash`"))?;
        check_user_name(name).map_err(|reason| format!("line {number}: {reason}"))?;
        check_hash(hash).map_err(|reason| format!("line {number} (user {name:?}): {reason}"))?;
        if users.insert(name.to_string(), hash.to_string()).is_some() {
            return Err(format!("line {number}: user {name:?} is listed twice"));
        }
    }
    check_uniform_costs(&users)?;
    Ok(users)
}

/// Verify every hash in one table has the same algorithm and cost.
///
/// An unknown user is checked against one of these hashes to keep timing flat; that only works when
/// every hash takes the same time. Mixed costs let response time reveal which user names exist.
pub(crate) fn check_uniform_costs(users: &BTreeMap<String, String>) -> Result<(), String> {
    let mut shape: Option<String> = None;
    for (name, hash) in users {
        let this = timing_shape(hash)
            .ok_or_else(|| format!("user {name:?}: the hash parameters are unreadable"))?;
        match &shape {
            None => shape = Some(this),
            Some(expected) if *expected != this => {
                return Err(format!(
                    "user {name:?}: all users in one basic_auth table must use the same algorithm \
                     and cost ({expected} vs {this}); mixed costs let response time reveal which \
                     user names exist"
                ));
            }
            Some(_) => {}
        }
    }
    Ok(())
}

type CredentialDigest = [u8; 32];

/// One `[basic_auth]` table, ready to be asked.
pub struct BasicAuth {
    realm: String,
    users: BTreeMap<String, String>,
    scope: PathScope,
    attempts: RateLimitPolicy,
    remembered: Mutex<HashSet<CredentialDigest>>,
    pending: Mutex<HashMap<CredentialDigest, Arc<OnceLock<bool>>>>,
}

/// What a request's `Authorization` header amounts to, before anything is hashed.
#[derive(Debug)]
pub enum AuthStep {
    /// A credential already verified. Carries the user name.
    Allowed(String),
    /// No usable credential: answer `401`.
    Challenge,
    /// This client has spent its attempts: answer `429`.
    Limited(Duration),
    /// The password has to be checked. [`Attempt::verify`] blocks.
    Verify(Attempt),
}

/// A password waiting to be checked against its hash.
pub struct Attempt {
    policy: Arc<BasicAuth>,
    user: String,
    password: Vec<u8>,
    digest: CredentialDigest,
    /// Shared by every request carrying this credential while it is being checked.
    outcome: Arc<OnceLock<bool>>,
}

impl std::fmt::Debug for Attempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Attempt")
            .field("user", &self.user)
            .finish_non_exhaustive()
    }
}

/// Never the hashes: a policy appears in the site table, and that gets logged.
impl std::fmt::Debug for BasicAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BasicAuth")
            .field("realm", &self.realm)
            .field("users", &self.users.keys().collect::<Vec<_>>())
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

/// Two policies are equal when they were configured alike; what each has cached is not part of it.
impl PartialEq for BasicAuth {
    fn eq(&self, other: &Self) -> bool {
        self.realm == other.realm
            && self.users == other.users
            && self.scope == other.scope
            && self.attempts.shape() == other.attempts.shape()
    }
}

impl BasicAuth {
    /// A policy over already validated parts.
    pub fn new(
        realm: String,
        users: BTreeMap<String, String>,
        scope: PathScope,
        attempts: RateLimitPolicy,
    ) -> Self {
        BasicAuth {
            realm,
            users,
            scope,
            attempts,
            remembered: Mutex::default(),
            pending: Mutex::default(),
        }
    }

    /// A policy nobody can pass, covering the whole site.
    ///
    /// What a table that cannot be built becomes. Loading the configuration reports such a table and
    /// stops there; this is for a caller that skipped that step, which must not be left with a site
    /// that asks for no password at all.
    pub fn locked(realm: &str) -> Self {
        let attempts = RateLimitPolicy::new(
            crate::ratelimit::KeyMode::Ip,
            None,
            1,
            Duration::from_secs(60),
            None,
            None,
        )
        .expect("a fixed, valid limit");
        BasicAuth::new(
            realm.to_string(),
            BTreeMap::new(),
            PathScope::default(),
            attempts,
        )
    }

    #[must_use]
    pub fn realm(&self) -> &str {
        &self.realm
    }

    /// The user names, for `volucer check`.
    pub fn user_names(&self) -> impl Iterator<Item = &str> {
        self.users.keys().map(String::as_str)
    }

    /// The `WWW-Authenticate` value a `401` carries.
    #[must_use]
    pub fn challenge(&self) -> String {
        format!("Basic realm=\"{}\", charset=\"UTF-8\"", self.realm)
    }

    /// Whether this request needs a password at all. See [`PathScope::covers_any`].
    #[must_use]
    pub fn covers_any(&self, target: &str, others: &[&str], scripts: &ScriptExtensions) -> bool {
        self.scope.covers_any(target, others, scripts)
    }

    /// Judge a request's `Authorization` value without hashing anything.
    ///
    /// `peer` is the client as `[server.proxy]` resolved it. With no address (a unix socket) every
    /// attempt shares one global bucket, so guessing is still throttled.
    pub fn begin(
        self: &Arc<Self>,
        header: Option<&[u8]>,
        peer: Option<IpAddr>,
        now: Instant,
    ) -> AuthStep {
        let Some((user, password)) = header.and_then(parse_credential) else {
            return AuthStep::Challenge;
        };
        if self.users.is_empty() {
            return AuthStep::Challenge;
        }

        let mut hasher = Sha256::new();
        hasher.update(user.as_bytes());
        hasher.update([0]);
        hasher.update(&password);
        let digest: CredentialDigest = hasher.finalize().into();

        if lock(&self.remembered).contains(&digest) {
            return AuthStep::Allowed(user);
        }

        let mut pending = lock(&self.pending);
        let outcome = match pending.get(&digest) {
            Some(outcome) => Arc::clone(outcome),
            None => {
                let identity = match peer {
                    Some(peer) => Identity::Address(peer),
                    None => Identity::Global,
                };
                if let Verdict::Limited { retry_after, .. } = self.attempts.check(identity, now) {
                    return AuthStep::Limited(retry_after);
                }
                let outcome = Arc::new(OnceLock::new());
                if pending.len() >= MAX_REMEMBERED {
                    pending.clear();
                }
                pending.insert(digest, Arc::clone(&outcome));
                outcome
            }
        };
        drop(pending);

        AuthStep::Verify(Attempt {
            policy: Arc::clone(self),
            user,
            password,
            digest,
            outcome,
        })
    }
}

impl Attempt {
    /// Check the password. The user name when it is right.
    ///
    /// Blocks: for as long as the hash takes, and before that for a free hashing slot.
    #[must_use]
    pub fn verify(self) -> Option<String> {
        let policy = &self.policy;
        let right = *self.outcome.get_or_init(|| {
            let _slot = Slot::take();
            // An unknown user is verified against somebody's hash and then refused, so that the time
            // taken does not say which names exist.
            let known = policy.users.get(&self.user);
            let hash = known.or_else(|| policy.users.values().next());
            let matched = hash.is_some_and(|hash| verify(&self.password, hash));
            matched && known.is_some()
        });

        if right {
            let mut remembered = lock(&policy.remembered);
            if remembered.len() >= MAX_REMEMBERED {
                remembered.clear();
            }
            remembered.insert(self.digest);
        }
        lock(&policy.pending).remove(&self.digest);
        right.then_some(self.user)
    }
}

fn verify(password: &[u8], hash: &str) -> bool {
    if hash.starts_with("$argon2id$") {
        Argon2::default().verify_password(password, hash).is_ok()
    } else {
        bcrypt::verify(password, hash).unwrap_or(false)
    }
}

/// `Basic base64(user:password)`, or nothing usable.
fn parse_credential(header: &[u8]) -> Option<(String, Vec<u8>)> {
    if header.len() > MAX_HEADER_BYTES {
        return None;
    }
    let header = std::str::from_utf8(header).ok()?.trim();
    let (scheme, encoded) = header.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let mut decoded = BASE64.decode(encoded.trim()).ok()?;
    let colon = decoded.iter().position(|byte| *byte == b':')?;
    let password = decoded.split_off(colon + 1);
    decoded.truncate(colon);
    Some((String::from_utf8(decoded).ok()?, password))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// How many passwords this process hashes at once: half the cores, so that a flood of guesses cannot
/// take every core from the requests behind it.
#[must_use]
pub fn hashing_slots() -> usize {
    std::thread::available_parallelism()
        .map_or(1, |cores| cores.get() / 2)
        .max(1)
}

struct Slots {
    free: Mutex<usize>,
    returned: Condvar,
}

fn slots() -> &'static Slots {
    static SLOTS: OnceLock<Slots> = OnceLock::new();
    SLOTS.get_or_init(|| Slots {
        free: Mutex::new(hashing_slots()),
        returned: Condvar::new(),
    })
}

/// One held hashing slot, given back when dropped.
struct Slot;

impl Slot {
    fn take() -> Slot {
        let slots = slots();
        let mut free = lock(&slots.free);
        while *free == 0 {
            free = slots
                .returned
                .wait(free)
                .unwrap_or_else(PoisonError::into_inner);
        }
        *free -= 1;
        Slot
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let slots = slots();
        *lock(&slots.free) += 1;
        slots.returned.notify_one();
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ratelimit::KeyMode;

    /// bcrypt at the lowest cost, so a test does not spend its time hashing.
    pub(crate) fn cheap_hash(password: &str) -> String {
        bcrypt::hash(password, 4).expect("hashes")
    }

    fn policy(users: &[(&str, &str)], attempts: u32) -> Arc<BasicAuth> {
        let users = users
            .iter()
            .map(|(name, password)| (name.to_string(), cheap_hash(password)))
            .collect();
        let limit = RateLimitPolicy::new(
            KeyMode::Ip,
            None,
            attempts,
            Duration::from_secs(60),
            None,
            None,
        )
        .expect("a limit");
        Arc::new(BasicAuth::new(
            "Test".to_string(),
            users,
            PathScope::default(),
            limit,
        ))
    }

    fn header(user: &str, password: &str) -> Vec<u8> {
        format!("Basic {}", BASE64.encode(format!("{user}:{password}"))).into_bytes()
    }

    fn peer() -> Option<IpAddr> {
        Some("192.0.2.1".parse().expect("an address"))
    }

    /// Run a request through both steps: `Ok(user)`, or the refusal's name.
    fn admit(auth: &Arc<BasicAuth>, header: Option<&[u8]>) -> Result<String, &'static str> {
        match auth.begin(header, peer(), Instant::now()) {
            AuthStep::Allowed(user) => Ok(user),
            AuthStep::Challenge => Err("challenge"),
            AuthStep::Limited(_) => Err("limited"),
            AuthStep::Verify(attempt) => attempt.verify().ok_or("challenge"),
        }
    }

    #[test]
    fn the_right_password_passes_and_nothing_else_does() {
        let auth = policy(&[("alice", "open sesame:with a colon")], 10);
        let right = header("alice", "open sesame:with a colon");
        assert_eq!(admit(&auth, Some(&right)), Ok("alice".to_string()));
        for wrong in [
            header("alice", "open sesame"),
            header("bob", "open sesame:with a colon"),
            header("Alice", "open sesame:with a colon"),
            b"Bearer token".to_vec(),
            b"Basic ???".to_vec(),
            b"Basic".to_vec(),
        ] {
            assert_eq!(admit(&auth, Some(&wrong)), Err("challenge"));
        }
        assert_eq!(admit(&auth, None), Err("challenge"));
    }

    #[test]
    fn argon2id_verifies_too() {
        let hash = hash_password(b"secret", HashAlgorithm::Argon2id).expect("hashes");
        check_hash(&hash).expect("accepted");
        assert!(verify(b"secret", &hash));
        assert!(!verify(b"Secret", &hash));
    }

    #[test]
    fn a_verified_credential_is_remembered_and_costs_no_attempt() {
        let auth = policy(&[("alice", "secret")], 1);
        let right = header("alice", "secret");
        assert_eq!(admit(&auth, Some(&right)), Ok("alice".to_string()));
        for _ in 0..5 {
            assert!(matches!(
                auth.begin(Some(&right), peer(), Instant::now()),
                AuthStep::Allowed(_)
            ));
        }
    }

    #[test]
    fn requests_arriving_together_share_one_attempt() {
        let auth = policy(&[("alice", "secret")], 1);
        let right = header("alice", "secret");
        let waiting: Vec<_> = (0..5)
            .map(|_| auth.begin(Some(&right), peer(), Instant::now()))
            .collect();
        for step in waiting {
            let AuthStep::Verify(attempt) = step else {
                panic!("expected a verification, got {step:?}");
            };
            assert_eq!(attempt.verify().as_deref(), Some("alice"));
        }
    }

    #[test]
    fn guessing_runs_out_of_attempts() {
        let auth = policy(&[("alice", "secret")], 2);
        for guess in ["a", "b"] {
            assert_eq!(
                admit(&auth, Some(&header("alice", guess))),
                Err("challenge")
            );
        }
        assert_eq!(admit(&auth, Some(&header("alice", "c"))), Err("limited"));
        // The right password is a new attempt for this client as well.
        assert_eq!(
            admit(&auth, Some(&header("alice", "secret"))),
            Err("limited")
        );
    }

    #[test]
    fn a_unix_listener_without_a_peer_still_throttles_guesses() {
        let auth = policy(&[("alice", "secret")], 1);
        let step = auth.begin(Some(&header("alice", "wrong")), None, Instant::now());
        let AuthStep::Verify(attempt) = step else {
            panic!("expected a verification, got {step:?}");
        };
        assert!(attempt.verify().is_none());
        assert!(matches!(
            auth.begin(Some(&header("alice", "wrong2")), None, Instant::now()),
            AuthStep::Limited(_)
        ));
    }

    #[test]
    fn a_locked_policy_admits_nobody() {
        let auth = Arc::new(BasicAuth::locked("Test"));
        assert!(auth.covers_any("/anything", &[], &ScriptExtensions::php()));
        assert_eq!(
            admit(&auth, Some(&header("alice", "secret"))),
            Err("challenge")
        );
    }

    #[test]
    fn only_strong_hashes_are_accepted() {
        check_hash(&cheap_hash("x")).expect("bcrypt");
        for refused in [
            "secret",
            "$apr1$abcdefgh$ijklmnopqrstuvwxyz012",
            "{SHA}5en6G6MezRroT3XKqkdPOmY/BfQ=",
            "$2y$05$tooshort",
            "$argon2i$v=19$m=19456,t=2,p=1$c29tZXNhbHQ$aGFzaGhhc2hoYXNo",
        ] {
            assert!(check_hash(refused).is_err(), "{refused}");
        }
        let expensive = cheap_hash("x").replacen("$04$", "$31$", 1);
        assert!(check_hash(&expensive).expect_err("refused").contains("31"));
    }

    #[test]
    fn a_users_file_is_read_line_by_line() {
        let hash = cheap_hash("x");
        let text = format!("\u{feff}# staff\r\n\r\nalice:{hash}\r\nbob:{hash}\r\n");
        let users = parse_users_file(&text).expect("parses");
        assert_eq!(users.keys().collect::<Vec<_>>(), ["alice", "bob"]);

        let twice = parse_users_file(&format!("a:{hash}\na:{hash}\n")).expect_err("refused");
        assert!(twice.contains("line 2"), "{twice}");
        let plain = parse_users_file("alice:hunter2\n").expect_err("refused");
        assert!(
            plain.contains("line 1") && !plain.contains("hunter2"),
            "{plain}"
        );
    }

    #[test]
    fn mixed_hash_costs_are_refused() {
        let cheap = bcrypt::hash("x", 4).expect("a cheap hash");
        let expensive = bcrypt::hash("y", 6).expect("an expensive hash");
        let err = parse_users_file(&format!("alice:{cheap}\nbob:{expensive}\n"))
            .expect_err("mixed costs leak user names by timing");
        assert!(
            err.contains("bob") && err.contains("same algorithm"),
            "{err}"
        );
    }
}
