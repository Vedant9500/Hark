use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// Temp-file naming for saves is handled inside `config::write_private_file`.

/// Soft cap: after this, drop coldest entries by frecency.
const MAX_ENTRIES: usize = 500;
/// Don't rewrite usage.json more often than this (memory still updates immediately).
const SAVE_DEBOUNCE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct UsageEntry {
    count: u64,
    last: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct UsageFile {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    entries: HashMap<String, UsageEntry>,
}

fn default_version() -> u32 {
    1
}

pub struct UsageStore {
    inner: RwLock<UsageFile>,
    path: PathBuf,
    dirty: AtomicBool,
    last_save: Mutex<Instant>,
    /// Highest wall-clock seen (audit P3): `now_secs()` drops to 0 on
    /// pre-epoch clock rollback, which would freeze every entry at full
    /// recency/decay until recovery. Pinning `now` to the max seen keeps
    /// decay progressing through the rollback; records stamped during it
    /// stay sane instead of `last = 0`.
    max_now: AtomicU64,
    /// Test fixtures own their temp dir: removed after the final `Drop`
    /// flush (fields drop after `Drop::drop`), so nothing leaks into /tmp.
    #[cfg(test)]
    #[allow(dead_code)]
    scratch: Option<crate::test_support::ScratchDir>,
}

/// Upper bound for a per-id count. A tampered `usage.json` can carry
/// `u64::MAX`; clamping on load keeps frecency's float→i64 cast from
/// saturating and later score additions from overflowing (panic=abort).
const MAX_COUNT: u64 = 1_000_000;

impl UsageStore {
    pub fn load() -> Self {
        let p = usage_path();
        let dir = p
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_default();
        Self::load_with_dir_impl(&dir)
    }

    /// Shared load logic (also used by the test-only `load_with_dir`).
    /// Clamps poisoned `count` values and drops empty ids.
    fn load_with_dir_impl(dir: &std::path::Path) -> Self {
        let path = dir.join("usage.json");
        // read_private_file refuses files in shared /tmp fallback space not
        // owned by this user — a planted usage table would skew ranking.
        let mut data = load_usage_file(&path);
        data = UsageFile {
            version: data.version,
            entries: data
                .entries
                .into_iter()
                .filter(|(id, _)| !id.is_empty())
                .map(|(id, mut e)| {
                    e.count = e.count.min(MAX_COUNT);
                    (id, e)
                })
                .collect(),
        };
        // Cap on load so old bloated files shrink once.
        let now = now_secs();
        if data.entries.len() > MAX_ENTRIES {
            prune_entries(&mut data.entries, MAX_ENTRIES, now);
        }
        Self {
            inner: RwLock::new(data),
            path,
            dirty: AtomicBool::new(false),
            max_now: AtomicU64::new(now),
            last_save: Mutex::new(
                Instant::now()
                    .checked_sub(SAVE_DEBOUNCE)
                    .unwrap_or_else(Instant::now),
            ),
            #[cfg(test)]
            scratch: None,
        }
    }

    /// Test-only: empty store backed by a unique temp dir so any `record`
    /// debounce-write lands in /tmp, never the working directory. The dir
    /// is removed when the store drops.
    #[cfg(test)]
    pub(crate) fn new_empty() -> Self {
        let scratch = crate::test_support::ScratchDir::new("usage-empty");
        Self {
            inner: RwLock::new(UsageFile::default()),
            path: scratch.path().join("usage.json"),
            dirty: AtomicBool::new(false),
            max_now: AtomicU64::new(now_secs()),
            last_save: Mutex::new(
                Instant::now()
                    .checked_sub(SAVE_DEBOUNCE)
                    .unwrap_or_else(Instant::now),
            ),
            scratch: Some(scratch),
        }
    }

    /// Test-only: real `load()` logic but from an explicit directory.
    #[cfg(test)]
    pub(crate) fn load_with_dir(dir: &std::path::Path) -> Self {
        Self::load_with_dir_impl(dir)
    }

    pub fn record(&self, id: &str) {
        if id.is_empty() {
            return;
        }
        let now = self.now_clamped();
        {
            let mut g = self.inner.write().unwrap_or_else(|p| p.into_inner());
            if let Some(e) = g.entries.get_mut(id) {
                e.count = e.count.saturating_add(1);
                e.last = now;
            } else {
                let e = g.entries.entry(id.to_string()).or_default();
                e.count = 1;
                e.last = now;
                if g.entries.len() > MAX_ENTRIES {
                    prune_entries_pinning(&mut g.entries, MAX_ENTRIES, now, id);
                }
            }
        }
        self.dirty.store(true, Ordering::Relaxed);
        self.maybe_save(false);
    }

    pub fn boost(&self, id: &str) -> i64 {
        let g = self.inner.read().unwrap_or_else(|p| p.into_inner());
        let Some(e) = g.entries.get(id) else {
            return 0;
        };
        squash_query_boost(frecency(e.count, e.last, self.now_clamped()))
    }

    /// Batched `boost` under a single read guard (audit P3 Pass 14): the
    /// engine scores ~45 results per keystroke, and one guard + one clock
    /// read beats ~45 of each. Output aligns with `ids`.
    pub fn boost_many(&self, ids: &[&str]) -> Vec<i64> {
        let g = self.inner.read().unwrap_or_else(|p| p.into_inner());
        let now = self.now_clamped();
        ids.iter()
            .map(|id| {
                g.entries
                    .get(*id)
                    .map(|e| squash_query_boost(frecency(e.count, e.last, now)))
                    .unwrap_or(0)
            })
            .collect()
    }

    /// Top ids by frecency, highest first. Ties break on (score, count, id)
    /// so the admitted set is identical across restarts (audit P3): the old
    /// score-only sort over `HashMap` order admitted a random subset of
    /// tied entries per process.
    pub fn top(&self, n: usize) -> Vec<(String, i64)> {
        let g = self.inner.read().unwrap_or_else(|p| p.into_inner());
        let now = self.now_clamped();
        let mut items: Vec<(&str, i64, u64)> = g
            .entries
            .iter()
            .map(|(id, e)| (id.as_str(), frecency(e.count, e.last, now), e.count))
            .collect();
        items.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| a.0.cmp(b.0))
        });
        items.truncate(n);
        items
            .into_iter()
            .map(|(id, score, _)| (id.to_string(), score))
            .collect()
    }

    /// Absolute filesystem paths from top frecency `path:…` usage ids (no prefix).
    /// Used to build the file-search hot set (see `docs/hot-path-file-search.md`).
    pub fn top_path_ids(&self, n: usize) -> Vec<String> {
        if n == 0 {
            return Vec::new();
        }
        let g = self.inner.read().unwrap_or_else(|p| p.into_inner());
        let now = self.now_clamped();
        let mut items: Vec<(&str, i64, u64)> = g
            .entries
            .iter()
            .filter_map(|(id, e)| {
                let path = id.strip_prefix("path:")?;
                if path.is_empty() {
                    return None;
                }
                Some((path, frecency(e.count, e.last, now), e.count))
            })
            .collect();
        // Same total order as `top` (audit P3): the hot-set 64-of-128 cut
        // must admit a deterministic subset on frecency ties.
        items.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| a.0.cmp(b.0))
        });
        items.truncate(n);
        items.into_iter().map(|(p, _, _)| p.to_string()).collect()
    }

    /// Flush pending writes (process exit / tests).
    pub fn flush(&self) {
        self.maybe_save(true);
    }

    fn maybe_save(&self, force: bool) {
        if !self.dirty.load(Ordering::Relaxed) {
            return;
        }
        {
            let last = self.last_save.lock().unwrap_or_else(|p| p.into_inner());
            if !force && last.elapsed() < SAVE_DEBOUNCE {
                return;
            }
        }
        self.save();
    }

    fn save(&self) {
        // usage-race: claim the flag BEFORE snapshotting. A record landing
        // mid-write re-sets it, so the next flush retries — clearing after the
        // rename could erase a concurrent record's dirty flag (lost write).
        self.dirty.store(false, Ordering::Release);
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        // Compact JSON — humans rarely edit usage; pretty was pure overhead.
        let data = {
            let g = self.inner.read().unwrap_or_else(|p| p.into_inner());
            match serde_json::to_vec(&*g) {
                Ok(v) => v,
                Err(_) => return,
            }
        };
        // Shared atomic write: unique 0600 tmp, fsync, rename.
        if crate::config::write_private_file(&self.path, &data) {
            *self.last_save.lock().unwrap_or_else(|p| p.into_inner()) = Instant::now();
        } else {
            // Write failed — stay dirty so the next flush retries.
            self.dirty.store(true, Ordering::Release);
        }
    }
}

