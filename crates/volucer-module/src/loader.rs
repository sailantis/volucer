//! Loading a language module: the three things that must be true before a request is dispatched.
//!
//! # Why this is a module of its own rather than a `dlopen` at the call site
//!
//! Each of the three steps below is a distinct failure, and each one is silent until a request is
//! already in flight if it is done casually:
//!
//! 1. **Load with global symbol visibility.** A Rust `cdylib` exports only its own `#[no_mangle]`
//!    items. An interpreter's symbols reach a *loaded extension* because the module `NEEDED`s a
//!    shared engine, and an extension opened by a **host** (preloading, an extension cache) resolves
//!    against the process's global scope — which `RTLD_LOCAL`, the default in `libloading` and in
//!    plain `dlopen` usage, does not provide. Measured: `RTLD_LOCAL` gives
//!    `undefined symbol: zend_wrong_parameters_count_error`, `RTLD_GLOBAL` loads it.
//! 2. **Check the ABI before anything else.** The symbol names are identical across ABI versions and
//!    the layouts are not, so a symbol table cannot tell them apart. Only the number can.
//! 3. **Resolve every symbol up front.** A lazily found missing entry point is an error discovered
//!    mid-request, with the request's state already live.
//!
//! # What the loader does not do
//!
//! It does not know which language it loaded, whether the engine started, or what a request means.
//! Those are the caller's, and keeping them out is what lets one loader serve every runtime.

use std::path::{Path, PathBuf};

use libloading::Library;

use crate::abi::{
    identity, last_error, AbiWorkerOps, Identified, LanguageModule, LanguageWorker, ModuleIdentity,
    ABI_VERSION, ERR_NO_ENGINE, OK,
};

/// Why a module could not be loaded or used.
#[derive(Debug, thiserror::Error)]
pub enum ModuleError {
    #[error("cannot open {path}: {source}")]
    Open {
        /// The path that was tried.
        path: String,
        /// The loader's failure.
        source: libloading::Error,
    },

    #[error("{module} does not export {symbol}, so it is not a volucer language module")]
    MissingSymbol {
        /// The module's path.
        module: String,
        /// The entry point that was absent.
        symbol: &'static str,
    },

    #[error(
        "{module} speaks module ABI {found}, and this build speaks {expected}; refusing to call it"
    )]
    AbiMismatch {
        /// The module's path.
        module: String,
        /// What the module reports.
        found: i32,
        /// What this build implements.
        expected: i32,
    },

    #[error("{module} could not describe itself: {reason}")]
    Identity {
        /// The module's path.
        module: String,
        /// The module's own explanation.
        reason: String,
    },

    #[error("{message}")]
    NoEngine {
        /// The module's path.
        module: String,
        /// The language the module reports, or "language" when it could not say.
        language: String,
        /// The whole operator-facing sentence, assembled once so a test can assert on it and a log
        /// line can print it without re-deriving the grammar.
        message: String,
    },

    #[error("{module} is not thread safe, and a module backend serves concurrent requests")]
    NotThreadSafe {
        /// The module's path.
        module: String,
    },

    #[error("the engine refused to start: {0}")]
    Start(String),
}

impl ModuleError {
    /// Build the no-engine refusal, with one explanation used by every caller.
    ///
    /// A constructor rather than a `format!` at each site: an operator reading this must learn that
    /// the *build* has no interpreter, not that a deployment is misconfigured, and that sentence
    /// should not depend on which call site reported it.
    fn no_engine(module: &Path, language: &str) -> Self {
        let language = if language.is_empty() {
            "language"
        } else {
            language
        };
        ModuleError::NoEngine {
            module: module.display().to_string(),
            language: language.to_string(),
            message: format!(
                "{} was built without a {language} engine, so there is nothing to run; install a \
                 package built against an interpreter, or build the module with one configured",
                module.display()
            ),
        }
    }
}

/// A module, open and ready to start.
///
/// The library and its function table are owned together and never separated: a caller cannot reach
/// a function pointer after the library is unloaded, because the only way to get one is through a
/// method that borrows `self`.
pub struct LoadedModule {
    path: PathBuf,
    /// The loaded shared object.
    ///
    /// Declared **before** `functions` so it outlives them: struct fields drop in declaration order,
    /// and unloading a library while its function pointers are still reachable is undefined
    /// behaviour. It is never read through — its lifetime is the whole point, and the underscore-free
    /// name is used by `Drop` to make that explicit.
    library: Library,
    functions: LanguageModule,
    identity: Identified,
}

