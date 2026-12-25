use super::*;
use crate::api::test_support::{
    ScriptedResponse, api_only_transport, instant_policy, version_body, version_url,
};

fn package(name: &str, version: &str, is_registry: bool) -> lockfile::Package {
    lockfile::Package {
        name: name.to_string(),
        version: version.to_string(),
        is_registry,
        source: None,
        dependencies: vec![],
    }
}

/// Runs `check_packages` against one HTTP status per name and version. A 200
/// says that the version was published just now.
fn check(
    policy: report::Policy,
    responses: &[(&str, &str, u16)],
    packages: &[lockfile::Package],
) -> report::RunReport {
    let now = chrono::Utc::now();
    let transport = api_only_transport();
    for &(name, version, status) in responses {
        transport.push(
            &version_url(name, version),
            ScriptedResponse::Http(status, version_body(now)),
        );
    }
    check_packages(
        &mut api::CratesIoClient::with_transport(transport, None, 24, instant_policy(1)),
        &policy::FreshnessPolicy::new(&policy).unwrap(),
        packages,
        PathBuf::from("Cargo.lock"),
        now,
        false,
    )
}

#[test]
fn suggest_fix_and_include_prerelease_require_their_prerequisite_flags() {
    let cases: [(&[&str], bool); 4] = [
        (&["--suggest-fix", "--max-age-days", "30"], false),
        (&["--suggest-fix", "--min-age-days", "7"], true),
        (&["--include-prerelease", "--min-age-days", "7"], false),
        (
            &[
                "--suggest-fix",
                "--min-age-days",
                "7",
                "--include-prerelease",
            ],
            true,
        ),
    ];
    for (args, parses) in cases {
        let result = Cli::try_parse_from(["cargo-oxidate"].into_iter().chain(args.iter().copied()));
        assert_eq!(result.is_ok(), parses, "args: {args:?}");
    }
}

#[test]
fn required_lookup_errors_take_precedence_and_keep_other_findings() {
    let report = check(
        report::Policy::new(Some(30), None, false, vec![]),
        &[
            ("young", "1.0.0", 200),
            ("missing", "1.0.0", 404),
            ("broken", "1.0.0", 400),
            ("flaky", "2.0.0", 503),
        ],
        &[
            package("young", "1.0.0", true),
            package("missing", "1.0.0", true),
            package("broken", "1.0.0", true),
            package("flaky", "2.0.0", true),
            package("local", "0.1.0", false),
        ],
    );

    let summary = report.summary.as_ref().unwrap();
    assert_eq!(report.exit_code(), 2);
    assert_eq!(summary.total_packages, 5);
    assert_eq!(summary.checked_packages, 2);
    assert_eq!(summary.failed_packages, 2);
    assert_eq!(summary.unsupported_packages, 1);
    assert_eq!(report.violations.len(), 2);
    assert_eq!(report.required_errors.len(), 2);
    assert_eq!(report.required_errors[0].package.as_deref(), Some("broken"));
    assert_eq!(report.required_errors[0].version.as_deref(), Some("1.0.0"));
    assert!(report.required_errors[0].message.contains("400"));
    assert_eq!(report.required_errors[0].retryable, Some(false));
    assert_eq!(report.required_errors[1].package.as_deref(), Some("flaky"));
    assert_eq!(report.required_errors[1].version.as_deref(), Some("2.0.0"));
    assert_eq!(report.required_errors[1].retryable, Some(true));
}

#[test]
fn excluded_missing_dates_are_not_required_errors() {
    let report = check(
        report::Policy::new(Some(30), None, true, vec![]),
        &[("missing", "1.0.0", 404)],
        &[package("missing", "1.0.0", true)],
    );

    assert_eq!(report.exit_code(), 0);
    assert_eq!(report.summary.unwrap().excluded_missing_packages, 1);
    assert!(report.violations.is_empty());
    assert!(report.required_errors.is_empty());
}

#[test]
fn exclude_missing_keeps_lookup_failures_and_later_violations() {
    let report = check(
        report::Policy::new(Some(30), None, true, vec![]),
        &[
            ("missing", "1.0.0", 404),
            ("flaky", "1.0.0", 503),
            ("young", "1.0.0", 200),
        ],
        &["missing", "flaky", "young"].map(|name| package(name, "1.0.0", true)),
    );

    assert_eq!(report.exit_code(), 2);
    let summary = report.summary.unwrap();
    assert_eq!(summary.excluded_missing_packages, 1);
    assert_eq!(summary.failed_packages, 1);
    assert_eq!(summary.checked_packages, 1);
    assert_eq!(report.required_errors.len(), 1);
    assert_eq!(report.required_errors[0].package.as_deref(), Some("flaky"));
    assert_eq!(report.violations.len(), 1);
    assert_eq!(report.violations[0].package, "young");
}

#[test]
fn unsupported_entries_are_counted_before_exemptions() {
    let report = check(
        report::Policy::new(Some(30), None, false, vec!["same@1.0.0".into()]),
        &[],
        &[
            package("same", "1.0.0", false),
            package("same", "1.0.0", true),
        ],
    );

    assert_eq!(report.exit_code(), 0);
    let summary = report.summary.as_ref().unwrap();
    assert_eq!(summary.unsupported_packages, 1);
    assert_eq!(summary.exempt_packages, 1);
    assert_eq!(summary.checked_packages, 0);
}

#[test]
fn unavailable_warning_carries_the_package_spec() {
    let spec = "registry+https://example.test/index#anyhow";
    let warning = unavailable_warning(&suggest::Outcome {
        package: "anyhow".into(),
        package_spec: spec.into(),
        locked_version: "1.0.102".into(),
        kind: suggest::OutcomeKind::Unavailable {
            reason: "network error".into(),
        },
    })
    .unwrap();

    assert_eq!(warning.category, "suggestion");
    assert_eq!(warning.package.as_deref(), Some("anyhow"));
    assert_eq!(warning.version.as_deref(), Some("1.0.102"));
    assert_eq!(warning.package_spec.as_deref(), Some(spec));
    assert_eq!(
        warning.message,
        format!("Could not determine a downgrade for {spec}@1.0.102: network error")
    );
}