impl Drop for UsageStore {
    fn drop(&mut self) {
        self.flush();
    }
}

/// Keep the `keep` highest-frecency entries; drop the rest.
fn prune_entries(entries: &mut HashMap<String, UsageEntry>, keep: usize, now: u64) {
    if entries.len() <= keep {
        return;
    }
    let mut ranked: Vec<(&str, i64)> = entries
        .iter()
        .map(|(id, e)| (id.as_str(), frecency(e.count, e.last, now)))
        .collect();
    // Sort ascending by score; for tied scores, drop lexicographically larger keys first.
    ranked.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(a.0)));
    let drop_count = entries.len().saturating_sub(keep);
    let to_drop: Vec<String> = ranked
        .into_iter()
        .take(drop_count)
        .map(|(id, _)| id.to_string())
        .collect();
    for id in to_drop {
        entries.remove(&id);
    }
}

/// Prune variant for `record`: the just-recorded id is pinned so a first-use
/// entry can never be evicted by its own record call (audit P3). Keeps
/// `keep - 1` best of the rest plus the pinned id.
fn prune_entries_pinning(
    entries: &mut HashMap<String, UsageEntry>,
    keep: usize,
    now: u64,
    pin: &str,
) {
    if entries.len() <= keep {
        return;
    }
    let mut ranked: Vec<(&str, i64)> = entries
        .iter()
        .filter(|(id, _)| id.as_str() != pin)
        .map(|(id, e)| (id.as_str(), frecency(e.count, e.last, now)))
        .collect();
    // Sort ascending by score; for tied scores, drop lexicographically larger keys first.
    ranked.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(a.0)));
    let drop_count = entries.len().saturating_sub(keep);
    let to_drop: Vec<String> = ranked
        .into_iter()
        .take(drop_count)
        .map(|(id, _)| id.to_string())
        .collect();
    for id in to_drop {
        entries.remove(&id);
    }
}

