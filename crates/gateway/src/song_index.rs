use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
struct Entry {
    size: u64,
    modified_ns: u128,
    checksum: String,
}

#[derive(Clone, Default)]
struct Index {
    entries: HashMap<PathBuf, Entry>,
    by_checksum: HashMap<String, PathBuf>,
}

type Indexes = HashMap<PathBuf, Arc<Index>>;
static INDEXES: OnceLock<Mutex<Indexes>> = OnceLock::new();
static SCAN: Mutex<()> = Mutex::new(());

fn cache_file(root: &Path) -> PathBuf {
    let key = md5::compute(root.to_string_lossy().as_bytes());
    st_core::paths::cache_dir().join(format!("song-index-v1-{key:x}.json"))
}

fn index(root: &Path) -> Arc<Index> {
    let mut indexes = INDEXES.get_or_init(Mutex::default).lock().unwrap();
    indexes
        .entry(root.to_owned())
        .or_insert_with(|| {
            let entries = fs::read(cache_file(root))
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_default();
            Arc::new(Index::from_entries(entries))
        })
        .clone()
}

impl Index {
    fn from_entries(mut entries: HashMap<PathBuf, Entry>) -> Self {
        entries.retain(|path, _| {
            path.components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
        });
        let by_checksum = entries
            .iter()
            .map(|(path, entry)| (entry.checksum.clone(), path.clone()))
            .collect();
        Self {
            entries,
            by_checksum,
        }
    }
}

pub fn lookup(root: &Path, checksum: &str) -> Option<PathBuf> {
    let root = root.canonicalize().ok()?;
    let index = index(&root);
    let relative = index.by_checksum.get(checksum)?;
    let path = root.join(relative);
    let entry = index.entries.get(relative)?;
    let (size, modified_ns) = signature(&fs::metadata(&path).ok()?)?;
    (size == entry.size && modified_ns == entry.modified_ns).then_some(path)
}

pub fn remember(root: &Path, path: &Path, checksum: &str) {
    let (Ok(root), Ok(path)) = (root.canonicalize(), path.canonicalize()) else {
        return;
    };
    let Ok(relative) = path.strip_prefix(&root) else {
        return;
    };
    let Some((size, modified_ns)) = fs::metadata(&path).ok().and_then(|m| signature(&m)) else {
        return;
    };
    index(&root);
    let mut indexes = INDEXES.get_or_init(Mutex::default).lock().unwrap();
    let index = Arc::make_mut(indexes.get_mut(&root).expect("Songs index initialized"));
    let entry = Entry {
        size,
        modified_ns,
        checksum: checksum.to_owned(),
    };
    if let Some(old) = index.entries.insert(relative.to_owned(), entry) {
        if index
            .by_checksum
            .get(&old.checksum)
            .is_some_and(|path| path == relative)
        {
            index.by_checksum.remove(&old.checksum);
        }
    }
    index
        .by_checksum
        .insert(checksum.to_owned(), relative.to_owned());
}

fn signature(metadata: &fs::Metadata) -> Option<(u64, u128)> {
    let size = metadata.len();
    if !(1..=32 * 1024 * 1024).contains(&size) {
        return None;
    }
    let modified = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some((size, modified.as_nanos()))
}

/// Refresh metadata for the library and hash the contents of changed files only.
pub fn scan(root: &Path) -> anyhow::Result<Vec<(PathBuf, String)>> {
    let root = root.canonicalize()?;
    let _scan = SCAN.lock().unwrap();
    let previous = index(&root);
    let mut entries = HashMap::new();
    let mut dirs = vec![root.clone()];
    let mut reused = 0;
    while let Some(dir) = dirs.pop() {
        let items = match fs::read_dir(&dir) {
            Ok(items) => items,
            Err(error) if dir == root => return Err(error.into()),
            Err(_) => continue,
        };
        for item in items.flatten() {
            let path = item.path();
            let Ok(kind) = item.file_type() else { continue };
            if kind.is_dir() {
                dirs.push(path);
                continue;
            }
            if !kind.is_file()
                || !path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("osu"))
            {
                continue;
            }
            let Ok(relative) = path.strip_prefix(&root) else {
                continue;
            };
            let Some((size, modified_ns)) = item.metadata().ok().and_then(|m| signature(&m)) else {
                continue;
            };
            if let Some(entry) = previous
                .entries
                .get(relative)
                .filter(|entry| entry.size == size && entry.modified_ns == modified_ns)
            {
                reused += 1;
                entries.insert(relative.to_owned(), entry.clone());
            } else if let Ok(bytes) = fs::read(&path) {
                if bytes.len() as u64 == size {
                    let checksum = format!("{:x}", md5::compute(bytes));
                    entries.insert(
                        relative.to_owned(),
                        Entry {
                            size,
                            modified_ns,
                            checksum,
                        },
                    );
                }
            }
        }
    }
    let files = entries
        .iter()
        .map(|(path, entry)| (root.join(path), entry.checksum.clone()))
        .collect();
    tracing::info!(
        reused,
        hashed = entries.len() - reused,
        "refreshed Songs index"
    );
    if entries != previous.entries {
        let cache = cache_file(&root);
        let saved = (|| -> anyhow::Result<()> {
            fs::create_dir_all(st_core::paths::cache_dir())?;
            st_core::session::write_atomic_bytes(&cache, &serde_json::to_vec(&entries)?)
        })();
        if let Err(error) = saved {
            tracing::warn!(%error, "could not save Songs index");
        }
    }
    INDEXES
        .get_or_init(Mutex::default)
        .lock()
        .unwrap()
        .insert(root, Arc::new(Index::from_entries(entries)));
    Ok(files)
}
