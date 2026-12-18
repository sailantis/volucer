use super::*;
use crate::error::ServerError;
use crate::pool::launch::SlotLaunch;
use std::path::PathBuf;
use volucer_core::config::SpawnCgiConfig;

#[test]
fn zero_workers_means_the_available_parallelism() {
    assert!(worker_count(0) >= 1);
    assert_eq!(worker_count(4), 4);
    assert_eq!(worker_count(1), 1);
}

/// `{concurrency}` becomes the *resolved* number in the argv the pool is about to spawn.
///
/// Asserted on the `Command` the pool builds rather than on the configuration string, because
/// the substitution is the thing that can be wrong: a `replace` on the wrong token, or the
/// configured `0` instead of the resolved `1`, both leave a file that looks correct and a
/// program that starts no workers. `get_args` is the same argv `spawn_slot` hands the OS.
#[test]
fn a_command_substitutes_the_resolved_concurrency() {
    let program = if cfg!(windows) { "cmd" } else { "true" };
    let mut config = SpawnCgiConfig {
        binary: None,
        command: Some(format!(
            "{program} --workers {{concurrency}} --bind {{address}}"
        )),
        workers: 2,
        bind_host: "127.0.0.1".to_string(),
        base_port: 19_001,
        socket: None,
        max_requests: None,
        request_timeout: None,
        children: 0,
        concurrency: 4,
        working_dir: None,
        env: Default::default(),
        legacy_capacity: None,
        services: Vec::new(),
        overlap_slots: None,
        drain_timeout: None,
        strip_headers: Vec::new(),
    };

    let launch = SlotLaunch::from_config(&config, "test").expect("the slot resolves");
    let args: Vec<String> = launch
        .command("127.0.0.1:19001")
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        args,
        vec![
            "--workers".to_string(),
            "4".to_string(),
            "--bind".to_string(),
            "127.0.0.1:19001".to_string()
        ],
        "both placeholders are replaced, and neither survives into the argv"
    );

    // `concurrency = 0` means one. Passing the configured value through would hand the
    // program `--workers 0`, which starts nothing, while the pool holds one permit for it.
    config.concurrency = 0;
    let launch = SlotLaunch::from_config(&config, "test").expect("the slot resolves");
    let args: Vec<String> = launch
        .command("127.0.0.1:19001")
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        args[1], "1",
        "zero means one, so that is what the program is told: {args:?}"
    );
}

/// A placeholder the pool does not substitute is left exactly as written.
///
/// `-DKEY={value}` is a legal argument for a program that takes one, so the substitution must
/// not be a general "replace every brace" pass. Only the named tokens move; anything else
/// reaches the program intact, which is what makes adding a placeholder safe for the
/// deployments that already work.
#[test]
fn an_unknown_placeholder_is_left_alone() {
    let program = if cfg!(windows) { "cmd" } else { "true" };
    let config = SpawnCgiConfig {
        binary: None,
        command: Some(format!("{program} --define={{a:1}} --bind {{address}}")),
        workers: 1,
        bind_host: "127.0.0.1".to_string(),
        base_port: 19_001,
        socket: None,
        max_requests: None,
        request_timeout: None,
        children: 0,
        concurrency: 2,
        working_dir: None,
        env: Default::default(),
        legacy_capacity: None,
        services: Vec::new(),
        overlap_slots: None,
        drain_timeout: None,
        strip_headers: Vec::new(),
    };

    let launch = SlotLaunch::from_config(&config, "test").expect("the slot resolves");
    let args: Vec<String> = launch
        .command("127.0.0.1:19001")
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        args[0], "--define={a:1}",
        "an unrelated brace pair is untouched: {args:?}"
    );
    assert_eq!(
        args[2], "127.0.0.1:19001",
        "the address is still substituted: {args:?}"
    );
}

#[test]
fn a_missing_binary_is_a_misconfiguration_not_a_panic() {
    let config = SpawnCgiConfig {
        binary: Some(PathBuf::from("definitely-not-a-php-cgi")),
        command: None,
        workers: 1,
        bind_host: "127.0.0.1".to_string(),
        base_port: 19_700,
        socket: None,
        children: 0,
        concurrency: 0,
        max_requests: None,
        request_timeout: None,
        working_dir: None,
        env: Default::default(),
        legacy_capacity: None,
        services: Vec::new(),
        overlap_slots: None,
        drain_timeout: None,
        strip_headers: Vec::new(),
    };
    let err = CgiPool::start("test", &config).unwrap_err();
    assert!(matches!(err, ServerError::Misconfigured { .. }), "{err}");
    assert!(err.to_string().contains("does not exist"), "{err}");
}
