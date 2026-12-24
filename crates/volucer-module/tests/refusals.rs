//! The refusals a host must make, against a module that really refuses.
//!
//! Every case here sets a process-global switch the fixture reads, so all of them — except the
//! duplicate-start one — are written as a single test that walks the list in order. libtest cannot give
//! a test its own process without a second binary per case, and a suite that set four switches from
//! four threads would be racing itself.
//!
//! The alternative was a mock in the loader, which would prove the loader against the loader. A real
//! `cdylib` returning a real `VM_ERR_*` is what makes this a test of the ABI rather than of a struct.
//!
//! # Why one test
//!
//! A switch cannot be un-set for a *loaded* module: `vm_identity` reads it while the library is open.
//! Walking the list in one test means each switch is set, observed, and cleared before the next, with
//! the library loaded once at the end of each step — which is sequential and therefore reproducible.
//! Splitting them would put two of them in the same process at once about half the time.

use std::path::PathBuf;

use volucer_module::{load, ModuleError};

#[cfg(windows)]
const FIXTURE_NAME: &str = "volucer_module_fixture.dll";
#[cfg(target_os = "macos")]
const FIXTURE_NAME: &str = "libvolucer_module_fixture.dylib";
#[cfg(all(unix, not(target_os = "macos")))]
const FIXTURE_NAME: &str = "libvolucer_module_fixture.so";

fn fixture_path() -> PathBuf {
    if let Some(path) = std::env::var_os("VOLUCER_MODULE_FIXTURE") {
        return PathBuf::from(path);
    }
    let mut dir = std::env::current_exe().expect("the test binary has a path");
    dir.pop();
    if dir.file_name().is_some_and(|name| name == "deps") {
        dir.pop();
    }
    dir.join(FIXTURE_NAME)
}

/// Set a switch for the duration of one check, then clear it.
///
/// A guard rather than a pair of statements so a panicking assertion cannot leave the switch set for
/// the next case — which would turn one failure into a cascade that names the wrong module state.
struct Switch {
    name: &'static str,
}

impl Switch {
    fn set(name: &'static str, value: &str) -> Self {
        std::env::set_var(name, value);
        Self { name }
    }
}

impl Drop for Switch {
    fn drop(&mut self) {
        std::env::remove_var(self.name);
    }
}

