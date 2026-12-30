//! One indexed root: a flat, parent-linked arena of entries.
//!
//! Memory layout is deliberately compact (24 bytes per entry plus the raw name bytes; names are
//! matched case-insensitively on the fly instead of keeping a lower-cased copy).
//!
//! Invariant: an entry's `parent` index is always lower than its own index, so
//! forward passes can propagate deletion to descendants and compaction can
//! remap parents in a single sweep.

use crate::timeutil::now_unix;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering as Cmp;
use std::borrow::Cow;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

pub const NO_PARENT: u32 = u32::MAX;
const DIR: u8 = 1;
const DEAD: u8 = 2;
const NO_CHILD: u32 = u32::MAX;
const EMPTY: u32 = u32::MAX;

#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
struct Entry {
    size: u64,
    parent: u32,
    name_off: u32,
    /// Unix seconds, clamped to `0..=u32::MAX`.
    mtime: u32,
    name_len: u16,
    flags: u8,
}

/// Names that are skipped while scanning (compared ASCII case-insensitively).
#[derive(Clone, Debug, Default)]
pub struct Excludes(Vec<String>);

impl Excludes {
    pub fn new(names: &[String]) -> Self {
        Self(names.iter().map(|n| n.to_lowercase()).collect())
    }

    pub fn skip(&self, name: &str) -> bool {
        if self.0.is_empty() { return false; }
        if name.is_ascii() {
            self.0.iter().any(|x| x.eq_ignore_ascii_case(name))
        } else {
            self.0.contains(&name.to_lowercase())
        }
    }
}

/// Open-addressing table `(parent, name) -> entry id`, rebuilt on demand. 4 bytes per slot.
#[derive(Debug)]
struct Lookup {
    table: Vec<u32>,
}

/// A lookup table built from a shared reference (see [`Shard::build_lookup`]), so the
/// expensive part can run under a read lock and only [`Shard::install_lookup`] needs a write lock.
pub struct LookupBuild {
    shard: u64,
    len: usize,
    table: Vec<u32>,
}

impl LookupBuild {
    /// [`Shard::id`] of the shard it was built for.
    pub fn shard(&self) -> u64 {
        self.shard
    }
}

/// How hard a scan may use the machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pace {
    /// Every core at normal priority (a scan someone is waiting for).
    Fast,
    /// Half the cores at background CPU and I/O priority (automatic rescans).
    Quiet,
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Shard {
    pub root: PathBuf,
    pub scanned_at: i64,
    names: String,
    entries: Vec<Entry>,
    dead: usize,
    #[serde(skip)]
    lookup: Option<Lookup>,
    /// Unique per shard instance in this process; a rescan, reload or compaction yields a new one.
    #[serde(skip, default = "next_id")]
    id: u64,
}

/// Names and metadata of one directory, children nested. Much cheaper than one allocation per entry.
struct Batch {
    names: String,
    items: Vec<Item>,
    children: Vec<Batch>,
}

struct Item {
    size: u64,
    mtime: u32,
    off: u32,
    child: u32,
    len: u16,
    flags: u8,
}

static POOL: LazyLock<rayon::ThreadPool> = LazyLock::new(|| {
    rayon::ThreadPoolBuilder::new()
        .stack_size(16 << 20)
        .thread_name(|i| format!("fyndr-scan-{i}"))
        .build()
        .expect("failed to build scan thread pool")
});

static QUIET_POOL: LazyLock<rayon::ThreadPool> = LazyLock::new(|| {
    let threads = std::thread::available_parallelism().map_or(2, |n| n.get()).div_ceil(2);
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .stack_size(16 << 20)
        .thread_name(|i| format!("fyndr-quiet-scan-{i}"))
        .start_handler(|_| background_priority())
        .build()
        .expect("failed to build quiet scan thread pool")
});

/// Lowers the calling thread's CPU and I/O priority so scans yield to the user's work.
fn background_priority() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN};
        // SAFETY: the pseudo handle of the current thread is always valid.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
    }
}

fn is_reparse(md: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        md.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        md.file_type().is_symlink()
    }
}

