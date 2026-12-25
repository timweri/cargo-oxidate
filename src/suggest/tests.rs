use super::*;
use crate::api::test_support::{
    FakeTransport, ScriptedResponse, index_url, instant_policy, versions_url,
};
use crate::lockfile::PackageRef;
use crate::report::Aged;
use chrono::TimeZone;

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap()
}

fn age_policy(max_days: Option<u64>) -> FreshnessPolicy {
    FreshnessPolicy::new(&crate::report::Policy::new(
        Some(30),
        max_days,
        false,
        vec![],
    ))
    .unwrap()
}

trait FakeTransportExt {
    /// Scripts a crate's version list: `(num, days_ago)`, none yanked.
    fn versions(&self, name: &str, entries: &[(&str, i64)]);
    fn versions_error(&self, name: &str);
    fn index_ok(&self, name: &str, records_ndjson: &str);
    fn index_error(&self, name: &str);
}

impl FakeTransportExt for FakeTransport {
    fn versions(&self, name: &str, entries: &[(&str, i64)]) {
        let versions: Vec<String> = entries
            .iter()
            .map(|(num, days_ago)| {
                let created_at = now() - chrono::Duration::days(*days_ago);
                format!(
                    r#"{{"num":"{num}","created_at":"{}","yanked":false}}"#,
                    created_at.to_rfc3339()
                )
            })
            .collect();
        let body = format!(r#"{{"versions":[{}]}}"#, versions.join(","));
        self.push(&versions_url(name), ScriptedResponse::Http(200, body));
    }

    fn versions_error(&self, name: &str) {
        self.push(&versions_url(name), ScriptedResponse::Error);
    }

    fn index_ok(&self, name: &str, records_ndjson: &str) {
        self.push(
            &index_url(name),
            ScriptedResponse::Http(200, records_ndjson.to_string()),
        );
    }

    fn index_error(&self, name: &str) {
        self.push(&index_url(name), ScriptedResponse::Error);
    }
}

/// A client with retry/pacing delays zeroed out, so the suite doesn't sleep.
fn fast_client(transport: FakeTransport, cache: Option<&Path>) -> CratesIoClient<FakeTransport> {
    CratesIoClient::with_transport(transport, cache, 24, instant_policy(1))
}

fn too_new(package: &str, locked_version: &str) -> Violation {
    Violation {
        package: package.to_string(),
        version: locked_version.to_string(),
        kind: ViolationKind::TooNew(Aged {
            published: now(),
            age_days: 1,
        }),
    }
}

fn project(requirements: Vec<DirectRequirement>) -> Project<'static> {
    Project {
        working_dir: Path::new("/work"),
        requirements,
        update_manifest: None,
    }
}

fn suggestions(
    transport: FakeTransport,
    violations: &[Violation],
    packages: &[Package],
    requirements: Vec<DirectRequirement>,
) -> Vec<Outcome> {
    generate_suggestions(
        &mut fast_client(transport, None),
        violations,
        packages,
        Ok(&project(requirements)),
        SuggestionOptions {
            policy: &age_policy(None),
            allow_prerelease: false,
            now: now(),
        },
        &mut |_| {},
    )
}

fn suggested(version: &str, age_days: i64, unverified: &[&str]) -> OutcomeKind {
    OutcomeKind::Suggested {
        suggested_version: version.into(),
        suggested_age_days: age_days,
        unverified_dependents: unverified.iter().map(|s| (*s).into()).collect(),
    }
}

fn v(s: &str) -> Version {
    Version::parse(s).unwrap()
}

fn make_version(version: &str, days_ago: i64, yanked: bool) -> CrateVersionInfo {
    let created_at = now() - chrono::Duration::days(days_ago);
    CrateVersionInfo {
        num: version.to_string(),
        created_at,
        yanked,
    }
}

fn constraint(req: &str) -> Constraint {
    Constraint {
        blocker_name: "dep".to_string(),
        blocker_kind: BlockerKind::Package {
            version: "1.0.0".to_string(),
            package_spec: "dep".to_string(),
        },
        req: VersionReq::parse(req).unwrap(),
    }
}

mod filter_candidates_tests;
mod generate_suggestions_tests;
mod walk_tests;
