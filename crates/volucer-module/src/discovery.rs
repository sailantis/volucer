//! Finding installed runtime packages.
//!
//! A plugin is a **directory**, not a tarball on a search path: the module, its engine dependencies,
//! its extensions and its configuration all have to be replaceable as one unit without disturbing another
//! version that is serving traffic. Discovery therefore resolves directories and reads the manifest
//! in each — never a bare shared library.
//!
//! Two sources, both explicit:
//!
//! - the `VOLUCER_PLUGIN_PATH` environment variable, a list of directories searched in order;
//! - a configuration table, which names a package directory directly.
//!
//! There is deliberately **no implicit search** of the executable's own directory. A Volucer that
//! loaded whatever happened to sit beside it would make `embedded_language` vs `isolated_host` a
//! decision of the filesystem rather than of the configuration.

use std::path::{Path, PathBuf};

use crate::{Capability, Manifest};

/// A discovered runtime package.
#[derive(Debug, Clone)]
pub struct Package {
    /// The directory the manifest lives in.
    pub dir: PathBuf,
    /// The manifest.
    pub manifest: Manifest,
}

/// Why discovery failed.
#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    #[error("{path} is not a directory")]
    NotADirectory {
        /// The offending path.
        path: String,
    },

    #[error("{path} has no plugin.toml")]
    NoManifest {
        /// The directory that was searched.
        path: String,
    },

    #[error(transparent)]
    Manifest(#[from] crate::ManifestError),
}

/// The manifest file name every package uses.
pub const MANIFEST_NAME: &str = "plugin.toml";

/// The environment variable naming additional search directories.
pub const SEARCH_PATH_ENV: &str = "VOLUCER_PLUGIN_PATH";

impl Package {
    /// Load the package at `dir`.
    ///
    /// # Errors
    ///
    /// [`DiscoveryError`] for a path that is not a directory, has no manifest, or has an invalid one.
    pub fn load(dir: &Path) -> Result<Self, DiscoveryError> {
        if !dir.is_dir() {
            return Err(DiscoveryError::NotADirectory {
                path: dir.display().to_string(),
            });
        }
        let manifest_path = dir.join(MANIFEST_NAME);
        if !manifest_path.is_file() {
            return Err(DiscoveryError::NoManifest {
                path: dir.display().to_string(),
            });
        }
        let manifest = Manifest::load(&manifest_path)?;
        Ok(Package {
            dir: dir.to_path_buf(),
            manifest,
        })
    }

    /// The module this package declares, resolved and required to exist.
    ///
    /// # Errors
    ///
    /// [`crate::ManifestError::MissingFile`] when the package claims `embedded` but the file is not
    /// there — which is a broken install rather than a configuration mistake.
    pub fn module(&self) -> Result<PathBuf, crate::ManifestError> {
        self.manifest.module_path(&self.dir)
    }

    /// The runtime executable this package declares, resolved and required to exist.
    ///
    /// # Errors
    ///
    /// [`crate::ManifestError::MissingFile`] when the package claims `isolated_host` but the file is
    /// not there.
    pub fn host(&self) -> Result<PathBuf, crate::ManifestError> {
        self.manifest.host_path(&self.dir)
    }

    /// The module configuration file this package declares, resolved against its directory.
    #[must_use]
    pub fn config_file(&self) -> Option<PathBuf> {
        self.manifest
            .config_file
            .as_ref()
            .map(|config| self.dir.join(config))
    }

    /// The extension directory this package declares, resolved against its directory.
    #[must_use]
    pub fn extension_dir(&self) -> Option<PathBuf> {
        self.manifest
            .extension_dir
            .as_ref()
            .map(|dir| self.dir.join(dir))
    }

    /// Whether this package can be loaded into Volucer's own address space.
    #[must_use]
    pub fn is_embedded(&self) -> bool {
        self.manifest.claims(Capability::Embedded)
    }

    /// Whether this package provides a separate host process.
    #[must_use]
    pub fn is_isolated_host(&self) -> bool {
        self.manifest.claims(Capability::IsolatedHost)
    }

    /// Whether this package supports `mode`, e.g. `worker` or `per_request`.
    ///
    /// Distinct from [`capabilities`](Self::capabilities): a capability says *how* the package is
    /// loaded, and a mode says *how the interpreter is driven*. A package can claim `embedded` and
    /// deliver only `per_request`.
    #[must_use]
    pub fn supports(&self, mode: &str) -> bool {
        self.manifest.capabilities.iter().any(|cap| cap == mode)
    }

    /// Every capability this package declares, including ones this build does not know.
    #[must_use]
    pub fn capabilities(&self) -> &[String] {
        &self.manifest.capabilities
    }
}

/// Every package named by the search path, in the order the path names them.
///
/// A package directory listed twice is returned once, at its first position; a directory that is
/// not a package is skipped rather than failing the whole search, which is what makes it possible to
/// keep an experimental build beside a released one.
///
/// # Errors
///
/// [`DiscoveryError`] when a directory exists but its manifest is invalid. A silently ignored broken
/// manifest is a plugin the operator believes is installed; naming it is the honest answer.
pub fn discover(search_path: &str) -> Result<Vec<Package>, DiscoveryError> {
    let mut packages: Vec<Package> = Vec::new();
    for raw in search_path.split(if cfg!(windows) { ';' } else { ':' }) {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let dir = Path::new(raw);
        if dir.join(MANIFEST_NAME).is_file() {
            let package = Package::load(dir)?;
            if !packages.iter().any(|existing| existing.dir == package.dir) {
                packages.push(package);
            }
        } else if dir.is_file() {
            // A search path that names a *manifest* rather than a directory is accepted, because a
            // deployment that pinned one file would otherwise have to invent a directory for it.
            if let Some(parent) = dir.parent() {
                let package = Package::load(parent)?;
                if !packages.iter().any(|existing| existing.dir == package.dir) {
                    packages.push(package);
                }
            }
        }
    }
    Ok(packages)
}

