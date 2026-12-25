use chrono::{Duration, Utc};
use flate2::write::GzEncoder;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tar::Builder;
use tempfile::{TempDir, tempdir};

const BIN: &str = env!("CARGO_BIN_EXE_cargo-oxidate");
/// `(name, locked_version, locked_age_days, [(version, age_days)])`.
type CacheEntry<'a> = (&'a str, &'a str, i64, Vec<(&'a str, i64)>);

fn run_oxidate(cwd: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .env_remove("CARGO_OXIDATE_CACHE_PATH")
        .current_dir(cwd)
        .output()
        .expect("cargo-oxidate should run")
}

fn run_suggest_fix(cwd: &Path, cache: &Path, extra: &[&str]) -> Output {
    let mut args = vec![
        "--min-age-days",
        "30",
        "--suggest-fix",
        "--cache-path",
        cache.to_str().unwrap(),
    ];
    args.extend_from_slice(extra);
    run_oxidate(cwd, &args)
}

fn suggestions_json(cwd: &Path, cache: &Path, lockfile: &str) -> Value {
    let output = run_suggest_fix(cwd, cache, &[lockfile, "--format", "json"]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn edit_cache(path: &Path, edit: impl FnOnce(&mut Value)) {
    let mut cache: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    edit(&mut cache);
    fs::write(path, serde_json::to_vec(&cache).unwrap()).unwrap();
}

fn write_cache(dir: &Path, entries: &[CacheEntry<'_>]) -> PathBuf {
    let now = Utc::now();
    let mut publish_dates = serde_json::Map::new();
    let mut all_versions = serde_json::Map::new();
    let mut index_records = serde_json::Map::new();

    for (name, locked, locked_age, versions) in entries {
        publish_dates.insert(
            format!("{name}/{locked}"),
            json!(now - Duration::days(*locked_age)),
        );
        all_versions.insert(
            (*name).to_string(),
            json!({
                "fetched_at": now,
                "versions": versions.iter().map(|(version, age)| json!({
                    "num": version,
                    "created_at": now - Duration::days(*age),
                    "yanked": false,
                })).collect::<Vec<_>>(),
            }),
        );
        index_records.insert(
            (*name).to_string(),
            json!({
                "fetched_at": now,
                "records": [{ "vers": locked, "yanked": false, "deps": [] }],
            }),
        );
    }

    let path = dir.join("responses.json");
    fs::write(
        &path,
        serde_json::to_vec(&json!({
            "version": 1,
            "publish_dates": publish_dates,
            "all_versions": all_versions,
            "index_records": index_records,
        }))
        .unwrap(),
    )
    .unwrap();
    path
}

fn copy_fixture(dir: &Path) {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/suggest_fix_e2e");
    fs::create_dir_all(dir.join("app")).unwrap();
    // Cargo omits nested packages from the published archive.
    for file in ["Cargo.toml.in", "Cargo.lock", "app/Cargo.toml.in"] {
        fs::copy(fixture.join(file), dir.join(file.trim_end_matches(".in"))).unwrap();
    }
}

fn copied_fixture() -> TempDir {
    let temp = tempdir().unwrap();
    copy_fixture(temp.path());
    temp
}

fn set_gamma_requirement(cache: &Path, requirement: &str) {
    edit_cache(cache, |data| {
        data["index_records"]["consumer"]["records"][0]["deps"] =
            json!([{"name": "gamma", "req": requirement}]);
    });
}

fn mixed_cache(dir: &Path, gamma_requirement: &str) -> PathBuf {
    let cache = write_cache(
        dir,
        &[
            ("alpha", "1.5.0", 2, vec![("1.5.0", 2), ("1.4.0", 80)]),
            ("beta", "1.5.0", 2, vec![("1.5.0", 2), ("1.4.0", 80)]),
            ("gamma", "1.5.0", 2, vec![("1.5.0", 2), ("1.4.0", 80)]),
            ("delta", "1.5.0", 2, vec![("1.5.0", 2)]),
            ("consumer", "2.0.0", 100, vec![("2.0.0", 100)]),
        ],
    );
    set_gamma_requirement(&cache, gamma_requirement);
    cache
}

#[test]
fn suggest_fix_cli_reports_mixed_outcomes_and_preserves_project_files() {
    let project = copied_fixture();
    let cache = mixed_cache(project.path(), "^1.5");
    let manifest_before = fs::read(project.path().join("Cargo.toml")).unwrap();
    let lock_before = fs::read(project.path().join("Cargo.lock")).unwrap();
    let output = run_suggest_fix(project.path(), &cache, &[]);
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("cargo update -p alpha@1.5.0 --precise 1.4.0"),
        "stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains(
            "  Downgrade blocked by dependency requirements for beta@1.5.0: newest eligible version is 1.4.0, but app/Cargo.toml requires ^1.5\n"
        ),
        "stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains(
            "  Downgrade blocked by dependency requirements for gamma@1.5.0: newest eligible version is 1.4.0, but consumer 2.0.0 requires ^1.5\n"
        ),
        "stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains(
            "No eligible downgrade found for delta@1.5.0 within its compatible version range and age limits"
        ),
        "stdout was:\n{stdout}"
    );
    assert!(stdout.contains("They do not run Cargo's resolver"));
    for package in ["beta", "gamma", "delta"] {
        assert!(
            !stdout
                .lines()
                .any(|line| line.contains("cargo update") && line.contains(&format!("{package}@"))),
            "no command expected for {package}; stdout was:\n{stdout}"
        );
    }
    assert_eq!(
        fs::read(project.path().join("Cargo.toml")).unwrap(),
        manifest_before
    );
    assert_eq!(
        fs::read(project.path().join("Cargo.lock")).unwrap(),
        lock_before
    );
}

