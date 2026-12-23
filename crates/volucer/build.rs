//! Linker arguments that make jemalloc the process's allocator, not only Rust's.
//!
//! `#[global_allocator]` routes Rust allocations through jemalloc, and the
//! `override_allocator_on_supported_platforms` feature compiles jemalloc without its
//! `_rjem_` prefix and keeps its `malloc`/`free`/… objects in the binary. That is still not
//! enough for a *shared library* loaded later — the embedded interpreter, `libphp.so` —
//! to use it: `dlsym`-led symbol resolution from a shared object searches the global
//! scope, and a binary's own defined symbols are absent from its `.dynsym` unless the
//! linker is told to export them. So `libphp.so`'s `malloc@GLIBC` kept binding to glibc
//! while the server's Rust allocations went to jemalloc.
//!
//! Exporting just the six C allocator entry points is deliberate: `--export-dynamic`
//! would publish every symbol the binary happens to define, and this server has no
//! reason to be a library. The list matches the set `tikv-jemalloc-sys` references in its
//! `set_up_statics` block, so whichever of them the interpreter calls resolves to
//! jemalloc.
//!
//! Linux only: the flag is a GNU ld / lld option, the override was measured there, and
//! Apple's `jemalloc-sys` falls back to the prefixed build (which `override_allocator…`
//! already handles by compiling those references out).

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    for symbol in [
        "malloc",
        "calloc",
        "realloc",
        "free",
        "posix_memalign",
        "aligned_alloc",
    ] {
        println!("cargo:rustc-link-arg-bin=volucer=-Wl,--export-dynamic-symbol={symbol}");
    }
}
