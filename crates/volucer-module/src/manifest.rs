//! A language runtime's manifest: what a plugin package says about itself, before any code runs.
//!
//! # Why this type lives here and not in the plugin
//!
//! A manifest is a **promise the host enforces**, not a note the plugin writes. `php_api` and
//! `zend_module_api` are only worth declaring because a host compares them against what the module
//! reports and refuses the mismatch — which is exactly the argument that put [`loader`](crate::loader)
//! in this crate. A type that lives in the plugin's own repository can be changed to match whatever
//! the plugin happens to do; one that lives beside the ABI cannot.
//!
//! It also keeps the check honest in one place. [`Expected`](crate::Expected) is what the *backend*
//! is configured to require; a manifest is what the *package* claims. The host compares both to
//! [`Identified`](crate::Identified), the module's own answer, and reports whichever disagreed.
//!
//! # What it answers
//!
//! - which module ABI the package implements;
//! - which language and exact version it embeds;
//! - which PHP/Zend module APIs its extensions were built against;
//! - which platform and architecture it was built for;
//! - which execution modes it supports;
//! - which artifacts belong to it, and where they sit inside the package.
//!
//! **The PHP version alone is not enough.** Two PHP 8.5 builds with different module API numbers
//! cannot share extensions, and a check that compared only `"8.5"` would pass and then fail inside
//! an extension. [`Manifest::validate`] therefore requires the API numbers for a language that
//! declares them.

use std::path::{Path, PathBuf};

use serde::Deserialize;

/// A runtime package's self-description.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Manifest {
    /// The plugin ABI this package implements, as `"MAJOR.MINOR"`.
    pub abi: String,
    /// What kind of plugin this is. `language` is the only kind today.
    pub kind: String,
    /// The language, e.g. `php`.
    pub language: String,
    /// The plugin's name, e.g. `volucer-php`.
    pub plugin: String,
    /// The exact language version, e.g. `8.5.13`.
    pub runtime: String,
    /// The target triple the package was built for, e.g. `x86_64-unknown-linux-gnu`.
    pub target: String,

    /// Which threading model the package contains: `"zts"` or `"nts"`.
    ///
    /// Absent means "not stated", which is how packages written before the field existed keep
    /// verifying. A package that states it is compared against what the module reports from
    /// `vm_identity`, so a manifest cannot claim a thread-safe engine over an NTS binary.
    #[serde(default)]
    pub threading: Option<String>,

    /// The module this package provides, relative to the package directory.
    ///
    /// This is the `embedded_language` artifact: `volucer_php.so`, `.dll` or `.dylib`. Required
    /// exactly when [`capabilities`](Self::capabilities) contains `embedded`, and refused when the
    /// capability does not — a package that shipped a module it did not claim would be an artifact
    /// nothing could select.
    #[serde(default)]
    pub module: Option<String>,

    /// The runtime **executable** this package provides, relative to the package directory.
    ///
    /// This is the isolated-host artifact: a process that serves requests over the language
    /// protocol. Required exactly when the capabilities contain `isolated_host`, on the same rule as
    /// [`module`](Self::module).
    ///
    /// **It was required unconditionally, and that was wrong.** The plan that produced it had the
    /// isolated host as the architecture, so every package was a host process; by the time the
    /// direct module became the primary path there were two artifacts and one field. A manifest for
    /// a `mod_php`-shaped package then had to name a host executable that does not exist, and
    /// [`validate`](Self::validate) refused it for the absence. Both are optional now, and which
    /// ones are mandatory follows from what the package claims to do.
    #[serde(default)]
    pub host: Option<String>,

    /// The PHP module API number, for a `php` package.
    #[serde(default)]
    pub php_api: Option<u32>,
    /// The Zend module API number, for a `php` package.
    ///
    /// The number that decides whether an extension loads. It is the same value the module reports
    /// from `vm_identity`, which is what makes the two comparable.
    #[serde(default)]
    pub zend_module_api: Option<u32>,
    /// Optional module configuration file the runtime ships, relative to the package directory.
    #[serde(default, alias = "ini")]
    pub config_file: Option<String>,
    /// The extension directory, relative to the package directory.
    #[serde(default)]
    pub extension_dir: Option<String>,
    /// Execution modes the runtime supports, e.g. `embedded`, `isolated_host`, `worker`.
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// A capability a package can declare, and the artifact it obliges the package to contain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capability {
    /// A loadable module, loaded into Volucer's own address space.
    Embedded,
    /// A separate process, reached over the language protocol.
    IsolatedHost,
}

