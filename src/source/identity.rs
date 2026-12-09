//! Who "me" is at each source, cached on disk so not every `rq` run has to ask again.
//!
//! Entries are keyed by a SHA-256 of the source's URL and token, so switching tokens (or
//! instances) never reuses another identity and the token itself is never written out. They
//! expire after `TTL`, which bounds how long a newly joined Phabricator group goes unnoticed.
//! It's only a cache: a missing, unreadable or corrupt file just means looking the identity up
//! again, and concurrent `rq` runs racing to write it at worst repeat a lookup.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

const TTL: chrono::TimeDelta = chrono::TimeDelta::days(1);

#[derive(Serialize, Deserialize)]
struct Entry {
    fetched: chrono::DateTime<chrono::Utc>,
    value: serde_json::Value,
}

/// The on-disk cache, or a no-op one (`path: None`) for tests and callers that don't persist.
#[derive(Debug, Clone, Default)]
pub struct IdentityCache {
    path: Option<PathBuf>,
}

impl IdentityCache {
    pub fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    /// The cached identity for `url` + `token`, or `lookup`'s answer (then cached).
    pub async fn get_or_lookup<T, F>(&self, url: &str, token: Option<&str>, lookup: F) -> Result<T>
    where
        T: Serialize + DeserializeOwned,
        F: Future<Output = Result<T>>,
    {
        let key = cache_key(url, token);
        if let Some(path) = &self.path
            && let Some(value) = load(path)
                .ok()
                .and_then(|mut entries| entries.remove(&key))
                .filter(|e| chrono::Utc::now() - e.fetched < TTL)
                .and_then(|e| serde_json::from_value(e.value).ok())
        {
            return Ok(value);
        }
        let value = lookup.await?;
        if let Some(path) = &self.path
            && let Err(e) = store(path, &key, &value)
        {
            tracing::warn!("caching identity in {}: {e:#}", path.display());
        }
        Ok(value)
    }
}

fn cache_key(url: &str, token: Option<&str>) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(url.as_bytes());
    ctx.update(b"\0");
    ctx.update(token.unwrap_or_default().as_bytes());
    ctx.finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn load(path: &Path) -> Result<BTreeMap<String, Entry>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// Atomic write: temp file in the same directory, then rename over the target. Expired entries
/// are dropped on the way.
fn store<T: Serialize>(path: &Path, key: &str, value: &T) -> Result<()> {
    let mut entries = load(path).unwrap_or_default();
    let now = chrono::Utc::now();
    entries.retain(|_, e| now - e.fetched < TTL);
    entries.insert(
        key.to_string(),
        Entry {
            fetched: now,
            value: serde_json::to_value(value)?,
        },
    );
    let dir = path.parent().context("identity cache has no parent dir")?;
    std::fs::create_dir_all(dir)?;
    let tmp = tempfile::NamedTempFile::new_in(dir)?;
    std::fs::write(tmp.path(), serde_json::to_string_pretty(&entries)?)?;
    tmp.persist(path)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_cached_identity_is_reused_per_url_and_token() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = IdentityCache::new(tmp.path().join("identity.json"));
        let first: String = cache
            .get_or_lookup("u", Some("t"), async { Ok("me".to_string()) })
            .await
            .unwrap();
        let again: String = cache
            .get_or_lookup("u", Some("t"), async { panic!("should be cached") })
            .await
            .unwrap();
        let other_token: String = cache
            .get_or_lookup("u", Some("t2"), async { Ok("someone".to_string()) })
            .await
            .unwrap();
        assert_eq!((first.as_str(), again.as_str()), ("me", "me"));
        assert_eq!(other_token, "someone");
        let text = std::fs::read_to_string(tmp.path().join("identity.json")).unwrap();
        assert!(
            !text.contains("\"t\""),
            "the token itself must not be written"
        );
    }

    #[tokio::test]
    async fn an_expired_identity_is_looked_up_again() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("identity.json");
        let stale = BTreeMap::from([(
            cache_key("u", None),
            Entry {
                fetched: chrono::Utc::now() - TTL - chrono::TimeDelta::minutes(1),
                value: serde_json::json!("old"),
            },
        )]);
        std::fs::write(&path, serde_json::to_string(&stale).unwrap()).unwrap();
        let cache = IdentityCache::new(path);
        let value: String = cache
            .get_or_lookup("u", None, async { Ok("new".to_string()) })
            .await
            .unwrap();
        assert_eq!(value, "new");
    }
}
