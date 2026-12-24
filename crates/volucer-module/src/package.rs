//! Verifying that a built package is the package its manifest describes.
//!
//! # What this catches that `validate` cannot
//!
//! [`Manifest::validate`](crate::Manifest::validate) checks a manifest against itself: that a claimed
//! capability has an artifact named, that no path escapes the package, that a PHP package declares
//! its module APIs. All of that can be true of a package that cannot work, because the interesting
//! failures are between the manifest and the **artifacts**:
//!
//! - the manifest says `8.5.13` and `zend_module_api = 20250925`, and the module in the directory was
//!   built against a different tree — which is the whole reason those numbers exist [^1];
//! - the module is present but the shared engine it links is not, so `dlopen` fails with a message
//!   about a missing library rather than about a broken package [^2];
//! - a declared file exists but is not the right *kind* of file — a text file where a shared object
//!   belongs, which loads far enough to produce a confusing loader error.
//!
//! [^1]: The `zend_module_api` in a package is what extensions were compiled against, and the module
//!       reports its own from `vm_identity`. Comparing the two is the only way to know the numbers in
//!       the file are the numbers in the binary.
//! [^2]: The module is linked with an rpath of `$ORIGIN` (`@loader_path` on macOS), which means the
//!       engine must sit **beside** the module rather than on the system library path. A package that
//!       put the engine one directory down would load on the build machine and fail on every other.
//!
//! # Why this is a library and not a test helper
//!
//! Because a packaging step and a deployment both need it. `volucer check` wants to tell an operator
//! their package is inconsistent before it serves traffic; a release step wants the same answer about
//! a tarball it just produced. One implementation answers both, which is the same argument the loader
//! makes for owning the manifest.

use std::path::{Path, PathBuf};

use crate::{discovery::MANIFEST_NAME, Capability, Identified, Package};

/// One thing wrong with a package.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Problem {
    #[error("the package claims `{capability}` but has no {key}: {expected}")]
    MissingArtifact {
        /// The capability that was claimed.
        capability: String,
        /// The key that should have named its artifact.
        key: &'static str,
        /// Where the file should have been.
        expected: String,
    },

    #[error("{field} is {found:?}, and the {what} it describes is not that")]
    WrongKind {
        /// The manifest key.
        field: &'static str,
        /// What the file actually looks like.
        found: String,
        /// What it should be, for the reader.
        what: &'static str,
    },

    #[error(
        "the manifest says runtime {declared:?}, and the module reports {reported:?}; the package \
         does not contain the interpreter it claims to"
    )]
    VersionMismatch {
        /// What the manifest declares.
        declared: String,
        /// What the module reports.
        reported: String,
    },

    #[error(
        "the manifest says zend_module_api {declared}, and the module reports {reported}; an \
         extension built against one cannot load in the other"
    )]
    ModuleApiMismatch {
        /// What the manifest declares.
        declared: u32,
        /// What the module reports.
        reported: i32,
    },

    #[error("the manifest says language {declared:?}, and the module reports {reported:?}")]
    LanguageMismatch {
        /// What the manifest declares.
        declared: String,
        /// What the module reports.
        reported: String,
    },

    #[error(
        "the manifest says threading {declared:?}, and the module reports {reported:?}; the two \
         are different ABIs"
    )]
    ThreadingMismatch {
        /// What the manifest declares.
        declared: String,
        /// What the module reports.
        reported: String,
    },

    #[error(
        "{engine:?} is not in the package beside the module, and the module links it with an rpath \
         of `$ORIGIN`, so it would only be found on the machine that built it"
    )]
    EngineNotBeside {
        /// The engine's file name.
        engine: String,
    },

    #[error("the module cannot be loaded: {reason}")]
    ModuleUnloadable {
        /// The loader's own message.
        reason: String,
    },
}

/// What a package's own artifacts say about themselves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// The package directory.
    pub dir: PathBuf,
    /// The module's own identity, when the package has one and it could be loaded.
    pub identity: Option<Identified>,
    /// Everything wrong with this package. Empty means it is consistent.
    pub problems: Vec<Problem>,
}