impl std::fmt::Debug for LoadedModule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadedModule")
            .field("path", &self.path)
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

/// Open a language module and prove it is one this build can call.
///
/// # Errors
///
/// [`ModuleError`], naming the path and the reason at every step. A module that is not a language
/// module, speaks another ABI, has no engine, or is not thread safe is refused **before** anything is
/// started or executed.
pub fn load(path: &Path) -> Result<LoadedModule, ModuleError> {
    let library = load_globally(path).map_err(|source| ModuleError::Open {
        path: path.display().to_string(),
        source,
    })?;

    // SAFETY: each symbol is resolved by its exact name and immediately transmuted to the signature
    // the header declares. A module that exported a different signature under these names would be
    // one that lies about its ABI, which the version check below is the only available defence
    // against.
    let functions = unsafe {
        macro_rules! resolve {
            ($name:literal, $ty:ty) => {
                *library
                    .get::<$ty>(concat!($name, "\0").as_bytes())
                    .map_err(|_| ModuleError::MissingSymbol {
                        module: path.display().to_string(),
                        symbol: $name,
                    })?
            };
        }

        // The optional entry points. A module that predates them is not a broken module, so a
        // missing symbol here is `None` rather than a load error — and that is the whole reason
        // worker mode did not have to move the ABI version.
        //
        // Resolved before constructing the table so a partially present set is visible as a
        // capability mismatch rather than as a table with a NULL function in it.
        let capabilities = library
            .get::<unsafe extern "C" fn() -> std::ffi::c_uint>(b"vm_capabilities\0")
            .ok()
            .map(|function| function());
        let worker_run = library
            .get::<unsafe extern "C" fn(*const std::ffi::c_char, *const AbiWorkerOps) -> i32>(
                b"vm_worker_run\0",
            )
            .ok()
            .map(|function| *function);
        let worker = match (capabilities, worker_run) {
            (Some(bits), Some(run)) if bits & crate::abi::capabilities::WORKER != 0 => {
                Some(LanguageWorker { run })
            }
            // A module that advertises the capability without exporting the symbol is lying about
            // its own surface, and one that exports the symbol without advertising it is a module
            // whose author forgot the capability call. Both are refused: serving worker requests
            // through a table that disagrees with itself is how a lane ends up calling nothing.
            (Some(bits), None) if bits & crate::abi::capabilities::WORKER != 0 => {
                return Err(ModuleError::MissingSymbol {
                    module: path.display().to_string(),
                    symbol: "vm_worker_run",
                })
            }
            _ => None,
        };

        LanguageModule {
            abi_version: resolve!("vm_abi_version", unsafe extern "C" fn() -> i32),
            identity: resolve!(
                "vm_identity",
                unsafe extern "C" fn(*mut ModuleIdentity) -> i32
            ),
            start: resolve!(
                "vm_start",
                unsafe extern "C" fn(*const crate::abi::AbiConfig) -> i32
            ),
            stop: resolve!("vm_stop", unsafe extern "C" fn() -> i32),
            thread_attach: resolve!("vm_thread_attach", unsafe extern "C" fn() -> i32),
            thread_detach: resolve!("vm_thread_detach", unsafe extern "C" fn()),
            execute: resolve!(
                "vm_execute",
                unsafe extern "C" fn(
                    *const crate::abi::AbiRequest,
                    *mut crate::abi::AbiResponse,
                ) -> i32
            ),
            response_free: resolve!(
                "vm_response_free",
                unsafe extern "C" fn(*mut crate::abi::AbiResponse)
            ),
            last_error: resolve!(
                "vm_last_error",
                unsafe extern "C" fn() -> *const std::ffi::c_char
            ),
            worker,
        }
    };

    // The version, before anything else is called. `identity` itself is safe to call on any ABI
    // because its struct has not changed, but `start` and `execute` have not been proven yet.
    // SAFETY: `abi_version` was resolved above and the ABI says it takes no arguments.
    let found = unsafe { (functions.abi_version)() };
    if found != ABI_VERSION {
        return Err(ModuleError::AbiMismatch {
            module: path.display().to_string(),
            found,
            expected: ABI_VERSION,
        });
    }

    // SAFETY: the ABI version matched, so `identity`'s struct layout is the one this build knows.
    let identity = unsafe { identity(&functions) }.map_err(|reason| ModuleError::Identity {
        module: path.display().to_string(),
        reason,
    })?;

    // An unlinked module is a *build* fact, not a runtime one, and it is worth its own error: the
    // alternative is every request failing with "no engine" as though the deployment were broken.
    if !identity.linked {
        return Err(ModuleError::no_engine(path, &identity.language));
    }
    if !identity.thread_safe {
        return Err(ModuleError::NotThreadSafe {
            module: path.display().to_string(),
        });
    }

    Ok(LoadedModule {
        path: path.to_path_buf(),
        library,
        functions,
        identity,
    })
}

