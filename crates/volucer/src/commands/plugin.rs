//! The package commands: `plugin sums`, `plugin verify` and `plugin install`.
//!
//! A language package is a directory holding a `plugin.toml`, the module it describes, and a `SUMS`
//! file over the lot. These verbs are the packaging step's side of that contract: writing the digest
//! list, checking a package somebody shipped, and moving a verified package into a plugin root.
//!
//! # Why they live in `volucer` rather than in each plugin
//!
//! The manifest, the digests and the directory layout are a promise the *host* enforces — the same
//! reason `volucer-module` owns the manifest type and the verifier. A plugin repository that shipped
//! its own installer would be defining what a package is, and two plugins would eventually disagree
//! about it. The library is [`volucer_module::install`]; these commands are its command line.
//!
//! # Exit codes
//!
//! `0` success, `1` the operation was refused (with the reason on stderr), `2` the arguments were
//! wrong. A refusal is not a crash: a script that checks `$?` should see the difference.

use volucer_module::install;

use crate::*;

/// What `volucer plugin` can be asked to do.
#[derive(Subcommand, Debug)]
pub(crate) enum PluginAction {
    /// Write the package's `SUMS` file over every file in it.
    ///
    /// Run last in a build, so what the release vouches for is exactly what the build produced.
    Sums {
        /// The package directory to write `SUMS` into.
        package_dir: PathBuf,
    },

    /// Verify every file in a package against its `SUMS`.
    ///
    /// Refuses a missing file, a corrupted one, and a file present but not listed — the last one is
    /// either a packaging mistake or something added afterwards, and neither should be installed
    /// silently.
    Verify {
        /// The package directory to verify.
        package_dir: PathBuf,
    },

    /// Verify a package and move it into a plugin root, atomically.
    ///
    /// The installed directory is named from the package's own manifest (`<language>-<runtime>`, for
    /// example `php-8.5.14`), so several versions can coexist and a directory can never claim a
    /// version the package does not.
    Install {
        /// The package directory to install.
        package_dir: PathBuf,
        /// The plugin root to install into, created if it does not exist.
        root_dir: PathBuf,
    },
}

/// Run one of the package verbs.
///
/// # Errors
///
/// [`ServerError::Plugin`] when the operation was refused — a bad digest, a missing manifest, an
/// occupied target.
pub(crate) fn plugin(action: PluginAction) -> Result<(), ServerError> {
    match action {
        PluginAction::Sums { package_dir } => {
            let path = install::write_sums(&package_dir).map_err(refused)?;
            let files = std::fs::read_to_string(&path)
                .map(|text| text.lines().count())
                .unwrap_or(0);
            println!("wrote {} ({files} files)", path.display());
            Ok(())
        }
        PluginAction::Verify { package_dir } => {
            let files = install::verify_sums(&package_dir).map_err(refused)?;
            println!("verified {files} files in {}", package_dir.display());
            Ok(())
        }
        PluginAction::Install {
            package_dir,
            root_dir,
        } => {
            let installed = install::install(&package_dir, &root_dir).map_err(refused)?;
            println!(
                "installed {} files to {}",
                installed.files,
                installed.path.display()
            );
            Ok(())
        }
    }
}

fn refused(err: install::InstallError) -> ServerError {
    ServerError::Plugin {
        reason: err.to_string(),
    }
}
