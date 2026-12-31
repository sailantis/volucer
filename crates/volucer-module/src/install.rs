//! Installing a versioned language package: checksums, staging, and one atomic rename.
//!
//! # Why this is a library and not a shell script
//!
//! Three things have to be true before a package may serve traffic, and each has a way of being
//! *almost* true:
//!
//! 1. **The files are the files that were released.** A checksum list is only worth having if it is
//!    checked before anything activates, and only trustworthy if it covers the manifest too — a
//!    package whose `plugin.toml` was edited after the fact claims a runtime and a module API its
//!    binary does not have.
//! 2. **A half-copied directory never becomes visible.** Copying into the final path means a crash, a
//!    full disk or a `Ctrl-C` leaves a plausible-looking directory with half a package in it, and the
//!    next start loads it. Staging elsewhere and renaming is the only cheap fix, because `rename` is
//!    atomic within one filesystem.
//! 3. **An installed version is never overwritten in place.** Two versions of one language in one
//!    directory is the layout mistake `Manifest::validate` cannot see; the *installer* is what has to
//!    refuse.
//!
//! # What this deliberately is not
//!
//! **It is not authentication.** SHA-256 detects corruption and a truncated download; it does not stop
//! someone who can rewrite both the archive and its `SUMS` file. That needs a signature and a key the
//! installer trusts, which is a deployment decision this crate has no business guessing. [`install`]
//! says so in its own documentation rather than implying a guarantee it does not provide.
//!
//! **It does not verify the engine.** Loading the module and comparing its report against the manifest
//! is [`crate::verify`], which needs the engine to be loadable in the current process. This module only
//! handles bytes on disk, so a packaging job can use it without an interpreter.

use std::path::{Path, PathBuf};

/// The name of the checksum file a package carries.
pub const SUMS_NAME: &str = "SUMS";

/// The name of the manifest inside a package.
///
/// The same constant the host's discovery uses, re-exported rather than respelled: two spellings of
/// `plugin.toml` is exactly how an installer and a loader come to disagree about what a package is.
pub use crate::MANIFEST_NAME;

/// Why an install was refused.
#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    #[error("{0}: {1}")]
    Io(String, std::io::Error),

    #[error(
        "{dir} has no {SUMS_NAME}, so there is nothing to check it against. A package is installed \
         by verifying its checksums first; generate the list with `volucer plugin sums <dir>` and \
         ship it alongside"
    )]
    NoSums {
        /// The package directory.
        dir: String,
    },

    #[error("{SUMS_NAME} does not describe {path}: it lists {listed} file(s), and {found} present file(s) need one")]
    SumsIncomplete {
        /// The `SUMS` path.
        path: String,
        /// How many files it lists.
        listed: usize,
        /// How many files are present that it does not list.
        found: usize,
    },

    #[error("{path} is {state}: {detail}")]
    BadChecksum {
        /// The offending file.
        path: String,
        /// `missing`, `not listed`, or `corrupted`.
        state: &'static str,
        /// The expected and actual digests, or the reason there is none.
        detail: String,
    },

    #[error(
        "{0} already exists; a version is never overwritten in place. Remove it first if this is \
         a reinstall, so that replacing it is a deliberate act"
    )]
    Occupied(String),
}

impl InstallError {
    fn io(path: &Path, source: std::io::Error) -> Self {
        InstallError::Io(path.display().to_string(), source)
    }
}

/// What an install did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    /// Where the package now lives.
    pub path: PathBuf,
    /// How many files were verified and moved.
    pub files: usize,
}

