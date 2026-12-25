use cargo_toml::{Dependency, DepsSet, Manifest};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

/// A manifest registry identity; aliases are not lockfile source URLs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequirementSource {
    /// The default registry or its accepted name/index identities.
    CratesIo,
    /// An alternate registry alias or raw index, retained for diagnostics.
    Registry(String),
}

/// Registry values Cargo treats as crates.io.
const CRATES_IO_REGISTRY_NAME: &str = "crates-io";
const CRATES_IO_GIT_INDEX: &str = "https://github.com/rust-lang/crates.io-index";
const CRATES_IO_SPARSE_INDEX: &str = "sparse+https://index.crates.io/";

fn is_crates_io_identity(registry: &str) -> bool {
    matches!(
        registry,
        CRATES_IO_REGISTRY_NAME | CRATES_IO_GIT_INDEX | CRATES_IO_SPARSE_INDEX
    )
}

/// A registry requirement scoped to its declaring package and registry.
/// A missing `declaring_version` is unresolved, never a wildcard.
pub struct DirectRequirement {
    pub manifest: PathBuf,
    pub declaring_package: String,
    pub declaring_version: Option<String>,
    pub crate_name: String,
    pub req: semver::VersionReq,
    pub source: RequirementSource,
}

/// The project beside the resolved lockfile. A bare lockfile can still be
/// checked, but its update command must name the missing manifest explicitly.
pub struct Project<'a> {
    /// Manifest paths in reports are shown relative to this directory.
    pub working_dir: &'a Path,
    pub requirements: Vec<DirectRequirement>,
    pub update_manifest: Option<String>,
}

pub fn load_project<'a>(
    lockfile: &'a Path,
    working_dir: &'a Path,
    warnings: &mut Vec<String>,
) -> Result<Project<'a>, String> {
    if !lockfile.ends_with("Cargo.lock") {
        return Err("Check the project's active Cargo.lock to get an update command.".into());
    }

    let dir = lockfile.parent().unwrap_or(working_dir);
    let path = dir.join("Cargo.toml");
    let has_manifest = path.is_file();
    let update_manifest = if dir == working_dir && has_manifest {
        None
    } else {
        let relative = path.strip_prefix(working_dir).unwrap_or(&path);
        let printable = relative
            .to_str()
            .filter(|s| !s.chars().any(char::is_control))
            .ok_or("The manifest path cannot be represented safely in an update command.")?;
        Some(printable.replace(std::path::MAIN_SEPARATOR, "/"))
    };

    let requirements = if has_manifest {
        match load_manifest(&path) {
            Ok(root) if uses_parent_workspace(dir, &root) => {
                return Err(
                    "Check Cargo.lock at the workspace root instead of the member's copy.".into(),
                );
            }
            Ok(root) => load_direct_requirements(dir, path, root, warnings),
            Err(warning) => {
                warnings.push(warning);
                Vec::new()
            }
        }
    } else {
        warnings.push(format!(
            "No Cargo.toml found beside the lockfile at {}. Restore the matching Cargo.toml before applying updates.",
            dir.display()
        ));
        Vec::new()
    };

    Ok(Project {
        working_dir,
        requirements,
        update_manifest,
    })
}

// Even an explicit --manifest-path selects the workspace lockfile for a member.
fn uses_parent_workspace(dir: &Path, manifest: &Manifest) -> bool {
    if manifest.workspace.is_some() {
        return false;
    }
    if manifest
        .package
        .as_ref()
        .is_some_and(|p| p.workspace.is_some())
    {
        return true;
    }
    for parent in dir.ancestors().skip(1) {
        let path = parent.join("Cargo.toml");
        if path.is_file()
            && let Ok(root) = load_manifest(&path)
            && let Some(workspace) = root.workspace
        {
            return !is_excluded(parent, dir, &workspace);
        }
    }
    false
}

