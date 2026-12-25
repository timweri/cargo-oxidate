use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// A dependency edge. `source` is the origin as `cargo_lock::SourceId`'s
/// canonical string, so same-name, same-version packages from different origins differ.
pub struct PackageRef {
    pub name: String,
    pub version: String,
    pub source: Option<String>,
}

/// A `Cargo.lock` entry. Path and git packages are kept so workspace members can
/// appear as dependents; `is_registry` marks the ones eligible for the age check.
pub struct Package {
    pub name: String,
    pub version: String,
    pub is_registry: bool,
    pub source: Option<String>,
    pub dependencies: Vec<PackageRef>,
}

/// The canonical lockfile path and its packages. Derive the lockfile's directory
/// from `path`, which has symlinks and `..` already resolved.
pub struct LoadedLockfile {
    pub path: PathBuf,
    pub packages: Vec<Package>,
}

/// Whether Cargo takes a package from crates.io. Like Cargo, this ignores the scheme,
/// letter case, a trailing slash and `.git` in GitHub URLs.
fn is_crates_io(source: &cargo_lock::SourceId) -> bool {
    let path = source.url().path().to_lowercase();
    source.is_default_registry()
        || source.is_registry()
            && source.url().host_str() == Some("github.com")
            && path.trim_end_matches('/').trim_end_matches(".git") == "/rust-lang/crates.io-index"
}

