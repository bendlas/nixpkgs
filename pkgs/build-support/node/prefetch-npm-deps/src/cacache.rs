use crate::lock::FileLock;
use anyhow::anyhow;
use data_encoding::BASE64;
use digest::{Digest, Update};
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::{Sha256, Sha512};
use std::{
    fmt::Write as FmtWrite,
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;
use url::Url;

#[allow(clippy::struct_field_names)]
#[derive(Serialize, Deserialize)]
pub(super) struct Key {
    pub(super) key: String,
    pub(super) integrity: String,
    pub(super) time: u8,
    pub(super) size: usize,
    pub(super) metadata: Metadata,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Metadata {
    pub(super) url: Url,
    #[serde(rename = "reqHeaders", skip_serializing_if = "Option::is_none")]
    pub(super) req_headers: Option<ReqHeaders>,
    pub(super) options: Options,
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
pub struct ReqHeaders {
    pub accept: String,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Options {
    pub(super) compress: bool,
}

/// A local npm cache in cacache's on-disk format.
///
/// Concurrency is handled entirely with [`flock(2)`](crate::lock), so rayon threads and
/// separately spawned `prefetch-npm-deps` processes sharing one output directory behave
/// identically and serialise against each other:
///
/// * `content-v2/…` is content addressed and immutable, so it needs no lock. Writes are
///   atomic (temp file + `rename(2)`), so a reader either sees no file or a complete one.
/// * `index-v5/…/` bucket files are read-modified-written via `rename(2)`, which would
///   drop a lock held on the old inode, so the *containing directory* is locked instead.
/// * `tmp/…` holds one claim file per cache key. Holding its lock means "I am fetching
///   this key", which lets a peer wait for the result instead of downloading it twice.
///   `tmp/` is cacache's own scratch convention (`cacache.verify()` removes it).
pub struct Cache {
    path: PathBuf,
}

fn push_hash_segments(path: &mut PathBuf, hash: &str) {
    path.push(&hash[0..2]);
    path.push(&hash[2..4]);
    path.push(&hash[4..]);
}

fn hex_string(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut out, n| {
        let _ = write!(out, "{n:02x}");
        out
    })
}

/// Compare two `req_headers` values for equivalence (both None, or both Some with same accept).
fn req_headers_match(a: &Option<ReqHeaders>, b: &Option<ReqHeaders>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.accept == b.accept,
        _ => false,
    }
}

impl Cache {
    pub fn new(path: PathBuf) -> Cache {
        Cache { path }
    }

    /// Create the cache directory structure.
    ///
    /// `tmp/` is deliberately not created here: every directory in the output
    /// contributes to the hash of the resulting derivation, and an empty `tmp/` would
    /// invalidate every existing `npmDepsHash`. It is created on demand instead and
    /// removed again by [`Cache::cleanup`].
    pub fn init(&self) -> anyhow::Result<()> {
        fs::create_dir_all(self.path.join("content-v2"))?;
        fs::create_dir_all(self.path.join("index-v5"))?;

        Ok(())
    }

    /// Remove the temporary claim directory, folding away directories we created.
    pub fn cleanup(&self) {
        let tmp = self.path.join("tmp");

        let _ = fs::remove_file(&tmp);
        let _ = fs::remove_dir(&tmp);
    }

    /// Compute the index-v5 bucket file path for a given cache key.
    fn index_path(&self, key: &str) -> PathBuf {
        let mut p = self.path.join("index-v5");
        push_hash_segments(&mut p, &hex_string(&Sha256::new().chain(key).finalize()));
        p
    }

    /// Compute the path of the claim file guarding a given cache key.
    fn claim_path(&self, key: &str) -> PathBuf {
        let mut p = self.path.join("tmp");
        p.push(hex_string(&Sha256::new().chain(key).finalize()));
        p
    }

    /// Take (waiting if necessary) the exclusive claim on `key`.
    ///
    /// The returned [`Claim`] must be dropped only after the cache has been updated, so
    /// that a peer which acquires the claim afterwards finds the entry and can skip its
    /// own download.
    pub fn claim(&self, key: &str) -> anyhow::Result<Claim> {
        let path = self.claim_path(key);

        fs::create_dir_all(self.path.join("tmp"))?;

        loop {
            let lock = FileLock::create(&path)?;

            // A peer may have renamed the claimed file into place while we were waiting
            // on its inode, in which case this descriptor no longer names the current
            // claim file and excludes nobody. Start over on the fresh file.
            if lock.still_owns_path() {
                return Ok(Claim { _lock: lock, path });
            }
        }
    }

    /// Read all index entries for a given key from its bucket file.
    ///
    /// Returns an empty vec if the bucket file does not exist yet. Safe to call without
    /// holding any lock: bucket files are only ever replaced atomically.
    pub(super) fn read_index(&self, key: &str) -> anyhow::Result<Vec<Key>> {
        let index_path = self.index_path(key);
        let content = match fs::read_to_string(&index_path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };

        let mut entries = Vec::new();
        for line in content.lines() {
            if line.is_empty() {
                continue;
            }
            let json_part = line
                .split_once('\t')
                .map(|(_, json)| json)
                .ok_or_else(|| anyhow!("invalid cache index entry: missing tab separator"))?;
            let entry: Key = serde_json::from_str(json_part)?;
            if entry.key == key {
                entries.push(entry);
            }
        }
        Ok(entries)
    }

    /// Check whether an entry for `key` exists in the cache.
    ///
    /// If `integrity` is `Some`, only returns true if an entry with that exact
    /// integrity string exists. If `integrity` is `None`, returns true if any
    /// entry for the key exists (used for git deps where integrity is computed
    /// from the tarball data).
    pub fn has(&self, key: &str, integrity: Option<&str>) -> bool {
        match self.read_index(key) {
            Ok(entries) => entries
                .iter()
                .any(|e| integrity.map_or(true, |i| e.integrity == i)),
            Err(_) => false,
        }
    }

    /// Check whether an entry for `key` with a specific `accept` header exists.
    ///
    /// Used for packuments, which are cached under the same key but with
    /// different `req_headers.accept` values (corgi vs full doc).
    pub fn has_with_headers(&self, key: &str, accept: &str) -> bool {
        match self.read_index(key) {
            Ok(entries) => entries
                .iter()
                .any(|e| e.metadata.req_headers.as_ref().is_some_and(|h| h.accept == accept)),
            Err(_) => false,
        }
    }

    /// Write `data` into `path` atomically, creating parent directories as needed.
    fn write_content(&self, content_path: &Path, data: &[u8]) -> anyhow::Result<()> {
        fs::create_dir_all(content_path.parent().unwrap())?;

        let mut tmp = NamedTempFile::new_in(content_path.parent().unwrap())?;
        tmp.write_all(data)?;
        tmp.as_file().sync_all()?;
        tmp.persist(content_path)
            .map_err(|e| anyhow!("failed to persist content file: {e}"))?;

        Ok(())
    }

    /// Insert an entry for `key` into the cache, fetching `content` if it is missing.
    ///
    /// Claiming `key` first means concurrent fetchers of the same key download it once:
    /// whoever loses the race re-checks the cache and finds the winner's entry. A tarball
    /// whose `integrity` is already known is skipped before and after claiming, so the
    /// common case of a warm cache costs one index read and never touches `content`.
    pub fn put(
        &self,
        key: String,
        url: Url,
        integrity: Option<String>,
        req_headers: Option<ReqHeaders>,
        content: impl FnOnce() -> anyhow::Result<Vec<u8>>,
    ) -> anyhow::Result<()> {
        // `has` can't be used here: packuments are stored once per `accept` header under
        // the same key, and callers only know which variants they still need.
        let done = |algo: &str, hash: &[u8]| {
            let entries = self.read_index(&key).unwrap_or_default();

            entries.iter().any(|e| {
                e.metadata.req_headers == req_headers
                    && e.integrity == format!("{algo}-{}", BASE64.encode(hash))
            })
        };

        let claim = self.claim(&key)?;

        // A peer may have finished the same entry while we were waiting for the claim.
        if let Some(integrity) = &integrity {
            let (algo, hash) = integrity
                .split_once('-')
                .expect("hash should be SRI format");

            if done(algo, &BASE64.decode(hash.as_bytes())?) {
                return Ok(());
            }
        }

        let data = content()?;

        let (algo, hash, integrity) = if let Some(integrity) = integrity {
            let (algo, hash) = integrity
                .split_once('-')
                .expect("hash should be SRI format");

            (algo.to_string(), BASE64.decode(hash.as_bytes())?, integrity)
        } else {
            let hash = Sha512::new().chain(&data).finalize();

            (
                String::from("sha512"),
                hash.to_vec(),
                format!("sha512-{}", BASE64.encode(&hash)),
            )
        };

        if done(&algo, &hash) {
            return Ok(());
        }

        // --- Content write (idempotent, content-addressed, no lock needed) ---
        let content_path = {
            let mut p = self.path.join("content-v2");

            p.push(algo);

            push_hash_segments(&mut p, &hex_string(&hash));

            p
        };

        self.write_content(&content_path, &data)?;

        // --- Index write (upsert: read-modify-write with atomic rename) ---
        let index_path = self.index_path(&key);

        fs::create_dir_all(index_path.parent().unwrap())?;

        let key_struct = Key {
            key: key.clone(),
            integrity,
            time: 0,
            size: data.len(),
            metadata: Metadata {
                url,
                req_headers,
                options: Options { compress: true },
            },
        };
        let serialized = serde_json::to_string(&key_struct)?;
        let new_line = format!(
            "{:x}\t{serialized}",
            Sha1::new().chain(&serialized).finalize()
        );

        {
            // Serialise bucket updates across threads and processes. The bucket file
            // itself can't be locked because it is replaced by `rename(2)` below.
            let _bucket = FileLock::create(&index_path.with_extension(""))?;

            // Read existing bucket content (may not exist yet).
            let existing = fs::read_to_string(&index_path).unwrap_or_default();

            // Rebuild: keep all lines except those matching (key, req_headers),
            // then append our single new line.
            // cacache format uses newline as entry separator (see cacache entry-index.js).
            // First entry has no leading newline; subsequent entries are \n-separated.
            let mut new_content = String::new();
            let mut first = true;
            for line in existing.lines() {
                if line.is_empty() {
                    continue;
                }
                let json_part = match line.split_once('\t') {
                    Some((_, json)) => json,
                    None => continue, // skip malformed lines
                };
                let entry: Key = match serde_json::from_str(json_part) {
                    Ok(e) => e,
                    Err(_) => continue, // skip malformed lines
                };
                // Drop entries with same key AND same req_headers (upsert).
                if entry.key == key
                    && req_headers_match(
                        &entry.metadata.req_headers,
                        &key_struct.metadata.req_headers,
                    )
                {
                    continue;
                }
                if !first {
                    new_content.push('\n');
                }
                new_content.push_str(line);
                first = false;
            }
            if !first {
                new_content.push('\n');
            }
            new_content.push_str(&new_line);

            // Atomic write: temp file in same dir, then rename.
            let dir = index_path.parent().unwrap();
            let mut tmp = NamedTempFile::new_in(dir)?;
            tmp.write_all(new_content.as_bytes())?;
            tmp.as_file().sync_all()?;
            tmp.persist(&index_path)
                .map_err(|e| anyhow!("failed to persist index file: {e}"))?;
        }

        claim.release()?;

        Ok(())
    }
}

/// An exclusive claim on one cache key, held for as long as the [`Claim`] lives.
pub struct Claim {
    /// Held for its side effect only: dropping it releases the claim.
    _lock: FileLock,
    path: PathBuf,
}

impl Claim {
    /// Delete the claim file and release the claim.
    pub fn release(self) -> anyhow::Result<()> {
        Ok(self.delete()?)
    }

    fn delete(&self) -> std::io::Result<()> {
        match fs::remove_file(&self.path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            res => res,
        }
    }
}

impl Drop for Claim {
    /// Make sure a failed or panicking fetch doesn't leave a stale claim file behind.
    fn drop(&mut self) {
        let _ = self.delete();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn make_cache() -> (tempfile::TempDir, Cache) {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().join("_cacache"));
        cache.init().unwrap();
        (dir, cache)
    }

    fn data(bytes: &'static [u8]) -> impl Fn() -> anyhow::Result<Vec<u8>> {
        move || Ok(bytes.to_vec())
    }

    #[test]
    fn put_same_key_twice_has_one_entry() {
        let (_dir, cache) = make_cache();
        let url = Url::parse("https://example.com/foo.tgz").unwrap();
        let key = String::from("make-fetch-happen:request-cache:https://example.com/foo.tgz");

        cache
            .put(
                key.clone(),
                url.clone(),
                Some("sha512-aaaa".into()),
                None,
                data(b"data1"),
            )
            .unwrap();
        cache
            .put(
                key.clone(),
                url,
                Some("sha512-aaaa".into()),
                None,
                data(b"data1"),
            )
            .unwrap();

        let entries = cache.read_index(&key).unwrap();
        assert_eq!(entries.len(), 1, "duplicate put should result in one entry");
    }

    #[test]
    fn put_different_headers_both_present() {
        let (_dir, cache) = make_cache();
        let url = Url::parse("https://registry.npmjs.org/foo").unwrap();
        let key = String::from("make-fetch-happen:request-cache:https://registry.npmjs.org/foo");

        cache
            .put(
                key.clone(),
                url.clone(),
                None,
                Some(ReqHeaders {
                    accept: "corgi".into(),
                }),
                data(b"data"),
            )
            .unwrap();
        cache
            .put(
                key.clone(),
                url,
                None,
                Some(ReqHeaders {
                    accept: "full".into(),
                }),
                data(b"data"),
            )
            .unwrap();

        let entries = cache.read_index(&key).unwrap();
        assert_eq!(
            entries.len(),
            2,
            "different req_headers should coexist under same key"
        );
    }

    #[test]
    fn has_returns_correct() {
        let (_dir, cache) = make_cache();
        let url = Url::parse("https://example.com/foo.tgz").unwrap();
        let key = String::from("make-fetch-happen:request-cache:https://example.com/foo.tgz");

        assert!(!cache.has(&key, Some("sha512-aaaa")));
        assert!(!cache.has(&key, None));

        cache
            .put(
                key.clone(),
                url,
                Some("sha512-aaaa".into()),
                None,
                data(b"data"),
            )
            .unwrap();

        assert!(cache.has(&key, Some("sha512-aaaa")));
        assert!(cache.has(&key, None));
        assert!(!cache.has(&key, Some("sha512-bbbb")));
    }

    #[test]
    fn has_with_headers_returns_correct() {
        let (_dir, cache) = make_cache();
        let url = Url::parse("https://registry.npmjs.org/foo").unwrap();
        let key = String::from("make-fetch-happen:request-cache:https://registry.npmjs.org/foo");

        assert!(!cache.has_with_headers(&key, "corgi"));
        assert!(!cache.has_with_headers(&key, "full"));

        cache
            .put(
                key.clone(),
                url,
                None,
                Some(ReqHeaders {
                    accept: "corgi".into(),
                }),
                data(b"data"),
            )
            .unwrap();

        assert!(cache.has_with_headers(&key, "corgi"));
        assert!(!cache.has_with_headers(&key, "full"));
    }

    #[test]
    fn two_different_keys_both_survive() {
        let (_dir, cache) = make_cache();
        let url1 = Url::parse("https://example.com/foo.tgz").unwrap();
        let url2 = Url::parse("https://example.com/bar.tgz").unwrap();
        let key1 = String::from("make-fetch-happen:request-cache:https://example.com/foo.tgz");
        let key2 = String::from("make-fetch-happen:request-cache:https://example.com/bar.tgz");

        cache
            .put(
                key1.clone(),
                url1,
                Some("sha512-aaaa".into()),
                None,
                data(b"data1"),
            )
            .unwrap();
        cache
            .put(
                key2.clone(),
                url2,
                Some("sha512-bbbb".into()),
                None,
                data(b"data2"),
            )
            .unwrap();

        assert!(cache.has(&key1, Some("sha512-aaaa")));
        assert!(cache.has(&key2, Some("sha512-bbbb")));
    }

    #[test]
    fn put_replaces_stale_entry() {
        // Putting with different integrity for the same key should replace, not duplicate.
        let (_dir, cache) = make_cache();
        let url = Url::parse("https://example.com/foo.tgz").unwrap();
        let key = String::from("make-fetch-happen:request-cache:https://example.com/foo.tgz");

        cache
            .put(
                key.clone(),
                url.clone(),
                Some("sha512-aaaa".into()),
                None,
                data(b"data1"),
            )
            .unwrap();
        cache
            .put(
                key.clone(),
                url,
                Some("sha512-bbbb".into()),
                None,
                data(b"data2"),
            )
            .unwrap();

        let entries = cache.read_index(&key).unwrap();
        assert_eq!(entries.len(), 1, "upsert should replace, not duplicate");
        assert_eq!(entries[0].integrity, "sha512-bbbb");
    }

    #[test]
    fn concurrent_puts_fetch_once() {
        let (_dir, cache) = make_cache();
        let url = Url::parse("https://example.com/foo.tgz").unwrap();
        let key = String::from("make-fetch-happen:request-cache:https://example.com/foo.tgz");
        let fetches = AtomicUsize::new(0);

        std::thread::scope(|scope| {
            for _ in 0..16 {
                scope.spawn(|| {
                    cache
                        .put(
                            key.clone(),
                            url.clone(),
                            Some("sha512-aaaa".into()),
                            None,
                            || {
                                fetches.fetch_add(1, Ordering::SeqCst);
                                std::thread::sleep(std::time::Duration::from_millis(50));
                                Ok(b"data".to_vec())
                            },
                        )
                        .unwrap();
                });
            }
        });

        assert_eq!(fetches.load(Ordering::SeqCst), 1, "one thread should fetch");
        assert_eq!(cache.read_index(&key).unwrap().len(), 1);
    }

    #[test]
    fn concurrent_puts_to_one_bucket_keep_every_key() {
        let (_dir, cache) = make_cache();
        let url = Url::parse("https://example.com/foo.tgz").unwrap();
        // 64 keys landing in the same bucket is not guaranteed by construction, so the
        // test instead checks the general invariant: no entry is lost by concurrent
        // read-modify-write.
        let keys = (0..64)
            .map(|n| format!("make-fetch-happen:request-cache:https://example.com/{n}.tgz"))
            .collect::<Vec<_>>();

        std::thread::scope(|scope| {
            for key in keys.iter() {
                let url = url.clone();
                scope.spawn(|| {
                    cache
                        .put(
                            key.clone(),
                            url,
                            Some("sha512-aaaa".into()),
                            None,
                            data(b"data"),
                        )
                        .unwrap();
                });
            }
        });

        for key in keys.iter() {
            assert!(cache.has(key, Some("sha512-aaaa")), "{key} went missing");
        }
    }

    #[test]
    fn claims_exclude_each_other() {
        let (_dir, cache) = make_cache();
        let key = "make-fetch-happen:request-cache:https://example.com/foo.tgz";

        let claim = cache.claim(key).unwrap();
        claim.release().unwrap();

        let claim = cache.claim(key).unwrap();
        std::fs::rename(
            cache.claim_path(key),
            cache.claim_path(key).with_extension("moved"),
        )
        .unwrap();
        drop(claim);

        // A renamed-away claim file must not be adopted by the next claimant.
        let claim = cache.claim(key).unwrap();
        assert!(claim._lock.still_owns_path());
    }

    #[test]
    fn claims_and_cache_dirs_are_invisible_after_cleanup() {
        let (dir, cache) = make_cache();

        cache
            .put(
                String::from("make-fetch-happen:request-cache:https://example.com/foo.tgz"),
                Url::parse("https://example.com/foo.tgz").unwrap(),
                Some("sha512-aaaa".into()),
                None,
                data(b"data"),
            )
            .unwrap();

        cache.cleanup();

        let mut entries = std::fs::read_dir(dir.path().join("_cacache"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect::<Vec<_>>();
        entries.sort();

        assert_eq!(
            entries,
            ["content-v2", "index-v5"],
            "only the directories npm expects may remain"
        );
    }
}
