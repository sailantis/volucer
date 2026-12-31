//! The installer's promises, each one asserted against a directory on disk.
//!
//! Three properties, and every one of them is a way for a *plausible* install to be wrong:
//!
//! - a package with no `SUMS` is refused, rather than trusted;
//! - a file that changed after the release is refused, named, with both digests;
//! - a target directory that already exists is refused, rather than overwritten in place;
//! - a failed install leaves **nothing** behind — no staging directory for the next attempt, no
//!   half-copied version directory for the next start.
//!
//! No PHP engine is needed: this is bytes on disk, which is why it lives beside the manifest and
//! package verifier rather than in the plugin repository. That is deliberate — a packaging job should
//! be able to run on a machine that has never had an interpreter installed.

use std::path::{Path, PathBuf};

use volucer_module::install::{self, InstallError};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "volucer-install-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

/// A package that a verifier accepts: a manifest and two files of "binary".
fn package(root: &Path, runtime: &str) -> PathBuf {
    let dir = root.join("package");
    std::fs::create_dir_all(dir.join("ext")).expect("package dir");
    std::fs::write(
        dir.join("plugin.toml"),
        format!(
            r#"abi = "1.0"
kind = "language"
language = "php"
plugin = "volucer-php"
runtime = "{runtime}"
target = "x86_64-unknown-linux-gnu"

module = "volucer_php.so"
php_api = 20250925
zend_module_api = 20250925

capabilities = ["embedded", "worker", "per_request"]
"#
        ),
    )
    .expect("manifest");
    std::fs::write(dir.join("volucer_php.so"), b"module bytes").expect("module");
    // A nested file, so the checksum list has to walk rather than list one directory.
    std::fs::write(dir.join("ext/php_bz2.so"), b"extension bytes").expect("extension");
    dir
}

