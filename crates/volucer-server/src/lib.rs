//! Backend supervision and dispatch.
//!
//! One [`Backend`] per configured backend, one [`Dispatcher`] in front of them,
//! so both front-ends have a single call to make.

pub mod attach_supervisor;
pub mod backend;
pub mod build;
pub mod call_stats;
pub mod calls;
pub mod dispatch;
pub mod embedded;
pub mod error;
pub mod external_pool;
pub mod fdtable;
pub mod forward_auth;
pub mod frontend;
pub mod jobs;
pub mod lifecycle;
pub mod listener;
mod origin_pool;
pub mod pair_state;
pub mod params;
pub mod pool;
pub mod relay;
pub mod reload_command;
pub mod request_stats;
pub mod respawn;
pub mod rpc;
pub mod upstream_pool;
pub mod worker_pool;

pub use backend::{Backend, Contention};
pub use build::{MINIMUM_PHP_VERSION, VERSION, WORKER_PROTOCOL_VERSION};
pub use calls::{
    ConfigNamespace, KvNamespace, LiveConnections, MethodRegistry, Namespace, PoolLookup,
    ResetRefusal, WebSocketNamespace, WorkerStatus, WorkersNamespace,
};
pub use dispatch::Dispatcher;
pub use dispatch::ManagedPool;
pub use dispatch::PoolDirectory;
pub use dispatch::PreforkRole;
// For `serve` to declare a deployment's `[metrics.collect]` names in the process registry before the
// listener exists, and for the pool tests to call the same function rather than copy it.
pub use dispatch::describe_collected;
pub use error::{Result, ServerError};
pub use external_pool::{DialPool, ExternalSlots};
pub use forward_auth::{
    ForwardAuthClient, ForwardAuthContext, ForwardAuthDecision, ForwardAuthPool,
};
pub use frontend::fastcgi::{self, IncomingRequest};
pub use jobs::Consumers;
pub use lifecycle::LifecycleGuard;
pub use listener::{FastCgiListener, Limits, ShutdownHandle, Stats};
pub use pair_state::{PairSideState, PairState};
pub use params::{decode_base64, encode_base64, Params};
pub use pool::{CgiPool, Delivery};
pub use relay::Relayed;
pub use respawn::{RespawnReport, RespawnSelector, RespawnTarget, Unmanaged};
pub use rpc::{new_secret, RpcGrants, RpcListener, RpcStats, RpcStopHandle, Token, TokenHandler};
pub use upstream_pool::{Supervisor, UpstreamSlots, UpstreamTarget};
pub use worker_pool::WorkerPool;