#[test]
fn suggest_fix_cli_reports_excluded_lower_versions_as_no_eligible_downgrade() {
    // (lower candidate, its age in days, yanked, extra args)
    let cases: [(_, _, _, &[&str]); 3] = [
        ("1.4.0", 80, true, &[]),
        ("1.4.0-beta.1", 80, false, &[]),
        ("1.0.0", 1000, false, &["--max-age-days", "365"]),
    ];
    for (candidate, age, yanked, extra_args) in cases {
        let project = copied_fixture();
        let cache = write_cache(
            project.path(),
            &[
                ("alpha", "1.5.0", 100, vec![]),
                ("beta", "1.5.0", 100, vec![]),
                ("gamma", "1.5.0", 100, vec![]),
                ("delta", "1.5.0", 2, vec![("1.5.0", 2), (candidate, age)]),
                ("consumer", "2.0.0", 100, vec![]),
            ],
        );
        edit_cache(&cache, |cache| {
            cache["all_versions"]["delta"]["versions"][1]["yanked"] = json!(yanked);
        });

        let output = run_suggest_fix(project.path(), &cache, extra_args);
        assert_eq!(output.status.code(), Some(1), "candidate {candidate}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            stdout.lines().any(|line| {
                line
                    == "  No eligible downgrade found for delta@1.5.0 within its compatible version range and age limits"
            }),
            "candidate {candidate}, stdout was:\n{stdout}"
        );
        assert!(
            !stdout
                .lines()
                .any(|line| line.trim_start().starts_with("cargo update -p delta@")),
            "candidate {candidate}, stdout was:\n{stdout}"
        );
    }
}

#[test]
fn suggest_fix_cli_retains_best_effort_qualification() {
    let project = copied_fixture();
    let cache = mixed_cache(project.path(), "not a requirement");
    let output = run_suggest_fix(project.path(), &cache, &[]);
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("requirement of consumer unverified"),
        "stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains("They do not run Cargo's resolver"),
        "stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains("Apply them from top to bottom, then run this check again"),
        "stdout was:\n{stdout}"
    );
    assert!(
        stdout.contains("Build or test after applying each suggestion"),
        "stdout was:\n{stdout}"
    );
}

