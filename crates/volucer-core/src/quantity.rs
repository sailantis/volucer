//! Byte sizes and time spans, written with their unit beside the number.
//!
//! # Why the unit moved out of the key
//!
//! Every size and duration in this file used to carry its unit in the *key* — `max_body_bytes`,
//! `request_timeout`, `max_age`. That rule is sound where it is written down, and its reason is
//! at [`RateLimitConfig::interval_ms`](crate::config::RateLimitConfig): a number with its unit in the
//! name cannot be misread, and a duration parser is a parser the configuration file does not
//! otherwise have.
//!
//! It stops paying at the ranges an HTTP cache needs. A lifetime spans `0s` to `365d`, and
//! `max_ttl_s = 31536000` is a number nobody reads correctly at a glance; a byte bound spans
//! kilobytes to gigabytes, and `max_body_bytes = 268435456` has to be counted in digits. Every
//! comparable server accepts `"365d"` and `"256MiB"` for exactly that reason, and refusing the form
//! an operator copies from nginx or Varnish is a worse trade than one new parser.
//!
//! So the whole file moves to one convention: **unit-bearing values, unit-free keys**. This module is
//! that parser, and it is one parser rather than one per feature, because two spellings of `"2MiB"`
//! in one file is the ambiguity the migration exists to remove.
//!
//! # The four spellings of a byte size, and the one that is refused
//!
//! - **IEC**, and what the documentation and every example use: `KiB`, `MiB`, `GiB`, `TiB`. These are
//!   the correct names for 2^10, 2^20 and 2^30 bytes, so `"256MiB"` means what it says with no
//!   convention to remember.
//! - **Bare binary**, accepted because every other server uses it: `K`, `M`, `G`, `T`, also powers of
//!   1024. nginx's `client_max_body_size 32m` and Varnish's `malloc,64M` are both 1024-based, so
//!   refusing the form would make a copied line fail. `"256M"` and `"256MiB"` are one number.
//! - **Plain integers**, always accepted and canonical: `268435456`.
//! - **SI decimal — `KB`, `MB`, `GB`, `TB` — refused by name.** This is the one deliberate refusal,
//!   and the reason is that the mistake is silent: `"100MB"` in a cache bound almost certainly means
//!   100 MiB, and reading it as 100,000,000 bytes is a 4.8% shortfall no test would notice. The
//!   refusal names both correct spellings and the exact conversion.
//!
//! The IEC forms also remove the one real ambiguity between the two families: `"60m"` is sixty
//! minutes and `"60MiB"` is sixty mebibytes, where a bare `m` and a bare `M` differ only in case.
//!
//! # Case is significant, and each family refuses the other's units
//!
//! `"1m"` is one minute and `"1M"` is one mebibyte. Each is refused in the other's field *by the name
//! of the other unit*, because a size parser that read `"5m"` as five of something and a duration
//! parser that read `"5M"` as five of something else are both the silent-wrong-number failure this
//! module exists to prevent.
//!
//! # A duration has no unit-free spelling, and a byte size does
//!
//! That asymmetry is deliberate. A byte has exactly one base unit — there is no plausible reading of
//! `4096` in a size field other than 4096 bytes — so a bare integer is accepted and is what `check`
//! and `config.describe` print. A duration has several: milliseconds in every key that spelled its
//! unit `_ms`, seconds in the ones that spelled it `_s` or `_seconds`. A bare integer would therefore
//! mean one thing here and another there, and the migration would turn
//! `job_lease = 60` into sixty milliseconds without a single line changing meaning visibly.
//! So a duration must state its unit, and the refusal says so.
//!
//! # What a value is not allowed to be
//!
//! No leading `+`, no whitespace, no fractional component (`"1.5MiB"`, `"0.5s"`), no unknown unit, and
//! no value whose conversion overflows `u64`. Each is refused with the offending text and, for the
//! two cases where a person needs arithmetic — a refused SI size, a wrong-family unit — the exact
//! spelling that would work.

use std::fmt;
use std::time::Duration;

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The largest byte size this file can express, which is also the parser's overflow boundary.
const MAX_BYTES: u64 = u64::MAX;

/// The largest duration this file can express, in nanoseconds.
///
/// `u64` nanoseconds is 584 years, and every unit below is multiplied with `checked_mul` against it,
/// so a duration that overflows is a number an operator mistyped rather than a limit being enforced.
const MAX_NANOS: u128 = u64::MAX as u128;

/// A number of bytes, written as an integer or with a unit.
///
/// Parsed once at startup, so the request path only ever reads [`ByteSize::as_u64`]. Serializes as a
/// plain integer, which is what makes `config.describe` and `volucer check` print one resolved
/// spelling rather than echoing whatever the file happened to contain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct ByteSize(u64);

impl ByteSize {
    /// A size in bytes, for a default or a computed bound.
    #[must_use]
    pub const fn from_bytes(bytes: u64) -> Self {
        ByteSize(bytes)
    }

    /// The size in bytes.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// The size as a `usize`, saturating rather than wrapping on a platform too narrow to hold it.
    ///
    /// Every bound in this file reaches an allocator or a length counter that takes a `usize`, and a
    /// silent truncation on a 32-bit target would turn a 4 GiB bound into 0 — a cache that holds
    /// nothing, or a body limit that refuses everything. Saturating is the direction that keeps the
    /// bound honest: it becomes the platform's maximum rather than a different number.
    #[must_use]
    pub fn as_usize(self) -> usize {
        usize::try_from(self.0).unwrap_or(usize::MAX)
    }

