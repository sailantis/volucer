#!/usr/bin/env bash
# Run the suites a Windows host cannot, on a Linux kernel.
#
# # Why this exists
#
# Two whole categories of test are invisible on Windows, and both are the *interesting* ones for the
# `attach` backend:
#
#  - `tests/attach.rs` is `#![cfg(unix)]`. `AF_UNIX` sockets and `pcntl_fork` are the mechanisms the
#    feature is made of, so the file does not compile on Windows at all. An editing mistake inside it
#    is therefore not a failing test â€” it is a file the Windows build silently never reads. That
#    happened: a stale `AttachConfig` literal and a moved binding lived in it for a whole change,
#    and only showed up here.
#  - The PHP SDK's fork tests skip themselves without `ext-pcntl`, which does not exist on Windows.
#    Those are the tests for the hand-over rules â€” `rename()` publication, inode ownership,
#    successor detection.
#
# WSL2 is a real Linux kernel, so it fixes both. It is not a substitute for CI on Linux; it is what
# makes "clean locally" mean something on a Windows machine.
#
# # What it needs
#
#   sudo apt-get install -y php8.3-cli php8.3-cgi   # cli for the worker, cgi for `spawn_cgi`
#   curl https://sh.rustup.rs -sSf | sh -s -- -y --default-toolchain none
#
# `php8.3-cli` on Ubuntu 24.04 already carries `pcntl`, `posix` and `sockets`, which are what the
# supervisor needs. Verify with `php -m` rather than assuming.
#
# # A real remote Linux host is better than WSL2, and the competition VM is one
#
# `competition@192.168.9.138` (see `../volucer-competition`) has Rust 1.99, PHP 8.5.11, `composer`,
# `php-cgi` and `wrk`, and it is the machine the published benchmarks were measured on. Run this
# script there with `VOLUCER_SDK_DIR` pointing at a checkout and nothing has to be copied through 9p.
#
# Two of its properties are worth knowing because they change what a run means, and neither is a
# defect:
#
#   * **its PHP has no `grpc` extension**, so `SupervisorTest` takes the documented "no grpc means no
#     hazard" branch and reports 47 assertions rather than the 52 a build with `grpc` reports. Both
#     are correct; the missing five assert the fork hazard a PHP without `grpc` cannot have.
#   * `wrk` and `nproc` are there, which is what `vm-handover.sh` needs to drive a real deployment
#     under load rather than a unit test of one.
#
# # `scripts/vm-handover.sh` is the other half
#
# This script answers "does the suite pass". It cannot answer "does a client see any failures during
# a deploy", because that needs a load generator, a real application and code that changes half way
# through. `vm-handover.sh` does that against `volucer-competition`: it flips a symlink and sweeps
# while `wrk` is running, then asserts from `wrk`'s own summary that not one request failed.
#
# # `scripts/signal-check.sh` is the third answer, and it covers a path nothing else does
#
# Both of the above reach the sweep through `workers restart` — an HTTP POST on the status listener.
# `SIGUSR2` arrives on the signal thread and is dispatched by a different function, and no test in
# the tree asserts it: every signal test here is about `SIGHUP`. `signal-check.sh` drives the signal
# itself, for both `worker` and `attach`, and asserts the two directions that matter — `SIGUSR2`
# replaces the PHP processes, `SIGHUP` replaces none.
#
# It needs no load generator and no application, so it runs anywhere `php` does:
#
#     scripts/signal-check.sh target/debug/volucer ../volucer-php-sdk
#
# # Why the target directory is not the checkout's
#
# The checkout lives on a Windows drive mounted through 9p, where every file the compiler touches is
# a round trip. Building into `$HOME` is several times faster and, more importantly, keeps Linux
# artifacts away from the Windows ones in `target/`.
#
# # `VOLUCER_E2E=1`
#
# Set on purpose: it turns every skip into a failure, which is the only way to notice that a suite
# went quiet because a binary is missing rather than because it passed.
#
# # Why both trees are copied to the Linux filesystem
#
# The checkout lives on a Windows drive mounted through 9p, and 9p does not support `AF_UNIX`
# `socketpair` — `stream_socket_pair()` answers `EOPNOTSUPP`, which the PHP SDK's transport tests
# correctly report as "this platform has no socket pairs". It is not a platform fact, it is a
# filesystem one, and `AF_UNIX` listeners (which `attach` needs) fail the same way. So the trees are
# copied to `$HOME` and everything runs from there. Copies are removed on exit.
set -uo pipefail

source_root="$(cd "$(dirname "$0")/.." && pwd)"
work="${VOLUCER_WSL_WORK:-$HOME/volucer-wsl}"
export CARGO_TARGET_DIR="${VOLUCER_WSL_TARGET:-$HOME/volucer-target}"
export VOLUCER_E2E=1

sdk_source="${VOLUCER_SDK_DIR:-$(cd "$source_root/../volucer-php-sdk" && pwd)}"

copy_tree() {
    # The checkout, minus build output and version-control internals: the tests need the sources,
    # not the history, and `target/` is tens of gigabytes built for another kernel.
    mkdir -p "$2"
    tar -C "$1" \
        --exclude=.git --exclude=target --exclude=temp \
        --exclude=vendor --exclude=logs \
        -cf - . | tar -C "$2" -xf -
}

echo "source:  $source_root"
echo "work:    $work"
echo "target:  $CARGO_TARGET_DIR"

rm -rf "$work"
copy_tree "$source_root" "$work/volucer"
copy_tree "$sdk_source" "$work/volucer-php-sdk"
export VOLUCER_SDK_DIR="$work/volucer-php-sdk"

cleanup() { rm -rf "$work"; }
trap cleanup EXIT

echo "php:     $(php --version 2>/dev/null | head -1 || echo none)"
echo "php-cgi: $(command -v php-cgi || echo none)"

status=0

echo
echo "=== workspace (single-threaded: several suites assert on a shared port) ==="
(cd "$work/volucer" && cargo test --workspace -- --test-threads=1) || status=1

echo
echo "=== php sdk ==="
(cd "$work/volucer-php-sdk" && php tests/run.php) || status=1

exit "$status"