#[test]
fn violations_without_suggest_fix_print_no_downgrade_output() {
    let project = copied_fixture();
    let cache = write_cache(
        project.path(),
        &[
            ("alpha", "1.5.0", 2, vec![("1.5.0", 2), ("1.4.0", 80)]),
            ("beta", "1.5.0", 100, vec![]),
            ("gamma", "1.5.0", 100, vec![]),
            ("delta", "1.5.0", 100, vec![]),
            ("consumer", "2.0.0", 100, vec![]),
        ],
    );
    let output = run_oxidate(
        project.path(),
        &[
            "--min-age-days",
            "30",
            "--cache-path",
            cache.to_str().unwrap(),
        ],
    );
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("alpha@1.5.0: Below minimum age 30 days"),
        "stdout was:\n{stdout}"
    );
    for absent in [
        "cargo update",
        "Suggested downgrades",
        "Other downgrade outcomes",
    ] {
        assert!(!stdout.contains(absent), "stdout was:\n{stdout}");
    }
}

#[test]
fn suggest_fix_over_a_compliant_registry_package_prints_no_command() {
    let project = copied_fixture();
    let cache = write_cache(
        project.path(),
        &[
            ("alpha", "1.5.0", 100, vec![]),
            ("beta", "1.5.0", 100, vec![]),
            ("gamma", "1.5.0", 100, vec![]),
            ("delta", "1.5.0", 100, vec![]),
            ("consumer", "2.0.0", 100, vec![]),
        ],
    );
    let output = run_suggest_fix(project.path(), &cache, &[]);
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("No dependency age violations found."),
        "stdout was:\n{stdout}"
    );
    assert!(!stdout.contains("cargo update"), "stdout was:\n{stdout}");
}

#[test]
fn suggest_fix_without_min_age_days_is_a_usage_error() {
    let project = copied_fixture();
    let output = run_oxidate(project.path(), &["--suggest-fix"]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("--min-age-days"), "stderr was:\n{stderr}");
}

#[cfg(unix)]
#[test]
fn suggest_fix_uses_manifest_beside_the_symlinks_real_lockfile() {
    let project = tempdir().unwrap();
    let real_dir = project.path().join("real");
    copy_fixture(&real_dir);
    fs::write(project.path().join("Cargo.toml"), "[workspace]").unwrap();
    std::os::unix::fs::symlink(
        real_dir.join("Cargo.lock"),
        project.path().join("Cargo.lock"),
    )
    .unwrap();
    let cache = mixed_cache(project.path(), "^1.5");

    let output = run_suggest_fix(project.path(), &cache, &[]);
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains(
            "cargo update -p alpha@1.5.0 --precise 1.4.0 --manifest-path real/Cargo.toml"
        ),
        "{stdout}"
    );
    // Only the real manifest pins beta.
    assert!(
        stdout.contains(
            "for beta@1.5.0: newest eligible version is 1.4.0, but real/app/Cargo.toml requires ^1.5"
        ),
        "{stdout}"
    );
}

#[test]
fn standalone_lockfile_requires_a_matching_manifest_before_applying_updates() {
    let project = tempdir().unwrap();
    fs::write(
        project.path().join("Cargo.lock"),
        r#"version = 4

[[package]]
name = "alpha"
version = "1.5.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#,
    )
    .unwrap();
    let cache = write_cache(
        project.path(),
        &[("alpha", "1.5.0", 2, vec![("1.4.0", 80)])],
    );
    let output = run_suggest_fix(project.path(), &cache, &[]);
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stdout.contains("--manifest-path Cargo.toml"), "{stdout}");
    assert!(stderr.contains("matching Cargo.toml"), "{stderr}");
}