    /// Whether this states nothing at all, which several keys read as "unlimited" or "off".
    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    /// Clamp to a ceiling, for a value an operator may write larger than a hard limit.
    #[must_use]
    pub fn min(self, ceiling: ByteSize) -> ByteSize {
        ByteSize(self.0.min(ceiling.0))
    }
}

impl fmt::Display for ByteSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The integer is the canonical spelling, and the one `check` prints. Keeping the human form
        // out of `Display` is deliberate: two renderings of one setting in logs and in a report is
        // how an operator comes to believe a file says something it does not.
        write!(f, "{}", self.0)
    }
}

impl Serialize for ByteSize {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(self.0)
    }
}

impl<'de> Deserialize<'de> for ByteSize {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(ByteSizeVisitor)
    }
}

struct ByteSizeVisitor;

impl Visitor<'_> for ByteSizeVisitor {
    type Value = ByteSize;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "a byte size: a plain integer of bytes such as 268435456, or a string with a unit such \
             as \"256MiB\" or \"256M\"",
        )
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
        Ok(ByteSize(value))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
        // TOML integers are signed, so a negative size reaches here rather than `visit_u64`. It is
        // refused rather than cast: `-1` as a bound is either a typo or an attempt to mean
        // "unlimited", and both are better answered by the message than by 18446744073709551615.
        match u64::try_from(value) {
            Ok(bytes) => Ok(ByteSize(bytes)),
            Err(_) => Err(E::custom(format!(
                "a byte size cannot be negative, and {value} is; remove the minus sign"
            ))),
        }
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        parse_bytes(value).map(ByteSize).map_err(E::custom)
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
        self.visit_str(&value)
    }
}

/// A span of time, written with its unit.
///
/// Compound and summed: `"1m15s"`, `"1h30m"`, `"2d12h"`. Serializes as a canonical string built from
/// the largest unit that divides the value exactly, so a `config.describe` document round-trips
/// through [`parse_duration`] unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct TimeSpan(Duration);

impl TimeSpan {
    /// A span from a [`Duration`], for a default or a computed value.
    #[must_use]
    pub const fn from_duration(duration: Duration) -> Self {
        TimeSpan(duration)
    }

    /// A span of whole milliseconds.
    #[must_use]
    pub const fn from_millis(millis: u64) -> Self {
        TimeSpan(Duration::from_millis(millis))
    }

    /// A span of whole seconds.
    #[must_use]
    pub const fn from_secs(secs: u64) -> Self {
        TimeSpan(Duration::from_secs(secs))
    }

    /// The span as a [`Duration`], which is what every caller in this workspace already expects.
    #[must_use]
    pub const fn as_duration(self) -> Duration {
        self.0
    }

    /// Whole milliseconds, saturating at `u64::MAX`. For a key that rounds to a millisecond.
    #[must_use]
    pub fn as_millis(self) -> u64 {
        u64::try_from(self.0.as_millis()).unwrap_or(u64::MAX)
    }

    /// Whole seconds, truncating a sub-second remainder. For a key that states a lifetime in seconds
    /// and cannot express a fraction of one.
    #[must_use]
    pub fn as_secs(self) -> u64 {
        self.0.as_secs()
    }

    /// Whether this is zero, which several keys read as "off" rather than as an error.
    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.0.is_zero()
    }

    /// Clamp to a ceiling, for a lifetime an operator may write longer than a hard limit.
    #[must_use]
    pub fn min(self, ceiling: TimeSpan) -> TimeSpan {
        TimeSpan(self.0.min(ceiling.0))
    }
}

impl fmt::Display for TimeSpan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&render_duration(self.0))
    }
}

impl Serialize for TimeSpan {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&render_duration(self.0))
    }
}

impl<'de> Deserialize<'de> for TimeSpan {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(SpanVisitor)
    }
}

struct SpanVisitor;

impl Visitor<'_> for SpanVisitor {
    type Value = TimeSpan;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "a time span with a unit, such as \"30s\", \"500ms\" or \"1m15s\"; a bare integer is \
             refused because a duration has more than one plausible base unit",
        )
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
        Err(E::custom(bare_integer_refusal(value)))
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
        Err(E::custom(bare_integer_refusal(value)))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        parse_duration(value).map(TimeSpan).map_err(E::custom)
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
        self.visit_str(&value)
    }
}

/// The refusal a bare integer gets in a duration field, with both readings spelled out.
///
/// It names `ms` and `s` because those are the two units the keys this replaced used, so an operator
/// converting `request_timeout = 30000` is told exactly which spelling reproduces their number.
fn bare_integer_refusal(value: impl fmt::Display) -> String {
    format!(
        "a time span must state its unit, and {value} is a bare number: write \"{value}ms\" for \
         milliseconds, \"{value}s\" for seconds, or a compound form such as \"1m15s\" — a bare \
         integer used to mean milliseconds in some keys and seconds in others, so it is refused \
         rather than guessed"
    )
}

