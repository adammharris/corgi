//! Retire workspace artifacts a checkout has moved past.
//!
//! Every edit to a workspace crate gives its actions new keys, and the old
//! outputs stay in the store until age-based trimming reaches them. For
//! test binaries with debug info that is ~1 GB per edit per test target, so
//! a few agents iterating in their own worktrees can fill a disk in hours.
//!
//! A *slot* is one unit in one checkout: everything about the action except
//! its sources. Each slot remembers its most recent action keys (its heads).
//! A key pushed out of the heads is retired, and once it has been retired
//! for [`GRACE`] its record, blobs, pool aliases and OUT_DIR are removed —
//! unless some slot, in any checkout, still has it or a blob of it as a head.
//! A checkout that no longer exists retires all of its heads.
//!
//! Like the rest of retention this is advisory: a lost update keeps an entry
//! longer (it falls back to age-based trimming), and an early removal is a
//! cache miss.

use crate::store::{sha256_hex, RetentionClass, Store};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Action keys kept per slot: the current one and the one before it, so
/// flipping between two states (a revert, a stash) stays a cache hit.
const HEADS: usize = 2;
/// How long a retired key waits before removal, so a build still using it
/// (started before the newer build in the same slot) can finish.
pub(crate) const GRACE: Duration = Duration::from_secs(30 * 60);
/// Minimum interval between automatic sweeps after builds.
const SWEEP_INTERVAL: Duration = Duration::from_secs(10 * 60);

#[derive(Serialize, Deserialize, Default)]
struct Slot {
    workspace: String,
    unit: String,
    /// Most recent first.
    heads: Vec<String>,
    retired: Vec<Retired>,
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
struct Retired {
    key: String,
    /// Unix seconds.
    at: u64,
}

/// The parts of an action record retirement needs.
#[derive(Deserialize)]
struct Record {
    #[serde(default)]
    outputs: Vec<RecordOutput>,
    #[serde(default)]
    out_dir: Option<RecordBlob>,
}

#[derive(Deserialize)]
struct RecordOutput {
    name: String,
    hash: String,
}

#[derive(Deserialize)]
struct RecordBlob {
    hash: String,
}

impl Record {
    fn blobs(&self) -> impl Iterator<Item = &str> {
        self.outputs
            .iter()
            .map(|output| output.hash.as_str())
            .chain(self.out_dir.iter().map(|blob| blob.hash.as_str()))
    }
}

fn slots_dir(store: &Store) -> PathBuf {
    store.root.join("slots")
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// A slot's id: the checkout plus every source-free part of the action.
pub(crate) fn slot_id(workspace: &str, parts: &[&str]) -> String {
    let mut input = format!("slot\0{workspace}");
    for part in parts {
        input.push('\0');
        input.push_str(part);
    }
    sha256_hex(input.as_bytes())[..32].to_string()
}

/// Run `update` on a slot under its lock, writing the result back.
fn with_slot<T>(store: &Store, id: &str, update: impl FnOnce(&mut Slot) -> (bool, T)) -> Result<T> {
    let directory = slots_dir(store);
    fs::create_dir_all(&directory)?;
    let lock = fs::File::create(directory.join(format!("{id}.lock")))?;
    lock.lock().with_context(|| format!("locking slot {id}"))?;
    let path = directory.join(format!("{id}.json"));
    let mut slot: Slot = fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let (changed, value) = update(&mut slot);
    if changed {
        store.write_atomic(&path, &serde_json::to_vec(&slot)?)?;
    }
    Ok(value)
}

/// Make `key` the slot's newest head, retiring whatever falls out.
pub(crate) fn record(
    store: &Store,
    id: &str,
    workspace: &str,
    unit: &str,
    key: &str,
) -> Result<()> {
    with_slot(store, id, |slot| {
        if slot.heads.first().map(String::as_str) == Some(key) && slot.workspace == workspace {
            return (false, ());
        }
        slot.workspace = workspace.to_string();
        slot.unit = unit.to_string();
        slot.heads.retain(|head| head != key);
        slot.retired.retain(|retired| retired.key != key);
        slot.heads.insert(0, key.to_string());
        let now = unix_now();
        for old in slot.heads.split_off(HEADS.min(slot.heads.len())) {
            slot.retired.push(Retired { key: old, at: now });
        }
        (true, ())
    })
}

/// Sweep after a build, at most every [`SWEEP_INTERVAL`].
pub(crate) fn maybe_sweep(store: &Store) {
    let marker = slots_dir(store).join("sweep.txt");
    if fs::metadata(&marker)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < SWEEP_INTERVAL)
    {
        return;
    }
    if !slots_dir(store).exists() {
        return;
    }
    let _ = store.write_atomic(&marker, b"swept\n");
    if let Err(error) = sweep(store, GRACE) {
        eprintln!("corgi warning: retiring superseded artifacts failed: {error:#}");
    }
}

/// Remove what was retired at least `grace` ago and is not a head anywhere.
/// Returns (files removed, dirs removed, bytes removed).
pub(crate) fn sweep(store: &Store, grace: Duration) -> Result<(u64, u64, u64)> {
    let directory = slots_dir(store);
    let mut ids = Vec::new();
    if let Ok(entries) = fs::read_dir(&directory) {
        for entry in entries {
            let path = entry?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                if let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) {
                    ids.push(stem.to_string());
                }
            }
        }
    }

    // A checkout that is gone will not build again: retire its heads.
    let now = unix_now();
    let mut slots = Vec::new();
    for id in &ids {
        let slot = with_slot(store, id, |slot| {
            let gone = !slot.workspace.is_empty() && !Path::new(&slot.workspace).exists();
            if gone && !slot.heads.is_empty() {
                for key in std::mem::take(&mut slot.heads) {
                    slot.retired.retain(|retired| retired.key != key);
                    slot.retired.push(Retired { key, at: now });
                }
                return (true, (slot.heads.clone(), slot.retired.clone()));
            }
            (false, (slot.heads.clone(), slot.retired.clone()))
        })?;
        slots.push((id.clone(), slot));
    }

    let live: HashSet<String> = slots
        .iter()
        .flat_map(|(_, (heads, _))| heads.iter().cloned())
        .collect();
    let mut live_blobs: HashSet<String> = HashSet::new();
    for key in &live {
        if let Some(record) = load_record(store, key) {
            live_blobs.extend(record.blobs().map(str::to_string));
        }
    }

    let cutoff = now.saturating_sub(grace.as_secs());
    let (mut files, mut dirs, mut bytes) = (0u64, 0u64, 0u64);
    for (id, (_, retired)) in &slots {
        let mut done = Vec::new();
        for entry in retired {
            if entry.at > cutoff {
                continue;
            }
            if !live.contains(&entry.key) {
                let (f, d, b) = retire_action(store, &entry.key, &live_blobs)?;
                files += f;
                dirs += d;
                bytes += b;
            }
            done.push(entry.clone());
        }
        if done.is_empty() {
            continue;
        }
        // Drop only what was handled: a build may have added entries since.
        with_slot(store, id, |slot| {
            slot.retired.retain(|entry| !done.contains(entry));
            (true, ())
        })?;
    }
    Ok((files, dirs, bytes))
}

