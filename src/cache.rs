use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{BufWriter, ErrorKind};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

use crate::api::{CrateVersionInfo, IndexRecord};

const CACHE_VERSION: u32 = 1;

#[derive(Serialize, Deserialize, Default)]
struct CacheData {
    version: u32,
    publish_dates: HashMap<String, DateTime<Utc>>,
    all_versions: HashMap<String, AllVersionsEntry>,
    #[serde(default)]
    index_records: HashMap<String, IndexRecordsEntry>,
}

#[derive(Serialize, Deserialize)]
struct AllVersionsEntry {
    fetched_at: DateTime<Utc>,
    versions: Vec<CrateVersionInfo>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct IndexRecordsEntry {
    fetched_at: DateTime<Utc>,
    pub records: Vec<IndexRecord>,
    // A live response is authoritative until this process exits, even at zero TTL.
    #[serde(skip)]
    pub fetched_this_run: bool,
}

pub struct ResponseCache {
    file: Option<CacheFile>,
    data: CacheData,
    dirty: bool,
    load_warning: Option<CacheWarning>,
}

/// Only a missing file or a supported cache can be written.
struct CacheFile {
    path: PathBuf,
    original: Option<String>,
}

/// A cache failure that does not stop the dependency check.
#[derive(Debug)]
pub struct CacheWarning {
    pub path: PathBuf,
    pub message: String,
}

impl CacheFile {
    fn read(path: &Path) -> Result<Option<(CacheData, String)>> {
        match fs::metadata(path) {
            Ok(metadata) => anyhow::ensure!(
                metadata.is_file(),
                "Could not read cache: expected a regular file"
            ),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).context("Could not read cache"),
        }
        let original = fs::read_to_string(path).context("Could not read cache")?;
        let data: CacheData = serde_json::from_str(&original).context("Could not read cache")?;
        anyhow::ensure!(
            data.version == CACHE_VERSION,
            "Cache version {} is unsupported",
            data.version
        );
        Ok(Some((data, original)))
    }

    fn write(&self, data: &CacheData) -> Result<()> {
        let parent = self.path.parent().unwrap_or(Path::new("."));
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create cache directory: {}", parent.display()))?;

        let mut writer = BufWriter::new(NamedTempFile::new_in(parent)?);
        serde_json::to_writer(&mut writer, data)?;
        let file = writer.into_inner()?;
        if let Some(original) = &self.original {
            anyhow::ensure!(
                fs::symlink_metadata(&self.path)?.is_file(),
                "Refusing to replace a symlink or other non-regular file"
            );
            anyhow::ensure!(
                fs::read_to_string(&self.path)? == *original,
                "The cache changed during this check"
            );
            file.persist(&self.path)?;
        } else {
            file.persist_noclobber(&self.path)?;
        }
        Ok(())
    }
}

impl ResponseCache {
    pub fn load(path: Option<&Path>) -> Self {
        let mut cache = Self {
            file: None,
            data: CacheData {
                version: CACHE_VERSION,
                ..Default::default()
            },
            dirty: false,
            load_warning: None,
        };
        let Some(path) = path else { return cache };
        let original = match CacheFile::read(path) {
            Ok(None) => None,
            Ok(Some((data, original))) => {
                cache.data = data;
                Some(original)
            }
            Err(error) => {
                cache.load_warning = Some(CacheWarning {
                    path: path.to_owned(),
                    message: format!("{error:#}. Checking without cached responses"),
                });
                return cache;
            }
        };
        cache.file = Some(CacheFile {
            path: path.to_owned(),
            original,
        });
        cache
    }

    pub fn take_load_warning(&mut self) -> Option<CacheWarning> {
        self.load_warning.take()
    }

    pub fn save(&self) -> Result<(), CacheWarning> {
        let Some(file) = &self.file else {
            return Ok(());
        };
        if !self.dirty {
            return Ok(());
        }
        file.write(&self.data).map_err(|error| CacheWarning {
            path: file.path.clone(),
            message: format!(
                "Could not save cache: {error}. This does not change the dependency check result"
            ),
        })
    }