/// Parse a byte size: a plain integer of bytes, or a number with a unit.
///
/// See the module documentation for the four accepted spellings and the one that is refused. The
/// error text names the offending token and, where a conversion exists, the spelling that would work.
pub fn parse_bytes(text: &str) -> Result<u64, String> {
    if text.is_empty() {
        return Err(
            "a byte size cannot be empty: write a number such as 268435456, or one with a \
                    unit such as \"256MiB\""
                .to_string(),
        );
    }
    if text.chars().any(|ch| ch.is_whitespace() || ch == '+') {
        return Err(format!(
            "a byte size cannot contain whitespace or a leading plus sign, and {text:?} does: \
             write it as one token, e.g. \"1GiB\""
        ));
    }

    // The digits end at the first byte that is not one. Everything after is the unit, and a second
    // number is a fraction or a typo rather than a compound size — bytes do not sum.
    let split = text
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(text.len());
    let (digits, unit) = text.split_at(split);

    if digits.is_empty() {
        return Err(match unit {
            "" => "a byte size must be a number".to_string(),
            _ => format!(
                "{text:?} does not begin with a number; a byte size is digits followed by an \
                 optional unit, e.g. \"256MiB\" or 268435456"
            ),
        });
    }

    let count: u64 = digits.parse().map_err(|_| {
        format!(
            "{digits:?} is not a number this can read: a byte size is a plain integer of at most \
             {} digits",
            u64::MAX.to_string().len()
        )
    })?;

    let multiplier = match unit {
        "" | "B" => 1,
        "K" | "KiB" => 1024,
        "M" | "MiB" => 1024 * 1024,
        "G" | "GiB" => 1024 * 1024 * 1024,
        "T" | "TiB" => 1024_u64.pow(4),
        // The one deliberate refusal. See the module documentation: reading `"100MB"` as
        // 100,000,000 bytes is a 4.8% shortfall from what the operator meant, and it is invisible.
        "KB" | "kB" | "kb" => {
            return Err(format!(
                "{text:?} uses the decimal SI unit KB, which this reads as 10^3 rather than 2^10; \
                 write \"{}KiB\" for {} bytes, or a plain integer",
                count,
                checked_bytes(count, 1024, text)?
            ))
        }
        "MB" | "mB" | "mb" => {
            return Err(format!(
                "{text:?} uses the decimal SI unit MB, which this reads as 10^6 rather than 2^20; \
                 write \"{}MiB\" for {} bytes, or a plain integer",
                count,
                checked_bytes(count, 1024 * 1024, text)?
            ))
        }
        "GB" | "gB" | "gb" => {
            return Err(format!(
                "{text:?} uses the decimal SI unit GB, which this reads as 10^9 rather than 2^30; \
                 write \"{}GiB\" for {} bytes, or a plain integer",
                count,
                checked_bytes(count, 1024 * 1024 * 1024, text)?
            ))
        }
        "TB" | "tB" | "tb" => {
            return Err(format!(
                "{text:?} uses the decimal SI unit TB, which this reads as 10^12 rather than 2^40; \
                 write \"{}TiB\" for {} bytes, or a plain integer",
                count,
                checked_bytes(count, 1024_u64.pow(4), text)?
            ))
        }
        // The other family's units, refused by the name of what they mean in that family. Case is
        // significant here, which is exactly why `MiB` is the documented form: a bare `m` and a bare
        // `M` differing only in case is the mistake a shared parser would otherwise produce.
        "ns" | "us" | "µs" | "ms" | "s" => {
            return Err(format!(
                "{text:?} ends in {unit:?}, which is a time unit; a byte size wants `M` (or `MiB`) \
                 for mebibytes, or a plain integer of bytes"
            ))
        }
        "m" | "h" | "d" => {
            return Err(format!(
                "{text:?} ends in {unit:?}, which is a time unit ({}); a byte size wants `M` (or \
                 `MiB`) for mebibytes, or a plain integer of bytes — note that case is significant, \
                 so `{count}M` is {} bytes",
                duration_meaning(unit),
                checked_bytes(count, 1024 * 1024, text)?
            ))
        }
        _ => {
            return Err(format!(
                "{text:?} ends in the unknown unit {unit:?}; a byte size accepts B, KiB, MiB, GiB, \
                 TiB, the bare binary forms K, M, G, T, or a plain integer"
            ))
        }
    };

    checked_bytes(count, multiplier, text)
}

/// Multiply, refusing an overflow rather than wrapping to a number the operator did not write.
fn checked_bytes(count: u64, multiplier: u64, text: &str) -> Result<u64, String> {
    count.checked_mul(multiplier).ok_or_else(|| {
        format!(
            "{text:?} is larger than the largest byte size this file can express: {count} × \
             {multiplier} overflows {MAX_BYTES}"
        )
    })
}

/// What a duration unit means, for a message that has to explain the confusion.
fn duration_meaning(unit: &str) -> &'static str {
    match unit {
        "m" => "minutes",
        "h" => "hours",
        "d" => "days",
        _ => "a time unit",
    }
}

