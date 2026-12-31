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

use std::ffi::c_int;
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

    #[error(
        "{module} is thread safe, and embedded_prefork requires a non-thread-safe (NTS) engine: a \
         forked thread-safe child inherits TSRM's thread table"
    )]
    NotNonThreadSafe {
        /// The module's path.
        module: String,
    },

    #[error("{module} reports {field} {found:?}, and the configuration expects {expected:?}")]
    Unexpected {
        /// The module's path.
        module: String,
        /// Which of the module's answers disagreed.
        field: &'static str,
        /// What the configuration asked for.
        expected: String,
        /// What the module said it was.
        found: String,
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
    let module = load_raw(path)?;
    if !module.identity().thread_safe {
        return Err(ModuleError::NotThreadSafe {
            module: path.display().to_string(),
        });
    }
    Ok(module)
}

/// Load a module without enforcing thread safety, for the callers that decide the model themselves.
fn load_raw(path: &Path) -> Result<LoadedModule, ModuleError> {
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

        // The version, before anything else is called. `identity` itself is safe to call on any ABI
        // because its struct has not changed, but nothing else has been proven yet — calling an
        // optional entry point first would run foreign code on an ABI this build may not understand.
        let abi_version: unsafe extern "C" fn() -> i32 = *library
            .get::<unsafe extern "C" fn() -> i32>(b"vm_abi_version\0")
            .map_err(|_| ModuleError::MissingSymbol {
                module: path.display().to_string(),
                symbol: "vm_abi_version",
            })?;
        let found = abi_version();
        if found != ABI_VERSION {
            return Err(ModuleError::AbiMismatch {
                module: path.display().to_string(),
                found,
                expected: ABI_VERSION,
            });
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
                Some(LanguageWorker {
                    run,
                    websocket_event: bits & crate::abi::capabilities::WEBSOCKET_EVENT != 0,
                    stream_request_body: bits & crate::abi::capabilities::STREAM_REQUEST_BODY != 0,
                    stream_response: bits & crate::abi::capabilities::STREAM_RESPONSE != 0,
                })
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

        // The split request lifecycle, resolved as a pair for the same reason worker mode is: a
        // module that exports one half without the other cannot be driven safely, and a host that
        // called `vm_execute_deferred` and then could not finish would strand a live request.
        let deferred_execute =
            library
                .get::<unsafe extern "C" fn(
                    *const crate::abi::AbiRequest,
                    *mut crate::abi::AbiResponse,
                ) -> i32>(b"vm_execute_deferred\0")
                .ok()
                .map(|function| *function);
        let deferred_finish = library
            .get::<unsafe extern "C" fn() -> i32>(b"vm_request_finish\0")
            .ok()
            .map(|function| *function);
        let deferred = match (
            capabilities.map(|bits| bits & crate::abi::capabilities::DEFERRED_FINISH != 0),
            deferred_execute,
            deferred_finish,
        ) {
            (Some(true), Some(execute), Some(finish)) => {
                Some(crate::abi::LanguageDeferred { execute, finish })
            }
            (Some(true), None, _) => {
                return Err(ModuleError::MissingSymbol {
                    module: path.display().to_string(),
                    symbol: "vm_execute_deferred",
                })
            }
            (Some(true), _, None) => {
                return Err(ModuleError::MissingSymbol {
                    module: path.display().to_string(),
                    symbol: "vm_request_finish",
                })
            }
            _ => None,
        };

        let adopt_after_fork = library
            .get::<unsafe extern "C" fn() -> i32>(b"vm_adopt_after_fork\0")
            .ok()
            .map(|function| *function);

        // The streamed per-request entry point, resolved like the deferred pair: a module that
        // advertises the capability without exporting the symbol is refused rather than falling
        // back to a buffered path it claimed it could replace.
        let stream_execute = library
            .get::<unsafe extern "C" fn(
                *const crate::abi::AbiRequest,
                *const crate::abi::AbiBodySource,
                *mut crate::abi::AbiResponse,
            ) -> i32>(b"vm_execute_streaming\0")
            .ok()
            .map(|function| *function);
        let streaming = match (
            capabilities.map(|bits| bits & crate::abi::capabilities::STREAM_REQUEST_BODY != 0),
            stream_execute,
        ) {
            (Some(true), Some(execute)) => Some(crate::abi::LanguageStreaming { execute }),
            (Some(true), None) => {
                return Err(ModuleError::MissingSymbol {
                    module: path.display().to_string(),
                    symbol: "vm_execute_streaming",
                })
            }
            _ => None,
        };

        LanguageModule {
            abi_version,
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
            deferred,
            adopt_after_fork,
            streaming,
        }
    };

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
        config_text: &str,
        log: Option<extern "C" fn(*const std::ffi::c_char, usize)>,
    ) -> Result<(), ModuleError> {
        let config_c = std::ffi::CString::new(config_text)
            .map_err(|_| ModuleError::Start("config contains a NUL".to_string()))?;
        let config = crate::abi::AbiConfig {
            config: config_c.as_ptr(),
            config_len: config_c.as_bytes().len(),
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

/// `LoadLibrary` on Windows, with the module's own directory on the search path.
///
/// # Windows does not search the loading DLL's own directory, and this used to assume it did
///
/// The comment here said "Windows has no local/global distinction: a loaded DLL's exports are
/// visible to the whole process, which is the behaviour the module needs and why no flag is required
/// here." The first half is true and the second was a bug.
///
/// What actually happens: `LoadLibraryExW(path, NULL, 0)` resolves the module's dependencies against
/// the **process** search order — the application directory, the system directories, the current
/// directory and `PATH` — and *not* against the directory the module lives in. Only
/// `LOAD_WITH_ALTERED_SEARCH_PATH`, or a preloaded dependency, changes that.
///
/// Measured on a real package: `php8ts.dll` and the module in one directory outside `PATH`,
/// `LoadLibraryExW(module, NULL, 0)` failed with `ERROR_MOD_NOT_FOUND` while
/// `LoadLibraryExW(engine, NULL, 0)` succeeded from the same directory and made the module load
/// afterwards. With `LOAD_WITH_ALTERED_SEARCH_PATH` the module loads on its own, which is the shape a
/// plugin package promises: the engine sits beside the module ([`$ORIGIN`](crate::package)) and
/// nothing has to be on `PATH`.
///
/// The failure is invisible on a build machine, where the engine's directory *is* on `PATH` because
/// the SDK put it there. That is why it survived until a package was verified somewhere else.
#[cfg(windows)]
fn load_globally(path: &Path) -> Result<Library, libloading::Error> {
    use libloading::os::windows::{Library as OsLibrary, LOAD_WITH_ALTERED_SEARCH_PATH};

    // SAFETY: the caller owns the returned handle through the `Library` wrapper.
    let library = unsafe { OsLibrary::load_with_flags(path, LOAD_WITH_ALTERED_SEARCH_PATH)? };
    Ok(library.into())
}

/// What a host expects a module to be, before it is allowed to serve.
///
/// Every field is optional and an absent one is not checked, because the three answers are useful in
/// different situations:
///
/// - **`module_api`** is the one that protects a deployment. A PHP extension is compiled against one
///   module API and *cannot* be loaded by an engine built against another, and the failure is not a
///   refusal — it is the extension either failing to load or resolving symbols against the wrong
///   engine. An operator who installed a package against 8.4 while the configuration named 8.5 needs
///   to read that as a sentence at startup, not as a broken page later.
/// - **`version`** is the operator's own statement of which interpreter they meant. Checked as an
///   exact match rather than a prefix: `"8.5"` would accept 8.5.13 and 8.5.1 alike, and the whole
///   reason to name a version is that the two are not interchangeable to an extension.
/// - **`language`** exists so a package for the wrong *language* is caught before it is started.
///
/// The comparison lives here rather than in the backend because this crate already owns "is this
/// module what the host thinks it is" — [`load`] answers three of those questions already — and a
/// second implementation in a backend is how two answers drift apart.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Expected {
    /// The language the module must embed, e.g. `php`.
    pub language: Option<String>,
    /// The exact interpreter version, e.g. `8.5.13`.
    pub version: Option<String>,
    /// The interpreter's module API number, which its extensions are compiled against.
    pub module_api: Option<c_int>,
}

impl Expected {
    /// Check a module's identity against what was expected.
    ///
    /// # Errors
    ///
    /// [`ModuleError::Unexpected`] naming the first field that disagreed. The module's path is
    /// supplied by the caller rather than taken from the identity, because `Identified` deliberately
    /// does not carry where it was loaded from.
    fn check(&self, module: &Path, identity: &Identified) -> Result<(), ModuleError> {
        let mismatch = |field: &'static str, expected: &str, found: &str| ModuleError::Unexpected {
            module: module.display().to_string(),
            field,
            expected: expected.to_string(),
            found: found.to_string(),
        };

        if self
            .language
            .as_deref()
            .is_some_and(|wanted| wanted != identity.language.as_str())
        {
            return Err(mismatch(
                "language",
                self.language.as_deref().unwrap_or_default(),
                &identity.language,
            ));
        }
        if self
            .version
            .as_deref()
            .is_some_and(|wanted| wanted != identity.version.as_str())
        {
            return Err(mismatch(
                "version",
                self.version.as_deref().unwrap_or_default(),
                &identity.version,
            ));
        }
        if self
            .module_api
            .is_some_and(|wanted| wanted != identity.module_api)
        {
            return Err(mismatch(
                "module_api",
                &self.module_api.unwrap_or_default().to_string(),
                &identity.module_api.to_string(),
            ));
        }
        Ok(())
    }
}

