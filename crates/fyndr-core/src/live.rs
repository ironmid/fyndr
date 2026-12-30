//! A shared, optionally self-updating index: scanning, filesystem watching, persistence.
//!
//! Several processes (GUI, background watcher, MCP server) may open the same index file. Only the
//! one holding the owner lock (see [`Live::share`]) watches the disks and saves periodically; the
//! others reload the file whenever it changes and take over when the owner exits. A background
//! owner hands over to an interactive process (the GUI) so the window never reloads underneath
//! the user.

use crate::db::Database;
use crate::paths;
use crate::shard::{Excludes, LookupBuild, Pace, Shard};
use crate::timeutil::now_unix;
use anyhow::Result;
use notify::{EventKind, RecursiveMode, Watcher};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError, Weak};
use std::time::{Duration, Instant, SystemTime};

const SAVE_INTERVAL: Duration = Duration::from_secs(30);
const QUIET: Duration = Duration::from_millis(400);
const MAX_BATCH_AGE: Duration = Duration::from_secs(3);
/// How often a process checks whether another one replaced the index file.
const DISK_POLL: Duration = Duration::from_secs(2);
/// An index older than this is rescanned (quietly) when a process takes over watching.
pub const STALE_AFTER: Duration = Duration::from_secs(6 * 3600);

/// Owners save when they stop, so a file older than this was not being watched just before a
/// takeover and may miss changes. Leaves time for a handover between processes.
const HANDOVER: Duration = Duration::from_secs(15);

/// Modification time and length of the index file.
type Stamp = Option<(SystemTime, u64)>;