/// Load with backup + per-entry salvage (audit P2): mirrors the typos
/// store — a corrupt file is copied aside + logged, and each intact entry
/// survives instead of the whole history being silently wiped.
fn load_usage_file(path: &std::path::Path) -> UsageFile {
    let Some(s) = crate::config::read_private_file(path) else {
        return UsageFile::default();
    };
    match serde_json::from_str::<UsageFile>(&s) {
        Ok(f) => f,
        Err(err) => {
            match crate::config::backup_invalid_config(path) {
                Some(b) => eprintln!(
                    "hark: invalid usage store {} ({err}); salvaging intact entries (backup: {})",
                    path.display(),
                    b.display()
                ),
                None => eprintln!(
                    "hark: invalid usage store {} ({err}); salvaging intact entries (backup failed)",
                    path.display()
                ),
            }
            salvage_usage_file(&s)
        }
    }
}

/// Best-effort rescue: keep every entry that still parses, skip the rest.
fn salvage_usage_file(s: &str) -> UsageFile {
    let mut out = UsageFile::default();
    let Ok(v) = serde_json::from_str::<serde_json::Value>(s) else {
        return out;
    };
    out.version = v
        .get("version")
        .and_then(|x| x.as_u64())
        .map(|u| u as u32)
        .unwrap_or_else(default_version);
    if let Some(map) = v.get("entries").and_then(|a| a.as_object()) {
        for (k, ev) in map {
            if k.is_empty() {
                continue;
            }
            if let Ok(e) = UsageEntry::deserialize(ev) {
                out.entries.insert(k.clone(), e);
            }
        }
    }
    out
}

/// Cap for the per-query frecency boost added to search scores.
///
/// Match bands are ~15k apart (exact 50k, prefix 30k, contains 15k, keyword
/// token 14k — see `providers/apps.rs` / `providers/files/search/rank.rs`).
/// Raw frecency is unbounded (count × 1000), so a heavily launched item that
/// squeaks in via the weakest band — e.g. Zed matching `te` only through its
/// "Text Editor" GenericName, 14.1k + ~397k boost — vaulted over a genuine
/// prefix hit (Telegram, 30.2k + ~327k). Squashing below the band gap keeps
/// frecency from crossing bands (even a saturated token hit, 14k+cap, stays
/// under a bare prefix hit when cap < 15k), while staying above the ~13k
/// file path-boost stack (depth/high-value/mount/dir) so a heavily used
/// prefix app can still beat a shallow prefix folder. Monotonic (soft cap),
/// so ordering by raw frecency is preserved within the cap.
/// `top()`/pruning keep raw frecency — they rank with no query bands at risk.
const MAX_QUERY_BOOST: i64 = 14_000;