impl Capability {
    /// The string a manifest writes for this capability.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Capability::Embedded => "embedded",
            Capability::IsolatedHost => "isolated_host",
        }
    }

    /// The manifest key that names this capability's artifact.
    #[must_use]
    pub fn artifact_key(self) -> &'static str {
        match self {
            Capability::Embedded => "module",
            Capability::IsolatedHost => "host",
        }
    }

    fn from_str(value: &str) -> Option<Self> {
        match value {
            "embedded" => Some(Capability::Embedded),
            "isolated_host" => Some(Capability::IsolatedHost),
            _ => None,
        }
    }
}

/// Why a manifest cannot be used.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("cannot read {path}: {source}")]
    Read {
        /// The manifest path.
        path: String,
        /// The I/O failure.
        source: std::io::Error,
    },

    #[error("cannot parse {path}: {source}")]
    Parse {
        /// The manifest path.
        path: String,
        /// The TOML failure.
        source: toml::de::Error,
    },

    #[error("the manifest's abi {abi:?} is not MAJOR.MINOR")]
    BadAbi {
        /// The offending value.
        abi: String,
    },

    #[error("this build speaks plugin ABI {expected}.x, and the package speaks {found}.x")]
    AbiMajorMismatch {
        /// What this build supports.
        found: u32,
        /// What the package declares.
        expected: u32,
    },

    #[error("unsupported plugin kind {0:?}: the only kind today is \"language\"")]
    BadKind(String),

    #[error("a {language} package must declare {field}")]
    MissingField {
        /// The language that requires it.
        language: String,
        /// The missing field.
        field: &'static str,
    },

    #[error(
        "the package claims the {capability:?} capability but declares no {key}, so there is \
         nothing to load for it"
    )]
    MissingArtifact {
        /// The capability that was claimed.
        capability: String,
        /// The key that should have named its artifact.
        key: &'static str,
    },

    #[error(
        "the package declares {key} but not the {capability:?} capability, so nothing would ever \
         select it"
    )]
    UnclaimedArtifact {
        /// The key that was declared.
        key: &'static str,
        /// The capability that would have selected it.
        capability: String,
    },

    #[error("{field} {value:?} must be a plain relative path inside the package")]
    BadPath {
        /// The field name.
        field: &'static str,
        /// The offending value.
        value: String,
    },

    #[error("threading {0:?} is not \"zts\" or \"nts\"")]
    BadThreading(String),

    #[error("the package names {field} {path:?}, which does not exist")]
    MissingFile {
        /// The resolved path.
        path: String,
        /// The manifest key that named it.
        field: &'static str,
    },
}

/// The plugin ABI this crate speaks, as `MAJOR.MINOR`.
///
/// A **major** mismatch is refused: the message set and the header layout are agreed by major, so
/// loading across one is a framing bug rather than a compatibility question. A newer *minor* is
/// fine, because additions are additive by construction.
pub const SUPPORTED_ABI: (u32, u32) = (1, 0);