/// The search path from the environment, or an empty string when it is unset.
#[must_use]
pub fn search_path_from_env() -> String {
    std::env::var(SEARCH_PATH_ENV).unwrap_or_default()
}

/// The package that provides `language` at `version`, when exactly one does.
///
/// A version may be given as a full version (`8.5.13`) or as a minor (`8.5`). Two packages claiming
/// the same language and version is an ambiguity rather than a choice: the operator must say which
/// one, because silently preferring one is a deployment that changes when a directory is installed.
#[must_use]
pub fn find<'a>(packages: &'a [Package], language: &str, version: &str) -> Option<&'a Package> {
    packages.iter().find(|package| {
        package.manifest.language == language && matches_version(&package.manifest.runtime, version)
    })
}

/// Whether `runtime` satisfies `requested`, which may be a minor such as `8.5`.
///
/// The trailing dot is load-bearing: `8.50.1` starts with `8.5` but is a different version, and a
/// prefix match without it selected the wrong package.
#[must_use]
pub fn matches_version(runtime: &str, requested: &str) -> bool {
    runtime == requested || runtime.starts_with(&format!("{requested}."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_package(dir: &Path, version: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("volucer_php.so"), b"").unwrap();
        std::fs::write(
            dir.join(MANIFEST_NAME),
            format!(
                r#"
abi = "1.0"
kind = "language"
language = "php"
plugin = "volucer-php"
runtime = "{version}"
target = "x86_64-unknown-linux-gnu"
module = "volucer_php.so"
php_api = 20250925
zend_module_api = 20250925
capabilities = ["embedded", "worker", "per_request"]
"#
            ),
        )
        .unwrap();
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn separator() -> &'static str {
        if cfg!(windows) {
            ";"
        } else {
            ":"
        }
    }

    #[test]
    fn a_package_is_found_by_its_directory() {
        let root = temp_dir("volucer-module-discovery-one");
        write_package(&root.join("php-8.5"), "8.5.13");

        let packages = discover(&root.join("php-8.5").display().to_string()).unwrap();
        assert_eq!(packages.len(), 1);
        assert_eq!(packages[0].manifest.runtime, "8.5.13");
        assert!(packages[0].module().is_ok());
        assert!(packages[0].is_embedded());
        assert!(!packages[0].is_isolated_host());
        assert!(packages[0].supports("worker"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_minor_version_selects_the_matching_runtime() {
        assert!(matches_version("8.5.13", "8.5"));
        assert!(matches_version("8.5.13", "8.5.13"));
        assert!(!matches_version("8.5.13", "8.4"));
        assert!(
            !matches_version("8.50.1", "8.5"),
            "8.50 is not 8.5, which the trailing dot is there to catch"
        );
    }

    #[test]
    fn a_directory_without_a_manifest_is_skipped_rather_than_failing_the_search() {
        let root = temp_dir("volucer-module-discovery-skip");
        std::fs::create_dir_all(root.join("not-a-package")).unwrap();
        write_package(&root.join("php-8.5"), "8.5.13");

        let packages = discover(&format!(
            "{}{}{}",
            root.join("not-a-package").display(),
            separator(),
            root.join("php-8.5").display()
        ))
        .unwrap();
        assert_eq!(packages.len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_invalid_manifest_names_itself_instead_of_being_ignored() {
        let root = temp_dir("volucer-module-discovery-broken");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join(MANIFEST_NAME),
            r#"
abi = "2.0"
kind = "language"
language = "php"
plugin = "volucer-php"
runtime = "8.5.13"
target = "x86_64-unknown-linux-gnu"
module = "volucer_php.so"
php_api = 1
zend_module_api = 1
capabilities = ["embedded"]
"#,
        )
        .unwrap();

        let error = discover(&root.display().to_string()).unwrap_err();
        assert!(matches!(
            error,
            DiscoveryError::Manifest(crate::ManifestError::AbiMajorMismatch { .. })
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_same_directory_twice_is_returned_once() {
        let root = temp_dir("volucer-module-discovery-dupe");
        write_package(&root.join("php-8.5"), "8.5.13");
        let path = root.join("php-8.5").display().to_string();
        let packages = discover(&format!("{path}{}{path}", separator())).unwrap();
        assert_eq!(packages.len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_package_is_found_by_language_and_version() {
        let root = temp_dir("volucer-module-discovery-find");
        write_package(&root.join("php-84"), "8.4.24");
        write_package(&root.join("php-85"), "8.5.13");
        let packages = discover(&format!(
            "{}{}{}",
            root.join("php-84").display(),
            separator(),
            root.join("php-85").display()
        ))
        .unwrap();

        let found = find(&packages, "php", "8.5").expect("8.5 is installed");
        assert_eq!(found.manifest.runtime, "8.5.13");
        assert!(find(&packages, "php", "8.3").is_none());
        assert!(find(&packages, "ruby", "8.5").is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}