/// Collect registry requirements from the root, members and their path
/// dependencies. Only members contribute dev dependencies.
fn load_direct_requirements(
    lockfile_dir: &Path,
    root_path: PathBuf,
    mut root: Manifest,
    warnings: &mut Vec<String>,
) -> Vec<DirectRequirement> {
    let mut seen = HashSet::from([canonical_or(lockfile_dir)]);
    let workspace = root.workspace.take();
    let mut manifests = Vec::new();
    if let Some(ws) = &workspace {
        for member_dir in expand_members(lockfile_dir, ws) {
            if !seen.insert(canonical_or(&member_dir)) {
                continue;
            }
            let member_path = member_dir.join("Cargo.toml");
            match load_manifest(&member_path) {
                Ok(m) => manifests.push((member_path, m, true)),
                Err(e) => warnings.push(e),
            }
        }
    }
    manifests.push((root_path, root, true));

    // Path dependencies of members are members too when in-tree and not excluded.
    let mut next = 0;
    while let Some((path, manifest, parent_is_member)) = manifests.get(next) {
        next += 1;
        let parent_is_member = *parent_is_member;
        let base_dir = path.parent().unwrap_or(lockfile_dir);
        for dep_dir in path_dependency_dirs(base_dir, manifest, parent_is_member) {
            if !seen.insert(canonical_or(&dep_dir)) {
                continue;
            }
            let dep_path = dep_dir.join("Cargo.toml");
            let is_member = parent_is_member
                && workspace.as_ref().is_some_and(|ws| {
                    dep_dir.starts_with(lockfile_dir) && !is_excluded(lockfile_dir, &dep_dir, ws)
                });
            match load_manifest(&dep_path) {
                // Visit members first, so that a crate shared with a non-member counts as one.
                Ok(m) if is_member => manifests.insert(next, (dep_path, m, true)),
                Ok(m) => manifests.push((dep_path, m, false)),
                // Cargo never loads an optional dependency that a non-member leaves disabled.
                Err(_) if !parent_is_member && !dep_path.exists() => {}
                Err(e) => warnings.push(e),
            }
        }
    }

    let mut requirements = Vec::new();
    for (path, manifest, is_member) in &manifests {
        collect_requirements(path, manifest, *is_member, &mut requirements, warnings);
    }

    requirements
}

fn canonical_or(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn load_manifest(path: &Path) -> Result<Manifest, String> {
    Manifest::from_path(path)
        .map_err(|e| format!("Failed to load manifest {}: {e}", path.display()))
}

/// Expands `workspace.members` glob patterns against `root_dir`, dropping
/// anything matching `workspace.exclude`. Like cargo, a pattern that yields no
/// glob results (or isn't a usable glob) is taken as a literal path; glob
/// results that aren't directories are dropped.
fn expand_members(root_dir: &Path, workspace: &cargo_toml::Workspace) -> Vec<PathBuf> {
    let mut dirs = Vec::new();

    for pattern in &workspace.members {
        let full_pattern = root_dir.join(pattern);
        let matches = glob_matches(&full_pattern);
        let candidates = if matches.is_empty() {
            vec![full_pattern]
        } else {
            matches.into_iter().filter(|p| p.is_dir()).collect()
        };
        dirs.extend(
            candidates
                .into_iter()
                .filter(|entry| !is_excluded(root_dir, entry, workspace)),
        );
    }

    dirs
}

/// Paths matching `pattern`; empty if it is not valid UTF-8 or not a valid glob.
fn glob_matches(pattern: &Path) -> Vec<PathBuf> {
    pattern
        .to_str()
        .and_then(|s| glob::glob(s).ok())
        .map(|paths| paths.flatten().collect())
        .unwrap_or_default()
}

/// Mirrors cargo: a path is excluded when under an `exclude` entry, unless it is
/// also under a `members` entry (explicit members win over exclude).
fn is_excluded(root_dir: &Path, dir: &Path, workspace: &cargo_toml::Workspace) -> bool {
    let under = |paths: &[String]| paths.iter().any(|p| dir.starts_with(root_dir.join(p)));
    under(&workspace.exclude) && !under(&workspace.members)
}

/// Directories of the path dependencies declared in `manifest`.
fn path_dependency_dirs(base_dir: &Path, manifest: &Manifest, include_dev: bool) -> Vec<PathBuf> {
    all_dep_sets(manifest, include_dev)
        .into_iter()
        .flat_map(|deps| deps.values())
        .filter_map(|dep| dep.detail()?.path.as_ref())
        .map(|rel_path| normalize(&base_dir.join(rel_path)))
        .collect()
}

/// Resolves `..` without following symlinks, as Cargo does. Otherwise the search for
/// a dependency's workspace would pass through the directory that `..` leaves.
fn normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for part in path.components() {
        if part == Component::ParentDir {
            normalized.pop();
        } else {
            normalized.push(part);
        }
    }
    normalized
}

