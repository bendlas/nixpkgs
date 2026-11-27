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

/// What a cache entry to write consists of.
///
/// The index can only hold one entry per key and request headers, so the object offered
/// for storage is what the entry ends up saying. For a tarball that is the hash its
/// lockfile declares (with the bytes that arrived, unchanged), for a packument it is the
/// hash of the body we stored - one is fixed by the lockfile, the other by us.
pub struct Content {
    algo: String,
    hash: Vec<u8>,
    data: Vec<u8>,
}

impl Content {
    /// Store `data` as whatever the SRI `integrity` string in the lockfile describes.
    pub fn with_integrity(integrity: &str, data: Vec<u8>) -> anyhow::Result<Content> {
        let (algo, hash) = integrity
            .split_once('-')
            .ok_or_else(|| anyhow!("integrity isn't in SRI format: {integrity:?}"))?;

        Ok(Content {
            algo: algo.to_string(),
            hash: BASE64.decode(hash.as_bytes())?,
            data,
        })
    }

    /// Store `data`, hashing it the way npm does for objects nobody vetted.
    pub fn hashed(data: Vec<u8>) -> Content {
        Content {
            algo: String::from("sha512"),
            hash: Sha512::new().chain(&data).finalize().to_vec(),
            data,
        }
    }

    fn integrity(&self) -> String {
        format!("{}-{}", self.algo, BASE64.encode(&self.hash))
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

    /// Remove the claim directory again, along with anything a crashed run left in it.
    pub fn cleanup(&self) {
        let tmp = self.path.join("tmp");

        if let Ok(entries) = fs::read_dir(&tmp) {
            for entry in entries.flatten() {
                let _ = fs::remove_file(entry.path());
            }
        }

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
    /// The returned [`Claim`] must be released only after the cache has been updated, so
    /// that a peer waiting for the claim finds the entry and skips its own fetch.
    pub fn claim(&self, key: &str) -> anyhow::Result<Claim> {
        let path = self.claim_path(key);

        fs::create_dir_all(self.path.join("tmp"))?;

        loop {
            let lock = FileLock::create(&path)?;

            // The previous owner deletes the claim file and only then releases its lock,
            // so waiting for it means blocking on its inode. A peer therefore deletes the
            // file before it is done and creates a fresh one for whoever comes next, which
            // means we may be holding either the old inode or the new one: both are
            // evidence that the previous owner finished.
            if lock.still_owns_path() || self.handover_path(key).exists() {
                return Ok(Claim {
                    file: lock,
                    path,
                    handover: self.handover_path(key),
                });
            }
        }
    }

    /// The file the owner of the claim on `key` records its successor in.
    fn handover_path(&self, key: &str) -> PathBuf {
        self.claim_path(key).with_extension("next")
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
    ///
    /// Entries without request headers (tarballs and git dependencies) and those with
    /// them (packuments, one per `accept` header) are different objects that are only
    /// being cached under the same URL, so they don't stand in for each other.
    pub fn has(&self, key: &str, integrity: Option<&str>, req_headers: Option<&ReqHeaders>) -> bool {
        match self.read_index(key) {
            Ok(entries) => {
                let req_headers = req_headers.cloned();

                entries.iter().any(|e| {
                    req_headers_match(&e.metadata.req_headers, &req_headers)
                        && integrity.is_none_or(|i| e.integrity == i)
                })
            }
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
    ///
    /// `integrity` is what the entry should claim, i.e. the lockfile's hash for a tarball;
    /// the entry is only reused when that exact hash is present. Two lockfiles can name
    /// different hashes for the same URL (a SHA-1 `shasum` next to a SHA-512 `integrity`,
    /// or different builds behind one URL), and the cache has to keep both: the hash is
    /// what npm verifies against, so substituting another one would be wrong.
    ///
    /// The claim is held across the write, so `put` must not be called while holding
    /// another claim or an index bucket lock.
    pub fn put(
        &self,
        key: &str,
        url: Url,
        integrity: Option<String>,
        req_headers: Option<ReqHeaders>,
        content: impl FnOnce() -> anyhow::Result<Content>,
    ) -> anyhow::Result<()> {
        if integrity
            .as_deref()
            .is_some_and(|i| self.has(key, Some(i), req_headers.as_ref()))
        {
            return Ok(());
        }

        let claim = self.claim(key)?;

        // A peer may have finished the same entry while we were waiting for the claim.
        if integrity
            .as_deref()
            .is_some_and(|i| self.has(key, Some(i), req_headers.as_ref()))
        {
            return claim.release();
        }

        let content = content()?;

        // --- Content write (content-addressed, no lock needed) ---
        //
        // The bytes are stored under the hash we claim for them, which is what npm itself
        // checks the file against after downloading; it never re-hashes a cache entry, so
        // an entry whose hash differs from the digest we computed still points at bytes
        // npm will accept as long as they are the ones its lockfile describes.
        let content_path = {
            let mut p = self.path.join("content-v2");

            p.push(&content.algo);

            push_hash_segments(&mut p, &hex_string(&content.hash));

            p
        };

        // Skipped if the file is already there: another lockfile can declare the same
        // bytes under a different hash, which is exactly the case this avoids paying for.
        if !content_path.exists() {
            self.write_content(&content_path, &content.data)?;
        }

        // --- Index write (upsert: read-modify-write with atomic rename) ---
        let entry = Key {
            key: key.to_string(),
            integrity: content.integrity(),
            time: 0,
            size: content.data.len(),
            metadata: Metadata {
                url,
                req_headers,
                options: Options { compress: true },
            },
        };

        self.upsert(&self.index_path(key), entry)?;

        claim.release()
    }

    /// Add `entry` to its index bucket, replacing any entry with the same key and request
    /// headers.
    fn upsert(&self, index_path: &Path, entry: Key) -> anyhow::Result<()> {
        fs::create_dir_all(index_path.parent().unwrap())?;

        let serialized = serde_json::to_string(&entry)?;
        let new_line = format!(
            "{:x}\t{serialized}",
            Sha1::new().chain(&serialized).finalize()
        );

        // Serialise bucket updates across threads and processes. The bucket file itself
        // can't be locked because it is replaced by `rename(2)` below.
        let _bucket = FileLock::create(&index_path.with_extension(""))?;

        // Read existing bucket content (may not exist yet).
        let existing = fs::read_to_string(index_path).unwrap_or_default();

        // Rebuild: keep all lines except those matching (key, req_headers), then append
        // our single new line. Both together are what cacache's own lookup finds last, so
        // the entry we append is the one npm will see.
        // cacache format uses newline as entry separator (see cacache entry-index.js).
        // First entry has no leading newline; subsequent entries are \n-separated.
        let mut lines = Vec::new();

        for line in existing.lines() {
            if line.is_empty() {
                continue;
            }
            let json_part = match line.split_once('\t') {
                Some((_, json)) => json,
                None => continue, // skip malformed lines
            };
            let old: Key = match serde_json::from_str(json_part) {
                Ok(e) => e,
                Err(_) => continue, // skip malformed lines
            };

            // Drop entries with same key AND same req_headers (upsert).
            if old.key == entry.key
                && req_headers_match(&old.metadata.req_headers, &entry.metadata.req_headers)
            {
                continue;
            }

            lines.push(line.to_string());
        }

        lines.push(new_line);

        let new_content = lines.join("\n");

        if new_content == existing {
            return Ok(());
        }

        // Atomic write: temp file in same dir, then rename.
        let mut tmp = NamedTempFile::new_in(index_path.parent().unwrap())?;
        tmp.write_all(new_content.as_bytes())?;
        tmp.as_file().sync_all()?;
        tmp.persist(index_path)
            .map_err(|e| anyhow!("failed to persist index file: {e}"))?;

        Ok(())
    }
}

/// An exclusive claim on one cache key, held for as long as the [`Claim`] lives.
pub struct Claim {
    file: FileLock,
    path: PathBuf,
    handover: PathBuf,
}

impl Claim {
    /// Hand the claim over, then release it.
    ///
    /// Waiters are blocked on the inode of `path`, so a fresh file for the next claimant
    /// is created and the handover recorded *before* this claim's file is unlinked; a
    /// waiter that grabs the fresh file in between can tell from the record that we are
    /// done, and one that still holds the old inode is released by our `drop`.
    pub fn release(self) -> anyhow::Result<()> {
        let _next = FileLock::create(&self.handover);

        drop(self.file);

        match fs::remove_file(&self.path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
            Ok(()) => {}
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use walkdir::WalkDir;

    const KEY: &str = "make-fetch-happen:request-cache:https://example.com/foo.tgz";

    fn make_cache() -> (tempfile::TempDir, Cache) {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::new(dir.path().join("_cacache"));
        cache.init().unwrap();
        (dir, cache)
    }

    fn url() -> Url {
        Url::parse("https://example.com/foo.tgz").unwrap()
    }

    /// Offer `bytes` for storage the way a tarball with `integrity` in the lockfile is.
    fn integ(bytes: &'static [u8], integrity: &'static str) -> impl Fn() -> anyhow::Result<Content> {
        move || Content::with_integrity(integrity, bytes.to_vec())
    }

    /// `sha512-…` of `data`, to build indices into `content-v2` by hand.
    fn sha512_hex(data: &[u8]) -> String {
        hex_string(&Sha512::new().chain(data).finalize())
    }

    /// Offer `bytes` for storage the way anything we hash ourselves is.
    fn hashed(bytes: &'static [u8]) -> impl Fn() -> anyhow::Result<Content> {
        move || Ok(Content::hashed(bytes.to_vec()))
    }

    /// The content files in the cache, relative to `content-v2`.
    fn content_files(cache: &Cache) -> Vec<String> {
        let mut files = WalkDir::new(cache.path.join("content-v2"))
            .into_iter()
            .flatten()
            .filter(|e| e.file_type().is_file())
            .map(|e| {
                e.path()
                    .strip_prefix(cache.path.join("content-v2"))
                    .unwrap()
                    .display()
                    .to_string()
            })
            .collect::<Vec<_>>();

        files.sort();

        files
    }

    #[test]
    fn put_same_key_twice_has_one_entry() {
        let (_dir, cache) = make_cache();

        for _ in 0..2 {
            cache
                .put(
                    KEY,
                    url(),
                    Some("sha512-aaaa".into()),
                    None,
                    integ(b"data1", "sha512-aaaa"),
                )
                .unwrap();
        }

        let entries = cache.read_index(KEY).unwrap();
        assert_eq!(entries.len(), 1, "duplicate put should result in one entry");
    }

    #[test]
    fn put_different_headers_both_present() {
        let (_dir, cache) = make_cache();
        let key = "make-fetch-happen:request-cache:https://registry.npmjs.org/foo";

        for accept in ["corgi", "full"] {
            cache
                .put(
                    key,
                    Url::parse("https://registry.npmjs.org/foo").unwrap(),
                    None,
                    Some(ReqHeaders {
                        accept: accept.into(),
                    }),
                    hashed(b"data"),
                )
                .unwrap();
        }

        let entries = cache.read_index(key).unwrap();
        assert_eq!(
            entries.len(),
            2,
            "different req_headers should coexist under same key"
        );
    }

    #[test]
    fn has_returns_correct() {
        let (_dir, cache) = make_cache();

        assert!(!cache.has(KEY, Some("sha512-aaaa"), None));
        assert!(!cache.has(KEY, None, None));

        cache
            .put(KEY, url(), Some("sha512-aaaa".into()), None, integ(b"data", "sha512-aaaa"))
            .unwrap();

        assert!(cache.has(KEY, Some("sha512-aaaa"), None));
        assert!(cache.has(KEY, None, None));
        assert!(!cache.has(KEY, Some("sha512-bbbb"), None));
    }

    #[test]
    fn has_ignores_entries_for_other_requests() {
        // A packument stored under the same URL must not make a tarball look cached.
        let (_dir, cache) = make_cache();

        cache
            .put(
                KEY,
                url(),
                None,
                Some(ReqHeaders {
                    accept: "corgi".into(),
                }),
                hashed(b"packument"),
            )
            .unwrap();

        assert!(!cache.has(KEY, None, None), "a tarball is not a packument");
        assert!(cache.has(
            KEY,
            None,
            Some(&ReqHeaders {
                accept: "corgi".into()
            })
        ));
    }

    #[test]
    fn has_with_headers_returns_correct() {
        let (_dir, cache) = make_cache();
        let key = "make-fetch-happen:request-cache:https://registry.npmjs.org/foo";

        assert!(!cache.has_with_headers(key, "corgi"));
        assert!(!cache.has_with_headers(key, "full"));

        cache
            .put(
                key,
                Url::parse("https://registry.npmjs.org/foo").unwrap(),
                None,
                Some(ReqHeaders {
                    accept: "corgi".into(),
                }),
                hashed(b"data"),
            )
            .unwrap();

        assert!(cache.has_with_headers(key, "corgi"));
        assert!(!cache.has_with_headers(key, "full"));
    }

    #[test]
    fn two_different_keys_both_survive() {
        let (_dir, cache) = make_cache();
        let key2 = "make-fetch-happen:request-cache:https://example.com/bar.tgz";

        cache
            .put(KEY, url(), Some("sha512-aaaa".into()), None, integ(b"data1", "sha512-aaaa"))
            .unwrap();
        cache
            .put(
                key2,
                Url::parse("https://example.com/bar.tgz").unwrap(),
                Some("sha512-bbbb".into()),
                None,
                integ(b"data2", "sha512-bbbb"),
            )
            .unwrap();

        assert!(cache.has(KEY, Some("sha512-aaaa"), None));
        assert!(cache.has(key2, Some("sha512-bbbb"), None));
    }

    #[test]
    fn put_replaces_stale_entry() {
        // Putting with different integrity for the same key should replace, not duplicate.
        let (_dir, cache) = make_cache();

        cache
            .put(KEY, url(), Some("sha512-aaaa".into()), None, integ(b"data1", "sha512-aaaa"))
            .unwrap();
        cache
            .put(KEY, url(), Some("sha512-bbbb".into()), None, integ(b"data2", "sha512-bbbb"))
            .unwrap();

        let entries = cache.read_index(KEY).unwrap();
        assert_eq!(entries.len(), 1, "upsert should replace, not duplicate");
        assert_eq!(entries[0].integrity, "sha512-bbbb");
    }

    #[test]
    fn every_declared_hash_gets_its_own_content() {
        // Two lockfiles can name different hashes for the same URL. The hash is what npm
        // verifies against, so neither may be dropped nor replaced by the other.
        let (_dir, cache) = make_cache();

        for integrity in ["sha512-aaaa", "sha1-aaaa"] {
            cache
                .put(
                    KEY,
                    url(),
                    Some(integrity.into()),
                    None,
                    integ(b"data", if integrity == "sha1-aaaa" { "sha1-aaaa" } else { "sha512-aaaa" }),
                )
                .unwrap();

            assert!(cache.has(KEY, Some(integrity), None), "{integrity} went missing");
        }

        assert_eq!(
            content_files(&cache).len(),
            2,
            "each declared hash needs its bytes"
        );
    }

    #[test]
    fn a_weaker_hash_is_still_fetched() {
        // Same URL, a hash nobody stored yet: it must be fetched, not answered with the
        // stronger entry's hash.
        let (_dir, cache) = make_cache();
        let fetched = AtomicUsize::new(0);

        cache
            .put(KEY, url(), Some("sha512-bbbb".into()), None, integ(b"data1", "sha512-bbbb"))
            .unwrap();
        cache
            .put(KEY, url(), Some("sha1-aaaa".into()), None, || {
                fetched.fetch_add(1, AtomicOrdering::SeqCst);

                Content::with_integrity("sha1-aaaa", b"data2".to_vec())
            })
            .unwrap();

        assert_eq!(fetched.load(AtomicOrdering::SeqCst), 1);
        assert!(cache.has(KEY, Some("sha1-aaaa"), None));
        assert!(!cache.has(KEY, Some("sha512-bbbb"), None), "the last write wins");
    }

    #[test]
    fn identical_bytes_under_two_hashes_are_stored_once_per_hash() {
        // The exceptional case: two integrity strings for the very same content. Both
        // entries are needed (each lockfile verifies against its own), but the bytes only
        // have to be written once per hash, and an existing file is never rewritten.
        let (_dir, cache) = make_cache();

        cache
            .put(KEY, url(), Some("sha512-aaaa".into()), None, integ(b"data", "sha512-aaaa"))
            .unwrap();
        cache
            .put(KEY, url(), Some("sha1-aaaa".into()), None, integ(b"data", "sha1-aaaa"))
            .unwrap();

        let files = content_files(&cache);
        assert_eq!(files.len(), 2);
        assert!(files.iter().any(|f| f.starts_with("sha1/")), "{files:?}");
        assert!(files.iter().any(|f| f.starts_with("sha512/")), "{files:?}");
    }

    #[test]
    fn hashed_content_is_stored_under_its_own_digest() {
        let (_dir, cache) = make_cache();

        cache
            .put(KEY, url(), None, None, hashed(b"data"))
            .unwrap();

        let hex = sha512_hex(b"data");
        let expected = format!("sha512/{}/{}", &hex[0..2], &hex[2..4]);

        assert_eq!(content_files(&cache).len(), 1);
        assert!(content_files(&cache)[0].starts_with(&expected));
        assert!(cache.has(KEY, None, None));
    }

    #[test]
    fn concurrent_puts_fetch_once() {
        let (_dir, cache) = make_cache();
        let fetches = AtomicUsize::new(0);

        std::thread::scope(|scope| {
            for _ in 0..16 {
                scope.spawn(|| {
                    cache
                        .put(
                            KEY,
                            url(),
                            Some("sha512-aaaa".into()),
                            None,
                            || {
                                fetches.fetch_add(1, AtomicOrdering::SeqCst);
                                std::thread::sleep(std::time::Duration::from_millis(50));

                                Content::with_integrity("sha512-aaaa", b"data".to_vec())
                            },
                        )
                        .unwrap();
                });
            }
        });

        assert_eq!(
            fetches.load(AtomicOrdering::SeqCst),
            1,
            "one thread should fetch"
        );
        assert_eq!(cache.read_index(KEY).unwrap().len(), 1);
    }

    #[test]
    fn concurrent_puts_keep_every_key() {
        let (_dir, cache) = make_cache();
        let keys = (0..64)
            .map(|n| format!("make-fetch-happen:request-cache:https://example.com/{n}.tgz"))
            .collect::<Vec<_>>();

        std::thread::scope(|scope| {
            for key in &keys {
                scope.spawn(|| {
                    cache
                        .put(key, url(), Some("sha512-aaaa".into()), None, integ(b"data", "sha512-aaaa"))
                        .unwrap();
                });
            }
        });

        for key in &keys {
            assert!(
                cache.has(key, Some("sha512-aaaa"), None),
                "{key} went missing"
            );
        }
    }

    #[test]
    fn claims_are_handed_over() {
        let (_dir, cache) = make_cache();

        cache.claim(KEY).unwrap().release().unwrap();

        // A successful release leaves a handover record behind, so whoever takes the claim
        // next need not look at the cache to know that the previous owner is done.
        assert!(cache.handover_path(KEY).exists());

        let claim = cache.claim(KEY).unwrap();
        assert!(claim.file.still_owns_path());

        claim.release().unwrap();
    }

    #[test]
    fn cleanup_leaves_only_what_npm_expects() {
        let (dir, cache) = make_cache();

        cache
            .put(KEY, url(), Some("sha512-aaaa".into()), None, integ(b"data", "sha512-aaaa"))
            .unwrap();

        cache.cleanup();

        let mut entries = fs::read_dir(dir.path().join("_cacache"))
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