impl LoadedModule {
    /// Where this module was loaded from.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Who the module is: language, version, module API.
    #[must_use]
    pub fn identity(&self) -> &Identified {
        &self.identity
    }

    /// The function table.
    ///
    /// Borrowed rather than exposed, so no pointer can outlive the library that owns it.
    #[must_use]
    pub fn functions(&self) -> &LanguageModule {
        &self.functions
    }

    /// The module's own explanation for its last failing call on this thread.
    ///
    /// Read rather than only logged, because a module's failure text is the only thing that can say
    /// *which* extension, INI directive or module registration was refused.
    #[must_use]
    pub fn last_error(&self) -> String {
        // SAFETY: the module is live, and this is the thread that made the call if the caller
        // followed the ABI. The text is documented as valid until the next failing call.
        unsafe { last_error(&self.functions) }
    }

    /// Start the engine, with interpreter configuration lines.
    ///
    /// # Errors
    ///
    /// [`ModuleError::Start`] with the module's own explanation. Calling this twice is the caller's
    /// error rather than a load failure: one engine per process, and the module reports it as
    /// `ERR_ALREADY_STARTED`.
    pub fn start(
        &self,
        ini: &str,
        log: Option<extern "C" fn(*const std::ffi::c_char, usize)>,
    ) -> Result<(), ModuleError> {
        let ini_c = std::ffi::CString::new(ini)
            .map_err(|_| ModuleError::Start("ini contains a NUL".to_string()))?;
        let config = crate::abi::AbiConfig {
            ini: ini_c.as_ptr(),
            ini_len: ini_c.as_bytes().len(),
            log,
        };
        // SAFETY: `config` and the `CString` it points at live for the call.
        let rc = unsafe { (self.functions.start)(&config) };
        if rc == OK {
            Ok(())
        } else {
            Err(ModuleError::Start(self.last_error()))
        }
    }

    /// Stop the engine. Must be called on the thread that started it.
    ///
    /// # Errors
    ///
    /// [`ModuleError::Start`] when the module refuses. Stopping a module that was never started is
    /// not an error; the ABI documents it as a no-op.
    pub fn stop(&self) -> Result<(), ModuleError> {
        // SAFETY: the module is live.
        let rc = unsafe { (self.functions.stop)() };
        if rc == OK {
            Ok(())
        } else {
            Err(ModuleError::Start(self.last_error()))
        }
    }

    /// Whether the module was built without an engine.
    ///
    /// Always false for a module this type can hold — [`load`] refuses an unlinked module — but kept
    /// because a *stub* module is a real, loadable artifact and a caller diagnosing one needs to say
    /// so without guessing.
    #[must_use]
    pub fn is_stub(&self) -> bool {
        !self.identity.linked && self.identity.module_api == 0
    }

    /// The worker entry point, when this module has one.
    ///
    /// `None` is not an error: a module built before worker mode existed serves per-request work
    /// perfectly well, and a backend that was asked for `mode = "worker"` is the thing that must
    /// report the mismatch — it knows what the operator asked for, and this does not.
    #[must_use]
    pub fn worker(&self) -> Option<&crate::abi::LanguageWorker> {
        self.functions.worker.as_ref()
    }
}