/// Write a `SUMS` file covering every file in `dir` except `SUMS` itself, including the manifest.
///
/// `SUMS` cannot hash itself, so it is excluded — and excluding it only when writing would still leave
/// the reverse hole, which is why [`verify_sums`] refuses a list that names it.
///
/// `SHA-256`, lowercase hex, two spaces, then the file name — the format `sha256sum -c` already reads,
/// so a package can also be checked with tools that are already on the machine. Names are relative and
/// use `/`, so the file is meaningful on any platform.
///
/// The list is sorted by name. A digest list whose own order depends on directory iteration order
/// produces a different file on every run, which makes it useless for noticing that a *release*
/// changed.
///
/// # Errors
///
/// [`InstallError::Io`] when the directory cannot be read or a file cannot be hashed.
pub fn write_sums(dir: &Path) -> Result<PathBuf, InstallError> {
    // `SUMS` is excluded from its own list. Without this the *second* run hashes the first run's
    // `SUMS`, so the file describes a package it is part of and can never verify: measured as a
    // digest of `SUMS` in the list while the verifier correctly refuses to hash it.
    let mut entries: Vec<String> = files_in(dir)?
        .into_iter()
        .filter(|name| name != SUMS_NAME)
        .collect();
    entries.sort();
    let mut text = String::new();
    for name in &entries {
        let digest = hash_file(&dir.join(name))?;
        text.push_str(&format!("{digest}  {name}\n"));
    }
    let path = dir.join(SUMS_NAME);
    std::fs::write(&path, text).map_err(|err| InstallError::io(&path, err))?;
    Ok(path)
}

/// Verify every file in `dir` against its `SUMS`.
///
/// Two failures matter and both are refused: a **missing** file (the package is incomplete) and a
/// **corrupted** one (it is not the build that was released). A file present but *not listed* is also
/// refused, because `SUMS` is what the release vouches for — an extra file in a package is either a
/// mistake or something that was put there afterwards, and neither should be installed silently.
///
/// `SUMS` itself is not hashed; it cannot be.
///
/// # Errors
///
/// [`InstallError::NoSums`], [`InstallError::SumsIncomplete`] or [`InstallError::BadChecksum`].
pub fn verify_sums(dir: &Path) -> Result<usize, InstallError> {
    let sums_path = dir.join(SUMS_NAME);
    let text = match std::fs::read_to_string(&sums_path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(InstallError::NoSums {
                dir: dir.display().to_string(),
            })
        }
        Err(err) => return Err(InstallError::io(&sums_path, err)),
    };

    let listed = parse_sums(&text);
    // A list that names `SUMS` describes a package it cannot verify, and it only arises from a
    // generator that hashed its own output. Refused here rather than silently skipped, because the
    // silently-skipped version is how `write_sums` looked correct while being wrong.
    if listed.iter().any(|(_, name)| name == SUMS_NAME) {
        return Err(InstallError::BadChecksum {
            path: sums_path.display().to_string(),
            state: "self-referential",
            detail: format!("{SUMS_NAME} lists itself, which no generator should ever produce"),
        });
    }
    let present: Vec<String> = files_in(dir)?
        .into_iter()
        .filter(|name| name != SUMS_NAME)
        .collect();

    // `SUMS` has to describe the package, not a subset of it. Checked before any digest so the
    // message names the actual problem: "you added a file" reads differently from "a file changed".
    let unlisted: Vec<&String> = present
        .iter()
        .filter(|name| !listed.iter().any(|(_, entry)| entry == *name))
        .collect();
    if !unlisted.is_empty() {
        return Err(InstallError::SumsIncomplete {
            path: sums_path.display().to_string(),
            listed: listed.len(),
            found: unlisted.len(),
        });
    }

    for (expected, name) in &listed {
        if !is_safe_relative(name) {
            return Err(InstallError::BadChecksum {
                path: sums_path.display().to_string(),
                state: "invalid",
                detail: format!(
                    "{SUMS_NAME} names {name:?}, which is not a relative path inside the package"
                ),
            });
        }
        let path = dir.join(name);
        if !path.is_file() {
            return Err(InstallError::BadChecksum {
                path: path.display().to_string(),
                state: "missing",
                detail: format!("{SUMS_NAME} lists it as {expected}"),
            });
        }
        let actual = hash_file(&path)?;
        if &actual != expected {
            return Err(InstallError::BadChecksum {
                path: path.display().to_string(),
                state: "corrupted",
                detail: format!("{SUMS_NAME} says {expected}, the file is {actual}"),
            });
        }
    }
    Ok(listed.len())
}

