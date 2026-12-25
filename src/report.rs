use crate::suggest::{BlockerKind, Outcome, OutcomeKind};
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::time::Duration;

mod json;
pub use json::render_json;

/// A package's publish date and its resulting age, shared by both
/// age-threshold violation kinds.
#[derive(Debug, PartialEq, Eq)]
pub struct Aged {
    pub published: DateTime<Utc>,
    pub age_days: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ViolationKind {
    TooNew(Aged),
    TooOld(Aged),
    MissingPublishDate { reason: String },
}

pub struct Violation {
    pub package: String,
    pub version: String,
    pub kind: ViolationKind,
}

/// The normalized age policy used for a run.
#[derive(Clone, Serialize)]
pub struct Policy {
    pub min_age_days: Option<u64>,
    pub max_age_days: Option<u64>,
    pub exclude_missing: bool,
    pub exempt: Vec<String>,
}

impl Policy {
    pub fn new(
        min_age_days: Option<u64>,
        max_age_days: Option<u64>,
        exclude_missing: bool,
        mut exempt: Vec<String>,
    ) -> Self {
        exempt
            .iter_mut()
            .for_each(|name| *name = name.trim().to_string());
        exempt.retain(|name| !name.is_empty());
        exempt.sort();
        exempt.dedup();
        Self {
            min_age_days,
            max_age_days,
            exclude_missing,
            exempt,
        }
    }
}

/// Package counts. Each lockfile entry contributes to one field.
#[derive(Default)]
pub struct Summary {
    pub total_packages: usize,
    pub checked_packages: usize,
    pub exempt_packages: usize,
    pub unsupported_packages: usize,
    pub excluded_missing_packages: usize,
    pub failed_packages: usize,
}

/// Serialized as is in the JSON report.
#[derive(Serialize)]
pub struct Diagnostic {
    pub category: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Set only for lookup errors.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub package_spec: Option<String>,
}

impl Diagnostic {
    pub fn new(category: &'static str, message: String) -> Self {
        Self {
            category,
            message,
            package: None,
            version: None,
            path: None,
            retryable: None,
            package_spec: None,
        }
    }
}

/// The complete outcome of one invocation after argument parsing.
pub struct RunReport {
    /// The path supplied by the caller, retained even when resolution fails.
    pub lockfile: PathBuf,
    pub policy: Policy,
    pub summary: Option<Summary>,
    pub violations: Vec<Violation>,
    pub required_errors: Vec<Diagnostic>,
    pub warnings: Vec<Diagnostic>,
    /// None when suggestions were not requested. Otherwise, this contains
    /// every investigation outcome and may be empty.
    pub suggestions: Option<Vec<Outcome>>,
    /// Manifest argument for nested projects and standalone lockfiles.
    pub update_manifest: Option<String>,
    pub duration: Duration,
}

impl RunReport {
    pub fn completed(lockfile: PathBuf, policy: Policy, summary: Summary) -> Self {
        Self {
            lockfile,
            policy,
            summary: Some(summary),
            violations: Vec::new(),
            required_errors: Vec::new(),
            warnings: Vec::new(),
            suggestions: None,
            update_manifest: None,
            duration: Duration::ZERO,
        }
    }

    pub fn failed(lockfile: PathBuf, policy: Policy, message: impl Into<String>) -> Self {
        Self {
            summary: None,
            required_errors: vec![Diagnostic::new("input", message.into())],
            ..Self::completed(lockfile, policy, Summary::default())
        }
    }

