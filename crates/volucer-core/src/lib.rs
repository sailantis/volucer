//! Shared building blocks for volucer: configuration, backend model and PHP discovery.

pub mod access;
pub mod basic_auth;
pub mod cache;
pub mod clientip;
pub mod config;
pub mod env;
pub mod error;
pub mod extensions;
pub mod forward_auth;
pub mod headers;
pub mod hostmap;
pub mod path;
pub mod pathscope;
pub mod php;
pub mod preflight;
pub mod program;
pub mod proto;
pub mod quantity;
pub mod ratelimit;
pub mod route_limits;
pub mod script;
pub mod sendfile;
pub mod sites;
pub mod strip;
pub use access::{AccessPolicy, AccessRule, Action, PathAccess, Refusal};
pub use basic_auth::{AuthStep, BasicAuth, HashAlgorithm};
pub use cache::{
    BypassReason, CacheDecision, CachePoolPlan, CachePools, CacheRequest, EffectiveCachePolicy,
    ResolvedSiteCache, SiteCache,
};
pub use clientip::{ClientIpPolicy, HeaderLookup};
pub use config::{BackendConfig, Config, Listener, ServerConfig, SiteProtocol};
pub use error::{Error, Result};
pub use extensions::{ExtensionPolicy, ExtensionVerdict, Extensions};
pub use forward_auth::ForwardAuth;
pub use headers::{HeaderRule, ResponseHeaders};
pub use hostmap::HostMap;
pub use pathscope::PathScope;
pub use php::{PhpBinary, Sapi};
pub use preflight::{inspect, Warning};
pub use program::{resolve_program, split_command};
pub use quantity::{parse_bytes, parse_duration, ByteSize, LegacyUnit, TimeSpan};
pub use ratelimit::{Identity, KeyMode, RateLimitPolicy, Reason, Verdict};
pub use route_limits::RouteLimits;
pub use script::{ScriptExtensions, DEFAULT_SCRIPT_EXTENSIONS};
pub use sendfile::{SendfileConfig, SendfilePolicy, SENDFILE_HEADERS};
pub use sites::{ResolvedSite, Sites};
pub use strip::{is_stripped, retain_unstripped};
