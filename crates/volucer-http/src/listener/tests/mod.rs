//! Unit tests for the HTTP listener, grouped by the submodule whose behaviour they pin.

use super::*;

mod body;
mod cgi;
mod errors;
mod lifecycle;
mod response;
mod timeouts;
mod upstream;
