//! The vocabulary a blue/green pair is described in, shared by every backend kind that has one.
//!
//! # Why this is not a backend kind's own module
//!
//! Two backends can be a pair — an `upstream`, which volucer may or may not start, and an `external`
//! FastCGI server, which it never does — and the *concept* does not differ between them: two
//! addresses, one of which a request goes to, a lever that moves it, and a `switch` that is not a
//! roll. What differs is only what "one side" contains (an origin or a socket, a command or none),
//! and that stays in each kind's own table, as `UpstreamSideConfig` and `ExternalSideConfig`.
//!
//! Keeping the shared half in one place is what stops the two from drifting. The failure this
//! prevents is not a crash but a divergence: `upstream`'s pair answering `409` for a concurrent
//! switch while `external`'s answers `200`, or one kind calling a shape a pair while the other calls
//! it a single address. Neither is caught by a type check once the two have separate definitions.

use serde::{Deserialize, Serialize};

/// Which half of a blue/green pair a backend, or a message, is talking about.
///
/// Two variants and no `Default`-by-`derive`, so "which side is active when the file says nothing"
/// has exactly one spelling ([`PairSide::Blue`]) rather than a `#[default]` attribute a reader has to
/// find. The same reasoning [`crate::config::UpstreamRestart::as_str`] follows: a name an operator
/// greps for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairSide {
    /// The first side, and the default when `active` is absent.
    Blue,
    /// The second side.
    Green,
}

impl PairSide {
    /// The name this is written as in configuration, so a log line and the file agree.
    pub fn as_str(self) -> &'static str {
        match self {
            PairSide::Blue => "blue",
            PairSide::Green => "green",
        }
    }

    /// Which side is the other. A cut-over is one call, not a table of four entries.
    pub fn other(self) -> PairSide {
        match self {
            PairSide::Blue => PairSide::Green,
            PairSide::Green => PairSide::Blue,
        }
    }

    /// Both sides, in declaration order.
    ///
    /// An array rather than an iterator built from a `match`, because every caller walks the two in
    /// the file's own order, and two hand-written `[Blue, Green]` literals would be two chances to
    /// write `[Green, Blue]`.
    pub const ALL: [PairSide; 2] = [PairSide::Blue, PairSide::Green];
}

impl std::fmt::Display for PairSide {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Which backend kind a pair belongs to.
///
/// The status route and the CLI are shared between the kinds, so something has to say which one a
/// report is about — and it has to be a value rather than a `&str`, because the *filtering* is derived
/// from it: `/upstream` answers with the upstream pairs and `/external` with the external ones, and a
/// string compared in three places is three places to misspell a backend kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairKind {
    /// An HTTP origin volucer proxies to.
    Upstream,
    /// An already-running FastCGI server, reached over its socket.
    External,
}

impl PairKind {
    /// The backend kind, as `[backends.<n>].kind` spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            PairKind::Upstream => "upstream",
            PairKind::External => "external",
        }
    }

    /// The `[status] allow` namespace this kind's pair routes live under.
    ///
    /// The same string as [`Self::as_str`] today, and deliberately a separate method: the namespace is
    /// a *grant* name and the other is a configuration keyword, and nothing says a future kind cannot
    /// serve its routes under a different name from the one it is configured with.
    pub fn namespace(self) -> &'static str {
        self.as_str()
    }

    /// The key the list route publishes this kind's pairs under.
    ///
    /// `"upstreams"` keeps the JSON `GET /upstream` already answered before a second kind existed, and
    /// `"externals"` is the same shape for the other. A single generic key would have been tidier and
    /// would have broken every deploy script already reading `upstreams` — a wire format is not a place
    /// to prefer symmetry over a working client.
    pub fn collection(self) -> &'static str {
        match self {
            PairKind::Upstream => "upstreams",
            PairKind::External => "externals",
        }
    }

    /// Both kinds, so a caller that must ask "is this pair mine" can walk them.
    pub const ALL: [PairKind; 2] = [PairKind::Upstream, PairKind::External];
}

impl std::fmt::Display for PairKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_side_switches_to_the_other_and_back() {
        for side in PairSide::ALL {
            assert_eq!(side.other().other(), side);
            assert_ne!(side.other(), side);
        }
        assert_eq!(PairSide::Blue.other(), PairSide::Green);
        assert_eq!(PairSide::Green.other(), PairSide::Blue);
    }

    /// The order every consumer walks the sides in, so a report lists them as the file does.
    #[test]
    fn the_sides_are_listed_blue_then_green() {
        assert_eq!(PairSide::ALL, [PairSide::Blue, PairSide::Green]);
        assert_eq!(PairSide::Blue.as_str(), "blue");
        assert_eq!(PairSide::Green.as_str(), "green");
    }

    /// A kind's route namespace is the name a grant is written with, so these two must not drift.
    #[test]
    fn a_kind_writes_its_routes_under_its_own_name() {
        assert_eq!(PairKind::Upstream.namespace(), "upstream");
        assert_eq!(PairKind::External.namespace(), "external");
        assert_eq!(PairKind::Upstream.as_str(), "upstream");
    }

    /// The name the kind is written as is the one the status route publishes for the CLI to filter on,
    /// so a serde rename would otherwise change the wire format and the filter together — silently,
    /// because both sides would still compile.
    #[test]
    fn a_kind_is_written_as_its_own_name() {
        for kind in PairKind::ALL {
            #[derive(serde::Serialize, serde::Deserialize)]
            struct Wrapper {
                kind: PairKind,
            }
            let text = toml::to_string(&Wrapper { kind }).unwrap();
            assert_eq!(text.trim(), format!("kind = \"{}\"", kind.as_str()));
            let back: Wrapper = toml::from_str(&text).unwrap();
            assert_eq!(back.kind, kind);
        }
    }
}