fn squash_query_boost(raw: i64) -> i64 {
    // raw = count*1000 clamped (≤1e9) + ≤5000 recency, so raw*9_000 fits i64.
    let raw = raw.max(0);
    raw * MAX_QUERY_BOOST / (raw + MAX_QUERY_BOOST)
}

fn frecency(count: u64, last: u64, now: u64) -> i64 {
    let age = now.saturating_sub(last);
    let recency = if age < 86_400 {
        5_000
    } else if age < 86_400 * 7 {
        2_000
    } else if age < 86_400 * 30 {
        500
    } else {
        0
    };
    // Soft decay over ~2 weeks
    let days = age as f64 / 86_400.0;
    let decay = (-days / 14.0).exp();
    ((count as f64) * 1000.0 * decay) as i64 + recency
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl UsageStore {
    /// Wall-clock pinned to the highest value this store has seen.
    fn now_clamped(&self) -> u64 {
        let now = now_secs();
        self.max_now.fetch_max(now, Ordering::Relaxed).max(now)
    }
}

fn usage_path() -> PathBuf {
    dirs::state_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join(".local/state")))
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("hark/usage.json")
}

#[cfg(test)]
mod usage_tests {
    use super::*;

    /// Store in a private temp dir (removed when the store drops — after
    /// its final flush). The returned path stays valid for the store's life.
    fn temp_store() -> (UsageStore, PathBuf) {
        let scratch = crate::test_support::ScratchDir::new("usage");
        let dir = scratch.path().to_path_buf();
        let store = UsageStore {
            inner: RwLock::new(UsageFile::default()),
            path: dir.join("usage.json"),
            dirty: AtomicBool::new(false),
            max_now: AtomicU64::new(now_secs()),
            last_save: Mutex::new(
                Instant::now()
                    .checked_sub(SAVE_DEBOUNCE)
                    .unwrap_or_else(Instant::now),
            ),
            scratch: Some(scratch),
        };
        (store, dir)
    }