/// Install `source` as `<root>/<language>-<version>`, verified and visible only when complete.
///
/// The version comes from the package's own manifest rather than from the caller, so a directory can
/// never be named something the package does not claim.
///
/// # The order, and why each step is where it is
///
/// 1. **Verify the source.** Installing an unverified package and checking afterwards would leave a
///    bad package where the next start finds it.
/// 2. **Refuse an occupied target.** Upgrading in place is how two builds end up in one directory.
///    Reinstalling the same version is also refused: "already installed" is a fact the operator should
///    see, and silently overwriting it hides a mistake.
/// 3. **Copy into a sibling staging directory**, which is on the same filesystem as the target, so the
///    final step is a `rename` rather than a recursive copy that can be interrupted.
/// 4. **Verify the staging copy.** A short write or a full disk produces a directory that looks right
///    and is not.
/// 5. **Rename.** This is the only moment the package becomes visible, so anything that fails leaves
///    the target absent rather than half-present.
///
/// # What this does not promise
///
/// **Authentication.** A valid `SUMS` file proves the bytes match what the archive shipped, not who
/// shipped them. An attacker who can replace the archive can replace `SUMS` with it. Signing needs a
/// key and a trust decision that belongs to the deployment.
///
/// # Errors
///
/// [`InstallError`] at whichever step refused.
pub fn install(source: &Path, root: &Path) -> Result<Installed, InstallError> {
    if !source.is_dir() {
        return Err(InstallError::Io(
            source.display().to_string(),
            std::io::Error::new(std::io::ErrorKind::NotFound, "not a directory"),
        ));
    }

    let files = verify_sums(source)?;

    let manifest = crate::Manifest::load(&source.join(MANIFEST_NAME)).map_err(|err| {
        InstallError::Io(
            source.join(MANIFEST_NAME).display().to_string(),
            std::io::Error::other(err.to_string()),
        )
    })?;
    // The directory name says which language and version, so a root holding several runtimes is
    // readable and the host's discovery can find one by version without opening every manifest.
    let target = root.join(format!("{}-{}", manifest.language, manifest.runtime));
    if target.exists() {
        return Err(InstallError::Occupied(target.display().to_string()));
    }

    std::fs::create_dir_all(root).map_err(|err| InstallError::io(root, err))?;

    // A staging name unique to this process and this call: two installs running at once must not share
    // it, and a leftover from a killed run must not be reused.
    let staging = root.join(format!(
        ".staging-{}-{}-{}",
        std::process::id(),
        manifest.language,
        manifest.runtime.replace('.', "_")
    ));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).map_err(|err| InstallError::io(&staging, err))?;

    let outcome = (|| {
        for name in files_in(source)? {
            let to = staging.join(&name);
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent).map_err(|err| InstallError::io(parent, err))?;
            }
            std::fs::copy(source.join(&name), &to).map_err(|err| InstallError::io(&to, err))?;
        }
        // The staging copy is checked too. A short write is not hypothetical: it is what a full disk
        // does, and the copy above reports success for every file it managed to write.
        verify_sums(&staging)?;
        std::fs::rename(&staging, &target).map_err(|err| InstallError::io(&target, err))?;
        Ok(Installed {
            path: target.clone(),
            files,
        })
    })();

    if outcome.is_err() {
        // Never leave a staging directory behind: the next attempt would start by deleting it, but an
        // operator looking at the root should see only installed versions.
        let _ = std::fs::remove_dir_all(&staging);
    }
    outcome
}