fn all_dep_sets(manifest: &Manifest, include_dev: bool) -> Vec<&DepsSet> {
    let mut sets = vec![&manifest.dependencies, &manifest.build_dependencies];
    if include_dev {
        sets.push(&manifest.dev_dependencies);
    }
    for target in manifest.target.values() {
        sets.push(&target.dependencies);
        sets.push(&target.build_dependencies);
        if include_dev {
            sets.push(&target.dev_dependencies);
        }
    }
    sets
}

fn collect_requirements(
    manifest_path: &Path,
    manifest: &Manifest,
    include_dev: bool,
    out: &mut Vec<DirectRequirement>,
    warnings: &mut Vec<String>,
) {
    // A workspace root without [package] has no crate identity to scope.
    let Some(package) = manifest.package.as_ref() else {
        return;
    };
    let declaring_package = package.name().to_string();
    // Only unresolved `workspace = true` versions fail here; from_path
    // already applies resolvable workspace inheritance.
    let declaring_version = package.version.get().ok().map(|v| v.to_string());

    for deps in all_dep_sets(manifest, include_dev) {
        for (key, dep) in deps {
            // Path and git dependencies aren't registry-versioned.
            if let Some(detail) = dep.detail()
                && (detail.path.is_some() || detail.git.is_some())
            {
                continue;
            }

            let crate_name = dep.package().unwrap_or(key).to_string();
            let source = requirement_source(dep);
            match dep.try_req() {
                Ok(req) => out.push(DirectRequirement {
                    manifest: manifest_path.to_path_buf(),
                    declaring_package: declaring_package.clone(),
                    declaring_version: declaring_version.clone(),
                    crate_name,
                    req: req.clone(),
                    source,
                }),
                Err(e) => warnings.push(format!(
                    "Could not determine requirement for {crate_name} in {}: {e}",
                    manifest_path.display()
                )),
            }
        }
    }
}

