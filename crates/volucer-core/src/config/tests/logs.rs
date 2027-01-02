//! `[telemetry.logs]` and `[sites.<name>] otlp_logs`: OTLP log export and its volume bounds.

use super::*;

fn telemetry_with(extra: &str) -> String {
    format!(
        "[server]\nhttp = \"127.0.0.1:8080\"\n[telemetry]\nendpoint = \"http://127.0.0.1:4318\"\n\
         {extra}"
    )
}

#[test]
fn a_logs_table_enables_the_export_with_no_volume_bounds_by_default() {
    let config = Config::from_toml(&telemetry_with("[telemetry.logs]\n")).expect("parses");
    config.validate().expect("valid");
    let logs = config
        .telemetry
        .expect("present")
        .logs
        .expect("the table is present");
    assert_eq!(logs.sample_ratio, None, "absent exports all");
    assert_eq!(logs.status_min, None, "absent exports every status");

    // No table, no export.
    let config = Config::from_toml(&telemetry_with("")).expect("parses");
    assert!(config.telemetry.expect("present").logs.is_none());
}

#[test]
fn valid_volume_bounds_parse() {
    for ratio in ["0.0", "0.1", "1.0"] {
        let text = telemetry_with(&format!(
            "[telemetry.logs]\nsample_ratio = {ratio}\nstatus_min = 500\n"
        ));
        let config = Config::from_toml(&text).expect("parses");
        config.validate().expect("valid");
        let logs = config.telemetry.expect("present").logs.expect("present");
        assert_eq!(logs.sample_ratio, Some(ratio.parse().expect("a number")));
        assert_eq!(logs.status_min, Some(500));
    }
    for status in [100u16, 404, 599] {
        let text = telemetry_with(&format!("[telemetry.logs]\nstatus_min = {status}\n"));
        let config = Config::from_toml(&text).expect("parses");
        config.validate().expect("valid");
        assert_eq!(
            config
                .telemetry
                .expect("present")
                .logs
                .expect("present")
                .status_min,
            Some(status)
        );
    }
}

#[test]
fn a_logs_ratio_outside_the_representable_range_is_refused_rather_than_clamped() {
    // The same rule the trace sampler follows: `1.5` is arithmetic error, not "everything", and a
    // fraction below 2^-56 cannot be expressed by 56 bits of id.
    for bad in ["1.5", "-0.1", "1e-20", "nan", "inf"] {
        let text = telemetry_with(&format!("[telemetry.logs]\nsample_ratio = {bad}\n"));
        let config = Config::from_toml(&text)
            .unwrap_or_else(|err| panic!("{bad} did not even parse: {err}"));
        let err = config
            .validate()
            .expect_err(&format!("{bad} must be refused"));
        assert!(
            err.to_string().contains("telemetry.logs.sample_ratio"),
            "{bad}: {err}"
        );
    }
}

#[test]
fn a_logs_status_min_outside_the_http_status_range_is_refused() {
    for bad in [0u16, 99, 600, 1000] {
        let text = telemetry_with(&format!("[telemetry.logs]\nstatus_min = {bad}\n"));
        let config = Config::from_toml(&text).expect("parses");
        let err = config
            .validate()
            .expect_err(&format!("status_min {bad} must be refused"));
        assert!(
            err.to_string().contains("telemetry.logs.status_min"),
            "{bad}: {err}"
        );
    }
}

#[test]
fn an_unknown_key_inside_the_logs_table_is_refused() {
    let text = telemetry_with("[telemetry.logs]\nstatis_min = 500\n");
    let err = Config::from_toml(&text).expect_err("a misspelled key is refused");
    assert!(
        err.to_string().contains("statis_min") || err.to_string().contains("unknown field"),
        "{err}"
    );
}

#[test]
fn a_site_may_opt_out_of_otlp_log_export_independently_of_its_access_log() {
    let text = r#"
[server]
http = "127.0.0.1:8080"

[telemetry]
endpoint = "http://127.0.0.1:4318"

[telemetry.logs]

[sites.alpha]
hosts = ["alpha.test"]
document_root = "/srv/alpha"
otlp_logs = false

[sites.beta]
hosts = ["beta.test"]
document_root = "/srv/beta"
access_log = false
otlp_logs = true

[sites.gamma]
hosts = ["gamma.test"]
document_root = "/srv/gamma"
"#;
    let config = Config::from_toml(text).expect("parses");
    config.validate().expect("valid");
    assert_eq!(config.sites["alpha"].otlp_logs, Some(false));
    assert_eq!(config.sites["beta"].otlp_logs, Some(true));
    assert_eq!(
        config.sites["beta"].access_log.as_ref(),
        Some(&TableOrOff::Off),
        "the site keys are independent"
    );
    assert_eq!(config.sites["gamma"].otlp_logs, None);

    // The key without `[telemetry.logs]` is inert but still valid, so removing the export table
    // temporarily does not break a config that names which sites are excluded.
    let no_export = text.replace("[telemetry.logs]\n", "");
    let config = Config::from_toml(&no_export).expect("parses");
    config.validate().expect("valid");
    assert_eq!(config.sites["alpha"].otlp_logs, Some(false));
}

#[test]
fn the_endpoint_normaliser_strips_the_logs_path_like_the_other_service_paths() {
    let config = Config::from_toml(&telemetry_with("")).expect("parses");
    let mut telemetry = config.telemetry.expect("present");
    telemetry.endpoint = "http://127.0.0.1:4318/v1/logs".to_string();
    assert_eq!(telemetry.base_endpoint(), "http://127.0.0.1:4318");
    telemetry.endpoint = "http://127.0.0.1:4318/v1/logs/".to_string();
    assert_eq!(telemetry.base_endpoint(), "http://127.0.0.1:4318");
}