    pub fn get_publish_date(&self, name: &str, version: &str) -> Option<DateTime<Utc>> {
        let key = format!("{name}/{version}");
        self.data.publish_dates.get(&key).copied()
    }

    pub fn set_publish_date(&mut self, name: &str, version: &str, date: DateTime<Utc>) {
        let key = format!("{name}/{version}");
        self.data.publish_dates.insert(key, date);
        self.dirty = true;
    }

    pub fn get_all_versions(&self, name: &str, max_age: Duration) -> Option<Vec<CrateVersionInfo>> {
        let entry = self.data.all_versions.get(name)?;
        (Utc::now() - entry.fetched_at <= max_age).then(|| entry.versions.clone())
    }

    pub fn set_all_versions(&mut self, name: &str, versions: Vec<CrateVersionInfo>) {
        let entry = AllVersionsEntry {
            fetched_at: Utc::now(),
            versions,
        };
        self.data.all_versions.insert(name.to_string(), entry);
        self.dirty = true;
    }

    pub fn get_index_records(&self, name: &str, max_age: Duration) -> Option<&IndexRecordsEntry> {
        let entry = self.data.index_records.get(name)?;
        (entry.fetched_this_run || Utc::now() - entry.fetched_at <= max_age).then_some(entry)
    }

    pub fn set_index_records(&mut self, name: &str, records: Vec<IndexRecord>) {
        let entry = IndexRecordsEntry {
            fetched_at: Utc::now(),
            records,
            fetched_this_run: true,
        };
        self.data.index_records.insert(name.to_string(), entry);
        self.dirty = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn sample_date() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2024-09-02T15:30:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    fn sample_version() -> CrateVersionInfo {
        CrateVersionInfo {
            num: "1.0.0".to_string(),
            created_at: sample_date(),
            yanked: false,
        }
    }

    #[test]
    fn round_trip_publish_date() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cache.json");
        let sibling = dir.path().join("cache.tmp");
        fs::write(&sibling, "other work").unwrap();

        let mut cache = ResponseCache::load(Some(&path));
        cache.set_publish_date("serde", "1.0.0", sample_date());
        cache.save().unwrap();

        let mut loaded = ResponseCache::load(Some(&path));
        assert_eq!(
            loaded.get_publish_date("serde", "1.0.0"),
            Some(sample_date())
        );
        assert_eq!(loaded.get_publish_date("serde", "9.9.9"), None);
        loaded.set_publish_date("serde", "1.0.1", sample_date());
        loaded.save().unwrap();
        let updated = ResponseCache::load(Some(&path));
        assert_eq!(
            updated.get_publish_date("serde", "1.0.1"),
            Some(sample_date())
        );
        assert_eq!(fs::read_to_string(sibling).unwrap(), "other work");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn all_versions_ttl_expiry() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cache.json");

        let mut cache = ResponseCache::load(Some(&path));
        cache.set_all_versions("serde", vec![sample_version()]);

        // Fresh entry within TTL is returned.
        assert!(
            cache
                .get_all_versions("serde", Duration::hours(1))
                .is_some()
        );

        // With TTL of 0 (or negative), the entry is considered stale.
        assert!(
            cache
                .get_all_versions("serde", Duration::seconds(-1))
                .is_none()
        );
    }

    #[test]
    fn empty_index_record_cache_entry_expires() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cache.json");
        let mut cache = ResponseCache::load(Some(&path));
        cache.set_index_records("does-not-exist", vec![]);
        cache.save().unwrap();
        let cache = ResponseCache::load(Some(&path));