fn mtime_of(md: &fs::Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn pack_time(t: i64) -> u32 {
    t.clamp(0, u32::MAX as i64) as u32
}

fn clamp(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn read_dir_batch(dir: &Path, ex: &Excludes, progress: &AtomicU64) -> Batch {
    let mut b = Batch { names: String::new(), items: Vec::new(), children: Vec::new() };
    let Ok(rd) = fs::read_dir(dir) else {
        return b;
    };
    let mut subdirs: Vec<(usize, PathBuf)> = Vec::new();
    for e in rd.flatten() {
        let os = e.file_name();
        let name = os.to_string_lossy();
        if ex.skip(&name) {
            continue;
        }
        let Ok(md) = e.metadata() else { continue };
        let is_dir = md.is_dir();
        let recurse = is_dir && !is_reparse(&md);
        let name = clamp(&name, u16::MAX as usize);
        let off = b.names.len() as u32;
        b.names.push_str(name);
        b.items.push(Item {
            size: if is_dir { 0 } else { md.len() },
            mtime: pack_time(mtime_of(&md)),
            off,
            child: NO_CHILD,
            len: name.len() as u16,
            flags: if is_dir { DIR } else { 0 },
        });
        if recurse {
            subdirs.push((b.items.len() - 1, e.path()));
        }
    }
    b.names.shrink_to_fit();
    b.items.shrink_to_fit();
    progress.fetch_add(b.items.len() as u64, Ordering::Relaxed);
    let kids: Vec<(usize, Batch)> = subdirs
        .into_par_iter()
        .map(|(i, p)| (i, read_dir_batch(&p, ex, progress)))
        .collect();
    for (n, (i, kid)) in kids.into_iter().enumerate() {
        b.items[i].child = n as u32;
        b.children.push(kid);
    }
    b
}

fn hash_name(parent: u32, name: &str) -> usize {
    let name = folded_key(name);
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ (parent as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    for b in name.bytes() {
        h ^= if cfg!(windows) { b.to_ascii_lowercase() as u64 } else { b as u64 };
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (h ^ (h >> 29)) as usize
}

fn folded_key(name: &str) -> Cow<'_, str> {
    if cfg!(windows) && !name.is_ascii() { Cow::Owned(name.to_lowercase()) } else { Cow::Borrowed(name) }
}

fn same_name(a: &str, b: &str) -> bool {
    a == b || (cfg!(windows) && (a.eq_ignore_ascii_case(b)
        || (!(a.is_ascii() && b.is_ascii()) && folded_key(a).eq_ignore_ascii_case(&folded_key(b)))))
}

#[derive(Deserialize)]
struct LegacyEntry {
    parent: u32,
    name_off: u32,
    _lower_off: u32,
    name_len: u16,
    _lower_len: u16,
    flags: u8,
    size: u64,
    mtime: i64,
}

pub(crate) fn load_legacy(mut reader: impl io::BufRead) -> anyhow::Result<(Vec<Shard>, Vec<String>)> {
    let count: u64 = bincode::deserialize_from(&mut reader)?;
    let mut shards = Vec::new();
    for _ in 0..count {
        let root = bincode::deserialize_from(&mut reader)?;
        let scanned_at = bincode::deserialize_from(&mut reader)?;
        let names = bincode::deserialize_from(&mut reader)?;
        let lower_len: u64 = bincode::deserialize_from(&mut reader)?;
        let skipped = io::copy(&mut io::Read::take(&mut reader, lower_len), &mut io::sink())?;
        anyhow::ensure!(skipped == lower_len, "truncated legacy name arena");
        let len: u64 = bincode::deserialize_from(&mut reader)?;
        let mut entries = Vec::new();
        entries.try_reserve_exact(usize::try_from(len)?)?;
        for _ in 0..len {
            let LegacyEntry { parent, name_off, name_len, flags, size, mtime, .. } =
                bincode::deserialize_from(&mut reader)?;
            entries.push(Entry { size, parent, name_off, mtime: pack_time(mtime), name_len, flags });
        }
        let dead = bincode::deserialize_from(&mut reader)?;
        shards.push(Shard { root, scanned_at, names, entries, dead, lookup: None, id: next_id() });
    }
    Ok((shards, bincode::deserialize_from(reader)?))
}

/// Case-insensitive (ASCII) ordering without allocating.
pub fn cmp_ci(a: &str, b: &str) -> Cmp {
    a.bytes().map(|c| c.to_ascii_lowercase()).cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

fn is_sep(c: char) -> bool {
    c == '\\' || c == '/'
}

impl Shard {
    fn new(root: PathBuf) -> Self {
        Self { root, scanned_at: 0, names: String::new(), entries: Vec::new(), dead: 0, lookup: None, id: next_id() }
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    /// Scan `root` in parallel. Junctions and symlinks are listed but not followed.
    pub fn scan(root: &Path, ex: &Excludes, progress: &AtomicU64, pace: Pace) -> io::Result<Shard> {
        let md = fs::metadata(root)?;
        if !md.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("{} is not a directory", root.display()),
            ));
        }
        let pool = match pace {
            Pace::Fast => &*POOL,
            Pace::Quiet => &*QUIET_POOL,
        };
        let batch = pool.install(|| read_dir_batch(root, ex, progress));
        let mut shard = Shard::new(root.to_path_buf());
        let rid = shard.push(NO_PARENT, &root.to_string_lossy(), true, 0, pack_time(mtime_of(&md)));
        shard.attach(rid, batch);
        shard.scanned_at = now_unix();
        shard.shrink();
        Ok(shard)
    }

    /// Release spare capacity (call after bulk loads).
    pub fn shrink(&mut self) {
        self.names.shrink_to_fit();
        self.entries.shrink_to_fit();
    }

    fn attach(&mut self, parent: u32, batch: Batch) {
        let mut stack = vec![(parent, batch)];
        while let Some((pid, b)) = stack.pop() {
            let mut kids = b.children.into_iter();
            for it in b.items {
                let name = &b.names[it.off as usize..it.off as usize + it.len as usize];
                let id = self.push(pid, name, it.flags & DIR != 0, it.size, it.mtime);
                if it.child != NO_CHILD {
                    stack.push((id, kids.next().expect("child batch for directory")));
                }
            }
        }
    }

    fn push(&mut self, parent: u32, name: &str, is_dir: bool, size: u64, mtime: u32) -> u32 {
        let name = clamp(name, u16::MAX as usize);
        let entry = Entry {
            size,
            parent,
            name_off: u32::try_from(self.names.len()).expect("index name arena exceeds 4 GiB"),
            mtime,
            name_len: name.len() as u16,
            flags: if is_dir { DIR } else { 0 },
        };
        if self.lookup.is_some() {
            if self.names.capacity() - self.names.len() < name.len() {
                self.names.reserve_exact(name.len().max(self.names.len() / 16));
            }
            if self.entries.len() == self.entries.capacity() {
                self.entries.reserve_exact((self.entries.len() / 16).max(64));
            }
        }
        self.names.push_str(name);
        let id = u32::try_from(self.entries.len()).expect("index exceeds u32 entries");
        self.entries.push(entry);
        id
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn live_count(&self) -> usize {
        self.entries.len() - self.dead
    }

    pub fn alive(&self, id: u32) -> bool {
        self.entries[id as usize].flags & DEAD == 0
    }

    pub fn is_dir(&self, id: u32) -> bool {
        self.entries[id as usize].flags & DIR != 0
    }

    pub fn size(&self, id: u32) -> u64 {
        self.entries[id as usize].size
    }

    pub fn mtime(&self, id: u32) -> i64 {
        self.entries[id as usize].mtime as i64
    }

    pub fn name(&self, id: u32) -> &str {
        let e = &self.entries[id as usize];
        &self.names[e.name_off as usize..e.name_off as usize + e.name_len as usize]
    }

    pub fn path(&self, id: u32) -> PathBuf {
        let mut parts = Vec::new();
        let mut cur = id;
        loop {
            parts.push(cur);
            let p = self.entries[cur as usize].parent;
            if p == NO_PARENT {
                break;
            }
            cur = p;
        }
        let mut out = PathBuf::new();
        for &i in parts.iter().rev() {
            out.push(self.name(i));
        }
        out
    }

    pub fn path_string(&self, id: u32) -> String {
        self.path(id).to_string_lossy().into_owned()
    }

    /// Components of `path` below the root (original case), or `None` if outside it.
    fn relative(&self, path: &Path) -> Option<Vec<String>> {
        let p = path.to_string_lossy();
        let root = self.root.to_string_lossy();
        let root = root.trim_end_matches(is_sep);
        if p.len() < root.len() || !p.is_char_boundary(root.len()) || !p[..root.len()].eq_ignore_ascii_case(root) {
            return None;
        }
        let rest = &p[root.len()..];
        if !rest.is_empty() && !rest.starts_with(is_sep) {
            return None;
        }
        Some(rest.split(is_sep).filter(|s| !s.is_empty()).map(String::from).collect())
    }

    pub fn owns(&self, path: &Path) -> bool {
        self.relative(path).is_some()
    }

    fn slot(&self, table_len: usize, parent: u32, name: &str) -> usize {
        hash_name(parent, name) & (table_len - 1)
    }

    pub fn has_lookup(&self) -> bool {
        self.lookup.is_some()
    }

    /// Build the `(parent, name)` lookup without mutating the shard.
    pub fn build_lookup(&self) -> LookupBuild {
        let cap = (self.entries.len() * 2).next_power_of_two().max(1024);
        let slots: Vec<usize> = (1..self.entries.len() as u32)
            .into_par_iter()
            .map(|id| self.slot(cap, self.entries[id as usize].parent, self.name(id)))
            .collect();
        let mut table = vec![EMPTY; cap];
        for (id, mut s) in (1u32..).zip(slots) {
            while table[s] != EMPTY {
                s = (s + 1) & (cap - 1);
            }
            table[s] = id;
        }
        LookupBuild { shard: self.id, len: self.entries.len(), table }
    }

    /// Adopt a lookup from [`Self::build_lookup`] if the shard has not changed since.
    pub fn install_lookup(&mut self, b: LookupBuild) {
        if self.lookup.is_none() && b.shard == self.id && b.len == self.entries.len() {
            self.lookup = Some(Lookup { table: b.table });
        }
    }

    fn ensure_lookup(&mut self) {
        if self.lookup.is_none() {
            let b = self.build_lookup();
            self.lookup = Some(Lookup { table: b.table });
        }
    }

    fn find_child(&self, parent: u32, name: &str) -> Option<u32> {
        let lk = self.lookup.as_ref()?;
        let mut s = self.slot(lk.table.len(), parent, name);
        loop {
            let id = lk.table[s];
            if id == EMPTY {
                return None;
            }
            if self.entries[id as usize].parent == parent && self.alive(id) && same_name(self.name(id), name) {
                return Some(id);
            }
            s = (s + 1) & (lk.table.len() - 1);
        }
    }

    fn register(&mut self, id: u32) {
        let cap = self.lookup.as_ref().map_or(0, |l| l.table.len());
        if cap == 0 {
            return;
        }
        let e = self.entries[id as usize];
        let mut s = self.slot(cap, e.parent, self.name(id));
        let lk = self.lookup.as_mut().expect("checked above");
        while lk.table[s] != EMPTY {
            s = (s + 1) & (cap - 1);
        }
        lk.table[s] = id;
    }

    fn mark_dead(&mut self, id: u32) {
        self.entries[id as usize].flags |= DEAD;
        self.dead += 1;
        if !self.is_dir(id) { return; }
        for i in id as usize + 1..self.entries.len() {
            let p = self.entries[i].parent;
            if self.entries[i].flags & DEAD == 0
                && p != NO_PARENT
                && self.entries[p as usize].flags & DEAD != 0
            {
                self.entries[i].flags |= DEAD;
                self.dead += 1;
            }
        }
    }

    /// Bring the index in line with the filesystem for a single changed path.
    /// Returns true if the index changed. Paths whose parent is not indexed are ignored.
    pub fn reconcile(&mut self, path: &Path, ex: &Excludes) -> bool {
        let Some(rel) = self.relative(path) else {
            return false;
        };
        let Some((last, dirs)) = rel.split_last() else {
            return false;
        };
        self.ensure_lookup();
        let mut parent = 0u32;
        for comp in dirs {
            match self.find_child(parent, comp) {
                Some(id) => parent = id,
                None => return false,
            }
        }
        let existing = self.find_child(parent, last);
        let md = fs::symlink_metadata(path).ok();

        let Some(md) = md else {
            return match existing {
                Some(id) => {
                    self.mark_dead(id);
                    true
                }
                None => false,
            };
        };
        let name = match path.file_name() {
            Some(n) => n.to_string_lossy().into_owned(),
            None => return false,
        };
        if ex.skip(&name) {
            return false;
        }
        let is_dir = md.is_dir();
        let size = if is_dir { 0 } else { md.len() };
        let mtime = pack_time(mtime_of(&md));

        if let Some(id) = existing {
            if self.is_dir(id) == is_dir {
                let e = &mut self.entries[id as usize];
                let changed = e.size != size || e.mtime != mtime;
                e.size = size;
                e.mtime = mtime;
                return changed;
            }
            self.mark_dead(id);
        }
        let id = self.push(parent, &name, is_dir, size, mtime);
        let first_new = id;
        if is_dir && !is_reparse(&md) {
            let batch = POOL.install(|| read_dir_batch(path, ex, &AtomicU64::new(0)));
            self.attach(id, batch);
        }
        if self.lookup.as_ref().is_some_and(|l| self.entries.len() * 10 > l.table.len() * 7) {
            self.lookup = None;
            self.ensure_lookup();
        } else {
            for child in first_new..self.entries.len() as u32 {
                self.register(child);
            }
        }
        true
    }

    /// True when enough tombstones accumulated that rebuilding pays off.
    pub fn needs_compaction(&self) -> bool {
        self.dead > 1024 && self.dead * 4 > self.entries.len()
    }

    pub fn compact(&mut self) {
        if self.dead > 0 {
            *self = self.compacted();
        }
    }

    /// A copy without tombstones (a new [`Self::id`]); entry ids change.
    pub fn compacted(&self) -> Shard {
        let mut fresh = Shard::new(self.root.clone());
        fresh.scanned_at = self.scanned_at;
        fresh.entries.reserve(self.entries.len() - self.dead);
        let mut remap = vec![NO_PARENT; self.entries.len()];
        for i in 0..self.entries.len() as u32 {
            if !self.alive(i) {
                continue;
            }
            let e = self.entries[i as usize];
            let parent = if e.parent == NO_PARENT { NO_PARENT } else { remap[e.parent as usize] };
            remap[i as usize] = fresh.push(parent, self.name(i), e.flags & DIR != 0, e.size, e.mtime);
        }
        fresh.shrink();
        fresh
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn scan(dir: &Path) -> Shard {
        Shard::scan(dir, &Excludes::default(), &AtomicU64::new(0), Pace::Fast).unwrap()
    }

    fn paths(s: &Shard) -> Vec<String> {
        let mut v: Vec<String> = (0..s.len() as u32)
            .filter(|&i| s.alive(i))
            .map(|i| {
                s.path(i)
                    .strip_prefix(&s.root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        v.sort();
        v
    }

    #[test]
    fn scan_and_reconcile_create_modify_delete_rename() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::write(root.join("a/one.txt"), "1").unwrap();
        fs::write(root.join("a/b/two.txt"), "22").unwrap();

        let mut s = scan(root);
        assert_eq!(paths(&s), ["", "a", "a/b", "a/b/two.txt", "a/one.txt"]);
        let ex = Excludes::default();

        // create a file and a whole new directory tree
        fs::write(root.join("a/new.txt"), "x").unwrap();
        fs::create_dir_all(root.join("c/d")).unwrap();
        fs::write(root.join("c/d/deep.txt"), "x").unwrap();
        assert!(s.reconcile(&root.join("a/new.txt"), &ex));
        assert!(s.reconcile(&root.join("c"), &ex));
        assert!(paths(&s).contains(&"c/d/deep.txt".to_string()));
        assert!(paths(&s).contains(&"a/new.txt".to_string()));

        // rename a directory: old path vanishes with descendants, new one appears with them
        fs::rename(root.join("a"), root.join("z")).unwrap();
        assert!(s.reconcile(&root.join("a"), &ex));
        assert!(s.reconcile(&root.join("z"), &ex));
        let p = paths(&s);
        assert!(!p.iter().any(|x| x.starts_with("a/") || x == "a"), "{p:?}");
        assert!(p.contains(&"z/b/two.txt".to_string()), "{p:?}");

        // names resolve case-insensitively (Windows semantics)
        #[cfg(windows)]
        assert!(!s.reconcile(&root.join("Z/B/TWO.TXT"), &ex), "unchanged file is not a change");

        // deleting a file, then compaction preserves the rest with valid parents
        fs::remove_file(root.join("z/one.txt")).unwrap();
        assert!(s.reconcile(&root.join("z/one.txt"), &ex));
        let before = paths(&s);
        s.compact();
        assert_eq!(s.dead, 0);
        assert_eq!(paths(&s), before);

        // paths outside the root or with unknown parents are ignored
        assert!(!s.reconcile(&root.join("nope/x.txt"), &ex));
    }

    #[test]
    fn many_registrations_survive_table_growth() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut s = scan(root);
        let ex = Excludes::default();
        for i in 0..3000 {
            let p = root.join(format!("f{i}.txt"));
            fs::write(&p, "x").unwrap();
            assert!(s.reconcile(&p, &ex));
        }
        // every file is still found (no duplicates created on re-reconcile)
        for i in (0..3000).step_by(97) {
            let name = if cfg!(windows) { format!("F{i}.TXT") } else { format!("f{i}.txt") };
            assert!(!s.reconcile(&root.join(name), &ex));
        }
        assert_eq!(s.live_count(), 3001);
    }
}
