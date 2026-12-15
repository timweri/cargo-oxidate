# cargo-oxidate

Check `Cargo.lock` for packages that are too new (supply chain risk) or too old (staleness/CVE risk).

## Installation

```sh
cargo install cargo-oxidate --locked
```

## Usage

```sh
# As a cargo subcommand
cargo oxidate --min-age-days 14 --max-age-days 730

# Direct invocation
cargo-oxidate Cargo.lock --min-age-days 14 --max-age-days 730
```

## Options

| Flag | Description |
|------|-------------|
| `--min-age-days N` | Reject packages newer than N days (supply chain security). At most 100000, and not above `--max-age-days` |
| `--max-age-days N` | Reject packages older than N days (staleness). At most 100000 |
| `--exempt pkg1,pkg2` | Packages to skip |
| `--exclude-missing` | Accept packages with unknown publish dates |
| `--timeout N` | HTTP timeout in seconds, 1–86400 (default: 10) |
| `--suggest-fix` | For "too new" violations, suggest `cargo update` commands to downgrade |
| `--include-prerelease` | Modifier for `--suggest-fix`. Consider prerelease versions as suggestion candidates. |
| `--cache-path PATH` | Enable response caching at PATH (or set `CARGO_OXIDATE_CACHE_PATH`) |
| `--cache-max-age-hours N` | Max age for cached version listings, at most 10000000 (default: 24) |
| `--quiet` | Suppress start and per-package progress messages |
| `--verbose` | Show each package as it is checked |
| `--format text\|json` | Render the final result as text (default) or JSON |

At least one of `--min-age-days` or `--max-age-days` must be specified.

## `--suggest-fix`

`--suggest-fix` prints a `cargo update --precise` command for the newest eligible downgrade of
each package that is too new. It checks dependency requirements it can verify from `Cargo.lock`
and workspace manifests. Suggested versions also satisfy `--max-age-days` when it is set.

Run the suggested commands from the directory where you ran the check. For a nested project,
the command includes `--manifest-path` pointing to the manifest beside the resolved lockfile.
Paths with spaces or shell characters use POSIX shell quoting. If the lockfile is standalone,
restore its matching `Cargo.toml` beside it before applying suggestions. A differently named
snapshot can be checked, but only the active `Cargo.lock` gets update commands.

Registry requirements come from the crates.io index. An optional registry declaration that cannot
be confirmed active is shown as unverified. Target-specific registry declarations are enforced.
For local and workspace manifests, the tool does not determine feature or target activation, so it
treats every declared requirement, including optional and target-specific ones, as mandatory.

Suggestions are best effort. The tool does not run Cargo's resolver or build your project, so Cargo
can still reject a suggested command. Apply suggestions in order, then run the command again and
run your tests.

## JSON output

`--format json` prints one JSON document with `schema_version` 2.

## Exit Codes

| Code | Meaning |
|------|---------|
| `0` | No dependency age violations |
| `1` | Dependency age violations found |
| `2` | Invalid input or incomplete required check |

## Caching

Repeat runs can reuse crates.io API responses by passing `--cache-path`:

```sh
cargo oxidate --cache-path .cache/oxidate.json --min-age-days 14
```

If an existing file cannot be read as a supported cache, the check warns and leaves it untouched.
Choose a new cache path to save responses in that case.

Per-version publish dates are cached indefinitely (they're immutable on crates.io). Per-crate version listings expire after `--cache-max-age-hours` (default 24h) so newly published versions are picked up.

To respect the crates.io API rate limit, requests are spaced one second apart, so a cold-cache run takes about one second per crate.

## GitHub Action

This tool is also available as a GitHub Action. See [examples/usage.yml](examples/usage.yml) or use it in your workflow:

```yaml
- uses: timweri/cargo-oxidate@v0.3.0
  with:
    min-age-days: 14
    max-age-days: 730
    cache-responses: true  # default; set to 'false' to disable
```

When `cache-responses` is enabled (the default), the action caches crates.io responses using the selected `Cargo.lock` hash. Its compiled binary is cached separately by the referenced cargo-oxidate action version, so dependency changes in the consuming repository do not trigger a rebuild of this tool.

## License

MIT