fn stamp(path: &Path) -> Stamp {
    let md = fs::metadata(path).ok()?;
    Some((md.modified().ok()?, md.len()))
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Who should hold the index when several processes want it (see [`Live::share`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// A window the user is looking at: owns the index while open; background owners yield to it.
    Interactive,
    /// Background watcher or server: owns the index only while no interactive process runs.
    Background,
}

struct Inner {
    db: RwLock<Database>,
    index_path: PathBuf,
    generation: AtomicU64,
    layout: AtomicU64,
    scanning: AtomicBool,
    scanned: AtomicU64,
    dirty: AtomicBool,
    /// Lock file held while this process is the owner.
    owner: Mutex<Option<fs::File>>,
    /// Lock file held for the lifetime of an interactive process.
    ui_claim: Mutex<Option<fs::File>>,
    /// Bumped to stop the running watcher.
    watch_epoch: AtomicU64,
    /// The index file as this process last loaded or wrote it; also serializes saves and reloads.
    disk: Mutex<Stamp>,
}

/// Cheap-to-clone handle. Background watcher threads stop once every handle is dropped.
#[derive(Clone)]
pub struct Live(Arc<Inner>);

pub struct IndexReport {
    pub entries: usize,
    pub errors: Vec<String>,
    pub elapsed: Duration,
}

impl Live {
    /// Load the index at `index_path` if present; otherwise start empty.
    pub fn open(index_path: PathBuf) -> Live {
        let disk = stamp(&index_path);
        let db = Database::load(&index_path).unwrap_or_default();
        Live(Arc::new(Inner {
            db: RwLock::new(db),
            index_path,
            generation: AtomicU64::new(1),
            layout: AtomicU64::new(1),
            scanning: AtomicBool::new(false),
            scanned: AtomicU64::new(0),
            dirty: AtomicBool::new(false),
            owner: Mutex::new(None),
            ui_claim: Mutex::new(None),
            watch_epoch: AtomicU64::new(0),
            disk: Mutex::new(disk),
        }))
    }

    pub fn read(&self) -> RwLockReadGuard<'_, Database> {
        self.0.db.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Like [`Self::read`], but `None` instead of waiting while a writer holds or awaits the lock.
    pub fn try_read(&self) -> Option<RwLockReadGuard<'_, Database>> {
        match self.0.db.try_read() {
            Ok(g) => Some(g),
            Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    fn write(&self) -> RwLockWriteGuard<'_, Database> {
        self.0.db.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Increments whenever search results may have changed.
    pub fn generation(&self) -> u64 {
        self.0.generation.load(Ordering::Relaxed)
    }

    /// Increments whenever previously returned [`EntryRef`](crate::EntryRef)s may point elsewhere
    /// (a root was rescanned, dropped or compacted, or the index was reloaded). Live updates alone
    /// keep refs valid. Read it under the same [`read`](Self::read) guard as the search that produced the refs.
    pub fn layout(&self) -> u64 {
        self.0.layout.load(Ordering::Relaxed)
    }

    pub fn is_scanning(&self) -> bool {
        self.0.scanning.load(Ordering::Relaxed)
    }

    /// Entries seen by the scan in progress (or the last one).
    pub fn scanned(&self) -> u64 {
        self.0.scanned.load(Ordering::Relaxed)
    }

    pub fn index_path(&self) -> &Path {
        &self.0.index_path
    }

    /// True while this process watches and saves the index (see [`Self::share`]).
    pub fn is_owner(&self) -> bool {
        lock(&self.0.owner).is_some()
    }

    /// Empty, or the oldest root was scanned more than [`STALE_AFTER`] ago.
    pub fn is_stale(&self) -> bool {
        self.read().indexed_at().is_none_or(|t| now_unix() - t > STALE_AFTER.as_secs() as i64)
    }

    /// Nobody kept the saved index current until just now.
    fn was_unwatched(&self) -> bool {
        stamp(&self.0.index_path).is_none_or(|(t, _)| t.elapsed().is_ok_and(|age| age > HANDOVER))
    }

    fn bump(&self) {
        self.0.generation.fetch_add(1, Ordering::Relaxed);
        self.0.dirty.store(true, Ordering::Relaxed);
    }

    /// Like [`bump`](Self::bump), for mutations that move entry ids. Call while holding the write guard.
    fn bump_layout(&self) {
        self.0.layout.fetch_add(1, Ordering::Relaxed);
        self.bump();
    }

    /// Scan `roots` (blocking), replacing the configured set, then persist.
    /// `None` keeps the current roots, falling back to the default drives.
    pub fn index(&self, roots: Option<Vec<PathBuf>>, excludes: Option<Vec<String>>, pace: Pace) -> Result<IndexReport> {
        let start = Instant::now();
        let roots = match roots {
            Some(r) => r,
            None => {
                let current = self.read().roots();
                if current.is_empty() { paths::default_roots() } else { current }
            }
        };
        let roots = roots
            .iter()
            .map(|r| paths::normalize_root(r))
            .collect::<std::io::Result<Vec<_>>>()?;
        let ex_list = {
            let mut db = self.write();
            if let Some(e) = excludes {
                db.excludes = e;
            }
            db.excludes.clone()
        };
        let ex = Excludes::new(&ex_list);

        self.0.scanned.store(0, Ordering::Relaxed);
        self.0.scanning.store(true, Ordering::Relaxed);
        let mut errors = Vec::new();
        let mut ok_roots = Vec::new();
        for root in &roots {
            match Shard::scan(root, &ex, &self.0.scanned, pace) {
                Ok(shard) => {
                    ok_roots.push(root.clone());
                    let mut db = self.write();
                    db.put_shard(shard);
                    self.bump_layout();
                }
                Err(e) => errors.push(format!("{}: {e}", root.display())),
            }
        }
        self.0.scanning.store(false, Ordering::Relaxed);
        {
            let mut db = self.write();
            let before = db.shards.len();
            db.retain_roots(&ok_roots);
            if db.shards.len() != before {
                self.bump_layout();
            }
        }
        self.save()?;
        Ok(IndexReport { entries: self.read().entry_count(), errors, elapsed: start.elapsed() })
    }

    /// Write the index file. Serializes under the read lock, writes to disk outside it.
    pub fn save(&self) -> Result<()> {
        let mut disk = lock(&self.0.disk);
        self.0.dirty.store(false, Ordering::Relaxed);
        let bytes = self.read().encode()?;
        Database::write_file(&self.0.index_path, &bytes)?;
        *disk = stamp(&self.0.index_path);
        Ok(())
    }

    /// Reload the index if another process replaced the file since this one last loaded or saved it.
    /// Returns true if it did.
    pub fn sync_from_disk(&self) -> bool {
        let mut disk = lock(&self.0.disk);
        let now = stamp(&self.0.index_path);
        if now.is_none() || now == *disk {
            return false;
        }
        // A file still being replaced fails to load; the next poll retries.
        let Ok(db) = Database::load(&self.0.index_path) else { return false };
        *disk = now;
        let mut guard = self.write();
        *guard = db;
        self.bump_layout();
        // Just loaded from disk: nothing to save.
        self.0.dirty.store(false, Ordering::Relaxed);
        true
    }

    /// Exclusively lock `<index>.<ext>`; `Ok(None)` if another process holds it.
    fn try_lock_file(&self, ext: &str) -> io::Result<Option<fs::File>> {
        let path = self.0.index_path.with_extension(ext);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let file = fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path)?;
        Ok(file.try_lock().is_ok().then_some(file))
    }

    fn try_own(&self) -> bool {
        let mut owner = lock(&self.0.owner);
        if owner.is_none()
            && let Ok(Some(file)) = self.try_lock_file("lock")
        {
            *owner = Some(file);
        }
        owner.is_some()
    }

    /// Another process holds the interactive claim.
    fn other_interactive_running(&self) -> bool {
        // The probe lock is dropped (released) at once; failing to open the file means no claimant.
        lock(&self.0.ui_claim).is_none() && matches!(self.try_lock_file("ui.lock"), Ok(None))
    }

    /// Stop watching, save, and let another process own the index.
    fn release(&self) {
        self.0.watch_epoch.fetch_add(1, Ordering::Relaxed);
        // Even when nothing changed: the file's age tells the next owner there was no gap.
        let _ = self.save();
        *lock(&self.0.owner) = None;
    }

    /// Watch and save the index in this process unless another process already does; otherwise
    /// follow that one by reloading the saved file, and take over once it exits. A
    /// [`Role::Background`] owner hands over while an interactive process runs. Returns immediately.
    /// On taking over, an empty index is built at once; one that is stale or was not being watched
    /// is rescanned quietly after `rescan_delay`.
    pub fn share(&self, rescan_delay: Duration, role: Role) {
        if role == Role::Interactive
            && let Ok(Some(file)) = self.try_lock_file("ui.lock")
        {
            *lock(&self.0.ui_claim) = Some(file);
        }
        let weak = Arc::downgrade(&self.0);
        std::thread::Builder::new()
            .name("fyndr-share".into())
            .spawn(move || {
                let mut rescan_at: Option<Instant> = None;
                loop {
                    let Some(inner) = weak.upgrade() else { return };
                    let live = Live(inner);
                    // A second window behaves like a background process.
                    let defer = live.other_interactive_running();
                    if live.is_owner() {
                        if defer {
                            live.release();
                            rescan_at = None;
                        }
                    } else if !defer && live.try_own() {
                        let unwatched = live.was_unwatched();
                        // Pick up the previous owner's final save.
                        live.sync_from_disk();
                        if live.read().shards.is_empty() {
                            let _ = live.index(None, None, Pace::Fast);
                        } else if unwatched || live.is_stale() {
                            rescan_at = Some(Instant::now() + rescan_delay);
                        }
                        live.watch();
                    } else {
                        live.sync_from_disk();
                    }
                    if rescan_at.is_some_and(|t| Instant::now() >= t) {
                        rescan_at = None;
                        let _ = live.index(None, None, Pace::Quiet);
                    }
                    drop(live);
                    std::thread::sleep(DISK_POLL);
                }
            })
            .expect("failed to spawn index sharing thread");
    }

    /// Keep the index current by watching every root. Returns immediately.
    pub fn watch(&self) {
        let roots = self.read().roots();
        let weak = Arc::downgrade(&self.0);
        let epoch = self.0.watch_epoch.load(Ordering::Relaxed);
        std::thread::Builder::new()
            .name("fyndr-watch".into())
            .spawn(move || watch_loop(weak, roots, epoch))
            .expect("failed to spawn watcher thread");
    }
}

/// Apply pending filesystem changes. Building lookup tables and compacting happen under the
/// read lock; the write lock is held only for the cheap swaps and per-path reconciles.
fn apply_pending(live: &Live, pending: &mut HashSet<PathBuf>) {
    let builds: Vec<LookupBuild> = {
        let db = live.read();
        db.shards
            .iter()
            .filter(|s| !s.has_lookup() && pending.iter().any(|p| s.owns(p)))
            .map(Shard::build_lookup)
            .collect()
    };
    {
        let mut db = live.write();
        for b in builds {
            if let Some(s) = db.shards.iter_mut().find(|s| s.id() == b.shard()) {
                s.install_lookup(b);
            }
        }
        let ex = Excludes::new(&db.excludes);
        let mut changed = false;
        for p in pending.drain() {
            if let Some(shard) = db.shards.iter_mut().find(|s| s.owns(&p)) {
                changed |= shard.reconcile(&p, &ex);
            }
        }
        if changed {
            live.bump();
        }
    }
    // Only this thread mutates shards in place, so a compacted copy stays current unless a rescan
    // or reload replaced the shard meanwhile (its id then differs and the copy is dropped).
    let compacted: Vec<(u64, Shard)> = {
        let db = live.read();
        db.shards.iter().filter(|s| s.needs_compaction()).map(|s| (s.id(), s.compacted())).collect()
    };
    if !compacted.is_empty() {
        let mut db = live.write();
        let mut swapped = false;
        for (id, fresh) in compacted {
            if let Some(s) = db.shards.iter_mut().find(|s| s.id() == id) {
                *s = fresh;
                swapped = true;
            }
        }
        if swapped {
            live.bump_layout();
        }
    }
}

fn watch_loop(weak: Weak<Inner>, roots: Vec<PathBuf>, epoch: u64) {
    let (tx, rx) = channel();
    let mut watcher = match notify::recommended_watcher(move |res| {
        let _ = tx.send(res);
    }) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("fyndr: filesystem watching unavailable: {e}");
            return;
        }
    };
    for root in &roots {
        if let Err(e) = watcher.watch(root, RecursiveMode::Recursive) {
            eprintln!("fyndr: cannot watch {}: {e}", root.display());
        }
    }
    let data_dir = paths::data_dir();
    let mut pending: HashSet<PathBuf> = HashSet::new();
    let mut first_pending: Option<Instant> = None;
    let mut rescan = false;
    let mut last_save = Instant::now();
    let mut last_sync = Instant::now();

    loop {
        let quiet = match rx.recv_timeout(QUIET) {
            Ok(Ok(ev)) => {
                rescan |= ev.need_rescan();
                if !matches!(ev.kind, EventKind::Access(_)) {
                    for p in ev.paths {
                        if !p.starts_with(&data_dir) {
                            pending.insert(p);
                            first_pending.get_or_insert_with(Instant::now);
                        }
                    }
                }
                false
            }
            Ok(Err(_)) => false,
            Err(RecvTimeoutError::Timeout) => true,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let Some(inner) = weak.upgrade() else { return };
        let live = Live(inner);
        if live.0.watch_epoch.load(Ordering::Relaxed) != epoch {
            return;
        }

        if last_sync.elapsed() >= DISK_POLL {
            // `fyndr index` or a follower's manual rescan replaced the file.
            live.sync_from_disk();
            last_sync = Instant::now();
        }
        let overdue = first_pending.is_some_and(|t| t.elapsed() >= MAX_BATCH_AGE);
        if rescan && (quiet || overdue) {
            rescan = false;
            pending.clear();
            first_pending = None;
            let _ = live.index(None, None, Pace::Quiet);
        } else if !pending.is_empty() && (quiet || overdue) {
            apply_pending(&live, &mut pending);
            first_pending = None;
        }
        if live.0.dirty.load(Ordering::Relaxed) && last_save.elapsed() >= SAVE_INTERVAL {
            let _ = live.save();
            last_save = Instant::now();
        }
    }
}