impl Manifest {
    /// Read and validate a manifest file.
    ///
    /// # Errors
    ///
    /// [`ManifestError`] for an unreadable, unparseable or invalid manifest.
    pub fn load(path: &Path) -> Result<Self, ManifestError> {
        let text = std::fs::read_to_string(path).map_err(|source| ManifestError::Read {
            path: path.display().to_string(),
            source,
        })?;
        let manifest: Self = toml::from_str(&text).map_err(|source| ManifestError::Parse {
            path: path.display().to_string(),
            source,
        })?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// The ABI as `(major, minor)`.
    ///
    /// # Errors
    ///
    /// [`ManifestError::BadAbi`] when the value is not `MAJOR.MINOR` with two integers.
    pub fn abi_parts(&self) -> Result<(u32, u32), ManifestError> {
        let (major, minor) = self
            .abi
            .split_once('.')
            .ok_or_else(|| ManifestError::BadAbi {
                abi: self.abi.clone(),
            })?;
        let major = major.parse::<u32>().map_err(|_| ManifestError::BadAbi {
            abi: self.abi.clone(),
        })?;
        let minor = minor.parse::<u32>().map_err(|_| ManifestError::BadAbi {
            abi: self.abi.clone(),
        })?;
        Ok((major, minor))
    }

    /// The capabilities this package claims, as values.
    ///
    /// An unrecognised capability is left out rather than refused: a package built for a newer
    /// Volucer may claim something this build does not implement, and refusing the whole package
    /// would make a forward-compatible package unusable by an older host that does not need it.
    #[must_use]
    pub fn claimed(&self) -> Vec<Capability> {
        self.capabilities
            .iter()
            .filter_map(|cap| Capability::from_str(cap))
            .collect()
    }

    /// Whether this package claims `capability`.
    #[must_use]
    pub fn claims(&self, capability: Capability) -> bool {
        self.claimed().contains(&capability)
    }

    /// Check everything that can be checked without executing the package.
    ///
    /// # Errors
    ///
    /// [`ManifestError`] naming the first problem found.
    pub fn validate(&self) -> Result<(), ManifestError> {
        let (major, _minor) = self.abi_parts()?;
        if major != SUPPORTED_ABI.0 {
            return Err(ManifestError::AbiMajorMismatch {
                found: major,
                expected: SUPPORTED_ABI.0,
            });
        }
        if self.kind != "language" {
            return Err(ManifestError::BadKind(self.kind.clone()));
        }
        // These four become directory or file names in `install`. A value carrying a separator
        // would place the package outside its root.
        for (field, value) in [
            ("language", self.language.as_str()),
            ("plugin", self.plugin.as_str()),
            ("runtime", self.runtime.as_str()),
            ("target", self.target.as_str()),
        ] {
            check_component(field, value)?;
        }
        if let Some(threading) = &self.threading {
            if !matches!(threading.as_str(), "zts" | "nts") {
                return Err(ManifestError::BadThreading(threading.clone()));
            }
        }

        // A PHP package's extensions are compiled against one module API. A version string cannot
        // stand in for it: two 8.5 builds with different module APIs are incompatible, so a package
        // that named only the version would install cleanly and fail inside an extension.
        if self.language == "php" {
            if self.php_api.is_none() {
                return Err(ManifestError::MissingField {
                    language: self.language.clone(),
                    field: "php_api",
                });
            }
            if self.zend_module_api.is_none() {
                return Err(ManifestError::MissingField {
                    language: self.language.clone(),
                    field: "zend_module_api",
                });
            }
        }

        // **The artifact follows from the capability, in both directions.** A claimed capability
        // with no artifact is a package that promises something it cannot provide; an artifact with
        // no capability is a file nothing can select. Only the first is dangerous, but the second is
        // always a mistake, and both are cheap to catch here rather than at load.
        for capability in [Capability::Embedded, Capability::IsolatedHost] {
            let declared = match capability {
                Capability::Embedded => self.module.as_deref(),
                Capability::IsolatedHost => self.host.as_deref(),
            };
            match (self.claims(capability), declared) {
                (true, None) => {
                    return Err(ManifestError::MissingArtifact {
                        capability: capability.as_str().to_string(),
                        key: capability.artifact_key(),
                    })
                }
                (false, Some(_)) => {
                    return Err(ManifestError::UnclaimedArtifact {
                        key: capability.artifact_key(),
                        capability: capability.as_str().to_string(),
                    })
                }
                _ => {}
            }
        }

        // Every path is checked, not only the ones a capability obliges: an `extension_dir` that
        // escapes the package is a path traversal whether or not anything loads it.
        for (field, value) in [
            ("module", self.module.as_deref()),
            ("host", self.host.as_deref()),
            ("config_file", self.config_file.as_deref()),
            ("extension_dir", self.extension_dir.as_deref()),
        ] {
            if let Some(value) = value {
                check_relative(field, value)?;
            }
        }
        Ok(())
    }

    /// The module this package declares, resolved against the package directory.
    ///
    /// # Errors
    ///
    /// [`ManifestError::MissingFile`] when the declared file is absent. A manifest that names a
    /// file nobody installed is a packaging bug, and startup is the only cheap moment to find it.
    pub fn module_path(&self, package_dir: &Path) -> Result<PathBuf, ManifestError> {
        self.resolve(package_dir, "module", self.module.as_deref())
    }

    /// The runtime executable this package declares, resolved against the package directory.
    ///
    /// # Errors
    ///
    /// [`ManifestError::MissingFile`] when the declared file is absent.
    pub fn host_path(&self, package_dir: &Path) -> Result<PathBuf, ManifestError> {
        self.resolve(package_dir, "host", self.host.as_deref())
    }

    /// Resolve one declared path against the package directory, requiring that it exists.
    fn resolve(
        &self,
        package_dir: &Path,
        field: &'static str,
        declared: Option<&str>,
    ) -> Result<PathBuf, ManifestError> {
        let declared = declared.ok_or(ManifestError::MissingFile {
            path: package_dir.display().to_string(),
            field,
        })?;
        let path = package_dir.join(declared);
        if path.is_file() {
            Ok(path)
        } else {
            Err(ManifestError::MissingFile {
                path: path.display().to_string(),
                field,
            })
        }
    }
}

/// Reject an absolute path, a parent traversal, or an empty component.
///
/// A manifest is untrusted input: a package that named `../../etc/passwd` as its host would make
/// Volucer execute a file of the installer's choosing. This is a string check rather than a
/// `canonicalize` because the file need not exist yet when the shape is validated.
/// A value used as one path component: no separators, no parent directory, no control characters.
fn check_component(field: &'static str, value: &str) -> Result<(), ManifestError> {
    let bad = value.is_empty()
        || value == "."
        || value == ".."
        || value.contains(['/', '\\', '\0'])
        || value.chars().any(char::is_control);
    if bad {
        Err(ManifestError::BadPath {
            field,
            value: value.to_owned(),
        })
    } else {
        Ok(())
    }
}

fn check_relative(field: &'static str, value: &str) -> Result<(), ManifestError> {
    let bad = value.is_empty()
        || value.starts_with('/')
        || value.starts_with('\\')
        || value.contains("..")
        || Path::new(value).is_absolute()
        || value.split(['/', '\\']).any(str::is_empty);
    if bad {
        Err(ManifestError::BadPath {
            field,
            value: value.to_owned(),
        })
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest_text(extra: &str) -> String {
        format!(
            r#"
abi = "1.0"
kind = "language"
language = "php"
plugin = "volucer-php"
runtime = "8.5.13"
target = "x86_64-unknown-linux-gnu"
{extra}
"#
        )
    }

    /// The primary shape: a module package, with no host executable at all.
    fn module_manifest_text() -> String {
        manifest_text(
            r#"module = "volucer_php.so"
php_api = 20250925
zend_module_api = 20250925
capabilities = ["embedded", "worker", "per_request"]
"#,
        )
    }

    /// The fallback shape: an isolated host process, with no module.
    fn host_manifest_text() -> String {
        manifest_text(
            r#"host = "volucer-php-host"
php_api = 20250925
zend_module_api = 20250925
capabilities = ["isolated_host"]
"#,
        )
    }

    #[test]
    fn a_module_only_package_is_accepted() {
        let manifest: Manifest = toml::from_str(&module_manifest_text()).unwrap();
        assert!(manifest.validate().is_ok());
        assert_eq!(manifest.abi_parts().unwrap(), (1, 0));
        assert_eq!(manifest.runtime, "8.5.13");
        assert!(manifest.claims(Capability::Embedded));
        assert!(!manifest.claims(Capability::IsolatedHost));
        assert!(manifest.host.is_none(), "a module package needs no host");
    }

    #[test]
    fn a_host_only_package_is_still_accepted() {
        let manifest: Manifest = toml::from_str(&host_manifest_text()).unwrap();
        assert!(manifest.validate().is_ok());
        assert!(manifest.claims(Capability::IsolatedHost));
        assert!(manifest.module.is_none());
    }

    #[test]
    fn a_claimed_capability_without_its_artifact_is_refused() {
        // The dangerous shape: an installer reads `embedded`, looks for a module that is not named,
        // and the package is installed but cannot serve.
        let text = module_manifest_text()
            .replace("module = \"volucer_php.so\"\n", "")
            .replace("\"embedded\", ", "");
        let manifest: Manifest = toml::from_str(&text).unwrap();
        assert!(
            manifest.validate().is_ok(),
            "dropping both the capability and the module is consistent"
        );

        // Now claim it without it.
        let text = manifest_text(
            r#"php_api = 20250925
zend_module_api = 20250925
capabilities = ["embedded"]
"#,
        );
        let manifest: Manifest = toml::from_str(&text).unwrap();
        match manifest.validate() {
            Err(ManifestError::MissingArtifact { capability, key }) => {
                assert_eq!(capability, "embedded");
                assert_eq!(key, "module");
            }
            other => panic!("expected a missing artifact, got {other:?}"),
        }
    }

    #[test]
    fn an_artifact_nothing_would_select_is_refused() {
        let text = manifest_text(
            r#"module = "volucer_php.so"
php_api = 20250925
zend_module_api = 20250925
capabilities = ["worker"]
"#,
        );
        let manifest: Manifest = toml::from_str(&text).unwrap();
        match manifest.validate() {
            Err(ManifestError::UnclaimedArtifact { key, capability }) => {
                assert_eq!(key, "module");
                assert_eq!(capability, "embedded");
            }
            other => panic!("expected an unclaimed artifact, got {other:?}"),
        }
    }

    #[test]
    fn threading_must_be_zts_or_nts_when_stated() {
        for value in ["zts", "nts"] {
            let text = manifest_text(&format!(
                "module = \"volucer_php.so\"\n\
                 threading = \"{value}\"\n\
                 php_api = 20250925\n\
                 zend_module_api = 20250925\n\
                 capabilities = [\"embedded\"]\n"
            ));
            let manifest: Manifest = toml::from_str(&text).unwrap();
            assert!(manifest.validate().is_ok(), "{value:?} should be accepted");
        }
        let text = module_manifest_text().replace("target =", "threading = \"both\"\ntarget =");
        let manifest: Manifest = toml::from_str(&text).unwrap();
        assert!(matches!(
            manifest.validate(),
            Err(ManifestError::BadThreading(_))
        ));
    }

    #[test]
    fn a_major_abi_mismatch_is_refused() {
        let text = module_manifest_text().replace(r#"abi = "1.0""#, r#"abi = "2.0""#);
        let manifest: Manifest = toml::from_str(&text).unwrap();
        assert!(matches!(
            manifest.validate(),
            Err(ManifestError::AbiMajorMismatch { found: 2, .. })
        ));
    }

    #[test]
    fn a_newer_minor_is_accepted_because_additions_are_additive() {
        let text = module_manifest_text().replace(r#"abi = "1.0""#, r#"abi = "1.7""#);
        let manifest: Manifest = toml::from_str(&text).unwrap();
        assert!(manifest.validate().is_ok());
    }

    #[test]
    fn a_malformed_abi_is_refused() {
        for bad in ["1", "1.0.0", "x.0", "1.y"] {
            let text =
                module_manifest_text().replace(r#"abi = "1.0""#, &format!(r#"abi = "{bad}""#));
            let manifest: Manifest = toml::from_str(&text).unwrap();
            assert!(
                matches!(manifest.validate(), Err(ManifestError::BadAbi { .. })),
                "{bad:?} should be refused"
            );
        }
    }

    #[test]
    fn a_php_package_must_declare_its_module_apis() {
        let text = manifest_text(
            r#"module = "volucer_php.so"
capabilities = ["embedded"]
"#,
        );
        let manifest: Manifest = toml::from_str(&text).unwrap();
        assert!(matches!(
            manifest.validate(),
            Err(ManifestError::MissingField {
                field: "php_api",
                ..
            })
        ));
    }

    #[test]
    fn a_package_cannot_escape_its_own_directory() {
        for bad in ["../module", "/usr/lib/module", "sub/../../module", ""] {
            let text = module_manifest_text().replace(
                r#"module = "volucer_php.so""#,
                &format!(r#"module = "{bad}""#),
            );
            let manifest: Manifest = toml::from_str(&text).unwrap();
            assert!(
                matches!(
                    manifest.validate(),
                    Err(ManifestError::BadPath {
                        field: "module",
                        ..
                    })
                ),
                "{bad:?} should be refused"
            );
        }
    }

    #[test]
    fn an_unknown_kind_is_refused_by_name() {
        let text = module_manifest_text().replace(r#"kind = "language""#, r#"kind = "framework""#);
        let manifest: Manifest = toml::from_str(&text).unwrap();
        assert!(matches!(
            manifest.validate(),
            Err(ManifestError::BadKind(_))
        ));
    }

    #[test]
    fn a_missing_artifact_file_is_reported_at_startup() {
        let dir = std::env::temp_dir().join("volucer-module-manifest-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let manifest: Manifest = toml::from_str(&module_manifest_text()).unwrap();
        assert!(matches!(
            manifest.module_path(&dir),
            Err(ManifestError::MissingFile { .. })
        ));
        std::fs::write(dir.join("volucer_php.so"), b"").unwrap();
        assert!(manifest.module_path(&dir).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_capability_this_build_does_not_know_is_left_out_rather_than_refused() {
        // A package built for a newer Volucer may claim something this one does not implement.
        // Refusing the whole package would make a forward-compatible package unusable by an older
        // host that does not need the newer capability.
        let text = module_manifest_text().replace(
            r#"capabilities = ["embedded", "worker", "per_request"]"#,
            r#"capabilities = ["embedded", "streaming"]"#,
        );
        let manifest: Manifest = toml::from_str(&text).unwrap();
        assert!(manifest.validate().is_ok());
        assert_eq!(manifest.claimed(), vec![Capability::Embedded]);
    }
}

#[cfg(test)]
mod path_component_tests {
    use super::*;

    #[test]
    fn a_manifest_field_used_as_a_path_cannot_escape_the_install_root() {
        for field in ["language", "plugin", "runtime", "target"] {
            for bad in ["../evil", "a/b", "a\\b", ".", "..", ""] {
                let mut fields = std::collections::BTreeMap::from([
                    ("abi", "1.0".to_string()),
                    ("kind", "language".to_string()),
                    ("language", "php".to_string()),
                    ("plugin", "volucer-php".to_string()),
                    ("runtime", "8.5.13".to_string()),
                    ("target", "x86_64-unknown-linux-gnu".to_string()),
                ]);
                fields.insert(field, bad.to_string());
                let text: String = fields
                    .iter()
                    .map(|(name, value)| format!("{name} = {value:?}\n"))
                    .collect();
                let manifest: Manifest = toml::from_str(&text).expect("parses as TOML");
                assert!(
                    matches!(manifest.validate(), Err(ManifestError::BadPath { field: f, .. }) if f == field),
                    "{field} = {bad:?} must be refused"
                );
            }
        }
    }
}