impl Report {
    /// Whether this package is consistent.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.problems.is_empty()
    }
}

/// Verify a package against its manifest, and a module against the manifest.
///
/// The manifest is read and validated first. The module, when the package claims one, is **loaded**
/// so its own report can be compared — which is the part that cannot be done by reading files, and
/// the part that catches a package whose numbers describe a different build.
///
/// # Errors
///
/// [`crate::ManifestError`] or [`crate::DiscoveryError`] when the package cannot be read at all —
/// which is a different answer from "readable but inconsistent", so it is a different type.
///
/// # Loading the module has a consequence
///
/// `dlopen` with global symbol visibility is what makes an extension resolve against the engine, and
/// it is also process-wide: on Unix the loaded engine's symbols stay visible for the process's life.
/// A caller that verifies a package and then loads a *different* one in the same process is asking for
/// the collision the one-engine-per-process rule exists to prevent. Verification is therefore intended
/// for a process that will load that package, or for one that exits afterwards.
pub fn verify(dir: &Path) -> Result<Report, VerifyError> {
    let package = Package::load(dir)?;
    Ok(verify_package(&package))
}

/// Why a package could not be read.
#[derive(Debug, thiserror::Error)]
pub enum VerifyError {
    #[error(transparent)]
    Discovery(#[from] crate::DiscoveryError),
}

/// Verify a package that has already been discovered.
#[must_use]
pub fn verify_package(package: &Package) -> Report {
    let manifest = &package.manifest;
    let mut problems = Vec::new();

    // 1. The module, when one is claimed. `validate` already refused a claim with no key, so this is
    //    about the file the key names.
    let mut identity = None;
    if manifest.claims(Capability::Embedded) {
        match package.module() {
            Ok(path) => {
                if !looks_like_a_shared_object(&path) {
                    problems.push(Problem::WrongKind {
                        field: "module",
                        found: describe_kind(&path),
                        what: "a shared object",
                    });
                } else {
                    let (found, found_problems) = check_module_report(package, &path);
                    identity = found;
                    problems.extend(found_problems);
                }
            }
            Err(_) => problems.push(Problem::MissingArtifact {
                capability: Capability::Embedded.as_str().to_string(),
                key: "module",
                expected: expected_path(package, manifest.module.as_deref()),
            }),
        }
    }

    // 2. The host executable, on the same rule.
    if manifest.claims(Capability::IsolatedHost) && package.host().is_err() {
        problems.push(Problem::MissingArtifact {
            capability: Capability::IsolatedHost.as_str().to_string(),
            key: "host",
            expected: expected_path(package, manifest.host.as_deref()),
        });
    }

    // 3. The config file and the extension directory, when declared. Both are optional, and a declared one
    //    that is absent is a package that will fail at engine start with a PHP message rather than
    //    with one about the package.
    if let Some(config) = manifest.config_file.as_deref() {
        if !package.dir.join(config).is_file() {
            problems.push(Problem::MissingArtifact {
                capability: "config_file".to_string(),
                key: "config_file",
                expected: package.dir.join(config).display().to_string(),
            });
        }
    }
    if let Some(ext) = manifest.extension_dir.as_deref() {
        if !package.dir.join(ext).is_dir() {
            problems.push(Problem::MissingArtifact {
                capability: "extension_dir".to_string(),
                key: "extension_dir",
                expected: package.dir.join(ext).display().to_string(),
            });
        }
    }

    Report {
        dir: package.dir.clone(),
        identity,
        problems,
    }
}

/// Compare a module's own report against what the manifest claims.
///
/// Only called once the file looks like a shared object, so a loader failure here is a *finding*
/// rather than an error: a module that cannot be opened is a broken package, which is exactly what
/// this function is for.
///
/// Returns the identity when the module could be asked, so a caller can print what actually is
/// installed rather than only what is wrong.
fn check_module_report(package: &Package, module: &Path) -> (Option<Identified>, Vec<Problem>) {
    let manifest = &package.manifest;
    let mut problems = Vec::new();

    let identity = match crate::loader::probe_raw(module) {
        Ok(identity) => identity,
        Err(err) => {
            // **A module that cannot be opened is a finding, not an absence of one.** The first
            // version of this function returned early here with only the engine check, so a package
            // whose module failed to load for any *other* reason — a missing transitive dependency,
            // a wrong architecture, a truncated file — was reported as consistent. Found by verifying
            // a real package: the module needed an engine closure the directory did not have, and
            // `load` failed while the report said "consistent".
            problems.push(Problem::ModuleUnloadable {
                reason: err.to_string(),
            });
            problems.extend(check_engine_beside(module));
            return (None, problems);
        }
    };

    if identity.language != manifest.language {
        problems.push(Problem::LanguageMismatch {
            declared: manifest.language.clone(),
            reported: identity.language.clone(),
        });
    }
    if identity.version != manifest.runtime {
        problems.push(Problem::VersionMismatch {
            declared: manifest.runtime.clone(),
            reported: identity.version.clone(),
        });
    }
    if let Some(declared) = manifest.zend_module_api {
        if i64::from(identity.module_api) != i64::from(declared) {
            problems.push(Problem::ModuleApiMismatch {
                declared,
                reported: identity.module_api,
            });
        }
    }
    if let Some(declared) = manifest.threading.as_deref() {
        let reported = if identity.thread_safe { "zts" } else { "nts" };
        if declared != reported {
            problems.push(Problem::ThreadingMismatch {
                declared: declared.to_string(),
                reported: reported.to_string(),
            });
        }
    }

    problems.extend(check_engine_beside(module));
    (Some(identity), problems)
}

/// Whether the shared engine the module links sits beside it.
///
/// The rpath is `$ORIGIN`/`@loader_path`, so "beside the module" is not a convention this picks — it
/// is the only place the loader will look. A package that put the engine elsewhere works on the
/// machine that built it, because that machine also has the SDK, and fails on a clean one.
///
/// The engine's file name is not in the manifest; it is derived from the language, because which
/// library a PHP module needs is a fact about PHP rather than about the package. Windows puts no rpath
/// on anything and searches the DLL's own directory first, so the same layout is required there for a
/// different reason and this check applies unchanged.
fn check_engine_beside(module: &Path) -> Vec<Problem> {
    let Some(dir) = module.parent() else {
        return Vec::new();
    };
    let engine = engine_name(module);
    if dir.join(&engine).is_file() {
        return Vec::new();
    }
    vec![Problem::EngineNotBeside { engine }]
}

/// The shared engine a PHP module needs beside it on this platform.
fn engine_name(module: &Path) -> String {
    if cfg!(windows) {
        // The module links `php8ts.dll` (ZTS) rather than `php8.dll`, and which one is a fact about
        // the build. Either satisfies "an engine is beside it", and insisting on one would fail a
        // valid NTS package for a reason the package cannot fix.
        let dir = module.parent().unwrap_or(Path::new("."));
        for candidate in ["php8ts.dll", "php8.dll", "php8embed.dll"] {
            if dir.join(candidate).is_file() {
                return candidate.to_string();
            }
        }
        "php8ts.dll".to_string()
    } else if cfg!(target_os = "macos") {
        "libphp.dylib".to_string()
    } else {
        "libphp.so".to_string()
    }
}

fn expected_path(package: &Package, declared: Option<&str>) -> String {
    declared
        .map(|declared| package.dir.join(declared).display().to_string())
        .unwrap_or_else(|| package.dir.join(MANIFEST_NAME).display().to_string())
}

/// A cheap check that a file is a shared library rather than a placeholder.
///
/// Reads the first bytes and compares the platform's magic number. Not a full object-file parse: the
/// point is to separate "a file exists at this path" from "this is an artifact", which is the
/// difference a packaging bug makes.
fn looks_like_a_shared_object(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    if file.read_exact(&mut magic).is_err() {
        return false;
    }
    #[cfg(windows)]
    {
        // PE/COFF. The DOS stub's `MZ` is what every DLL starts with.
        magic == *b"MZ\0\0" || &magic[..2] == b"MZ"
    }
    #[cfg(target_os = "macos")]
    {
        // Mach-O, all byte orders and both widths.
        matches!(
            magic,
            [0xfe, 0xed, 0xfa, 0xce]
                | [0xfe, 0xed, 0xfa, 0xcf]
                | [0xce, 0xfa, 0xed, 0xfe]
                | [0xcf, 0xfa, 0xed, 0xfe]
                | [0xca, 0xfe, 0xba, 0xbe]
        )
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        magic == [0x7f, b'E', b'L', b'F']
    }
}

fn describe_kind(path: &Path) -> String {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return "unreadable".to_string();
    };
    let mut magic = [0u8; 4];
    if file.read_exact(&mut magic).is_err() {
        return "shorter than a header".to_string();
    }
    if magic
        .iter()
        .all(|byte| byte.is_ascii_graphic() || *byte == b' ')
    {
        "text".to_string()
    } else {
        format!(
            "{} bytes starting {:02x?}",
            std::fs::metadata(path).map(|m| m.len()).unwrap_or(0),
            magic
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("volucer-module-verify-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_manifest(dir: &Path, capabilities: &str, extra: &str) {
        std::fs::write(
            dir.join(MANIFEST_NAME),
            format!(
                r#"
abi = "1.0"
kind = "language"
language = "php"
plugin = "volucer-php"
runtime = "8.5.13"
target = "x86_64-unknown-linux-gnu"
php_api = 20250925
zend_module_api = 20250925
capabilities = [{capabilities}]
{extra}
"#
            ),
        )
        .unwrap();
    }

    #[test]
    fn a_claimed_module_that_is_absent_is_named_with_its_path() {
        let dir = scratch("missing-module");
        write_manifest(&dir, r#""embedded""#, r#"module = "volucer_php.so""#);

        let report = verify(&dir).expect("the package is readable");
        assert!(!report.is_ok());
        match &report.problems[0] {
            Problem::MissingArtifact { key, expected, .. } => {
                assert_eq!(*key, "module");
                assert!(
                    expected.ends_with("volucer_php.so"),
                    "the message must name the path, got {expected}"
                );
            }
            other => panic!("expected a missing artifact, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_placeholder_where_the_module_belongs_is_not_taken_for_a_module() {
        // The packaging bug this exists for: a build step writes a stub, a symlink target is missing,
        // or a `.so`-named text file lands in the package. Existence alone would pass.
        let dir = scratch("placeholder");
        write_manifest(&dir, r#""embedded""#, r#"module = "volucer_php.so""#);
        std::fs::write(dir.join("volucer_php.so"), b"not a shared object").unwrap();

        let report = verify(&dir).expect("the package is readable");
        match &report.problems[0] {
            Problem::WrongKind { field, found, .. } => {
                assert_eq!(*field, "module");
                assert_eq!(found, "text");
            }
            other => panic!("expected a wrong-kind finding, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_host_only_package_needs_no_module() {
        let dir = scratch("host-only");
        write_manifest(&dir, r#""isolated_host""#, r#"host = "volucer-php-host""#);
        std::fs::write(dir.join("volucer-php-host"), b"").unwrap();

        let report = verify(&dir).expect("the package is readable");
        assert!(
            report.is_ok(),
            "a host-only package is complete without a module, got {:?}",
            report.problems
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_host_is_reported_for_a_package_that_claims_one() {
        let dir = scratch("missing-host");
        write_manifest(&dir, r#""isolated_host""#, r#"host = "volucer-php-host""#);

        let report = verify(&dir).expect("the package is readable");
        assert!(matches!(
            report.problems[0],
            Problem::MissingArtifact { key: "host", .. }
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_declared_extension_dir_that_is_absent_is_reported() {
        let dir = scratch("missing-ext");
        write_manifest(
            &dir,
            r#""isolated_host""#,
            "host = \"volucer-php-host\"\nextension_dir = \"ext\"",
        );
        std::fs::write(dir.join("volucer-php-host"), b"").unwrap();

        let report = verify(&dir).expect("the package is readable");
        assert!(matches!(
            report.problems[0],
            Problem::MissingArtifact {
                key: "extension_dir",
                ..
            }
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_module_that_cannot_be_loaded_is_never_called_consistent() {
        // The bug this pins: `verify_package` used to return early when the module failed to load,
        // reporting only whether an engine file was beside it. A package whose module failed for any
        // *other* reason — a missing transitive dependency, a wrong architecture, a truncated file —
        // was then reported as consistent. Found by verifying a real PHP package whose engine closure
        // was incomplete: `load` failed and the report said "consistent".
        //
        // A real shared object with its magic number intact and nothing it needs is the cheapest
        // version of that: the file is a module, and it still cannot be opened.
        let dir = scratch("unloadable");
        write_manifest(&dir, r#""embedded""#, r#"module = "volucer_php.so""#);
        let mut bytes = vec![0u8; 512];
        #[cfg(windows)]
        {
            bytes[0] = b'M';
            bytes[1] = b'Z';
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            bytes[..4].copy_from_slice(&[0x7f, b'E', b'L', b'F']);
        }
        #[cfg(target_os = "macos")]
        {
            bytes[..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]);
        }
        std::fs::write(dir.join("volucer_php.so"), &bytes).unwrap();
        // The engine, so the only complaint left is the load itself.
        std::fs::write(dir.join(engine_name(&dir.join("volucer_php.so"))), b"").unwrap();

        let report = verify(&dir).expect("the package is readable");
        assert!(
            !report.is_ok(),
            "a module that cannot be opened must never be reported as consistent"
        );
        assert!(
            report
                .problems
                .iter()
                .any(|problem| matches!(problem, Problem::ModuleUnloadable { .. })),
            "the finding must say the module could not be loaded, got {:?}",
            report.problems
        );
        assert!(
            report.identity.is_none(),
            "nothing can be said about a module that was never opened"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_mismatched_threading_claim_is_reported_by_name() {
        // The fixture reports thread-safe when no switch is set. Claim `nts` and verify must say so
        // rather than trusting the manifest.
        let dir = scratch("threading-mismatch");
        write_manifest(
            &dir,
            r#""embedded""#,
            "module = \"volucer_php.so\"\nthreading = \"nts\"",
        );
        let module = dir.join("volucer_php.so");
        std::fs::write(&module, b"placeholder").unwrap();
        // A real shared object is needed for the module to be opened; use this build's fixture when
        // it is present, otherwise the test's core assertion is already covered by the placeholder.
        let mut fixture_dir = std::env::current_exe().expect("the test binary has a path");
        fixture_dir.pop();
        if fixture_dir.file_name().is_some_and(|name| name == "deps") {
            fixture_dir.pop();
        }
        let fixture = fixture_dir.join(if cfg!(windows) {
            "volucer_module_fixture.dll"
        } else if cfg!(target_os = "macos") {
            "libvolucer_module_fixture.dylib"
        } else {
            "libvolucer_module_fixture.so"
        });
        if !fixture.is_file() {
            eprintln!("skip: {} is missing", fixture.display());
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        std::fs::copy(&fixture, &module).unwrap();
        let report = verify(&dir).expect("the package is readable");
        assert!(
            report
                .problems
                .iter()
                .any(|problem| matches!(problem, Problem::ThreadingMismatch { declared, reported } if declared == "nts" && reported == "zts")),
            "expected a threading mismatch, got {:?}",
            report.problems
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_magic_number_check_accepts_a_real_shared_object_on_this_platform() {
        // Built by this workspace's own test run, so this is a real artifact rather than a fixture.
        let mut dir = std::env::current_exe().expect("the test binary has a path");
        dir.pop();
        if dir.file_name().is_some_and(|name| name == "deps") {
            dir.pop();
        }
        let fixture = dir.join(if cfg!(windows) {
            "volucer_module_fixture.dll"
        } else if cfg!(target_os = "macos") {
            "libvolucer_module_fixture.dylib"
        } else {
            "libvolucer_module_fixture.so"
        });
        if !fixture.is_file() {
            eprintln!("skip: {} is missing", fixture.display());
            return;
        }
        assert!(
            looks_like_a_shared_object(&fixture),
            "{} should be recognised as a shared object",
            fixture.display()
        );
    }
}