/// Parse a time span: one or more `number unit` components, summed.
///
/// See the module documentation for why a bare integer is refused here and accepted for a byte size.
pub fn parse_duration(text: &str) -> Result<Duration, String> {
    if text.is_empty() {
        return Err(
            "a time span cannot be empty: write a unit with the number, such as \"30s\""
                .to_string(),
        );
    }
    if text.chars().any(|ch| ch.is_whitespace() || ch == '+') {
        return Err(format!(
            "a time span cannot contain whitespace or a leading plus sign, and {text:?} does: write \
             it as one token, e.g. \"1m15s\""
        ));
    }
    if text.contains('.') {
        // Refused before the split below can read the point as a unit, because "0.5s" would
        // otherwise be reported as an unknown unit "." — true, and of no help to whoever wrote it.
        return Err(format!(
            "{text:?} has a fractional number; a time span is whole units, so write milliseconds \
             instead, e.g. \"500ms\" for half a second"
        ));
    }
    if text.chars().all(|ch| ch.is_ascii_digit()) {
        return Err(bare_integer_refusal(text));
    }

    let mut nanos: u128 = 0;
    let mut rest = text;
    let mut components = 0usize;

    while !rest.is_empty() {
        let split = rest
            .find(|ch: char| !ch.is_ascii_digit())
            .unwrap_or(rest.len());
        let (digits, tail) = rest.split_at(split);

        if digits.is_empty() {
            // A unit with no number in front of it, or a leading `.` from a fractional value.
            return Err(if tail.starts_with('.') {
                format!(
                    "{text:?} has a fractional number; a time span is whole units, so write \
                     milliseconds instead, e.g. \"500ms\" for half a second"
                )
            } else {
                format!(
                    "{text:?} has a unit with no number in front of it; every component is a \
                     number then a unit, e.g. \"1m15s\""
                )
            });
        }

        let count: u64 = digits.parse().map_err(|_| {
            format!("{digits:?} in {text:?} is not a number this can read: at most 20 digits")
        })?;

        // The unit runs to the next digit, so `1m15s` splits into `1`+`m` then `15`+`s`.
        let unit_end = tail
            .find(|ch: char| ch.is_ascii_digit())
            .unwrap_or(tail.len());
        let unit = &tail[..unit_end];
        rest = &tail[unit_end..];

        let unit_nanos: u128 = match unit {
            "" => {
                return Err(format!(
                    "{text:?} has a number with no unit; every component states one, and the \
                     accepted units are ns, us, ms, s, m, h and d"
                ))
            }
            "ns" => 1,
            "us" | "µs" => 1_000,
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "m" => 60 * 1_000_000_000,
            "h" => 3_600 * 1_000_000_000,
            "d" => 86_400 * 1_000_000_000,
            // The other family's units, refused by what they mean there. `M` without the `i` is a
            // byte unit, and `"5M"` in a lifetime field is a mistyped bound rather than five
            // minutes.
            "MiB" | "GiB" | "TiB" | "KiB" | "MB" | "GB" | "TB" | "KB" => {
                return Err(format!(
                    "{text:?} ends in {unit:?}, which is a byte size; a time span wants a duration \
                     unit — ns, us, ms, s, m, h or d — and note that case is significant, so `{count}m` \
                     is {} minutes",
                    count
                ))
            }
            "K" | "M" | "G" | "T" | "B" => {
                return Err(format!(
                    "{text:?} ends in {unit:?}, which is a byte size; a time span wants a duration \
                     unit — ns, us, ms, s, m, h or d — and note that case is significant, so \
                     `{count}m` is minutes and `{count}s` is seconds"
                ))
            }
            _ => {
                return Err(format!(
                    "{text:?} ends in the unknown unit {unit:?}; a time span accepts ns, us, ms, s, \
                     m, h and d, and components may be summed such as \"1m15s\""
                ))
            }
        };

        let scaled = u128::from(count).checked_mul(unit_nanos).ok_or_else(|| {
            format!("{count}{unit} in {text:?} is too large to express as a time span")
        })?;
        nanos = nanos.checked_add(scaled).ok_or_else(|| {
            format!("{text:?} sums to more than the longest time span this file can express")
        })?;
        components += 1;
    }

    if components == 0 {
        return Err(format!("{text:?} states no time span"));
    }
    if nanos > MAX_NANOS {
        return Err(format!(
            "{text:?} is longer than the largest time span this file can express"
        ));
    }

    Ok(Duration::from_nanos(nanos as u64))
}

/// Render a [`Duration`] in the largest unit that divides it exactly.
///
/// The inverse of [`parse_duration`], and the reason a `config.describe` document can be read back:
/// `30s` stays `"30s"`, and `1.5s` becomes `"1500ms"` rather than a fractional form the parser
/// would refuse. Sub-microsecond values fall back to `ns`, which is the only unit that cannot lose
/// precision.
fn render_duration(duration: Duration) -> String {
    let nanos = duration.as_nanos();
    if nanos == 0 {
        return "0s".to_string();
    }
    const DAY: u128 = 86_400 * 1_000_000_000;
    const HOUR: u128 = 3_600 * 1_000_000_000;
    const MINUTE: u128 = 60 * 1_000_000_000;
    const SECOND: u128 = 1_000_000_000;
    const MILLI: u128 = 1_000_000;

    for (unit_nanos, suffix) in [
        (DAY, "d"),
        (HOUR, "h"),
        (MINUTE, "m"),
        (SECOND, "s"),
        (MILLI, "ms"),
    ] {
        if nanos.is_multiple_of(unit_nanos) {
            return format!("{}{suffix}", nanos / unit_nanos);
        }
    }
    // A duration the configuration can express only in nanoseconds. `TimeSpan` is built from a
    // `Duration` the caller chose, so this is reachable from code rather than from a file.
    if nanos.is_multiple_of(1_000) {
        format!("{}us", nanos / 1_000)
    } else {
        format!("{nanos}ns")
    }
}