/// Loads every package in a lockfile, together with its canonical path.
///
/// `path` is resolved against `working_dir` if relative, and must be a regular
/// file within `working_dir`; paths that leave it through `..` or a symlink are
/// rejected.
/// `cargo_lock` resolves each dependency edge to a concrete version itself, so
/// every `PackageRef` carries one.
pub fn load(path: &Path, working_dir: &Path) -> Result<LoadedLockfile> {
    // `join` keeps an absolute `path` as is. Canonicalizing resolves symlinks
    // and `..` components, and requires the file to exist.
    let canonical = working_dir.join(path).canonicalize().context(format!(
        "Cargo.lock path does not exist or is not accessible: {}",
        path.display()
    ))?;

    if !canonical.is_file() {
        anyhow::bail!("Cargo.lock path is not a regular file: {}", path.display());
    }

    let canonical_working_dir = working_dir
        .canonicalize()
        .context("Failed to canonicalize current directory")?;

    if !canonical.starts_with(&canonical_working_dir) {
        anyhow::bail!(
            "Cargo.lock is outside the current directory: {}. Run from the workspace root",
            path.display()
        );
    }

    let lockfile = cargo_lock::Lockfile::load(&canonical)
        .with_context(|| format!("Could not load lockfile at {}", canonical.display()))?;

    if lockfile.packages.is_empty() && lockfile.root.is_none() {
        anyhow::bail!("Cargo.lock has no packages: {}", path.display());
    }

    let packages: Vec<Package> = lockfile
        .packages
        .into_iter()
        // Cargo still reads the legacy `[root]` table as another package.
        .chain(lockfile.root)
        .map(|p| Package {
            name: p.name.as_str().to_string(),
            version: p.version.to_string(),
            is_registry: p.source.as_ref().is_some_and(is_crates_io),
            source: p.source.as_ref().map(|s| s.to_string()),
            dependencies: p
                .dependencies
                .iter()
                .map(|d| PackageRef {
                    name: d.name.as_str().to_string(),
                    version: d.version.to_string(),
                    source: d.source.as_ref().map(|s| s.to_string()),
                })
                .collect(),
        })
        .collect();

    // The report prints names and sources. A line break or escape code in one
    // could forge a line, such as a command to paste.
    let has_control = |text: &str| text.contains(char::is_control);
    if packages
        .iter()
        .any(|p| has_control(&p.name) || p.source.as_deref().is_some_and(has_control))
    {
        anyhow::bail!(
            "Cargo.lock has a control character in a package name or source: {}",
            path.display()
        );
    }

    Ok(LoadedLockfile {
        path: canonical,
        packages,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const LOCKFILE_HEADER: &str = "version = 4\n";

    fn registry_entry(name: &str, version: &str) -> String {
        registry_entry_with_deps(name, version, &[])
    }

    fn registry_entry_with_deps(name: &str, version: &str, deps: &[&str]) -> String {
        let deps_line = if deps.is_empty() {
            String::new()
        } else {
            let list = deps
                .iter()
                .map(|d| format!("\"{d}\""))
                .collect::<Vec<_>>()
                .join(",\n ");
            format!("dependencies = [\n {list},\n]\n")
        };
        format!(
            r#"
[[package]]
name = "{name}"
version = "{version}"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "0000000000000000000000000000000000000000000000000000000000000000"
{deps_line}"#
        )
    }

    fn git_entry(name: &str, version: &str) -> String {
        format!(
            r#"
[[package]]
name = "{name}"
version = "{version}"
source = "git+https://github.com/example/{name}#0000000000000000000000000000000000000000"
"#
        )
    }

    fn path_entry(name: &str, version: &str) -> String {
        format!(
            r#"
[[package]]
name = "{name}"
version = "{version}"
"#
        )
    }

    fn alt_registry_entry(name: &str, version: &str) -> String {
        format!(
            r#"
[[package]]
name = "{name}"
version = "{version}"
source = "registry+https://example.com/index"
"#
        )
    }

    fn write_lockfile(dir: &Path, contents: &str) {
        std::fs::write(
            dir.join("Cargo.lock"),
            format!("{LOCKFILE_HEADER}{contents}"),
        )
        .unwrap();
    }

    /// Writes `contents` as `Cargo.lock` in a fresh directory and loads it.
    fn load_packages(contents: &str) -> Vec<Package> {
        let dir = tempdir().unwrap();
        write_lockfile(dir.path(), contents);
        load(Path::new("Cargo.lock"), dir.path()).unwrap().packages
    }

    fn find<'a>(packages: &'a [Package], name: &str) -> &'a Package {
        packages.iter().find(|p| p.name == name).unwrap()
    }

    #[test]
    fn packages_from_every_source_are_kept_and_only_crates_io_ones_are_registry() {
        let packages = load_packages(
            &[
                registry_entry("serde", "1.0.0"),
                git_entry("rand", "0.8.0"),
                path_entry("local-crate", "0.1.0"),
            ]
            .concat(),
        );

        assert_eq!(packages.len(), 3);
        let serde = find(&packages, "serde");
        let rand = find(&packages, "rand");
        let local = find(&packages, "local-crate");
        assert!(serde.is_registry);
        assert!(!rand.is_registry);
        assert!(!local.is_registry);
        assert!(serde.source.is_some());
        assert!(rand.source.is_some());
        assert_ne!(serde.source, rand.source);
        assert_eq!(local.source, None);
    }

    #[test]
    fn crates_io_packages_are_eligible_however_the_lockfile_spells_them() {
        let canonical = registry_entry("serde", "1.0.0");
        for contents in [
            canonical.replace("[[package]]", "[root]"),
            canonical.replace("https:", "http:"),
            canonical.replace(
                "rust-lang/crates.io-index",
                "Rust-Lang/crates.io-index.git/",
            ),
        ] {
            assert!(load_packages(&contents)[0].is_registry, "{contents}");
        }
        for contents in [
            canonical.replace("rust-lang/", "rust-lang/staging."),
            alt_registry_entry("serde", "1.0.0"),
        ] {
            assert!(!load_packages(&contents)[0].is_registry, "{contents}");
        }
    }

    #[test]
    fn dependency_resolves_with_or_without_a_version_in_the_lockfile() {
        for dep in ["b 2.0.0", "b"] {
            let packages = load_packages(
                &[
                    registry_entry_with_deps("a", "1.0.0", &[dep]),
                    registry_entry("b", "2.0.0"),
                ]
                .concat(),
            );

            let edge = &find(&packages, "a").dependencies[0];
            assert_eq!(edge.name, "b", "{dep}");
            assert_eq!(edge.version, "2.0.0", "{dep}");
            assert_eq!(edge.source, find(&packages, "b").source, "{dep}");
        }
    }

    #[test]
    fn dependency_edges_carry_the_selected_packages_resolved_source() {
        // `cargo_lock` already resolves each dependency edge to its selected
        // package's source while parsing. A root package depends, without
        // source qualification, on a crates.io package, a git package, an
        // alternate-registry package, and a path package, plus one dangling
        // versioned edge to a package absent from the lockfile.
        let packages = load_packages(
            &[
                registry_entry_with_deps(
                    "root",
                    "1.0.0",
                    &[
                        "crates-dep 1.0.0",
                        "git-dep 1.0.0",
                        "alt-dep 1.0.0",
                        "path-dep 1.0.0",
                        "missing-dep 9.9.9",
                    ],
                ),
                registry_entry("crates-dep", "1.0.0"),
                git_entry("git-dep", "1.0.0"),
                alt_registry_entry("alt-dep", "1.0.0"),
                path_entry("path-dep", "1.0.0"),
            ]
            .concat(),
        );
        let root = find(&packages, "root");
        let edge = |name: &str| root.dependencies.iter().find(|d| d.name == name).unwrap();

        assert_eq!(
            edge("crates-dep").source,
            find(&packages, "crates-dep").source
        );
        assert_eq!(edge("git-dep").source, find(&packages, "git-dep").source);
        assert_eq!(edge("alt-dep").source, find(&packages, "alt-dep").source);
        assert_eq!(edge("path-dep").source, None);
        assert_eq!(edge("missing-dep").source, None);
    }

    #[test]
    fn source_qualified_edge_keeps_its_declared_source_over_a_same_identity_path_package() {
        // A path package and a crates.io package share a name and version.
        // The dependent's edge to it is source-qualified, so it must keep
        // that declared source rather than resolving to the path package.
        let packages = load_packages(
            &[
                registry_entry_with_deps(
                    "root",
                    "1.0.0",
                    &["shared 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)"],
                ),
                registry_entry("shared", "1.0.0"),
                path_entry("shared", "1.0.0"),
            ]
            .concat(),
        );
        let registry_shared = packages
            .iter()
            .find(|p| p.name == "shared" && p.source.is_some())
            .unwrap();

        assert_eq!(
            find(&packages, "root").dependencies[0].source,
            registry_shared.source
        );
    }

    #[test]
    fn dependency_edges_stay_separate_across_same_name_version_packages_from_different_sources() {
        // `Cargo.lock` is Cargo-generated for a workspace with a crates.io, a
        // git and a path `anyhow 1.0.102`. Only the directory of the git URL
        // was edited (to `file:///fixture/`) because the original is a
        // machine-specific path.
        let fixture = Path::new("tests/fixtures/duplicate_sources/Cargo.lock");
        let packages = load(fixture, Path::new(env!("CARGO_MANIFEST_DIR")))
            .unwrap()
            .packages;

        let registry = Some("registry+https://github.com/rust-lang/crates.io-index");
        let sources: Vec<_> = packages
            .iter()
            .filter(|p| p.name == "anyhow")
            .map(|p| p.source.as_deref())
            .collect();
        assert_eq!(sources.len(), 3);
        assert!(sources.contains(&None));
        assert!(sources.contains(&registry));
        assert!(
            sources
                .iter()
                .any(|s| s.is_some_and(|s| s.starts_with("git+")))
        );

        let edge_sources = |name| {
            find(&packages, name)
                .dependencies
                .iter()
                .map(|d| d.source.as_deref())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            edge_sources("app"),
            [registry, Some("git+file:///fixture/gitsrc")]
        );
        assert_eq!(edge_sources("other"), [None]);
    }

    #[test]
    fn path_outside_working_directory_is_rejected() {
        let outside = tempdir().unwrap();
        let working_dir = tempdir().unwrap();
        write_lockfile(outside.path(), &registry_entry("serde", "1.0.0"));

        let result = load(&outside.path().join("Cargo.lock"), working_dir.path());

        assert!(result.is_err());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escaping_working_directory_is_rejected() {
        let outside = tempdir().unwrap();
        let working_dir = tempdir().unwrap();
        write_lockfile(outside.path(), &registry_entry("serde", "1.0.0"));

        let link_path = working_dir.path().join("Cargo.lock");
        std::os::unix::fs::symlink(outside.path().join("Cargo.lock"), &link_path).unwrap();

        let result = load(Path::new("Cargo.lock"), working_dir.path());

        assert!(result.is_err());
    }

    #[test]
    fn lockfile_without_packages_is_rejected() {
        for contents in ["", LOCKFILE_HEADER] {
            let dir = tempdir().unwrap();
            std::fs::write(dir.path().join("Cargo.lock"), contents).unwrap();

            let error = load(Path::new("Cargo.lock"), dir.path()).err().unwrap();
            assert!(error.to_string().contains("no packages"), "{error}");
        }
    }

    #[test]
    fn control_characters_in_names_and_sources_are_rejected() {
        let git = "[[package]]\nname = \"a\"\nversion = \"1.0.0\"\nsource = \"git+https://example.com/a?branch=%0A#abc\"\n";
        for contents in [
            registry_entry("serde#\\n", "1.0.0"),
            registry_entry("serde#\\u001b[2K", "1.0.0"),
            git.to_string(),
        ] {
            let dir = tempdir().unwrap();
            write_lockfile(dir.path(), &contents);

            let error = load(Path::new("Cargo.lock"), dir.path()).err().unwrap();
            assert!(error.to_string().contains("control character"), "{error}");
        }
    }

    #[test]
    fn directory_given_where_a_file_is_expected_is_rejected() {
        let working_dir = tempdir().unwrap();
        std::fs::create_dir(working_dir.path().join("Cargo.lock")).unwrap();

        let result = load(Path::new("Cargo.lock"), working_dir.path());

        let error = result.err().unwrap().to_string();
        assert!(error.contains("is not a regular file"), "{error}");
    }
}
