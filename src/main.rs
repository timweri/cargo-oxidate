use clap::{Parser, ValueEnum};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

/// Shadows `println!`, which panics when the reader closes the pipe early, as `head` does.
macro_rules! println {
    ($($arg:tt)*) => {{
        use std::io::{ErrorKind, Write};
        if let Err(error) = writeln!(std::io::stdout(), $($arg)*)
            && error.kind() != ErrorKind::BrokenPipe
        {
            panic!("Could not write to stdout: {error}");
        }
    }};
}

/// Shadows `eprintln!` too. A lost message must not change the exit code.
macro_rules! eprintln {
    ($($arg:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

mod api;
mod cache;
mod lockfile;
mod manifest;
mod policy;
mod report;
mod suggest;

/// Caps that keep the `i64` casts, chrono durations and `Instant` arithmetic in range.
const MAX_AGE_DAYS: u64 = 100_000;
const MAX_CACHE_AGE_HOURS: u64 = 10_000_000;
const MAX_TIMEOUT_SECS: u64 = 86_400;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum OutputFormat {
    Text,
    Json,
}

#[derive(Parser, Debug)]
#[command(
    name = "cargo-oxidate",
    bin_name = "cargo oxidate",
    version,
    about = "Check Cargo dependency freshness",
    after_help = "By default, confirmed missing publish dates are reported as violations. Use --exclude-missing to exclude them. Lookup failures remain errors."
)]
struct Cli {
    /// Path to the Cargo.lock file, inside the current directory
    #[arg(default_value = "Cargo.lock")]
    cargo_lock: PathBuf,

    /// Minimum age in days - packages newer than this are flagged (supply chain security)
    #[arg(long, value_parser = clap::value_parser!(u64).range(..=MAX_AGE_DAYS))]
    min_age_days: Option<u64>,

    /// Maximum age in days - packages older than this are flagged (staleness)
    #[arg(long, value_parser = clap::value_parser!(u64).range(..=MAX_AGE_DAYS))]
    max_age_days: Option<u64>,

    /// Comma-separated packages to exempt from checks, as `name` or `name@version`
    #[arg(long, value_delimiter = ',')]
    exempt: Vec<String>,

    /// Exclude confirmed missing publish dates from violations
    #[arg(long)]
    exclude_missing: bool,

    /// HTTP request timeout in seconds
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u64).range(1..=MAX_TIMEOUT_SECS))]
    timeout: u64,

    /// For "too new" violations, suggest cargo update commands to downgrade to compliant versions
    #[arg(long, requires = "min_age_days")]
    suggest_fix: bool,

    /// Consider prerelease versions as suggestion candidates (requires --suggest-fix)
    ///
    /// This only admits prerelease versions as candidates; it does not change
    /// requirement matching. Ordinary SemVer requirements (e.g. `^1.2`) still
    /// generally do not match prereleases, so most will still be rejected.
    #[arg(long, requires = "suggest_fix")]
    include_prerelease: bool,

    /// Path to the response cache file (enables caching)
    #[arg(long, env = "CARGO_OXIDATE_CACHE_PATH")]
    cache_path: Option<PathBuf>,

    /// Maximum age in hours for cached index records (publish dates never expire)
    #[arg(long, default_value_t = 24, value_parser = clap::value_parser!(u64).range(..=MAX_CACHE_AGE_HOURS))]
    cache_max_age_hours: u64,

    /// Suppress start and progress messages
    #[arg(long, conflicts_with = "verbose")]
    quiet: bool,

    /// Show each package as it is checked
    #[arg(long, conflicts_with = "quiet")]
    verbose: bool,

    /// Render the final result as text or JSON
    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    format: OutputFormat,
}

fn print_start(lockfile: &std::path::Path, policy: &report::Policy) {
    eprintln!(
        "Checking dependency ages in {}. Minimum age is {}. Maximum age is {}.",
        lockfile.display(),
        report::age_text(policy.min_age_days),
        report::age_text(policy.max_age_days),
    );
}

fn failed_report(
    lockfile: PathBuf,
    policy: report::Policy,
    message: impl Into<String>,
    started: Instant,
) -> report::RunReport {
    let message = message.into();
    eprintln!("error: {message}");
    let mut report = report::RunReport::failed(lockfile, policy, message);
    report.duration = started.elapsed();
    report
}

/// Prints a cache warning and returns its report entry.
fn cache_diagnostic(warning: cache::CacheWarning) -> report::Diagnostic {
    let path = warning.path.display().to_string();
    eprintln!("warning: {path}: {}", warning.message);
    report::Diagnostic {
        path: Some(path),
        ..report::Diagnostic::new("cache", warning.message)
    }
}

fn main() -> ExitCode {
    // Filter out the "oxidate" subcommand name that cargo passes when invoked as `cargo oxidate`
    let args: Vec<std::ffi::OsString> = std::env::args_os()
        .enumerate()
        .filter(|(i, arg)| !(*i == 1 && arg == "oxidate"))
        .map(|(_, arg)| arg)
        .collect();
    let cli = Cli::parse_from(args);

    let suggestions_requested = cli.suggest_fix;
    let output_format = cli.format;
    let mut report = run(cli);
    if suggestions_requested && report.suggestions.is_none() {
        report.suggestions = Some(Vec::new());
    }
    let exit_code = report.exit_code();
    match output_format {
        OutputFormat::Text => report::print_report(&report),
        OutputFormat::Json => println!("{}", report::render_json(&report)),
    }
    ExitCode::from(exit_code)
}