/// Every key this release moved its unit out of the name and into the value.
///
/// **A table, not a field.** The alternative — a `skip_serializing` shim beside every renamed field —
/// was written first and abandoned: it makes a rename a three-line change in one struct and a
/// five-line change in another, it has to be remembered for every new table, and it turns a struct
/// literal in nine crates into a compile error. `deny_unknown_fields` reads the whole document before
/// any type is built, so one scan of the raw TOML catches every one of them, including the ones a
/// struct change would forget, and it catches `-o key=value` on the command line for the same reason.
///
/// Each entry is `(path suffix that names the key, new path suffix, unit)`. The *suffix* is matched
/// against the end of a dotted path, so `backends.app.request_timeout_ms` and
/// `sites.blog.routes[0].rate_limit.interval_ms` are found without this table having to know where
/// each table may appear.
pub struct LegacyUnit {
    /// The old key, without its table path.
    pub old: &'static str,
    /// The replacement key, without its table path.
    pub new: &'static str,
    /// How the old number converts, and therefore what a suggestion says.
    pub unit: Unit,
}

/// How an old key's number was read, which is what a suggestion has to preserve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    /// The number was bytes; a bare integer still means bytes, so the suggestion is the bare size.
    Bytes,
    /// The number was *megabytes*, and the new key takes a byte size — the one conversion that
    /// would otherwise be a silent factor of 1024.
    Megabytes,
    /// The number was milliseconds.
    Milliseconds,
    /// The number was seconds — the conversion that would otherwise be a silent factor of 1000.
    Seconds,
    /// The number was a count of seconds inside a wire header, where the unit never appears in a
    /// configuration file. Included so the table is exhaustive rather than because it can be typed.
    Unchanged,
}

/// The table of moved keys.
///
/// Ordered longest-old-first at the point of use, so `idle_ping_ms` is not first matched by a
/// shorter suffix. Every entry here also appears in the documentation's migration table, and the
/// `volucer check` report names the new spelling — so an operator has three sources and they agree.
pub const LEGACY_UNIT_KEYS: &[LegacyUnit] = &[
    LegacyUnit {
        old: "max_body_bytes",
        new: "max_body",
        unit: Unit::Bytes,
    },
    LegacyUnit {
        old: "stream_threshold_bytes",
        new: "stream_threshold",
        unit: Unit::Bytes,
    },
    LegacyUnit {
        old: "shutdown_timeout_ms",
        new: "shutdown_timeout",
        unit: Unit::Milliseconds,
    },
    LegacyUnit {
        old: "interval_ms",
        new: "interval",
        unit: Unit::Milliseconds,
    },
    LegacyUnit {
        old: "request_timeout_ms",
        new: "request_timeout",
        unit: Unit::Milliseconds,
    },
    LegacyUnit {
        old: "reload_timeout_ms",
        new: "reload_timeout",
        unit: Unit::Milliseconds,
    },
    LegacyUnit {
        old: "drain_timeout_ms",
        new: "drain_timeout",
        unit: Unit::Milliseconds,
    },
    LegacyUnit {
        old: "ready_timeout_ms",
        new: "ready_timeout",
        unit: Unit::Milliseconds,
    },
    LegacyUnit {
        old: "restart_backoff_ms",
        new: "restart_backoff",
        unit: Unit::Milliseconds,
    },
    LegacyUnit {
        old: "idle_ping_ms",
        new: "idle_ping",
        unit: Unit::Milliseconds,
    },
    LegacyUnit {
        old: "idle_timeout_ms",
        new: "idle_timeout",
        unit: Unit::Milliseconds,
    },
    LegacyUnit {
        old: "stream_idle_timeout_ms",
        new: "stream_idle_timeout",
        unit: Unit::Milliseconds,
    },
    LegacyUnit {
        old: "read_timeout_ms",
        new: "read_timeout",
        unit: Unit::Milliseconds,
    },
    LegacyUnit {
        old: "timeout_ms",
        new: "timeout",
        unit: Unit::Milliseconds,
    },
    LegacyUnit {
        old: "memory_limit_mb",
        new: "memory_limit",
        unit: Unit::Megabytes,
    },
    LegacyUnit {
        old: "max_multirange_bytes",
        new: "max_multirange",
        unit: Unit::Bytes,
    },
    LegacyUnit {
        old: "max_frame_bytes",
        new: "max_frame",
        unit: Unit::Bytes,
    },
    LegacyUnit {
        old: "max_message_bytes",
        new: "max_message",
        unit: Unit::Bytes,
    },
    LegacyUnit {
        old: "min_length",
        new: "min",
        unit: Unit::Bytes,
    },
    LegacyUnit {
        old: "job_lease_seconds",
        new: "job_lease",
        unit: Unit::Seconds,
    },
    LegacyUnit {
        old: "idle_timeout_seconds",
        new: "idle_timeout",
        unit: Unit::Seconds,
    },
    LegacyUnit {
        old: "call_timeout_seconds",
        new: "call_timeout",
        unit: Unit::Seconds,
    },
    LegacyUnit {
        old: "max_age_s",
        new: "max_age",
        unit: Unit::Seconds,
    },
    LegacyUnit {
        old: "alt_svc_ma_seconds",
        new: "alt_svc_max_age",
        unit: Unit::Seconds,
    },
];