#[test]
fn a_package_without_sums_is_refused() {
    let root = scratch("no-sums");
    let package = package(&root, "8.5.13");
    let err = install::install(&package, &root.join("root")).expect_err("a package with no SUMS");
    assert!(
        matches!(err, InstallError::NoSums { .. }),
        "the refusal must name the missing file rather than report a digest problem: {err}"
    );
    // And nothing was created: a refused install must not leave a target behind.
    assert!(!root.join("root/php-8.5.13").exists());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_file_that_changed_after_the_release_is_refused_with_both_digests() {
    let root = scratch("corrupt");
    let package = package(&root, "8.5.13");
    install::write_sums(&package).expect("write SUMS");

    // The interesting corruption is not a truncated file but a *replaced* one: same length, same
    // shape, different bytes -- what a tampered or wrongly-built artifact looks like.
    std::fs::write(package.join("volucer_php.so"), b"modula bytes").expect("tamper");

    let err = install::install(&package, &root.join("root")).expect_err("a changed file");
    match err {
        InstallError::BadChecksum {
            path,
            state,
            detail,
            ..
        } => {
            assert_eq!(state, "corrupted");
            assert!(path.ends_with("volucer_php.so"), "{path}");
            // Both digests, so an operator can tell a build-machine difference from a bad download.
            assert!(detail.contains("SUMS says"), "{detail}");
            assert!(detail.contains("the file is"), "{detail}");
        }
        other => panic!("expected a checksum failure, got {other}"),
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_file_that_is_present_but_not_listed_is_refused() {
    let root = scratch("extra");
    let package = package(&root, "8.5.13");
    install::write_sums(&package).expect("write SUMS");
    // Something put there after the release. It matters because SUMS is what the release vouches for.
    std::fs::write(package.join("ext/php_surprise.so"), b"nobody vouched").expect("extra file");

    let err = install::install(&package, &root.join("root")).expect_err("an unlisted file");
    assert!(
        matches!(err, InstallError::SumsIncomplete { .. }),
        "an unlisted file is its own refusal, not a digest mismatch: {err}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_missing_file_is_refused() {
    let root = scratch("missing");
    let package = package(&root, "8.5.13");
    install::write_sums(&package).expect("write SUMS");
    std::fs::remove_file(package.join("ext/php_bz2.so")).expect("remove");

    let err = install::install(&package, &root.join("root")).expect_err("a missing file");
    match err {
        InstallError::BadChecksum { state, .. } => assert_eq!(state, "missing"),
        other => panic!("expected a missing-file failure, got {other}"),
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_install_lands_in_a_versioned_directory_and_leaves_no_staging() {
    let root = scratch("install");
    let package = package(&root, "8.5.13");
    install::write_sums(&package).expect("write SUMS");

    let installed = install::install(&package, &root.join("root")).expect("install");
    // Named from the manifest, not from the caller: a directory can never claim a version the package
    // does not.
    assert_eq!(installed.path, root.join("root/php-8.5.13"));
    assert_eq!(
        installed.files, 3,
        "manifest, module and one nested extension"
    );
    assert!(installed.path.join("ext/php_bz2.so").is_file());

    // No staging directory survives, so an operator looking at the root sees only installed versions.
    let leftovers: Vec<String> = std::fs::read_dir(root.join("root"))
        .expect("root")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with('.'))
        .collect();
    assert!(
        leftovers.is_empty(),
        "a completed install must leave no hidden directories: {leftovers:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_existing_version_is_never_overwritten_in_place() {
    let root = scratch("occupied");
    let package = package(&root, "8.5.13");
    install::write_sums(&package).expect("write SUMS");
    let installed = install::install(&package, &root.join("root")).expect("install");
    // A marker inside the installed package: if a second install overwrote it, this would vanish.
    std::fs::write(installed.path.join("marker"), b"first").expect("marker");

    let err = install::install(&package, &root.join("root")).expect_err("already installed");
    assert!(
        matches!(err, InstallError::Occupied(_)),
        "a second install of the same version must be refused, got {err}"
    );
    assert_eq!(
        std::fs::read(installed.path.join("marker")).expect("marker"),
        b"first",
        "the first install must be untouched"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn sums_are_sorted_and_reproducible() {
    let root = scratch("reproducible");
    let package = package(&root, "8.5.13");
    let first = install::write_sums(&package).expect("write SUMS");
    let text = std::fs::read_to_string(&first).expect("read");
    let names: Vec<&str> = text
        .lines()
        .filter_map(|line| line.split_once("  ").map(|(_, name)| name))
        .collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(
        names, sorted,
        "the list must be sorted, or two releases of identical content produce different files"
    );

    // Rewriting over unchanged content must produce byte-identical output, which is what lets a
    // release step notice that *nothing* changed.
    install::write_sums(&package).expect("rewrite");
    assert_eq!(std::fs::read_to_string(&first).expect("read"), text);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_sums_entry_that_leaves_the_package_is_refused() {
    let root = scratch("sums-traversal");
    let package = package(&root, "8.5.13");
    install::write_sums(&package).expect("write SUMS");
    std::fs::write(root.join("secret"), b"outside the package").expect("outside file");
    let mut sums = std::fs::read_to_string(package.join("SUMS")).expect("read SUMS");
    sums.push_str(&format!("{}  ../secret\n", "0".repeat(64)));
    std::fs::write(package.join("SUMS"), sums).expect("write SUMS");

    let err = install::install(&package, &root.join("root")).expect_err("a bad SUMS name");
    match err {
        InstallError::BadChecksum { state, .. } => assert_eq!(state, "invalid"),
        other => panic!("expected a checksum refusal, got {other}"),
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn a_symlink_inside_a_package_is_refused() {
    let root = scratch("symlink");
    let package = package(&root, "8.5.13");
    install::write_sums(&package).expect("write SUMS");
    std::fs::write(root.join("external.so"), b"not in the package").expect("outside file");
    std::os::unix::fs::symlink(root.join("external.so"), package.join("link.so")).expect("symlink");

    let err = install::install(&package, &root.join("root")).expect_err("a symlink");
    assert!(
        err.to_string().contains("symbolic link"),
        "the refusal must name the symlink: {err}"
    );
    let _ = std::fs::remove_dir_all(&root);
}
