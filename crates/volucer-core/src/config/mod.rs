//! Configuration model.
//!
//! The shape is one or two listeners, a set of named backends, a route table selecting between
//! them, and an optional static-content layer in front of the whole thing.
//!
//! This module is the model's index: it declares the submodules, re-exports what they make public,
//! and holds the two defaults that more than one table names. Everything else lives in the
//! submodule named after the table it reads.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::ratelimit::KeyMode;

// Re-exported rather than reached through `crate::quantity::` by each table module: every table
// below declares at least one byte or duration field, and `use super::*` is how they get their
// imports, so one path means a new bound cannot be written with a different type.
pub use crate::quantity::{ByteSize, LegacyUnit, TimeSpan};

mod attach;
mod backend;
mod basic_auth;
mod cache;
mod catalogue;
mod embedded;
mod forward_auth;
mod grpc;
mod grpc_proto;
mod headers;
mod http3;
mod includes;
mod listener;
mod metrics;
mod pair;
mod path_access;
mod paths;
mod reload;
mod rpc;
mod rules;
mod server;
mod services;
mod setting;
mod sites;
mod spawn_cgi;
mod static_files;
mod tls;
mod top;
mod upstream;
mod validate;
mod validate_acme;
mod validate_backend;
mod validate_cache;
mod validate_http3;
mod validate_sites;
mod validate_tls;
mod validate_websockets;
mod websockets;
mod worker;

pub use attach::*;
pub use backend::*;
pub(crate) use basic_auth::site_basic_auth;
pub use basic_auth::{AttemptLimit, BasicAuthConfig, BasicAuthSetting};
pub use cache::*;
pub use catalogue::*;
pub use embedded::*;
pub(crate) use forward_auth::site_forward_auth;
pub use forward_auth::*;
pub use grpc::*;
pub use headers::HeadersConfig;
pub use http3::*;
pub use includes::Loaded;
pub use listener::*;
pub use metrics::*;
pub use pair::*;
pub(crate) use path_access::site_path_access;
pub use path_access::{PathAccessConfig, PathAccessSetting};
pub use paths::*;
pub use reload::*;
pub use rpc::*;
pub use rules::strip_route_prefix;
pub use server::*;
pub use services::*;
pub use setting::{Switchable, TableOrOff};
pub use sites::*;
pub use spawn_cgi::*;
pub use static_files::*;
pub use tls::*;
pub use top::*;
pub use upstream::*;
pub use websockets::*;
pub use worker::*;

const DEFAULT_WORKERS: u32 = 0; // 0 = number of logical CPUs

/// The two defaults that more than one table names, so they cannot live in a single table's module.
///
/// Each child module reaches them through `use super::*`, which is what makes
/// `#[serde(default = "default_workers")]` resolve from `worker.rs` and `spawn_cgi.rs` alike.
fn default_workers() -> u32 {
    DEFAULT_WORKERS
}

fn default_true() -> bool {
    true
}

#[cfg(test)]
mod tests;