impl LegacyUnit {
    /// The suggestion for a value that was written under the old key.
    ///
    /// `raw` is the TOML value as written, so a number the operator typed is what gets converted
    /// rather than a string this cannot read. A value that is not a number is handed back unchanged:
    /// the key is still wrong, and the message can still name the replacement.
    #[must_use]
    pub fn suggest(&self, raw: &toml::Value) -> String {
        let Some(number) = raw.as_integer().and_then(|n| u64::try_from(n).ok()) else {
            return raw.to_string();
        };
        match self.unit {
            Unit::Bytes => suggest_bytes(number),
            Unit::Megabytes => suggest_bytes(number.saturating_mul(1024 * 1024)),
            Unit::Milliseconds => suggest_millis(number),
            Unit::Seconds => suggest_secs(number),
            Unit::Unchanged => number.to_string(),
        }
    }

    /// The sentence a file with this key gets.
    #[must_use]
    pub fn refusal(&self, path: &str, raw: &toml::Value) -> String {
        format!(
            "{path} carries its unit in the value now rather than in the key: write `{} = {}` \
             (the old spelling is no longer read, and `{}` is the replacement)",
            self.new,
            self.suggest(raw),
            self.old
        )
    }
}

/// Find the first moved key anywhere in a configuration table.
///
/// Walks every table and array-of-tables, so a key is found wherever its table sits: the same entry
/// serves `[server].request_timeout_ms`, `[backends.app].request_timeout_ms` and a route's
/// `rate_limit.interval_ms` without this walk having to know the schema.
///
/// **A table's keys before its children**, so a table that names two moved keys reports the one the
/// operator wrote first in the file rather than one chosen by hash order.
pub fn find_legacy_unit_key(
    table: &toml::Table,
) -> Option<(String, &'static LegacyUnit, toml::Value)> {
    find_legacy_in("", table)
}

fn find_legacy_in(
    prefix: &str,
    table: &toml::Table,
) -> Option<(String, &'static LegacyUnit, toml::Value)> {
    for (key, value) in table {
        if let Some(entry) = LEGACY_UNIT_KEYS.iter().find(|entry| entry.old == key) {
            let path = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            return Some((path, entry, value.clone()));
        }
    }
    for (key, value) in table {
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        let found = match value {
            toml::Value::Table(child) => find_legacy_in(&path, child),
            toml::Value::Array(items) => items.iter().enumerate().find_map(|(index, item)| {
                item.as_table()
                    .and_then(|child| find_legacy_in(&format!("{path}[{index}]"), child))
            }),
            _ => None,
        };
        if found.is_some() {
            return found;
        }
    }
    None
}

/// Render a byte count as the shortest TOML value that reproduces it, for a refusal message.
///
/// Used by the shims that moved a unit out of a key: an operator who wrote
/// `max_body_bytes = 33554432` is told to write `max_body = "32MiB"`, which is the spelling the
/// documentation uses and is far easier to check against intent than the digits. A value no IEC
/// unit divides exactly falls back to the plain integer, which is always accepted.
#[must_use]
pub fn suggest_bytes(bytes: u64) -> String {
    for (unit, suffix) in [
        (1024_u64.pow(4), "TiB"),
        (1024_u64.pow(3), "GiB"),
        (1024_u64.pow(2), "MiB"),
        (1024, "KiB"),
    ] {
        if bytes >= unit && bytes.is_multiple_of(unit) {
            return format!("\"{}{suffix}\"", bytes / unit);
        }
    }
    bytes.to_string()
}

/// Render a millisecond count as a unit-bearing duration, quoted, for a refusal message.
///
/// The `_ms` keys are the ones this migration converted most often, so the shim for them always has
/// an exact answer: `30000` becomes `"30s"` and `500` becomes `"500ms"`.
#[must_use]
pub fn suggest_millis(millis: u64) -> String {
    format!("\"{}\"", render_duration(Duration::from_millis(millis)))
}