/// The registry a dependency names. `from_path` has already applied workspace
/// inheritance, so `{ workspace = true }` dependencies are read like direct ones.
fn requirement_source(dep: &Dependency) -> RequirementSource {
    match dep
        .detail()
        .and_then(|d| d.registry.clone().or_else(|| d.registry_index.clone()))
    {
        Some(registry) if is_crates_io_identity(&registry) => RequirementSource::CratesIo,
        Some(registry) => RequirementSource::Registry(registry),
        None => RequirementSource::CratesIo,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write(dir: &Path, rel: &str, contents: &str) {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    /// A manifest for package `name` whose `[dependencies]` table is `deps`.
    fn package(name: &str, deps: &str) -> String {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n\n[dependencies]\n{deps}\n")
    }

    /// Writes `files` (relative path, contents) into a fresh directory, then
    /// loads that directory.
    fn load(files: &[(&str, &str)]) -> (Vec<DirectRequirement>, Vec<String>) {
        let dir = tempdir().unwrap();
        for (rel, contents) in files {
            write(dir.path(), rel, contents);
        }
        load_from(dir.path())
    }

    fn load_from(dir: &Path) -> (Vec<DirectRequirement>, Vec<String>) {
        let mut warnings = Vec::new();
        let lockfile = dir.join("Cargo.lock");
        let project = load_project(&lockfile, dir, &mut warnings).unwrap();
        (project.requirements, warnings)
    }

    /// Like `load`, but asserts that no warnings were produced.
    fn load_ok(files: &[(&str, &str)]) -> Vec<DirectRequirement> {
        let (reqs, warnings) = load(files);
        assert!(warnings.is_empty(), "{warnings:?}");
        reqs
    }

    fn find<'a>(reqs: &'a [DirectRequirement], name: &str) -> &'a DirectRequirement {
        reqs.iter()
            .find(|r| r.crate_name == name)
            .unwrap_or_else(|| panic!("no requirement collected for {name}"))
    }

    fn crate_names(reqs: &[DirectRequirement]) -> Vec<&str> {
        let mut names: Vec<_> = reqs.iter().map(|r| r.crate_name.as_str()).collect();
        names.sort();
        names
    }

    #[test]
    fn plain_string_requirement() {
        let reqs = load_ok(&[("Cargo.toml", &package("root", r#"serde = "1.0""#))]);

        let serde = find(&reqs, "serde");
        assert_eq!(serde.req, semver::VersionReq::parse("1.0").unwrap());
        assert_eq!(serde.declaring_package, "root");
        assert_eq!(serde.declaring_version.as_deref(), Some("0.1.0"));
    }

    #[test]
    fn workspace_inherited_declaring_version_is_resolved() {
        let member = r#"
[package]
name = "member"
version.workspace = true

[dependencies]
serde = "1.0"
"#;
        let reqs = load_ok(&[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"member\"]\n\n[workspace.package]\nversion = \"2.3.4\"\n",
            ),
            ("member/Cargo.toml", member),
        ]);

        assert_eq!(
            find(&reqs, "serde").declaring_version.as_deref(),
            Some("2.3.4")
        );
    }

    #[test]
    fn unresolvable_inherited_version_warns_and_skips_the_member() {
        // The workspace root supplies no `[workspace.package] version`.
        let member = r#"
[package]
name = "member"
version.workspace = true

[dependencies]
serde = "1.0"
"#;
        let (reqs, warnings) = load(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"member\"]\n"),
            ("member/Cargo.toml", member),
        ]);

        assert!(!warnings.is_empty(), "expected a warning for the member");
        assert!(reqs.is_empty());
    }

    #[test]
    fn workspace_inherited_dependency_keeps_version_and_registry() {
        let reqs = load_ok(&[
            (
                "Cargo.toml",
                r#"
[workspace]
members = ["member"]

[workspace.dependencies]
serde = { version = "1.0", registry = "priv" }
"#,
            ),
            (
                "member/Cargo.toml",
                &package("member", "serde = { workspace = true }"),
            ),
        ]);

        let serde = find(&reqs, "serde");
        assert_eq!(serde.req, semver::VersionReq::parse("1.0").unwrap());
        assert_eq!(
            serde.source,
            RequirementSource::Registry("priv".to_string())
        );
    }

    #[test]
    fn dependency_table_records_registry_identity() {
        let reqs = load_ok(&[(
            "Cargo.toml",
            r#"
[package]
name = "root"
version = "0.1.0"

[dependencies]
serde = "1.0"
priv_serde = { package = "serde", version = "1.0", registry = "priv" }
by_index = { version = "1.0", registry-index = "sparse+https://alt.example/index/" }

[dev-dependencies]
rand = { version = "0.8", registry = "priv" }

[build-dependencies]
libc = { version = "0.2", registry = "priv" }

[target.'cfg(unix)'.dependencies]
nix = { version = "0.2", registry = "priv" }
"#,
        )]);

        let crates_io_serde = reqs
            .iter()
            .find(|r| r.crate_name == "serde" && r.source == RequirementSource::CratesIo)
            .expect("plain serde dependency should resolve to crates.io");
        assert_eq!(
            crates_io_serde.req,
            semver::VersionReq::parse("1.0").unwrap()
        );

        let priv_serde = reqs
            .iter()
            .find(|r| r.crate_name == "serde" && r.source != RequirementSource::CratesIo)
            .expect("renamed serde dependency should record its alternate registry");
        assert_eq!(
            priv_serde.source,
            RequirementSource::Registry("priv".to_string())
        );

        for name in ["rand", "libc", "nix"] {
            assert_eq!(
                find(&reqs, name).source,
                RequirementSource::Registry("priv".to_string()),
                "{name} should record its alternate registry"
            );
        }
        assert_eq!(
            find(&reqs, "by_index").source,
            RequirementSource::Registry("sparse+https://alt.example/index/".to_string())
        );
    }

    #[test]
    fn explicit_crates_io_registry_identity_is_recognized() {
        // `registry = "crates-io"` is Cargo's reserved name for the default
        // registry, and a `registry-index` naming crates.io's own index URL
        // is the same registry under its literal address.
        let reqs = load_ok(&[(
            "Cargo.toml",
            &package(
                "root",
                r#"
by_name = { package = "serde", version = "1.0", registry = "crates-io" }
by_git_index = { package = "rand", version = "0.8", registry-index = "https://github.com/rust-lang/crates.io-index" }
by_sparse_index = { package = "libc", version = "0.2", registry-index = "sparse+https://index.crates.io/" }"#,
            ),
        )]);

        for name in ["serde", "rand", "libc"] {
            assert_eq!(
                find(&reqs, name).source,
                RequirementSource::CratesIo,
                "{name} should resolve to crates.io"
            );
        }
    }

    #[test]
    fn workspace_exclude_drops_matching_glob_members() {
        // The `./` form must exclude exactly like the plain one.
        for exclude in ["crates/legacy", "./crates/legacy"] {
            let root =
                format!("[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"{exclude}\"]\n");
            let reqs = load_ok(&[
                ("Cargo.toml", &root),
                ("crates/a/Cargo.toml", &package("a", r#"serde = "1.0""#)),
                (
                    "crates/legacy/Cargo.toml",
                    &package("legacy", r#"rand = "0.8""#),
                ),
            ]);

            assert_eq!(crate_names(&reqs), ["serde"], "exclude = {exclude}");
        }
    }

    #[test]
    fn explicit_member_inside_excluded_dir_is_kept() {
        let reqs = load_ok(&[
            (
                "Cargo.toml",
                "[workspace]\nmembers = [\"crates/*\", \"crates/legacy/core\"]\nexclude = [\"crates/legacy\"]\n",
            ),
            (
                "crates/legacy/Cargo.toml",
                &package("legacy", r#"rand = "0.8""#),
            ),
            (
                "crates/legacy/core/Cargo.toml",
                &package("core", r#"serde = "1.0""#),
            ),
        ]);

        assert_eq!(crate_names(&reqs), ["serde"]);
    }

    #[test]
    fn stray_file_in_members_glob_is_not_a_member() {
        let reqs = load_ok(&[
            ("Cargo.toml", "[workspace]\nmembers = [\"crates/*\"]\n"),
            ("crates/a/Cargo.toml", &package("a", r#"serde = "1.0""#)),
            ("crates/.DS_Store", ""),
        ]);

        assert_eq!(crate_names(&reqs), ["serde"]);
    }

    #[test]
    fn member_under_root_with_glob_metacharacters_is_found() {
        // `[1]` in the root path makes the joined member pattern match nothing;
        // cargo then uses the literal path, so we must too.
        let parent = tempdir().unwrap();
        let root = parent.path().join("proj[1]");
        write(
            &root,
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/a\"]\n",
        );
        write(
            &root,
            "crates/a/Cargo.toml",
            &package("a", r#"serde = "1.0""#),
        );

        let (reqs, warnings) = load_from(&root);

        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(crate_names(&reqs), ["serde"]);
    }

    #[test]
    fn literal_member_with_missing_directory_warns() {
        let (_, warnings) = load(&[(
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/missing\"]\n",
        )]);

        assert!(
            warnings
                .iter()
                .any(|w| w.contains("Failed to load manifest") && w.contains("missing")),
            "{warnings:?}"
        );
    }

    #[test]
    fn only_a_path_dependency_that_is_a_member_contributes_dev_dependencies() {
        // Like Cargo, treat a path dependency as a workspace member only if it
        // is inside the workspace directory and not excluded.
        // Dependencies of the helper's own path dependencies count as well.
        let helper = package(
            "helper",
            r#"
helper-dep = "1"
inner = { path = "inner" }

[dev-dependencies]
helper-dev = "1"
dev-inner = { path = "dev-inner" }"#,
        );
        for (case, workspace, path, expected) in [
            (
                "member",
                "[workspace]",
                "helper",
                &[
                    "dev-inner-dep",
                    "helper-dep",
                    "helper-dev",
                    "inner-dep",
                    "root-dev",
                ][..],
            ),
            (
                "no workspace",
                "",
                "helper",
                &["helper-dep", "inner-dep", "root-dev"],
            ),
            (
                "excluded",
                "[workspace]\nexclude = [\"helper\"]",
                "helper",
                &["helper-dep", "inner-dep", "root-dev"],
            ),
            (
                "outside",
                "[workspace]",
                "../helper",
                &["helper-dep", "inner-dep", "root-dev"],
            ),
        ] {
            let deps =
                format!("helper = {{ path = \"{path}\" }}\n[dev-dependencies]\nroot-dev = \"1\"");
            let dir = tempdir().unwrap();
            let root = dir.path().join("root");
            write(
                &root,
                "Cargo.toml",
                &format!("{workspace}\n{}", package("root", &deps)),
            );
            let helper_dir = root.join(path);
            write(&helper_dir, "Cargo.toml", &helper);
            for name in ["inner", "dev-inner"] {
                write(
                    &helper_dir,
                    &format!("{name}/Cargo.toml"),
                    &package(name, &format!("{name}-dep = \"1\"")),
                );
            }

            let (reqs, warnings) = load_from(&root);

            assert!(warnings.is_empty(), "{case}: {warnings:?}");
            assert_eq!(crate_names(&reqs), expected, "{case}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_path_dependency_symlinked_into_the_workspace_is_a_member() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("root");
        let deps = r#"helper = { path = "helper" }"#;
        write(
            &root,
            "Cargo.toml",
            &format!("[workspace]\n{}", package("root", deps)),
        );
        let helper = package("helper", "[dev-dependencies]\nhelper-dev = \"1\"");
        write(dir.path(), "helper/Cargo.toml", &helper);
        std::os::unix::fs::symlink("../helper", root.join("helper")).unwrap();

        assert_eq!(crate_names(&load_from(&root).0), ["helper-dev"]);
    }

    #[test]
    fn a_crate_is_a_member_only_if_a_member_depends_on_it() {
        let shared = r#"common = { path = "../common" }"#;
        let reqs = load_ok(&[
            (
                "Cargo.toml",
                &format!(
                    "[workspace]\nexclude = [\"bench\"]\n{}",
                    package(
                        "root",
                        "bench = { path = \"bench\" }\nserver = { path = \"server\" }"
                    )
                ),
            ),
            (
                "bench/Cargo.toml",
                &package(
                    "bench",
                    &format!("{shared}\nonly = {{ path = \"../only\" }}"),
                ),
            ),
            (
                "only/Cargo.toml",
                &package("only", "[dev-dependencies]\ngadget = \"1\""),
            ),
            ("server/Cargo.toml", &package("server", shared)),
            (
                "common/Cargo.toml",
                &package("common", "[dev-dependencies]\nwidget = \"1\""),
            ),
        ]);
        assert_eq!(crate_names(&reqs), ["widget"]);
    }

    #[test]
    fn a_non_members_dependency_warns_only_if_its_manifest_is_broken() {
        let helper = r#"gone = { path = "../gone", optional = true }
broken = { path = "../broken" }"#;
        let (_, warnings) = load(&[
            (
                "Cargo.toml",
                &package("root", r#"helper = { path = "helper" }"#),
            ),
            ("helper/Cargo.toml", &package("helper", helper)),
            ("broken/Cargo.toml", "not a manifest"),
        ]);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("broken"), "{warnings:?}");
    }

    #[test]
    fn member_path_dependency_on_root_does_not_duplicate_root_requirements() {
        // "member" depends back on the workspace root (`app = { path = ".." }`).
        // The root is already collected as a member, so following that path
        // dependency must not collect it a second time.
        let reqs = load_ok(&[
            (
                "Cargo.toml",
                r#"
[workspace]
members = ["member"]

[package]
name = "root"
version = "0.1.0"

[dependencies]
serde = "1.0"
"#,
            ),
            (
                "member/Cargo.toml",
                &package("member", r#"app = { path = ".." }"#),
            ),
        ]);

        assert_eq!(crate_names(&reqs), ["serde"]);
    }

    #[test]
    fn explicit_workspace_outside_the_ancestor_directories_owns_the_lockfile() {
        let dir = tempdir().unwrap();
        write(
            dir.path(),
            "ws/Cargo.toml",
            "[workspace]\nmembers = [\"../app\"]",
        );
        write(
            dir.path(),
            "app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"1.0.0\"\nworkspace = \"../ws\"",
        );
        let lockfile = dir.path().join("app/Cargo.lock");
        let result = load_project(&lockfile, dir.path(), &mut Vec::new());
        assert!(matches!(result, Err(reason) if reason.contains("workspace")));
    }

    #[cfg(unix)]
    #[test]
    fn rejects_a_non_utf8_manifest_argument() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let lockfile = Path::new(OsStr::from_bytes(b"/work/\xff/Cargo.lock"));
        let result = load_project(lockfile, Path::new("/work"), &mut Vec::new());
        assert!(matches!(result, Err(reason) if reason.contains("path")));
    }

    #[test]
    fn missing_manifest_degrades_to_a_warning() {
        let (reqs, warnings) = load(&[]);

        assert!(reqs.is_empty());
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("No Cargo.toml"));
    }

    #[test]
    fn path_dependency_of_a_nested_workspace_inherits_from_its_own_workspace() {
        let dir = tempdir().unwrap();
        let root = "[workspace]\nmembers = [\"lib\"]\n\n[workspace.dependencies]\nserde = \"1\"\n";
        let fuzz = package("lib-fuzz", r#"lib = { path = ".." }"#);
        write(dir.path(), "Cargo.toml", root);
        write(
            dir.path(),
            "lib/Cargo.toml",
            &package("lib", "serde.workspace = true"),
        );
        write(
            dir.path(),
            "lib/fuzz/Cargo.toml",
            &format!("[workspace]\n{fuzz}"),
        );

        let (reqs, warnings) = load_from(&dir.path().join("lib/fuzz"));

        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(crate_names(&reqs), ["serde"]);
    }
}