#[test]
fn every_refusal_a_module_can_make_is_reported_as_that_refusal() {
    let path = fixture_path();
    assert!(
        path.is_file(),
        "{} is missing; build -p volucer-module-fixture",
        path.display()
    );

    // 1. A module that speaks another ABI. The symbol table cannot tell the versions apart — the names
    //    are identical and the layouts are not — so the number is the only defence.
    {
        let _switch = Switch::set("VOLUCER_FIXTURE_ABI", "2");
        let err = load(&path).unwrap_err();
        match err {
            ModuleError::AbiMismatch {
                found, expected, ..
            } => {
                assert_eq!(found, 2);
                assert_eq!(expected, 1);
            }
            other => panic!("expected an ABI mismatch, got {other:?}"),
        }
    }

    // 2. A module built without an interpreter. This is a *build* fact, not a deployment one, and the
    //    sentence an operator reads has to say so rather than sending them to check their config.
    {
        let _switch = Switch::set("VOLUCER_FIXTURE_UNLINKED", "1");
        let err = load(&path).unwrap_err();
        match &err {
            ModuleError::NoEngine { message, .. } => assert!(
                message.contains("without a") && message.contains("fixture"),
                "the refusal must name the build and the language, got {message}"
            ),
            other => panic!("expected a no-engine refusal, got {other:?}"),
        }
    }

    // 3. An interpreter that cannot serve concurrent requests. A host serves concurrent requests, so
    //    this must be refused before the first one rather than corrupting state under load.
    {
        let _switch = Switch::set("VOLUCER_FIXTURE_UNSAFE", "1");
        let err = load(&path).unwrap_err();
        assert!(
            matches!(err, ModuleError::NotThreadSafe { .. }),
            "expected a thread-safety refusal, got {err:?}"
        );
        // The same module is exactly what `embedded_prefork` wants: a non-thread-safe engine is
        // admissible there, through its own loader, and only through it.
        let prefork = volucer_module::load_prefork(
            &path,
            &volucer_module::Expected {
                language: None,
                version: None,
                module_api: None,
            },
        );
        assert!(
            prefork.is_ok(),
            "a non-thread-safe module must load through load_prefork, got {:?}",
            prefork.err()
        );
    }

    // 3b. The mirror image: a thread-safe module is refused by the prefork loader, because a forked
    //     ZTS child inherits a thread table describing the parent's threads.
    {
        let err = volucer_module::load_prefork(
            &path,
            &volucer_module::Expected {
                language: None,
                version: None,
                module_api: None,
            },
        )
        .unwrap_err();
        assert!(
            matches!(err, ModuleError::NotNonThreadSafe { .. }),
            "expected a thread-safety refusal for the prefork loader, got {err:?}"
        );
    }

    // 3c. The package verifier must inspect an NTS package too: `embedded_prefork` packages are NTS by
    //     contract, so `verify` has to be able to report their identity without refusing them. This is
    //     what `probe` (which calls `load`) could not do.
    {
        let _switch = Switch::set("VOLUCER_FIXTURE_UNSAFE", "1");
        let identity = volucer_module::probe_raw(&path)
            .expect("an NTS module must be inspectable by the package verifier");
        assert!(!identity.thread_safe);
        assert!(volucer_module::probe(&path).is_err());
    }

    // 4. A module that is healthy but not the one the configuration asked for. Each expectation is
    //    checked separately, because each one catches a different deployment mistake and an operator
    //    needs the sentence to say which one they made.
    {
        let module = load(&path).expect("the fixture loads with no switches set");
        let right = module.identity().clone();

        let expecting = |version: Option<&str>, api: Option<i32>| {
            volucer_module::load_expecting(
                &path,
                &volucer_module::Expected {
                    language: None,
                    version: version.map(str::to_string),
                    module_api: api,
                },
            )
            .err()
            .map(|err| err.to_string())
        };

        // 4a. What actually is installed is accepted, which is the case that makes the three
        //     refusals below meaningful: the same file and the same loader.
        assert!(
            expecting(Some(&right.version), Some(right.module_api)).is_none(),
            "a module must be accepted when it is what the configuration expects"
        );

        // 4b. The wrong interpreter version. `module` is a path, so a plugin directory replaced by
        //     another build loads cleanly — and a wrong engine that started cannot be replaced
        //     without a restart, which is why this is checked before `start`.
        let message = expecting(Some("9.9.9"), None).expect("a version mismatch must be refused");
        assert!(
            message.contains("version") && message.contains("9.9.9"),
            "the refusal must name the field and what was expected, got {message:?}"
        );

        // 4c. The wrong module API, which is the number that decides whether an extension loads.
        let message =
            expecting(None, Some(right.module_api + 1)).expect("an API mismatch must be refused");
        assert!(
            message.contains("module_api"),
            "the refusal must name the field, got {message:?}"
        );
    }

    // 5. The healthy module, which is what makes the refusals above meaningful: the same file,
    //    with nothing set, loads.
    let module = load(&path).expect("the fixture must load with no switches set");
    assert!(module.identity().linked);

    // Everything below runs on one thread, because `start` and `stop` must be called on the same one.
    // The first version of this test did the stopping from the test thread and was refused — which is
    // the contract working, and it is worth stating rather than working around.
    let (report_tx, report_rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("fixture-owner".to_string())
        .spawn(move || {
            // 5. A start the engine refuses. The module's own explanation crosses, rather than a
            //    generic "could not start", because that explanation is the only thing that can name a
            //    missing extension or a bad configuration line.
            let refused = module
                .start("fixture.start_fails=1\n", None)
                .map_err(|err| err.to_string());

            // 6. The engine never started, so stopping it is a no-op rather than a failure — which is
            //    what lets a host call `stop` unconditionally in its own shutdown path.
            let stop_unstarted = module.stop().map_err(|err| err.to_string());

            // 7. A start the engine accepts, then a second one it must refuse: one engine per process
            //    is the module's rule, and a host that tries twice has to see it rather than quietly
            //    getting a second engine.
            let first = module
                .start("fixture.config=1\n", None)
                .map_err(|err| err.to_string());
            let second = module.start("", None).map_err(|err| err.to_string());

            // 8. A stop from a thread that is not the owner, which is the mistake that segfaults a real
            //    interpreter: shutdown runs against the starting thread's globals. Asserted from
            //    another thread precisely because it must be refused there.
            let (wrong_tx, wrong_rx) = std::sync::mpsc::channel();
            std::thread::scope(|scope| {
                let module = &module;
                scope.spawn(move || {
                    let _ = wrong_tx.send(module.stop().map_err(|err| err.to_string()));
                });
            });
            let stop_wrong_thread = wrong_rx.recv().expect("the foreign thread reported");

            // 9. And the owner's own stop, which is the only one that may succeed.
            let stop_owner = module.stop().map_err(|err| err.to_string());

            let _ = report_tx.send((
                refused,
                stop_unstarted,
                first,
                second,
                stop_wrong_thread,
                stop_owner,
            ));
        })
        .expect("spawn the fixture owner thread");

    let (refused, stop_unstarted, first, second, stop_wrong_thread, stop_owner) =
        report_rx.recv().expect("the owner thread reported");

    let reason = refused.expect_err("the fixture was told to refuse this start");
    assert!(
        reason.contains("refuse"),
        "the module's own explanation must cross, got {reason:?}"
    );

    assert!(
        stop_unstarted.is_ok(),
        "stopping an engine that never started must be a no-op, got {stop_unstarted:?}"
    );

    first.expect("the second, clean start must succeed");
    let second = second.expect_err("a second start must be refused");
    assert!(
        second.contains("already"),
        "the refusal must say the engine is already running, got {second:?}"
    );

    let wrong = stop_wrong_thread.expect_err("a stop from a foreign thread must be refused");
    assert!(
        wrong.contains("thread"),
        "the refusal must name the thread requirement, got {wrong:?}"
    );

    assert!(
        stop_owner.is_ok(),
        "the owner's stop must succeed, got {stop_owner:?}"
    );
}