        assert!(
            cache
                .get_index_records("does-not-exist", Duration::hours(1))
                .is_some_and(|entry| entry.records.is_empty())
        );
        assert!(
            cache
                .get_index_records("does-not-exist", Duration::seconds(-1))
                .is_none()
        );
    }

    #[test]
    fn unusable_file_is_preserved_after_a_warning_and_a_successful_lookup() {
        let cases = [
            (
                "Cargo.lock",
                include_str!("../tests/fixtures/duplicate_sources/Cargo.lock"),
                "Could not read cache",
            ),
            ("bad.json", "{ not valid json", "Could not read cache"),
            (
                "future.json",
                r#"{"version":99,"publish_dates":{"serde/1.0.0":"2020-01-01T00:00:00Z"},"all_versions":{}}"#,
                "Cache version 99 is unsupported",
            ),
        ];
        for (filename, contents, expected) in cases {
            let dir = tempdir().unwrap();
            let path = dir.path().join(filename);
            fs::write(&path, contents).unwrap();

            let mut cache = ResponseCache::load(Some(&path));
            assert_eq!(cache.get_publish_date("serde", "1.0.0"), None);
            let warning = cache
                .take_load_warning()
                .expect("unusable cache should produce a warning");
            assert_eq!(warning.path, path);
            assert!(warning.message.contains(expected));
            assert!(
                warning
                    .message
                    .contains("Checking without cached responses")
            );
            cache.set_publish_date("serde", "1.0.0", sample_date());
            cache.save().unwrap();
            assert_eq!(fs::read_to_string(path).unwrap(), contents);
        }
    }

    #[test]
    fn clean_save_writes_nothing() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cache.json");

        let cache = ResponseCache::load(Some(&path));
        cache.save().unwrap();

        assert!(!path.exists(), "save() must not write when cache is clean");
    }

    #[test]
    fn saving_preserves_a_file_created_or_replaced_during_the_run() {
        for existing in [false, true] {
            let dir = tempdir().unwrap();
            let path = dir.path().join("cache.json");
            if existing {
                fs::write(
                    &path,
                    r#"{"version":1,"publish_dates":{},"all_versions":{}}"#,
                )
                .unwrap();
            }
            let mut cache = ResponseCache::load(Some(&path));
            cache.set_publish_date("serde", "1.0.0", sample_date());
            fs::write(&path, "other work").unwrap();

            assert!(cache.save().is_err());
            assert_eq!(fs::read_to_string(path).unwrap(), "other work");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[cfg(unix)]
    #[test]
    fn saving_never_replaces_a_cache_symlink() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cache.json");
        let link = dir.path().join("link.json");
        let original = r#"{"version":1,"publish_dates":{},"all_versions":{}}"#;
        fs::write(&path, original).unwrap();
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let mut cache = ResponseCache::load(Some(&link));
        cache.set_publish_date("serde", "1.0.0", sample_date());

        let result = cache.save();
        assert!(link.is_symlink());
        assert_eq!(fs::read_to_string(path).unwrap(), original);
        assert_eq!(result.unwrap_err().path, link);
    }

    #[test]
    fn load_missing_file_is_empty() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("does-not-exist.json");

        let mut cache = ResponseCache::load(Some(&path));
        assert_eq!(cache.get_publish_date("serde", "1.0.0"), None);
        assert!(cache.take_load_warning().is_none());
    }

    #[test]
    fn no_path_save_is_noop() {
        let mut cache = ResponseCache::load(None);
        cache.set_publish_date("serde", "1.0.0", sample_date());
        // Should not panic or error even though there's no path.
        cache.save().unwrap();
    }

    #[test]
    fn cache_file_without_index_records_still_loads() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("cache.json");

        // A cache file as written by a release before index_records existed.
        fs::write(
            &path,
            r#"{"version":1,"publish_dates":{"serde/1.0.0":"2020-01-01T00:00:00Z"},"all_versions":{}}"#,
        )
        .unwrap();

        let cache = ResponseCache::load(Some(&path));
        assert_eq!(
            cache.get_publish_date("serde", "1.0.0"),
            Some(
                DateTime::parse_from_rfc3339("2020-01-01T00:00:00Z")
                    .unwrap()
                    .with_timezone(&Utc)
            )
        );
        assert!(
            cache
                .get_index_records("serde", Duration::hours(1))
                .is_none()
        );
    }
}
