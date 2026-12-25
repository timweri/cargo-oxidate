# cargo-oxidate

Flag crates.io releases in `Cargo.lock` that are too new or too old.
The check covers direct and transitive dependencies. It skips Git, path and alternate registry dependencies.

## Quick start

From your workspace root, flag releases younger than 14 days or older than 730 days.

```sh
cargo install cargo-oxidate --locked
cargo oxidate --min-age-days 14 --max-age-days 730
```

Use either limit or both. A two-day-old release fails this check.

```text
widget@1.2.3: Below minimum age 14 days (published 2026-12-13, 2 days old)
```

## Results

| Exit | Meaning |
| --- | --- |
| `0` | No violations |
| `1` | A release falls outside the age limits or has a missing publish date |
| `2` | Invalid input or an incomplete check |

`--exclude-missing` skips confirmed missing dates. Failed publish date lookups still cause exit code `2`.

`--format json` writes one JSON report to stdout (schema v2). Diagnostics go to stderr.

## GitHub Actions

Add this step after checkout or see the [full workflow](https://github.com/timweri/cargo-oxidate/blob/main/examples/usage.yml).

```yaml
- uses: timweri/cargo-oxidate@v0.3.1
  with:
    min-age-days: 14
    max-age-days: 730
```

The Action caches responses by default. Set [`cache-responses`](https://github.com/timweri/cargo-oxidate/blob/main/action.yml) to `false` to opt out.

## Suggest downgrades

```sh
cargo oxidate --min-age-days 14 --max-age-days 730 --suggest-fix
```

For each release that’s too new, `--suggest-fix` looks for the newest eligible downgrade.
It prints a command when it finds one and leaves `Cargo.lock` unchanged.

```text
cargo update -p widget@1.2.3 --precise 1.2.2
```

Review and run the commands in order from the same directory. Cargo may reject a suggestion.
Rerun the check and your tests afterward.

<details>
<summary>Workspace and dependency rules</summary>

Use the workspace root’s `Cargo.lock`. Snapshots and stale member copies get age checks only.
For a standalone lockfile, restore its matching `Cargo.toml` before applying updates.

Suggestions respect age limits and verifiable requirements, including target-specific
and optional local requirements. Optional registry dependencies appear as unverified
when the tool cannot confirm they are active.

</details>

## Caching

Publish dates come from the crates.io index. The CLI asks the crates.io API only when the index has no
date, one request per second. Caching speeds up repeat checks.

```sh
cargo oxidate --min-age-days 14 --max-age-days 730 --cache-path .cache/oxidate.json
```

You can also set `CARGO_OXIDATE_CACHE_PATH`. Use a regular file.
Publish dates stay cached indefinitely. Version listings expire after 24 hours by default.

## CLI reference

Use `--exempt foo,bar` to skip packages by name. See `cargo oxidate --help` for all flags.

| Option | Range | Default |
| --- | --- | --- |
| `--min-age-days`, `--max-age-days` | 0–100,000 days, minimum ≤ maximum | None |
| `--timeout` | 1–86,400 seconds | 10 |
| `--cache-max-age-hours` | 0–10,000,000 hours | 24 |

[MIT license](https://github.com/timweri/cargo-oxidate/blob/main/LICENSE)