    #[test]
    fn top_breaks_ties_deterministically() {
        // Audit P3: score-only sorting over `HashMap` order admitted a random
        // subset of tied entries per process. Ties now break on
        // (score, count, id) — a total order, identical every restart.
        let (store, _dir) = temp_store();
        {
            let mut g = store.inner.write().unwrap();
            // Equal (count, last) → equal frecency: id decides.
            for id in ["path:/b", "path:/a", "path:/c"] {
                g.entries.insert(
                    id.to_string(),
                    UsageEntry {
                        count: 3,
                        last: 1_700_000_000,
                    },
                );
            }
            // Same score band but higher count must still outrank on ties...
            // (count participates between score and id).
            g.entries.insert(
                "path:/z".to_string(),
                UsageEntry {
                    count: 3,
                    last: 1_700_000_000,
                },
            );
        }
        let top = store.top(4);
        let ids: Vec<&str> = top.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["path:/a", "path:/b", "path:/c", "path:/z"]);
        let paths = store.top_path_ids(4);
        assert_eq!(paths, ["/a", "/b", "/c", "/z"]);
    }

    #[test]
    fn debounce_skips_rapid_rewrites() {
        let (store, _dir) = temp_store();
        store.record("app:a");
        store.flush(); // force first write
        let m0 = fs::metadata(&store.path).unwrap().modified().unwrap();

        // Within debounce window — dirty but no rewrite if we only record.
        // Reset last_save to now so debounce applies.
        *store.last_save.lock().unwrap() = Instant::now();
        store.dirty.store(false, Ordering::Relaxed);
        store.record("app:b");
        // Immediate second record should not pass debounce.
        store.record("app:c");
        let m1 = fs::metadata(&store.path).unwrap().modified().unwrap();
        assert_eq!(m0, m1, "debounced records must not rewrite immediately");

        // Force flush writes compact file with all three.
        store.flush();
        let m2 = fs::metadata(&store.path).unwrap().modified().unwrap();
        assert!(m2 >= m0);
        let raw = fs::read_to_string(&store.path).unwrap();
        assert!(raw.contains("app:a") && raw.contains("app:c"));
        // Compact encoding: single-line-ish (no pretty 2-space indent after newline).
        assert!(
            !raw.contains("\n  "),
            "expected compact JSON without pretty indentation"
        );
    }

    #[test]
    fn prune_caps_entries() {
        let (store, _dir) = temp_store();
        for i in 0..(MAX_ENTRIES + 50) {
            store.record(&format!("app:{i}"));
        }
        store.flush();
        let n = store.inner.read().unwrap().entries.len();
        assert!(n <= MAX_ENTRIES, "entries={n} > {MAX_ENTRIES}");
    }

    #[test]
    fn record_pins_new_entry() {
        // Audit P3 (Pass 13): a first-use entry must survive its own
        // record call's prune instead of being evicted immediately.
        let (store, _dir) = temp_store();
        for i in 0..MAX_ENTRIES {
            store.record(&format!("app:{i}"));
        }
        store.record("app:newcomer");
        let g = store.inner.read().unwrap();
        assert!(g.entries.contains_key("app:newcomer"));
        assert!(g.entries.len() <= MAX_ENTRIES);
    }

    #[test]
    fn load_clamps_poisoned_counts() {
        // A corrupt-but-parseable usage.json with count: u64::MAX must not
        // survive load as-is — frecency's float→i64 cast would saturate and
        // later unsaturating adds aborted the daemon (panic=abort).
        let (store, dir) = temp_store();
        let poisoned = format!(
            r#"{{"version":1,"entries":{{"app:evil":{{"count":{},"last":0}}}}}}"#,
            u64::MAX
        );
        fs::write(&store.path, poisoned).unwrap();

        let loaded = UsageStore::load_with_dir(&dir);
        let boost = loaded.boost("app:evil");
        assert!(boost >= 0, "boost must never be negative, got {boost}");
        let g = loaded.inner.read().unwrap();
        let e = g.entries.get("app:evil").expect("entry kept");
        assert_eq!(e.count, MAX_COUNT, "poisoned count clamped on load");
    }

    #[test]
    fn query_boost_capped_and_monotonic() {
        // Regression: raw frecency (~count×1000) let a heavily used weak
        // match outrank genuine prefix/exact hits. The query boost must stay
        // below the ~15k band gap while preserving frecency order.
        let (store, _dir) = temp_store();
        for _ in 0..400 {
            store.record("app:heavy");
        }
        for _ in 0..300 {
            store.record("app:lighter");
        }
        store.record("app:once");
        let heavy = store.boost("app:heavy");
        let lighter = store.boost("app:lighter");
        let once = store.boost("app:once");
        assert!(
            heavy < MAX_QUERY_BOOST,
            "boost {heavy} must stay below the band-gap cap {MAX_QUERY_BOOST}"
        );
        assert!(
            heavy > lighter && lighter > once && once > 0,
            "boost must preserve frecency order: heavy={heavy} lighter={lighter} once={once}"
        );
    }

    #[test]
    fn boost_many_matches_single_boosts() {
        // Audit P3 (Pass 14): batched scoring must equal per-id `boost`.
        let (store, _dir) = temp_store();
        store.record("app:a");
        store.record("app:a");
        store.record("app:b");
        let ids = ["app:a", "app:b", "app:ghost"];
        let batched = store.boost_many(&ids);
        let singles: Vec<i64> = ids.iter().map(|id| store.boost(id)).collect();
        assert_eq!(batched, singles);
        assert!(batched[0] > 0 && batched[1] > 0);
        assert_eq!(batched[2], 0);
        assert!(store.boost_many(&[]).is_empty());
    }

    #[test]
    fn corrupt_store_backs_up_and_salvages_intact_entries() {
        // Audit P2: one wrong-typed entry must not wipe the whole history.
        let (store, dir) = temp_store();
        let path = dir.join("usage.json");
        fs::write(
            &path,
            r#"{"version":1,"entries":{"app:good":{"count":3,"last":0},"app:bad":{"count":"lots"}}}"#,
        )
        .unwrap();
        let loaded = UsageStore::load_with_dir(&dir);
        let g = loaded.inner.read().unwrap();
        assert!(g.entries.contains_key("app:good"));
        assert!(!g.entries.contains_key("app:bad"));
        drop(g);
        assert!(
            path.with_extension("json.invalid").exists(),
            "corrupt store must be copied aside"
        );
        drop(store);
        // Scratch dir is removed by the store's Drop (after its final flush).
    }
}
