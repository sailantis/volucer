//! The subcommands, one module each.

pub(crate) mod cache;
pub(crate) mod check;
pub(crate) mod hash_password;
pub(crate) mod pairs;
pub(crate) mod plugin;
#[cfg(unix)]
pub(crate) mod prefork;
pub(crate) mod serve;
pub(crate) mod workers;