fn assert_updates_unavailable(report: &Value, reason: &str) {
    let outcomes = report["suggestions"].as_array().unwrap();
    assert_eq!(outcomes.len(), 4);
    for outcome in outcomes {
        assert_eq!(outcome["kind"], "unavailable", "{outcome}");
        assert!(
            outcome["reason"].as_str().unwrap().contains(reason),
            "{outcome}"
        );
        assert!(outcome.get("command").is_none());
    }
}

#[test]
fn a_snapshot_cannot_suggest_an_update_to_the_active_lockfile() {
    let project = copied_fixture();
    let cache = mixed_cache(project.path(), "^1.5");
    fs::copy(
        project.path().join("Cargo.lock"),
        project.path().join("snapshot.lock"),
    )
    .unwrap();
    let json = suggestions_json(project.path(), &cache, "snapshot.lock");
    assert_updates_unavailable(&json, "Cargo.lock");
}

#[test]
fn updates_require_the_workspace_lockfile_unless_the_package_is_excluded() {
    let project = copied_fixture();
    let root = project.path();
    let member = root.join("app");
    let cache = mixed_cache(root, "^1.5");
    fs::copy(root.join("Cargo.lock"), member.join("Cargo.lock")).unwrap();

    for (cwd, lockfile) in [(root, "app/Cargo.lock"), (member.as_path(), "Cargo.lock")] {
        let json = suggestions_json(cwd, &cache, lockfile);
        assert_updates_unavailable(&json, "workspace");
    }

    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nexclude = [\"app\"]\n",
    )
    .unwrap();
    let json = suggestions_json(root, &cache, "app/Cargo.lock");
    assert_eq!(
        json["suggestions"][0]["command"],
        "cargo update -p alpha@1.5.0 --precise 1.4.0 --manifest-path app/Cargo.toml"
    );
}

#[cfg(unix)]
#[test]
fn only_the_path_printed_in_the_update_command_has_to_be_printable() {
    let project = tempdir().unwrap();
    let dir = project.path().join("two\nlines");
    copy_fixture(&dir);
    let cache = mixed_cache(project.path(), "^1.5");

    let nested = suggestions_json(project.path(), &cache, "two\nlines/Cargo.lock");
    assert_updates_unavailable(&nested, "path");
    let local = suggestions_json(&dir, &cache, "Cargo.lock");
    assert_eq!(
        local["suggestions"][0]["command"],
        "cargo update -p alpha@1.5.0 --precise 1.4.0"
    );
}

#[test]
fn suggest_fix_with_no_too_new_violations_does_not_warn_about_a_missing_manifest() {
    // No Cargo.toml beside the lockfile, and no registry packages to
    // check, so there is nothing to suggest a fix for. `--suggest-fix`
    // must not still load (and warn about) direct requirements when
    // there are no "too new" violations to act on.
    let project = tempdir().unwrap();
    fs::write(
        project.path().join("Cargo.lock"),
        r#"version = 4

[[package]]
name = "clean"
version = "0.1.0"
"#,
    )
    .unwrap();

    let output = run_oxidate(project.path(), &["--suggest-fix", "--min-age-days", "30"]);
    assert!(output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains("No Cargo.toml"), "stderr was:\n{stderr}");
}

fn write_crate_source(dir: &Path, name: &str, version: &str) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\n"),
    )
    .unwrap();
    fs::write(dir.join("src/lib.rs"), "").unwrap();
}

fn write_local_registry(registry: &Path, name: &str, version: &str) {
    let source = registry.join(".build").join(format!("{name}-{version}"));
    write_crate_source(&source, name, version);
    let mut bytes = Vec::new();
    let encoder = GzEncoder::new(&mut bytes, flate2::Compression::default());
    let mut tar = Builder::new(encoder);
    tar.append_dir_all(format!("{name}-{version}"), &source)
        .unwrap();
    tar.into_inner().unwrap().finish().unwrap();
    fs::write(registry.join(format!("{name}-{version}.crate")), &bytes).unwrap();
    let checksum = Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let shard = registry.join("index").join(&name[..2]).join(&name[2..4]);
    fs::create_dir_all(&shard).unwrap();
    let entry = json!({"name": name, "vers": version, "deps": [], "cksum": checksum, "features": {}, "yanked": false});
    use std::io::Write;
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(shard.join(name))
        .unwrap()
        .write_all(format!("{entry}\n").as_bytes())
        .unwrap();
}