fn check_packages<T: api::Transport>(
    client: &mut api::CratesIoClient<T>,
    freshness_policy: &policy::FreshnessPolicy,
    packages: &[lockfile::Package],
    supplied_lockfile: PathBuf,
    now: chrono::DateTime<chrono::Utc>,
    verbose: bool,
) -> report::RunReport {
    let mut report = report::RunReport::completed(
        supplied_lockfile,
        freshness_policy.report_policy().clone(),
        report::Summary {
            total_packages: packages.len(),
            ..Default::default()
        },
    );

    for pkg in packages {
        let summary = report
            .summary
            .as_mut()
            .expect("completed reports have coverage");
        if !pkg.is_registry {
            summary.unsupported_packages += 1;
            continue;
        }
        if freshness_policy.is_exempt(&pkg.name, &pkg.version) {
            summary.exempt_packages += 1;
            continue;
        }

        if verbose {
            eprintln!("Checking {}@{}", pkg.name, pkg.version);
        }

        match client.fetch_publish_date(&pkg.name, &pkg.version) {
            Ok(published) => match freshness_policy.evaluate(published, now) {
                policy::Decision::Compliant { .. } => summary.checked_packages += 1,
                policy::Decision::ExcludedMissing => summary.excluded_missing_packages += 1,
                policy::Decision::Violation(kind) => {
                    summary.checked_packages += 1;
                    report.violations.push(report::Violation {
                        package: pkg.name.clone(),
                        version: pkg.version.clone(),
                        kind,
                    });
                }
            },
            Err(error) => {
                eprintln!(
                    "error: Could not check {}@{}: {error}",
                    pkg.name, pkg.version
                );
                summary.failed_packages += 1;
                report.required_errors.push(report::Diagnostic {
                    package: Some(pkg.name.clone()),
                    version: Some(pkg.version.clone()),
                    retryable: Some(matches!(error, api::FetchError::Retryable(_))),
                    ..report::Diagnostic::new("lookup", error.to_string())
                });
            }
        }
    }

    report
}

/// The warning for a downgrade that could not be determined, if `outcome` is one.
fn unavailable_warning(outcome: &suggest::Outcome) -> Option<report::Diagnostic> {
    let suggest::OutcomeKind::Unavailable { reason } = &outcome.kind else {
        return None;
    };
    let message = report::unavailable_message(outcome, reason);
    Some(report::Diagnostic {
        package: Some(outcome.package.clone()),
        version: Some(outcome.locked_version.clone()),
        package_spec: Some(outcome.package_spec.clone()),
        ..report::Diagnostic::new("suggestion", message)
    })
}

fn run(cli: Cli) -> report::RunReport {
    let started = Instant::now();
    let supplied_lockfile = cli.cargo_lock.clone();
    let report_policy = report::Policy::new(
        cli.min_age_days,
        cli.max_age_days,
        cli.exclude_missing,
        cli.exempt,
    );
    let freshness_policy = match policy::FreshnessPolicy::new(&report_policy) {
        Ok(policy) => policy,
        Err(error) => {
            return failed_report(supplied_lockfile, report_policy, error.to_string(), started);
        }
    };

    // The lockfile path is canonical too, so the two can be compared on Windows.
    let working_dir = match std::env::current_dir().and_then(|dir| dir.canonicalize()) {
        Ok(directory) => directory,
        Err(error) => {
            return failed_report(
                supplied_lockfile,
                report_policy,
                format!("Failed to get current directory: {error}"),
                started,
            );
        }
    };

    let loaded_lockfile = match lockfile::load(&cli.cargo_lock, &working_dir) {
        Ok(lockfile) => lockfile,
        Err(error) => {
            return failed_report(
                supplied_lockfile,
                report_policy,
                format!("{error:#}"),
                started,
            );
        }
    };
    let packages = loaded_lockfile.packages;

    let mut client = api::CratesIoClient::new(
        cli.timeout,
        cli.cache_path.as_deref(),
        cli.cache_max_age_hours,
    );
    let cache_load_warning = client.take_cache_warning().map(cache_diagnostic);

    if !cli.quiet {
        print_start(&loaded_lockfile.path, freshness_policy.report_policy());
    }

    let now = chrono::Utc::now();
    let mut report = check_packages(
        &mut client,
        &freshness_policy,
        &packages,
        supplied_lockfile,
        now,
        cli.verbose,
    );
    report.warnings.extend(cache_load_warning);

    let has_too_new = report
        .violations
        .iter()
        .any(|violation| matches!(violation.kind, report::ViolationKind::TooNew(_)));
    if cli.suggest_fix && has_too_new {
        let mut manifest_warnings = Vec::new();
        let project =
            manifest::load_project(&loaded_lockfile.path, &working_dir, &mut manifest_warnings);
        for warning in manifest_warnings {
            eprintln!("warning: {warning}");
            report
                .warnings
                .push(report::Diagnostic::new("manifest", warning));
        }

        let mut print_suggestion_progress = |progress: suggest::SuggestionProgress| {
            if cli.verbose {
                eprintln!(
                    "Checking suggestion [{}/{}] {}",
                    progress.current, progress.total, progress.package
                );
            }
        };
        let outcomes = suggest::generate_suggestions(
            &mut client,
            &report.violations,
            &packages,
            project.as_ref().map_err(String::as_str),
            suggest::SuggestionOptions {
                policy: &freshness_policy,
                allow_prerelease: cli.include_prerelease,
                now,
            },
            &mut print_suggestion_progress,
        );
        for warning in outcomes.iter().filter_map(unavailable_warning) {
            eprintln!("warning: {}", warning.message);
            report.warnings.push(warning);
        }
        report.update_manifest = project.ok().and_then(|p| p.update_manifest);
        report.suggestions = Some(outcomes);
    }

    report
        .warnings
        .extend(client.finish().map(cache_diagnostic));
    report.duration = started.elapsed();

    report
}

#[cfg(test)]
#[path = "main/tests.rs"]
mod tests;