/// Whether a `SUMS` name is a plain relative path with no way out of the package directory.
fn is_safe_relative(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('/')
        && !name.starts_with('\\')
        && !name.contains(['\\', '\0'])
        && !Path::new(name).is_absolute()
        && !name
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
}

/// Every regular file under `dir`, as relative `/`-separated names. Symbolic links are refused:
/// they would let verification and installation read or copy files outside the package.
fn files_in(dir: &Path) -> Result<Vec<String>, InstallError> {
    let mut found = Vec::new();
    collect(dir, "", &mut found)?;
    Ok(found)
}

fn collect(dir: &Path, prefix: &str, found: &mut Vec<String>) -> Result<(), InstallError> {
    let entries = std::fs::read_dir(dir).map_err(|err| InstallError::io(dir, err))?;
    for entry in entries {
        let entry = entry.map_err(|err| InstallError::io(dir, err))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        let relative = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let file_type = entry
            .file_type()
            .map_err(|err| InstallError::io(&path, err))?;
        if file_type.is_symlink() {
            return Err(InstallError::Io(
                path.display().to_string(),
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "a package may not contain a symbolic link",
                ),
            ));
        }
        if file_type.is_dir() {
            collect(&path, &relative, found)?;
        } else if file_type.is_file() {
            found.push(relative);
        }
    }
    Ok(())
}

/// The `(digest, name)` pairs in a `SUMS` file, skipping blanks and comments.
fn parse_sums(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim_end();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            // `sha256sum` writes two spaces; `sha256 -r` writes one. Both are accepted.
            let (digest, rest) = line.split_once(' ')?;
            let name = rest.trim_start_matches(' ');
            if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            Some((digest.to_ascii_lowercase(), name.to_string()))
        })
        .collect()
}

/// The SHA-256 of a file, lowercase hex.
///
/// Hand-written rather than a dependency, and that is a deliberate trade: the crate has no hashing
/// dependency, this is the only use of one, and the alternative is pulling `sha2` and its transitive
/// tree into a crate that otherwise needs nothing. The risk of a hand-written SHA-256 is a wrong
/// digest — which does not fail silently, because `write_sums` and `verify_sums` are checked against
/// the published test vectors in `tests/package.rs`.
fn hash_file(path: &Path) -> Result<String, InstallError> {
    let bytes = std::fs::read(path).map_err(|err| InstallError::io(path, err))?;
    Ok(sha256_hex(&bytes))
}

/// SHA-256, FIPS 180-4.
fn sha256_hex(input: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut message = input.to_vec();
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());

    for block in message.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let mut a = h;
        for i in 0..64 {
            let s1 = a[4].rotate_right(6) ^ a[4].rotate_right(11) ^ a[4].rotate_right(25);
            let ch = (a[4] & a[5]) ^ (!a[4] & a[6]);
            let temp1 = a[7]
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a[0].rotate_right(2) ^ a[0].rotate_right(13) ^ a[0].rotate_right(22);
            let maj = (a[0] & a[1]) ^ (a[0] & a[2]) ^ (a[1] & a[2]);
            let temp2 = s0.wrapping_add(maj);

            a[7] = a[6];
            a[6] = a[5];
            a[5] = a[4];
            a[4] = a[3].wrapping_add(temp1);
            a[3] = a[2];
            a[2] = a[1];
            a[1] = a[0];
            a[0] = temp1.wrapping_add(temp2);
        }
        for (slot, value) in h.iter_mut().zip(a.iter()) {
            *slot = slot.wrapping_add(*value);
        }
    }

    h.iter().map(|word| format!("{word:08x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::sha256_hex;

    /// The FIPS 180-4 vectors, plus the empty string. A hand-written hash is worth nothing without
    /// them: every other test here would agree with a *wrong* implementation.
    #[test]
    fn sha256_matches_the_published_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // Longer than one block, so the padding and the length field are exercised.
        let million_a = vec![b'a'; 1_000_000];
        assert_eq!(
            sha256_hex(&million_a),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }
}
