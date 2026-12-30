//! The multi-root index plus search, sorting and on-disk persistence.

use crate::query::Query;
use crate::shard::{Shard, cmp_ci};
use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::BufReader;
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 8] = b"FYNDRIX2";

#[cfg(windows)]
pub const DEFAULT_EXCLUDES: &[&str] = &["$Recycle.Bin", "System Volume Information"];
#[cfg(not(windows))]
pub const DEFAULT_EXCLUDES: &[&str] = &[];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortKey {
    #[default]
    Name,
    Path,
    Size,
    Modified,
}

#[derive(Clone, Copy, Debug)]
pub struct SearchOpts {
    pub limit: usize,
    pub offset: usize,
    pub sort: SortKey,
    pub descending: bool,
}

impl Default for SearchOpts {
    fn default() -> Self {
        Self { limit: 100, offset: 0, sort: SortKey::Name, descending: false }
    }
}

/// `(shard index, entry id)`. Stays valid across live reconciles (they only append and tombstone);
/// replacing, dropping or compacting a shard invalidates it (see `Live::layout`).
pub type EntryRef = (u32, u32);

pub struct SearchResult {
    /// Matches before `offset`/`limit` were applied.
    pub total: usize,
    pub refs: Vec<EntryRef>,
}

#[derive(Clone, Debug)]
pub struct Hit {
    pub path: String,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: i64,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Database {
    pub shards: Vec<Shard>,
    pub excludes: Vec<String>,
}

impl Default for Database {
    fn default() -> Self {
        Self {
            shards: Vec::new(),
            excludes: DEFAULT_EXCLUDES.iter().map(|s| s.to_string()).collect(),
        }
    }
}

impl Database {
    pub fn entry_count(&self) -> usize {
        self.shards.iter().map(Shard::live_count).sum()
    }

    pub fn roots(&self) -> Vec<PathBuf> {
        self.shards.iter().map(|s| s.root.clone()).collect()
    }

    /// Oldest scan time across roots (unix seconds), if any root exists.
    pub fn indexed_at(&self) -> Option<i64> {
        self.shards.iter().map(|s| s.scanned_at).min()
    }

    pub fn search(&self, q: &Query, o: &SearchOpts) -> SearchResult {
        let mut all: Vec<EntryRef> = Vec::new();
        for (si, s) in self.shards.iter().enumerate() {
            let ids: Vec<u32> = (0..s.len() as u32)
                .into_par_iter()
                .filter(|&id| s.alive(id) && q.matches(s, id))
                .collect();
            all.extend(ids.into_iter().map(|id| (si as u32, id)));
        }
        let total = all.len();
        let at = |r: EntryRef| &self.shards[r.0 as usize];
        match o.sort {
            SortKey::Name => all.par_sort_unstable_by(|a, b| {
                cmp_ci(at(*a).name(a.1), at(*b).name(b.1)).then(a.cmp(b))
            }),
            SortKey::Size => all.par_sort_unstable_by(|a, b| {
                at(*a).size(a.1).cmp(&at(*b).size(b.1)).then(a.cmp(b))
            }),
            SortKey::Modified => all.par_sort_unstable_by(|a, b| {
                at(*a).mtime(a.1).cmp(&at(*b).mtime(b.1)).then(a.cmp(b))
            }),
            SortKey::Path => {
                let mut keyed: Vec<(String, EntryRef)> = all
                    .par_iter()
                    .map(|&r| (at(r).path_string(r.1).to_lowercase(), r))
                    .collect();
                keyed.par_sort_unstable();
                all = keyed.into_iter().map(|(_, r)| r).collect();
            }
        }
        if o.descending {
            all.reverse();
        }
        let refs = all.into_iter().skip(o.offset).take(o.limit).collect();
        SearchResult { total, refs }
    }

    pub fn hit(&self, r: EntryRef) -> Option<Hit> {
        let s = self.shards.get(r.0 as usize)?;
        if r.1 as usize >= s.len() || !s.alive(r.1) {
            return None;
        }
        Some(Hit {
            path: s.path_string(r.1),
            name: s.name(r.1).to_owned(),
            is_dir: s.is_dir(r.1),
            size: s.size(r.1),
            modified: s.mtime(r.1),
        })
    }

    pub fn hits(&self, refs: &[EntryRef]) -> Vec<Hit> {
        refs.iter().filter_map(|&r| self.hit(r)).collect()
    }

    /// Replace the shard with the same root, or add it.
    pub fn put_shard(&mut self, shard: Shard) {
        match self.shards.iter().position(|s| s.root == shard.root) {
            Some(i) => self.shards[i] = shard,
            None => self.shards.push(shard),
        }
    }

    pub fn retain_roots(&mut self, roots: &[PathBuf]) {
        self.shards.retain(|s| roots.contains(&s.root));
    }

    /// The on-disk form; write it with [`Self::write_file`] (no lock on the database needed then).
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(MAGIC.len() + bincode::serialized_size(self)? as usize);
        out.extend_from_slice(MAGIC);
        bincode::serialize_into(&mut out, self).context("serializing index")?;
        Ok(out)
    }

    /// Atomically replace `path` with an [`Self::encode`]d index.
    pub fn write_file(path: &Path, bytes: &[u8]) -> Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        fs::write(&tmp, bytes).context("writing index file")?;
        fs::rename(&tmp, path).context("replacing index file")?;
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Database> {
        let mut r = BufReader::with_capacity(1 << 20, fs::File::open(path)?);
        let mut magic = [0u8; 8];
        std::io::Read::read_exact(&mut r, &mut magic)?;
        if &magic == b"FYNDRIX1" {
            let (shards, excludes) = crate::shard::load_legacy(r).context("reading legacy index")?;
            return Ok(Self { shards, excludes });
        }
        if &magic != MAGIC {
            bail!("{} is not a fyndr index (or a different version); run `fyndr index`", path.display());
        }
        bincode::deserialize_from(r).context("reading index")
    }
}