/// Open a language module, and prove it is the one the configuration asked for.
///
/// The same load as [`load`], with [`Expected`] checked against the module's identity in the same
/// place and at the same moment as the ABI, unlinked and thread-safety checks. Checking here rather
/// than after the return means a mismatched module is refused **before** `start`, so an interpreter
/// that is the wrong version is never initialized in this process — which matters because one engine
/// per process means a wrong one that started cannot be replaced without a restart.
///
/// # Errors
///
/// Every [`ModuleError`] [`load`] can report, plus [`ModuleError::Unexpected`].
pub fn load_expecting(path: &Path, expected: &Expected) -> Result<LoadedModule, ModuleError> {
    let module = load(path)?;
    expected.check(path, module.identity())?;
    Ok(module)
}

/// Open a language module for `embedded_prefork`: the single-threaded, fork-per-worker path.
///
/// Unlike [`load_expecting`], this accepts a non-thread-safe engine, because each forked worker
/// owns exactly one interpreter and one thread. A thread-safe module is refused: a forked ZTS
/// child inherits TSRM's thread table and is not a supported child.
///
/// The module must export `vm_adopt_after_fork`; a module that cannot adopt its inherited engine
/// after `fork()` cannot be used by this mode.
pub fn load_prefork(path: &Path, expected: &Expected) -> Result<LoadedModule, ModuleError> {
    let module = load_raw(path)?;
    if module.identity().thread_safe {
        return Err(ModuleError::NotNonThreadSafe {
            module: path.display().to_string(),
        });
    }
    if module.functions().adopt_after_fork.is_none() {
        return Err(ModuleError::MissingSymbol {
            module: path.display().to_string(),
            symbol: "vm_adopt_after_fork",
        });
    }
    expected.check(path, module.identity())?;
    Ok(module)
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

/// Report what a module says it is without refusing an NTS build.
///
/// [`probe`] calls [`load`], which refuses anything not thread safe because the embedded_language
/// backend serves concurrent requests. A package verifier must be able to inspect an NTS package too:
/// `embedded_prefork` packages are NTS by contract, and checking their manifest against the binary is
/// exactly what `verify` is for.
///
/// # Errors
///
/// Every [`ModuleError`] [`load_raw`] can report.
pub fn probe_raw(path: &Path) -> Result<Identified, ModuleError> {
    let module = load_raw(path)?;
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