    pub fn exit_code(&self) -> u8 {
        if !self.required_errors.is_empty() {
            2
        } else if !self.violations.is_empty() {
            1
        } else {
            0
        }
    }
}

/// A threshold as text, such as `30 days`.
pub fn age_text(days: Option<u64>) -> String {
    days.map_or_else(|| "not set".to_string(), |days| format!("{days} days"))
}

fn print_policy(policy: &Policy, lockfile: &Path) {
    println!("Dependency age policy");
    println!("  Lockfile: {}", lockfile.display());
    println!("  Minimum age: {}", age_text(policy.min_age_days));
    println!("  Maximum age: {}", age_text(policy.max_age_days));
    if !policy.exempt.is_empty() {
        println!("  Exempt packages: {}", policy.exempt.join(", "));
    }
    println!(
        "  Missing publish dates: {}",
        if policy.exclude_missing {
            "excluded"
        } else {
            "reported as violations"
        }
    );
}

fn print_summary(summary: &Summary, violations: usize, duration: Duration) {
    println!("Coverage");
    println!(
        "  packages: total={}, checked={}, exempt={}, unsupported={}, excluded missing={}, failed={}",
        summary.total_packages,
        summary.checked_packages,
        summary.exempt_packages,
        summary.unsupported_packages,
        summary.excluded_missing_packages,
        summary.failed_packages,
    );
    println!("  violations: {violations}");
    println!("  elapsed: {} ms", duration.as_millis());
}

fn print_violations(violations: &[Violation], policy: &Policy) {
    if violations.is_empty() {
        return;
    }

    println!("Dependency age violations");
    for violation in violations {
        match &violation.kind {
            ViolationKind::TooNew(aged) => println!(
                "  {}@{}: Below minimum age {} days (published {}, {} days old)",
                violation.package,
                violation.version,
                policy
                    .min_age_days
                    .expect("too-new violations require a minimum age"),
                aged.published.format("%Y-%m-%d"),
                aged.age_days,
            ),
            ViolationKind::TooOld(aged) => println!(
                "  {}@{}: Above maximum age {} days (published {}, {} days old)",
                violation.package,
                violation.version,
                policy
                    .max_age_days
                    .expect("too-old violations require a maximum age"),
                aged.published.format("%Y-%m-%d"),
                aged.age_days,
            ),
            ViolationKind::MissingPublishDate { reason } => println!(
                "  {}@{}: Publish date unavailable: {reason}",
                violation.package, violation.version
            ),
        }
    }
}

/// Prints the final result to standard output.
pub fn print_report(report: &RunReport) {
    if !report.required_errors.is_empty() {
        println!("Dependency age check incomplete");
    } else if !report.violations.is_empty() {
        println!("Dependency age violations found");
    } else if report
        .summary
        .as_ref()
        .is_some_and(|summary| summary.checked_packages == 0)
    {
        println!("No eligible dependencies checked.");
    } else {
        println!("No dependency age violations found.");
    }
    print_policy(&report.policy, &report.lockfile);

    if let Some(summary) = &report.summary {
        print_summary(summary, report.violations.len(), report.duration);
    } else {
        println!("Coverage unavailable.");
        println!("Elapsed: {} ms", report.duration.as_millis());
    }

    print_violations(&report.violations, &report.policy);

    if let Some(outcomes) = &report.suggestions {
        print_suggestions(outcomes, report.update_manifest.as_deref());
    }
}

fn print_suggestions(outcomes: &[Outcome], manifest: Option<&str>) {
    let suggested: Vec<String> = outcomes
        .iter()
        .filter_map(|o| suggestion_line(o, manifest))
        .collect();
    let others: Vec<String> = outcomes.iter().filter_map(other_outcome_line).collect();

    if !suggested.is_empty() {
        println!(
            "\nSuggested downgrades. Apply them from top to bottom, then run this check again:"
        );
    }
    for line in &suggested {
        println!("{line}");
    }

    if !others.is_empty() {
        println!("\nOther downgrade outcomes:");
    }
    for line in &others {
        println!("{line}");
    }

    if !suggested.is_empty() {
        println!(
            "\nThese suggestions check the version requirements of your manifests and locked crates. They do not run Cargo's resolver, so Cargo may reject them. The check skipped requirements marked \"unverified\". Build or test after applying each suggestion."
        );
    }
}

fn suggestion_line(outcome: &Outcome, manifest: Option<&str>) -> Option<String> {
    let OutcomeKind::Suggested {
        suggested_version,
        suggested_age_days,
        unverified_dependents,
    } = &outcome.kind
    else {
        return None;
    };
    let annotation = if unverified_dependents.is_empty() {
        String::new()
    } else {
        format!(
            " (requirement of {} unverified)",
            unverified_dependents.join(", ")
        )
    };
    let command = update_command(outcome, suggested_version, manifest);
    // The detail goes on its own line so the command can be copied on its own.
    Some(format!(
        "  {command}\n      {suggested_version} is {suggested_age_days} days old{annotation}"
    ))
}

/// The `cargo update` command that applies a suggested downgrade.
fn update_command(outcome: &Outcome, suggested_version: &str, manifest: Option<&str>) -> String {
    let Outcome {
        package_spec,
        locked_version,
        ..
    } = outcome;
    let mut command =
        format!("cargo update -p {package_spec}@{locked_version} --precise {suggested_version}");
    if let Some(path) = manifest {
        command.push_str(" --manifest-path ");
        if path.starts_with('-') {
            command.push_str("./");
        }
        if path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
        {
            command.push_str(path);
        } else {
            // A single quote ends a POSIX shell literal. Escape it outside
            // the literal, then reopen it for the rest of the path.
            command.push_str(&format!("'{}'", path.replace('\'', "'\\''")));
        }
    }
    command
}

pub fn unavailable_message(outcome: &Outcome, reason: &str) -> String {
    format!(
        "Could not determine a downgrade for {}@{}: {reason}",
        outcome.package_spec, outcome.locked_version
    )
}

fn other_outcome_line(outcome: &Outcome) -> Option<String> {
    let Outcome {
        package_spec,
        locked_version,
        kind,
        ..
    } = outcome;
    match kind {
        OutcomeKind::Suggested { .. } => None,
        OutcomeKind::Blocked {
            newest_compliant,
            blocker,
        } => {
            let (name_and_version, source) = match &blocker.kind {
                BlockerKind::Manifest => (blocker.name.clone(), blocker.name.clone()),
                BlockerKind::Package {
                    version,
                    package_spec,
                } => {
                    let name_and_version = format!("{} {version}", blocker.name);
                    // A bare spec leaves the short form; a qualified one names the source.
                    let source = if *package_spec == blocker.name {
                        name_and_version.clone()
                    } else {
                        format!("{package_spec}@{version}")
                    };
                    (name_and_version, source)
                }
            };
            let also_suggested = if blocker.also_suggested {
                format!(
                    " ({name_and_version} also has a suggested downgrade above; applying it may unblock this, so re-run to check)"
                )
            } else {
                String::new()
            };
            Some(format!(
                "  Downgrade blocked by dependency requirements for {package_spec}@{locked_version}: newest eligible version is {newest_compliant}, but {source} requires {}{also_suggested}",
                blocker.requirement
            ))
        }
        OutcomeKind::NoEligibleDowngrade => Some(format!(
            "  No eligible downgrade found for {package_spec}@{locked_version} within its compatible version range and age limits"
        )),
        OutcomeKind::Unavailable { reason } => {
            Some(format!("  {}", unavailable_message(outcome, reason)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::suggest::Blocker;

    #[test]
    fn non_suggest_outcome_lines_name_the_package_by_its_spec() {
        let kinds = [
            OutcomeKind::Blocked {
                newest_compliant: "1.0.100".into(),
                blocker: Blocker {
                    name: "app".into(),
                    kind: BlockerKind::Manifest,
                    requirement: "=1.0.102".into(),
                    also_suggested: false,
                },
            },
            OutcomeKind::NoEligibleDowngrade,
            OutcomeKind::Unavailable {
                reason: "offline".into(),
            },
        ];
        for kind in kinds {
            let outcome = Outcome {
                package: "anyhow".into(),
                package_spec: "registry+https://example.com/index#anyhow".into(),
                locked_version: "1.0.102".into(),
                kind,
            };
            let line = other_outcome_line(&outcome).unwrap();
            assert!(
                line.contains("for registry+https://example.com/index#anyhow@1.0.102"),
                "{line}"
            );
        }
    }

    #[test]
    fn blocker_line_qualifies_the_blocker_only_when_its_spec_is_not_the_bare_name() {
        let spec = "registry+https://example.com/index#clap";
        let tail = |kind: BlockerKind, also_suggested| {
            let line = other_outcome_line(&Outcome {
                package: "clap_derive".into(),
                package_spec: "clap_derive".into(),
                locked_version: "4.6.9".into(),
                kind: OutcomeKind::Blocked {
                    newest_compliant: "4.6.7".into(),
                    blocker: Blocker {
                        name: "clap".into(),
                        kind,
                        requirement: "=4.6.9".into(),
                        also_suggested,
                    },
                },
            })
            .unwrap();
            line.split_once(", but ").unwrap().1.to_string()
        };
        let package = |package_spec: &str| BlockerKind::Package {
            version: "4.6.9".into(),
            package_spec: package_spec.into(),
        };

        assert_eq!(tail(BlockerKind::Manifest, false), "clap requires =4.6.9");
        assert_eq!(tail(package("clap"), false), "clap 4.6.9 requires =4.6.9");
        assert_eq!(
            tail(package(spec), false),
            format!("{spec}@4.6.9 requires =4.6.9")
        );
        // The note keeps the short form rather than repeating the spec.
        assert_eq!(
            tail(package(spec), true),
            format!(
                "{spec}@4.6.9 requires =4.6.9 (clap 4.6.9 also has a suggested downgrade above; applying it may unblock this, so re-run to check)"
            )
        );
    }
}
