//! Verify an installed package, and say what is wrong with it.
//!
//! ```text
//! cargo run -p volucer-module --example verify-package -- /opt/volucer/plugins/php-8.5.13
//! ```
//!
//! This is the same code a host calls, exposed as a command because a release step wants to verify a
//! package it just produced without starting a server. The exit code is 1 when the package is
//! inconsistent, so it composes with a shell script.

fn main() {
    let Some(dir) = std::env::args_os().nth(1) else {
        eprintln!("usage: verify-package <package-dir>");
        std::process::exit(2);
    };
    let dir = std::path::PathBuf::from(dir);

    let report = match volucer_module::verify(&dir) {
        Ok(report) => report,
        Err(err) => {
            eprintln!("{}: {err}", dir.display());
            std::process::exit(1);
        }
    };

    match &report.identity {
        Some(identity) => println!(
            "module: {} {} (module API {}), thread safe: {}",
            identity.language, identity.version, identity.module_api, identity.thread_safe
        ),
        None => println!("module: none"),
    }

    if report.is_ok() {
        println!("{}: consistent", report.dir.display());
        return;
    }
    for problem in &report.problems {
        println!("{}: {problem}", report.dir.display());
    }
    std::process::exit(1);
}