/// Cargo with an empty `CARGO_HOME`, so no user-global configuration applies.
fn isolated_cargo(project: &Path, cargo_home: &Path) -> Command {
    let mut command = Command::new("cargo");
    command.env("CARGO_HOME", cargo_home).current_dir(project);
    command
}

#[test]
fn printed_command_updates_only_the_selected_workspace_and_registry_package() {
    let root = tempdir().unwrap();
    let registry = root.path().join("registry");
    let parent = root.path().join("parent");
    let nested = if cfg!(unix) {
        "-team's $project"
    } else {
        "nested"
    };
    let project = parent.join(nested);
    let cargo_home = root.path().join("cargo-home");
    fs::create_dir(&cargo_home).unwrap();
    write_local_registry(&registry, "semver", "1.0.28");
    write_local_registry(&registry, "semver", "1.0.27");
    fs::create_dir_all(parent.join(".cargo")).unwrap();
    fs::write(
        parent.join(".cargo/config.toml"),
        format!(
            r#"[source.local-vendor]
local-registry = '{}'

[source.crates-io]
replace-with = "local-vendor"
"#,
            registry.display()
        ),
    )
    .unwrap();

    // Both workspaces accept exactly the same update. Only the nested lockfile
    // should change when the printed command is run from the parent.
    for dir in [&parent, &project] {
        write_crate_source(&dir.join("vendor-semver"), "semver", "1.0.28");
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            r#"[workspace]

[package]
name = "app"
version = "0.1.0"
edition = "2021"

[dependencies]
semver = "1"
semver-path = { package = "semver", path = "vendor-semver" }
"#,
        )
        .unwrap();
        let generated = isolated_cargo(dir, &cargo_home)
            .args(["generate-lockfile", "--offline"])
            .output()
            .unwrap();
        assert!(
            generated.status.success(),
            "{}",
            String::from_utf8_lossy(&generated.stderr)
        );
    }
    let parent_before = fs::read(parent.join("Cargo.lock")).unwrap();

    // The abbreviated spec really is ambiguous in this fixture; otherwise the
    // printed source-qualified command below proves nothing.
    let lock_before = fs::read_to_string(project.join("Cargo.lock")).unwrap();
    let abbreviated = isolated_cargo(&project, &cargo_home)
        .args([
            "update",
            "-p",
            "semver@1.0.28",
            "--precise",
            "1.0.27",
            "--offline",
        ])
        .output()
        .unwrap();
    assert!(
        !abbreviated.status.success()
            && String::from_utf8_lossy(&abbreviated.stderr).contains("ambiguous"),
        "expected the abbreviated spec to be ambiguous in this fixture: {}",
        String::from_utf8_lossy(&abbreviated.stderr)
    );
    assert_eq!(
        fs::read_to_string(project.join("Cargo.lock")).unwrap(),
        lock_before,
        "the failed abbreviated update must leave Cargo.lock unchanged"
    );

    let cache = write_cache(
        &project,
        &[("semver", "1.0.28", 2, vec![("1.0.28", 2), ("1.0.27", 80)])],
    );
    let lockfile = format!("./{nested}/Cargo.lock");
    let output = run_suggest_fix(&parent, &cache, &[&lockfile]);
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        !stdout.contains("Other downgrade outcomes"),
        "stdout was:\n{stdout}"
    );
    let command = stdout
        .lines()
        .find(|line| line.trim_start().starts_with("cargo update "))
        .unwrap_or_else(|| panic!("a rendered cargo update command; stdout was:\n{stdout}"));
    let json = suggestions_json(&parent, &cache, &lockfile);
    assert_eq!(json["suggestions"][0]["command"], command.trim());
    assert!(command.contains("#semver@1.0.28"), "{command}");

    // Exercise the printed quoting with a known, local project and registry.
    #[cfg(unix)]
    let applied = Command::new("sh")
        .args(["-c", command])
        .current_dir(&parent)
        .env("CARGO_HOME", &cargo_home)
        .env("CARGO_NET_OFFLINE", "true")
        .output()
        .unwrap();
    #[cfg(not(unix))]
    let applied = isolated_cargo(&parent, &cargo_home)
        .args(command.split_whitespace().skip(1))
        .arg("--offline")
        .output()
        .unwrap();
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert_eq!(fs::read(parent.join("Cargo.lock")).unwrap(), parent_before);
    assert_only_the_registry_package_was_downgraded(&project);
}