fn load_record(store: &Store, key: &str) -> Option<Record> {
    let bytes = fs::read(store.action_path(key)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn is_workspace_class(path: &Path) -> bool {
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(RetentionClass::from_modified)
        == Some(RetentionClass::Workspace)
}

fn remove_counted(path: &Path, files: &mut u64, bytes: &mut u64) {
    let size = fs::symlink_metadata(path).map(|m| m.len()).unwrap_or(0);
    if fs::remove_file(path).is_ok() {
        *files += 1;
        *bytes += size;
    }
}

/// Remove one retired action. A record or blob a dependency also uses is
/// promoted to the dependency class, and is left to age-based trimming.
fn retire_action(
    store: &Store,
    key: &str,
    live_blobs: &HashSet<String>,
) -> Result<(u64, u64, u64)> {
    let (mut files, mut dirs, mut bytes) = (0u64, 0u64, 0u64);
    let record_path = store.action_path(key);
    if !is_workspace_class(&record_path) {
        return Ok((0, 0, 0));
    }
    let Some(record) = load_record(store, key) else {
        return Ok((0, 0, 0));
    };
    // The record first: once it is gone no build can select these outputs.
    remove_counted(&record_path, &mut files, &mut bytes);
    for output in &record.outputs {
        // Pool names embed this action's key, so no other action uses them;
        // a pool hardlink would otherwise keep the blob's bytes allocated.
        let alias = store
            .root
            .join("pool")
            .join(Store::pool_file_name(&output.name, key));
        if fs::symlink_metadata(&alias).is_ok() {
            // Hardlinked to the blob: count its bytes once, with the blob.
            if fs::remove_file(&alias).is_ok() {
                files += 1;
            }
        }
    }
    for hash in record.blobs() {
        if live_blobs.contains(hash) {
            continue;
        }
        let blob = store.cache_path(hash);
        if is_workspace_class(&blob) {
            remove_counted(&blob, &mut files, &mut bytes);
        }
    }
    let out_dir = store.root.join("outdirs").join(key);
    if out_dir.is_dir() {
        let retired = store.tmp_path("gc");
        if fs::rename(&out_dir, &retired).is_ok() {
            fs::remove_dir_all(&retired).ok();
            dirs += 1;
        }
    }
    Ok((files, dirs, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        store: Store,
        root: PathBuf,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.root).ok();
        }
    }

    fn fixture(tag: &str) -> Fixture {
        let root = std::env::temp_dir().join(format!(
            "corgi-supersede-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = Store::new(root.join("store")).unwrap();
        Fixture { store, root }
    }

    /// A workspace-class action with one output blob linked into the pool.
    fn action(store: &Store, key: &str, blob: &str, class: RetentionClass) -> (PathBuf, PathBuf) {
        let blob_path = store.cache_path(blob);
        fs::create_dir_all(blob_path.parent().unwrap()).unwrap();
        fs::write(&blob_path, blob.as_bytes()).unwrap();
        Store::touch_classified(&blob_path, class);
        let alias = store
            .root
            .join("pool")
            .join(Store::pool_file_name("libdemo-0123456789abcdef.rlib", key));
        fs::hard_link(&blob_path, &alias).unwrap();
        let record = serde_json::json!({
            "outputs": [{"name": "libdemo-0123456789abcdef.rlib", "hash": blob, "exe": false}],
        });
        store
            .save_action(key, serde_json::to_vec(&record).unwrap().as_slice())
            .unwrap();
        Store::touch_classified(&store.action_path(key), class);
        (blob_path, alias)
    }

    fn key(n: u8) -> String {
        format!("{n:02x}").repeat(32)
    }

    #[test]
    fn superseded_actions_are_removed_after_grace_and_heads_are_kept() {
        let f = fixture("heads");
        let workspace = f.root.join("checkout");
        fs::create_dir_all(&workspace).unwrap();
        let workspace = workspace.to_str().unwrap();
        let id = slot_id(workspace, &["demo"]);
        let mut paths = Vec::new();
        for n in 1..=3 {
            let k = key(n);
            paths.push(action(
                &f.store,
                &k,
                &key(0x10 + n),
                RetentionClass::Workspace,
            ));
            record(&f.store, &id, workspace, "demo", &k).unwrap();
        }
        // Retired just now: within grace, nothing goes.
        assert_eq!(sweep(&f.store, GRACE).unwrap().0, 0);
        assert!(paths[0].0.exists());
        // Past grace: the oldest of three goes; two heads stay.
        let (files, _, _) = sweep(&f.store, Duration::ZERO).unwrap();
        assert_eq!(files, 3, "record, pool alias, blob");
        assert!(!f.store.action_path(&key(1)).exists());
        assert!(!paths[0].0.exists() && !paths[0].1.exists());
        for (blob, alias) in &paths[1..] {
            assert!(blob.exists() && alias.exists());
        }
        // Returning to a head keeps both heads.
        record(&f.store, &id, workspace, "demo", &key(2)).unwrap();
        assert_eq!(sweep(&f.store, Duration::ZERO).unwrap().0, 0);
    }

    #[test]
    fn heads_and_blobs_of_other_checkouts_and_dependencies_survive() {
        let f = fixture("shared");
        let a = f.root.join("a");
        let b = f.root.join("b");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let (a, b) = (a.to_str().unwrap(), b.to_str().unwrap());
        let (slot_a, slot_b) = (slot_id(a, &["demo"]), slot_id(b, &["demo"]));
        // Checkout b sits at the state checkout a is about to leave.
        let shared = action(&f.store, &key(1), &key(0x11), RetentionClass::Workspace);
        record(&f.store, &slot_a, a, "demo", &key(1)).unwrap();
        record(&f.store, &slot_b, b, "demo", &key(1)).unwrap();
        // A dependency-class action that a retired key's blob also backs.
        let dependency = action(&f.store, &key(2), &key(0x12), RetentionClass::Dependency);
        record(&f.store, &slot_a, a, "demo", &key(2)).unwrap();
        for n in 3..=4 {
            action(&f.store, &key(n), &key(0x10 + n), RetentionClass::Workspace);
            record(&f.store, &slot_a, a, "demo", &key(n)).unwrap();
        }
        sweep(&f.store, Duration::ZERO).unwrap();
        assert!(f.store.action_path(&key(1)).exists() && shared.0.exists() && shared.1.exists());
        assert!(f.store.action_path(&key(2)).exists() && dependency.0.exists());
    }

    #[test]
    fn a_removed_checkout_retires_its_heads() {
        let f = fixture("gone");
        let workspace = f.root.join("gone");
        fs::create_dir_all(&workspace).unwrap();
        let workspace_str = workspace.to_str().unwrap().to_string();
        let id = slot_id(&workspace_str, &["demo"]);
        let (blob, alias) = action(&f.store, &key(1), &key(0x11), RetentionClass::Workspace);
        record(&f.store, &id, &workspace_str, "demo", &key(1)).unwrap();
        sweep(&f.store, Duration::ZERO).unwrap();
        assert!(blob.exists());
        fs::remove_dir_all(&workspace).unwrap();
        // First sweep retires (now); a later one past grace removes.
        sweep(&f.store, GRACE).unwrap();
        assert!(blob.exists());
        sweep(&f.store, Duration::ZERO).unwrap();
        assert!(!blob.exists() && !alias.exists());
    }
}
