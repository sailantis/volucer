//! Tests for the configuration model, grouped as `mod.rs` groups the modules.

use super::*;

mod access_log;
mod acme;
mod basic_auth;
mod cache;
mod client_limits;
mod endpoints;
mod external;
mod forward_auth;
mod grpc;
mod grpc_proto;
mod headers;
mod http3;
mod includes;
mod logs;
mod metrics;
mod modules;
mod parse;
mod path_access;
mod proxy;
mod relay;
mod routes;
mod rpc;
mod sampling;
mod services;
mod sites;
mod static_files;
mod storages;
mod strip_prefix;
mod threads;
mod tls;
mod trace_context;
mod unit_values;
mod upstream;