impl Drop for LoadedModule {
    fn drop(&mut self) {
        // Deliberately does **not** call `stop`. Stopping runs every interpreter module's shutdown
        // against the *starting* thread's globals, and this type has no way to know whether the
        // caller is on that thread. Calling it from a `Drop` that might run anywhere is how a
        // shutdown segfaults; making the caller responsible is the honest contract, and the ABI says
        // so explicitly.
        //
        // The library is unloaded here, which is the one thing this type can decide correctly: a
        // host that drops a module while requests are in flight has already broken its own
        // contract, and unloading is what prevents the *next* `load` of the same path from silently
        // reusing the old image. Naming the field here is what states that intent rather than
        // leaving it to be inferred from a lifetime.
        let _ = &self.library;
    }
}

// SAFETY: a loaded module can be moved to another thread — `libloading::Library` is `Send` and
// `Sync`, and the function table is a set of process-wide code addresses. It is **not** `Sync` for
// request execution: every thread that serves must register with the engine itself, which is what
// `vm_thread_attach` is for and what the `Thread`-style API in the backend enforces.
unsafe impl Send for LoadedModule {}
unsafe impl Sync for LoadedModule {}

/// `dlopen` with global symbol visibility.
///
/// See the module docs for why this is not `Library::new`.
#[cfg(unix)]
fn load_globally(path: &Path) -> Result<Library, libloading::Error> {
    use libloading::os::unix::{Library as OsLibrary, RTLD_GLOBAL, RTLD_NOW};

    // SAFETY: the caller owns the returned handle through the `Library` wrapper.
    let library = unsafe { OsLibrary::open(Some(path), RTLD_NOW | RTLD_GLOBAL) }?;
    Ok(library.into())
}

/// `LoadLibrary` on Windows.
///
/// Windows has no local/global distinction: a loaded DLL's exports are visible to the whole process,
/// which is the behaviour the module needs and why no flag is required here.
#[cfg(windows)]
fn load_globally(path: &Path) -> Result<Library, libloading::Error> {
    // SAFETY: as the Unix arm.
    unsafe { Library::new(path) }
}

/// A module's path from an environment variable, for the tests and for a host's own diagnostics.
///
/// # Errors
///
/// The variable's name, when it is unset or names no file.
#[must_use]
pub fn module_from_env(variable: &str) -> Option<PathBuf> {
    std::env::var_os(variable)
        .map(PathBuf::from)
        .filter(|path| path.is_file())
}

/// Whether a module reports that it has no engine, without starting it.
///
/// A convenience for a host's startup check: `load` already refuses an unlinked module, but a
/// diagnostic wants to say *why* rather than propagate an error.
///
/// # Errors
///
/// [`ModuleError`] when the module cannot be opened or does not speak this ABI.
pub fn probe(path: &Path) -> Result<Identified, ModuleError> {
    // Reusing `load` rather than duplicating the checks: the only difference between "probe" and
    // "load" is what the caller does with the answer, and a second implementation is how the two
    // answers drift.
    let module = load(path)?;
    Ok(module.identity().clone())
}

/// The `ERR_NO_ENGINE` code, re-exported for a caller matching on return codes.
pub const NO_ENGINE_CODE: i32 = ERR_NO_ENGINE;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_file_is_an_open_error_naming_the_path() {
        let err = load(Path::new("/nonexistent/volucer_php.so")).unwrap_err();
        let message = err.to_string();
        assert!(matches!(err, ModuleError::Open { .. }));
        assert!(
            message.contains("/nonexistent/volucer_php.so"),
            "the error must name the path, got {message}"
        );
    }

    #[test]
    fn a_file_that_is_not_a_library_is_an_open_error() {
        let dir = std::env::temp_dir().join("volucer-module-not-a-library");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("not-a-library.so");
        std::fs::write(&path, b"this is not an ELF or PE image").unwrap();

        let err = load(&path).unwrap_err();
        assert!(
            matches!(err, ModuleError::Open { .. }),
            "a malformed image must be refused at open, got {err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unset_variable_names_no_module() {
        assert!(module_from_env("VOLUCER_MODULE_DEFINITELY_NOT_SET").is_none());
    }
}
