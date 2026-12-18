use std::net::TcpListener;
use std::path::PathBuf;

use volucer_core::config::SpawnDriver;
use volucer_fcgi::Endpoint;

use crate::error::{Result, ServerError};

/// Where a slot binds: a loopback port, a unix socket path, or a Windows pipe.
#[derive(Debug, Clone)]
pub(super) enum SlotAddress {
    Port(u16),
    Socket(PathBuf),
    #[cfg(windows)]
    Pipe(PathBuf),
}

impl SlotAddress {
    /// The address string this slot's program is given.
    ///
    /// **One string, both drivers.** `php-cgi -b` takes a bare path for a unix socket and
    /// `host:port` for TCP; a configured command is handed the `unix:` form, because that is
    /// what the rest of the world spells a socket and what the same value looks like in
    /// [`FCGI_ADDRESS_ENV`] — a program reading the variable and a program reading the argument
    /// must not see two spellings of one address.
    pub(super) fn bind_argument(&self, bind_host: &str, driver: SpawnDriver) -> String {
        match self {
            SlotAddress::Port(port) => format!("{bind_host}:{port}"),
            SlotAddress::Socket(path) => match driver {
                // `php-cgi -b` parses its argument and only falls back to TCP when it contains
                // a `:` or is all digits, so the bare path is the form it understands. The
                // `unix:` prefix would be taken as a host name.
                SpawnDriver::PhpCgi => path.display().to_string(),
                SpawnDriver::Command => format!("unix:{}", path.display()),
            },
            #[cfg(windows)]
            SlotAddress::Pipe(name) => name.display().to_string(),
        }
    }

    /// The address the client connects to.
    ///
    /// Fallible rather than infallible because the `Socket` variant is
    /// unrepresentable as an [`Endpoint`] on Windows; config validation rejects
    /// such a configuration before a pool is built, so reaching the error here
    /// means the pool was constructed by hand.
    pub(super) fn endpoint(&self, bind_host: &str, backend: &str) -> Result<Endpoint> {
        match self {
            SlotAddress::Port(port) => Ok(Endpoint::Tcp(format!("{bind_host}:{port}"))),
            SlotAddress::Socket(path) => Endpoint::parse(&format!("unix:{}", path.display()))
                .map_err(|source| ServerError::Misconfigured {
                    backend: backend.to_string(),
                    reason: format!("{} cannot be a unix socket here: {source}", path.display()),
                }),
            #[cfg(windows)]
            SlotAddress::Pipe(name) => Ok(Endpoint::Pipe(name.display().to_string())),
        }
    }
}

/// The slot index an address spells, or `0` for an address that names none.
///
/// The inverse of [`versioned_address`]'s index half: `…/cgi.3.sock` is slot 3 and
/// `\\.\pipe\volucer-cgi.5` is slot 5. `0` for a bare `host:port`, whose slot number is not in the
/// address at all — the pool allocates those serially, so a slot that cannot say its index only
/// loses the ability to name a successor's socket, which a TCP pool does not use.
pub(super) fn slot_index_of(address: &SlotAddress) -> u32 {
    let spelled = match address {
        SlotAddress::Port(_) => return 0,
        SlotAddress::Socket(path) => path.to_string_lossy().into_owned(),
        #[cfg(windows)]
        SlotAddress::Pipe(name) => name.to_string_lossy().into_owned(),
    };
    spelled
        .rsplit_once('.')
        .and_then(|(_, tail)| {
            // `cgi.3.sock` and `volucer-cgi.5` both put the index last, with an optional suffix.
            tail.strip_suffix(".sock").or(Some(tail))
        })
        .and_then(|digits| digits.parse().ok())
        .unwrap_or(0)
}

/// The unix socket path an endpoint names, if it is one.
///
/// An extension trait rather than a `match` at each of the two unlink sites, and it is here rather
/// than inherent on [`Endpoint`] because `Endpoint::Unix` is `#[cfg(unix)]` while the calls are
/// compiled on every platform — a Windows build has no such variant, and a `match` written out twice
/// would need the `#[cfg]` twice as well.
pub(super) trait UnixPath {
    /// A borrow of the socket path.
    fn unix_path(&self) -> Option<&std::path::Path>;
}

impl UnixPath for Endpoint {
    fn unix_path(&self) -> Option<&std::path::Path> {
        #[cfg(unix)]
        {
            match self {
                Endpoint::Unix(path) => Some(std::path::Path::new(path)),
                Endpoint::Tcp(_) => None,
                #[cfg(windows)]
                Endpoint::Pipe(_) => None,
            }
        }
        #[cfg(not(unix))]
        {
            None
        }
    }
}

/// Recover the bind address from a live endpoint.///
/// This is the inverse of [`SlotAddress::endpoint`], and it is what lets recycling
/// and restart bind the *same* place again. A slot stores only its endpoint, so
/// there is no second field that could drift out of agreement with it.
pub(super) fn slot_address_of(endpoint: &Endpoint) -> SlotAddress {
    match endpoint {
        Endpoint::Tcp(spec) => SlotAddress::Port(
            spec.rsplit_once(':')
                .and_then(|(_, port)| port.parse().ok())
                .unwrap_or_else(|| panic!("a TCP endpoint always carries a port, got {spec:?}")),
        ),
        #[cfg(windows)]
        Endpoint::Pipe(name) => SlotAddress::Pipe(PathBuf::from(name)),
        #[cfg(unix)]
        Endpoint::Unix(path) => SlotAddress::Socket(PathBuf::from(path)),
    }
}

/// The address slot `index` binds in `generation`, when the pool has a socket prefix to version.
///
/// Generation `0` is the address the pool starts with today — `{prefix}.{index}.sock` or
/// `\\.\pipe\{name}.{index}` — so an untouched slot keeps the path an operator may have in a
/// monitoring config. Later generations append `.g{n}`, which is how a successor coexists with the
/// predecessor it will replace: **`php-cgi` can only bind one listener, so a second process needs a
/// second name.**
///
/// `None` means "allocate a fresh TCP port instead", which is a decision for the caller: the prefix
/// is what a `socket =` deployment has, and a `base_port` one does not.
pub(super) fn versioned_address(prefix: &str, index: u32, generation: u64) -> SlotAddress {
    let base = if generation == 0 {
        volucer_core::config::cgi_socket_path(prefix, index)
    } else {
        let versioned = format!("{prefix}.g{generation}");
        volucer_core::config::cgi_socket_path(&versioned, index)
    };
    #[cfg(windows)]
    if base.to_str().is_some_and(|p| p.starts_with(r"\\.\pipe\")) {
        return SlotAddress::Pipe(base);
    }
    SlotAddress::Socket(base)
}

/// Whether a port can be bound right now.
pub(super) fn port_is_free(host: &str, port: u16) -> bool {
    TcpListener::bind((host, port)).is_ok()
}