fn assert_only_the_registry_package_was_downgraded(project: &Path) {
    let lock = cargo_lock::Lockfile::load(project.join("Cargo.lock")).unwrap();
    assert!(
        lock.packages
            .iter()
            .any(|package| package.name.as_str() == "semver"
                && package.version.to_string() == "1.0.27"
                && package.source.is_some())
    );
    assert!(
        lock.packages
            .iter()
            .any(|package| package.name.as_str() == "semver"
                && package.version.to_string() == "1.0.28"
                && package.source.is_none())
    );
}

// Only the registry consumer can block gamma. The git consumer is unverified.
fn ambiguous_consumers(requirement: &str) -> (TempDir, PathBuf) {
    let project = tempdir().unwrap();
    fs::write(project.path().join("Cargo.toml"), "[workspace]").unwrap();
    fs::write(
        project.path().join("Cargo.lock"),
        r#"version = 4

[[package]]
name = "consumer"
version = "2.0.0"
source = "git+https://example.com/consumer#0000000000000000000000000000000000000000"
dependencies = ["gamma"]

[[package]]
name = "consumer"
version = "2.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
dependencies = ["gamma"]

[[package]]
name = "gamma"
version = "1.5.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#,
    )
    .unwrap();
    let cache = write_cache(
        project.path(),
        &[
            ("gamma", "1.5.0", 2, vec![("1.5.0", 2), ("1.4.0", 80)]),
            ("consumer", "2.0.0", 100, vec![("2.0.0", 100)]),
        ],
    );
    set_gamma_requirement(&cache, requirement);
    (project, cache)
}

#[test]
fn suggest_fix_cli_qualifies_an_ambiguous_blocker_in_text_and_json() {
    let (project, cache) = ambiguous_consumers("^1.5");
    let spec = "registry+https://github.com/rust-lang/crates.io-index#consumer";

    let output = run_suggest_fix(project.path(), &cache, &[]);
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains(&format!("but {spec}@2.0.0 requires ^1.5\n")),
        "{stdout}"
    );

    let json = suggestions_json(project.path(), &cache, "Cargo.lock");
    let blocker = &json["suggestions"][0]["blocker"];
    assert_eq!(blocker["kind"], "package");
    assert_eq!(blocker["version"], "2.0.0");
    assert_eq!(blocker["package_spec"], spec);
}

#[test]
fn suggest_fix_cli_labels_an_ambiguous_unverified_dependent_by_spec() {
    let (project, cache) = ambiguous_consumers("^1.0");
    let label = "git+https://example.com/consumer#consumer";

    let output = run_suggest_fix(project.path(), &cache, &[]);
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains(&format!("(requirement of {label} unverified)")),
        "{stdout}"
    );

    let json = suggestions_json(project.path(), &cache, "Cargo.lock");
    assert_eq!(
        json["suggestions"][0]["unverified_dependents"],
        json!([label])
    );
}