/// Render a second count as a unit-bearing duration, quoted, for a refusal message.
///
/// The `_s` and `_seconds` keys need their own entry point, because reading their number as
/// milliseconds would be the silent-factor-of-1000 error this migration exists to avoid.
#[must_use]
pub fn suggest_secs(secs: u64) -> String {
    format!("\"{}\"", render_duration(Duration::from_secs(secs)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_migrated_key_is_told_the_spelling_that_reproduces_its_number() {
        // The shims exist so an operator does not have to do arithmetic, so the suggestion has to be
        // exact rather than approximate: `33554432` is `"32MiB"`, and `30000` milliseconds is
        // `"30s"`.
        assert_eq!(suggest_bytes(1024 * 1024 * 1024), "\"1GiB\"");
        assert_eq!(suggest_bytes(32 * 1024 * 1024), "\"32MiB\"");
        assert_eq!(suggest_bytes(1024), "\"1KiB\"");
        assert_eq!(suggest_bytes(0), "0");
        assert_eq!(suggest_bytes(1000), "1000");
        assert_eq!(suggest_millis(30_000), "\"30s\"");
        assert_eq!(suggest_millis(500), "\"500ms\"");
        assert_eq!(suggest_millis(90_000), "\"90s\"");
        assert_eq!(suggest_secs(60), "\"1m\"");
        assert_eq!(suggest_secs(3600), "\"1h\"");
    }

    #[test]
    fn a_suggestion_is_always_something_the_parser_accepts() {
        // A refusal that recommends a spelling the parser then rejects is worse than no suggestion,
        // so every rendered form is fed back through the parser.
        for bytes in [0, 1, 512, 1024, 1_048_576, 268_435_456, 1_099_511_627_776] {
            let suggestion = suggest_bytes(bytes);
            let text = suggestion.trim_matches('"');
            assert_eq!(parse_bytes(text), Ok(bytes), "{suggestion}");
        }
        for millis in [0, 1, 999, 30_000, 3_600_000] {
            let suggestion = suggest_millis(millis);
            let text = suggestion.trim_matches('"');
            assert_eq!(
                parse_duration(text),
                Ok(Duration::from_millis(millis)),
                "{suggestion}"
            );
        }
    }

    #[test]
    fn every_accepted_byte_spelling_is_the_same_number() {
        // The three families, and the guarantee that makes them interchangeable: 256 MiB is one
        // number whether it is written with the IEC name, the bare binary form nginx and Varnish
        // use, or as digits.
        assert_eq!(parse_bytes("256MiB"), Ok(268_435_456));
        assert_eq!(parse_bytes("256M"), Ok(268_435_456));
        assert_eq!(parse_bytes("268435456"), Ok(268_435_456));
        assert_eq!(parse_bytes("1K"), Ok(1024));
        assert_eq!(parse_bytes("1KiB"), Ok(1024));
        assert_eq!(parse_bytes("1GiB"), Ok(1_073_741_824));
        assert_eq!(parse_bytes("1TiB"), Ok(1_099_511_627_776));
        assert_eq!(parse_bytes("1T"), Ok(1_099_511_627_776));
        assert_eq!(parse_bytes("0"), Ok(0));
        assert_eq!(parse_bytes("512B"), Ok(512));
    }

    #[test]
    fn a_decimal_si_size_is_refused_with_the_binary_spelling_that_works() {
        // The refusal is the point of the module, so the message has to carry the conversion. An
        // operator who wrote `100MB` meant 104,857,600 bytes, and being told so is the difference
        // between a fixable line and a bound that is quietly 4.8% smaller than intended.
        let err = parse_bytes("100MB").expect_err("decimal SI is refused");
        assert!(err.contains("100MB"), "{err}");
        assert!(err.contains("\"100MiB\""), "{err}");
        assert!(err.contains("104857600"), "{err}");

        for text in ["1KB", "1GB", "1TB", "1kb"] {
            let err = parse_bytes(text).expect_err("every decimal SI size is refused");
            assert!(
                err.contains("KiB") || err.contains("GiB") || err.contains("TiB"),
                "{err}"
            );
        }
    }

    #[test]
    fn a_duration_unit_in_a_byte_field_is_refused_by_the_name_of_what_it_means() {
        // `min` was the key this migration came closest to getting wrong: `min_length` is a byte
        // length, and `"5m"` in it is five *minutes* to whoever wrote it. Refusing the family, and
        // saying which meaning it has, is what turns that into a one-line fix.
        let err = parse_bytes("5m").expect_err("minutes are not bytes");
        assert!(err.contains("minutes"), "{err}");
        assert!(err.contains("5M"), "the fix names the spelling, got: {err}");

        let err = parse_bytes("30s").expect_err("seconds are not bytes");
        assert!(err.contains("time unit"), "{err}");
    }

    #[test]
    fn a_byte_size_that_is_not_a_number_is_refused_rather_than_read_as_zero() {
        for text in [
            "", "MiB", "1.5MiB", " 1MiB", "+1MiB", "1 MiB", "nope", "1XB",
        ] {
            assert!(
                parse_bytes(text).is_err(),
                "{text:?} should not parse as a byte size"
            );
        }
    }

    #[test]
    fn a_byte_size_that_overflows_is_refused_rather_than_wrapping() {
        // 2^64 bytes is not expressible, and a wrap would produce a tiny number from a large one —
        // the direction that turns a bound into no bound at all.
        assert!(parse_bytes("18446744073709551615B").is_ok());
        let err = parse_bytes("18446744073709551615KiB").expect_err("overflow");
        assert!(err.contains("overflow"), "{err}");
    }

    #[test]
    fn compound_durations_are_summed() {
        assert_eq!(parse_duration("1m15s"), Ok(Duration::from_secs(75)));
        assert_eq!(parse_duration("1h30m"), Ok(Duration::from_secs(90 * 60)));
        assert_eq!(
            parse_duration("2d12h"),
            Ok(Duration::from_secs(60 * 60 * 60))
        );
        assert_eq!(parse_duration("500ms"), Ok(Duration::from_millis(500)));
        assert_eq!(parse_duration("1d1h1m1s"), Ok(Duration::from_secs(90_061)));
        assert_eq!(parse_duration("250us"), Ok(Duration::from_micros(250)));
    }

    #[test]
    fn a_duration_component_order_is_the_value_that_is_written_not_a_canonical_form() {
        // Components are summed, not ordered: `1s1m` is the same span as `1m1s`, because the parser
        // has no business reinterpreting a number an operator wrote. Refusing the descending order
        // would be a second rule to learn for no gain.
        assert_eq!(parse_duration("1s1m"), parse_duration("1m1s"));
    }

    #[test]
    fn a_bare_integer_is_refused_as_a_duration_and_the_message_offers_both_readings() {
        // The keys this replaced spelled their unit `_ms` in some places and `_s`/`_seconds` in
        // others, so a bare integer has no single correct reading. Guessing milliseconds would turn
        // `job_lease = 60` into sixty milliseconds without changing a visible character.
        let err = parse_duration("30000").expect_err("a duration must state a unit");
        assert!(err.contains("\"30000ms\""), "{err}");
        assert!(err.contains("\"30000s\""), "{err}");
    }

    #[test]
    fn a_byte_unit_in_a_duration_field_is_refused_by_case() {
        // Case is what separates `m` from `M`, so the refusal has to be about the family rather than
        // about the letter.
        let err = parse_duration("5M").expect_err("M is a byte unit");
        assert!(err.contains("byte size"), "{err}");

        let err = parse_duration("30MiB").expect_err("MiB is a byte unit");
        assert!(err.contains("byte size"), "{err}");

        // And the lowercase form is the duration it looks like.
        assert_eq!(parse_duration("5m"), Ok(Duration::from_secs(300)));
    }

    #[test]
    fn a_fractional_duration_is_refused_with_the_millisecond_spelling() {
        let err = parse_duration("0.5s").expect_err("fractions are refused");
        assert!(err.contains("milliseconds"), "{err}");
        assert!(err.contains("\"500ms\""), "{err}");
    }

    #[test]
    fn a_duration_that_is_not_a_span_is_refused() {
        for text in ["", "s", "1", "1x", " 1s", "+1s", "1 s", "1S"] {
            assert!(
                parse_duration(text).is_err(),
                "{text:?} should not parse as a time span"
            );
        }
    }

    #[test]
    fn zero_has_a_spelling_and_is_not_an_error() {
        // `default_ttl = "0s"` is a documented policy — "cache only when the origin says so" — and
        // not a typo, so zero must parse. The keys that refuse zero refuse it in `validate`, where
        // the message can be about the key rather than about the number.
        assert_eq!(parse_duration("0s"), Ok(Duration::ZERO));
        assert_eq!(parse_duration("0ms"), Ok(Duration::ZERO));
        assert_eq!(parse_bytes("0"), Ok(0));
        assert_eq!(parse_bytes("0MiB"), Ok(0));
    }

    #[test]
    fn rendering_is_the_inverse_of_parsing() {
        // What makes `config.describe` readable and round-trippable: the canonical rendering of a
        // span is a string this module accepts back.
        for (span, text) in [
            (Duration::from_secs(30), "30s"),
            (Duration::from_secs(75), "75s"),
            (Duration::from_millis(1500), "1500ms"),
            (Duration::from_secs(90 * 60), "90m"),
            (Duration::from_secs(86_400), "1d"),
            (Duration::ZERO, "0s"),
        ] {
            let rendered = render_duration(span);
            assert_eq!(rendered, text);
            assert_eq!(
                parse_duration(&rendered),
                Ok(span),
                "{rendered} must parse back"
            );
        }
    }

    #[test]
    fn a_byte_size_serializes_as_the_integer_it_resolved_to() {
        // The canonical form is the integer, so a log line, a metric and a report cannot disagree
        // about what a bound is. `"256MiB"` is the input spelling, not the output one.
        let value = ByteSize::from_bytes(268_435_456);
        assert_eq!(
            toml::to_string(&Wrapper { value }).unwrap(),
            "value = 268435456\n"
        );
    }

    #[test]
    fn a_span_serializes_as_a_unit_string() {
        let value = TimeSpan::from_duration(Duration::from_secs(30));
        assert_eq!(
            toml::to_string(&Wrapper2 { value }).unwrap(),
            "value = \"30s\"\n"
        );
    }

    #[derive(Serialize)]
    struct Wrapper {
        value: ByteSize,
    }

    #[derive(Serialize)]
    struct Wrapper2 {
        value: TimeSpan,
    }

    #[test]
    fn a_toml_integer_and_a_toml_string_reach_the_same_byte_size() {
        #[derive(Debug, Deserialize)]
        struct Table {
            value: ByteSize,
        }
        let from_integer: Table = toml::from_str("value = 268435456").expect("an integer");
        let from_string: Table = toml::from_str("value = \"256MiB\"").expect("a string");
        assert_eq!(from_integer.value, from_string.value);
        assert_eq!(from_integer.value.as_u64(), 268_435_456);
    }

    #[test]
    fn a_negative_byte_size_is_refused_with_the_minus_sign_named() {
        #[derive(Debug, Deserialize)]
        struct Table {
            value: ByteSize,
        }
        let err = toml::from_str::<Table>("value = -1").expect_err("negative");
        assert!(err.to_string().contains("negative"), "{err}");
        let ok: Table = toml::from_str("value = 1").expect("one byte");
        assert_eq!(ok.value.as_u64(), 1);
    }

    #[test]
    fn a_duration_field_refuses_a_toml_integer_at_parse_time() {
        #[derive(Debug, Deserialize)]
        struct Table {
            value: TimeSpan,
        }
        let err = toml::from_str::<Table>("value = 30000").expect_err("bare integer");
        assert!(err.to_string().contains("unit"), "{err}");
        let ok: Table = toml::from_str("value = \"30s\"").expect("a span");
        assert_eq!(ok.value.as_secs(), 30);
    }
}
