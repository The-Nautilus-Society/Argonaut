//! "Import then clean up": deleting The Argonaut's own copy of files that every
//! Hydrus client they go to has.
//!
//! A file is only deleted when
//! - it was sent to each of its target clients (the sync state is "done"),
//! - each of those clients says, when asked right now, that it has the
//!   file by its SHA-256 (not trashed, not deleted),
//! - the file on disk still hashes to that SHA-256, and
//! - it lies inside The Argonaut's download folder (never in Hydrus's storage).
//!
//! The library keeps its record (post, file, hash), so the file still
//! counts as downloaded and plays from Hydrus's storage. Folders left with
//! nothing but link files and the post's .json are removed too.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use r2d2_sqlite::rusqlite::params;
use serde::Serialize;

use crate::core::Core;
use crate::error::Result;
use crate::hydrus::{Api, FileState, HydrusClient};

/// Files a folder may still hold and count as empty: link files The Argonaut
/// writes, and the post's metadata.
const LEFTOVER_EXTS: &[&str] = &["url", "webloc", "desktop"];
/// Files per lookup.
const CHUNK: usize = 100;
const BUSY_FILES: usize = 50;
const BUSY_ROWS: usize = 5000;

#[derive(Debug, Clone)]
struct Candidate {
    dest: String,
    sha: String,
    size: i64,
    clients: Vec<String>,
}

type Posts = BTreeSet<(String, String)>;

// All active library references to one physical pathname must be safe to
// remove, not just whichever deduplicated alias finished sending first.
fn alias_targets(
    conn: &r2d2_sqlite::rusqlite::Connection,
    resolver: &crate::hydrus_push::Targets,
    dest: &str,
    sha: &str,
) -> Result<Option<(Vec<String>, Posts)>> {
    let mut rows = conn.prepare_cached(&format!(
        "SELECT id, site, service, creator_id, post_id, sha256, quality IS NULL
         FROM library_files WHERE dest=?1 COLLATE {} AND missing_at IS NULL",
        crate::download::PATH_COLLATION,
    ))?;
    let mut synced = conn.prepare_cached(
        "SELECT 1 FROM hydrus_sync s JOIN hydrus_files f ON f.client_id=s.client_id
         WHERE s.library_id=?1 AND s.client_id=?2 AND s.state='done'
           AND f.sha256=?3 AND f.state='present'",
    )?;
    let mut aliases = rows.query([dest])?;
    let mut clients = BTreeSet::new();
    let mut posts = BTreeSet::new();
    while let Some(row) = aliases.next()? {
        let (id, site, service, creator, post, expected, original): (i64, String, String, String, String, Option<String>, bool) =
            (row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?);
        if !original || !expected.as_deref().is_some_and(|h| h.eq_ignore_ascii_case(sha)) {
            return Ok(None);
        }
        let targets = resolver.clients(&site, &service, &creator, &post);
        if targets.is_empty() { return Ok(None); }
        for client in targets {
            if !synced.exists(params![id, client.id, sha])? { return Ok(None); }
            clients.insert(client.id);
        }
        posts.insert((service, post));
    }
    Ok((!clients.is_empty()).then(|| (clients.into_iter().collect(), posts)))
}

/// What a clean-up would remove (the dry run).
#[derive(Debug, Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupPlan {
    pub files: i64,
    pub bytes: i64,
    pub posts: i64,
    /// A few of the files, for the summary.
    pub sample: Vec<String>,
    /// Target clients that aren't online: their files wait.
    pub offline: Vec<String>,
}

/// What a clean-up did.
#[derive(Debug, Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupResult {
    pub files: i64,
    pub bytes: i64,
    pub folders: i64,
    /// Not deleted: Hydrus didn't confirm it, or the file changed.
    pub kept: i64,
    pub failed: i64,
    /// Distinct destination client/hash pairs checked during this run.
    pub destination_verified: i64,
    /// API membership confirmed, no local mapping available for a byte check.
    pub destination_api_only: i64,
}

fn ext_of(name: &str) -> String {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// Files that are sent and known to be in every target client, by what
/// The Argonaut recorded (no Hydrus calls).
fn candidates(core: &Core, cursor: Option<i64>) -> Result<(Vec<Candidate>, i64)> {
    let root = core.download_root();
    let hydrus_dirs = hydrus_dirs(core);
    let resolver = crate::hydrus_push::Targets::load(core);
    let conn = core.db.conn()?;
    let mut st = conn.prepare(
        "SELECT id, dest, sha256 FROM library_files
         WHERE id>?1 AND missing_at IS NULL AND quality IS NULL AND sha256 IS NOT NULL AND length(sha256)=64
         ORDER BY id",
    )?;
    let mut rows = st.query([cursor.unwrap_or(0)])?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut scanned = 0;
    let mut last = 0;
    loop {
        if cursor.is_some() && (out.len() >= BUSY_FILES || scanned >= BUSY_ROWS) {
            return Ok((out, last));
        }
        let Some(row) = rows.next()? else { break; };
        last = row.get(0)?;
        scanned += 1;
        let dest: String = row.get(1)?;
        let sha: String = row.get::<_, String>(2)?.to_ascii_lowercase();
        if !sha.bytes().all(|b| b.is_ascii_hexdigit()) || crate::hydrus_push::is_archive(&dest) { continue; }
        let key = if crate::download::PATH_COLLATION == "NOCASE" { dest.to_ascii_lowercase() } else { dest.clone() };
        if !seen.insert(key) { continue; }
        let path = Path::new(&dest);
        if !path.starts_with(&root) || hydrus_dirs.iter().any(|d| path.starts_with(d)) { continue; }
        let Some((clients, _)) = alias_targets(&conn, &resolver, &dest, &sha)? else { continue; };
        if cursor.is_some() && clients.iter().any(|id| !core.hydrus.is_online(id)) { continue; }
        let Ok(meta) = std::fs::symlink_metadata(path) else { continue; };
        if !meta.is_file() { continue; }
        out.push(Candidate { dest, sha, size: meta.len() as i64, clients });
    }
    Ok((out, 0))
}

fn hydrus_dirs(core: &Core) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for c in core.settings().hydrus.clients {
        if let Ok(map) = crate::hydrus_store::folder_map(core, &c.id) {
            dirs.extend(map.into_values().map(PathBuf::from));
        }
        dirs.extend(c.storage_roots.iter().map(PathBuf::from));
    }
    dirs
}

/// Canonicalize mapped storage parents once, even when Hydrus has 4096
/// nested shards. Retain exact shard suffixes, not the entire parent drive.
fn canonical_hydrus_dirs(core: &Core) -> Vec<PathBuf> {
    let mut bases: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
    let mut out = HashSet::new();
    for c in core.settings().hydrus.clients {
        for root in c.storage_roots.iter().map(PathBuf::from) {
            if let Some(real) = bases.entry(root.clone()).or_insert_with(|| root.canonicalize().ok()) {
                out.insert(real.clone());
            }
        }
        if let Ok(map) = crate::hydrus_store::folder_map(core, &c.id) {
            for dir in map.into_values().map(PathBuf::from) {
                let Some(parent) = dir.parent() else { continue; };
                let base = if dir.file_name().is_some_and(|name| name.len() == 1) {
                    parent.parent().unwrap_or(parent)
                } else { parent };
                let Ok(suffix) = dir.strip_prefix(base) else { continue; };
                if let Some(real) = bases.entry(base.to_owned()).or_insert_with(|| base.canonicalize().ok()) {
                    out.insert(real.join(suffix));
                }
            }
        }
    }
    out.into_iter().collect()
}

fn clients_by_id(core: &Core) -> HashMap<String, HydrusClient> {
    core.settings()
        .hydrus
        .clients
        .into_iter()
        .map(|c| (c.id.clone(), c))
        .collect()
}

/// The dry run: what a clean-up would remove now.
pub fn preview(core: &Core) -> Result<CleanupPlan> {
    let (cands, _) = candidates(core, None)?;
    let by_id = clients_by_id(core);
    let mut plan = CleanupPlan::default();
    let mut posts = HashSet::new();
    let mut offline = BTreeSet::new();
    for c in &cands {
        plan.files += 1;
        plan.bytes += c.size;
        if let Some(dir) = Path::new(&c.dest).parent() {
            posts.insert(dir.to_path_buf());
        }
        if plan.sample.len() < 8 {
            plan.sample.push(c.dest.clone());
        }
        for id in &c.clients {
            if !core.hydrus.is_online(id) {
                if let Some(cl) = by_id.get(id) {
                    offline.insert(cl.name.clone());
                }
            }
        }
    }
    plan.posts = posts.len() as i64;
    plan.offline = offline.into_iter().collect();
    Ok(plan)
}

/// Delete The Argonaut's copies Hydrus has, after confirming each one with
/// every target client and re-hashing it. Files of clients that are
/// offline wait for the next run.
pub async fn run(core: &Arc<Core>) -> Result<CleanupResult> {
    run_inner(core, false, None).await
}

pub(crate) async fn run_automatic(core: &Arc<Core>, busy_cursor: Option<&mut i64>) -> Result<CleanupResult> {
    run_inner(core, true, busy_cursor).await
}

/// Reclaim the just-synced physical pathname without scanning the library.
pub(crate) async fn after_import(core: &Arc<Core>, dest: &str, sha: &str) -> Result<CleanupResult> {
    if !core.settings().hydrus.clean_up || crate::hydrus_push::imports_paused(core)? {
        return Ok(CleanupResult::default());
    }
    let (owner, dest, sha) = (core.clone(), dest.to_owned(), sha.to_ascii_lowercase());
    let candidate = tokio::task::spawn_blocking(move || -> Result<Option<Candidate>> {
        let path = Path::new(&dest);
        if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit())
            || crate::hydrus_push::is_archive(&dest)
            || !path.starts_with(owner.download_root())
            || hydrus_dirs(&owner).iter().any(|d| path.starts_with(d)) {
            return Ok(None);
        }
        let Ok(meta) = std::fs::symlink_metadata(path) else { return Ok(None); };
        if !meta.is_file() { return Ok(None); }
        let resolver = crate::hydrus_push::Targets::load(&owner);
        let conn = owner.db.conn()?;
        let Some((clients, _)) = alias_targets(&conn, &resolver, &dest, &sha)? else { return Ok(None); };
        Ok(Some(Candidate { dest, sha, size: meta.len() as i64, clients }))
    }).await.map_err(|e| crate::error::Error::Other(e.to_string()))??;
    run_selected(core, true, candidate.into_iter().collect(), true).await
}

async fn run_inner(core: &Arc<Core>, automatic: bool, busy_cursor: Option<&mut i64>) -> Result<CleanupResult> {
    if automatic && (!core.settings().hydrus.clean_up || crate::hydrus_push::imports_paused(core).unwrap_or(true)) { return Ok(CleanupResult::default()); }
    let c2 = core.clone();
    let cursor = busy_cursor.as_deref().copied();
    let (cands, next) = tokio::task::spawn_blocking(move || candidates(&c2, cursor))
        .await
        .map_err(|e| crate::error::Error::Other(e.to_string()))??;
    if let Some(cursor) = busy_cursor { *cursor = next; }
    run_selected(core, automatic, cands, false).await
}

async fn run_selected(core: &Arc<Core>, automatic: bool, cands: Vec<Candidate>, targeted: bool) -> Result<CleanupResult> {
    let paused = || automatic && (!core.settings().hydrus.clean_up || crate::hydrus_push::imports_paused(core).unwrap_or(true));
    let mut out = CleanupResult::default();
    if paused() { return Ok(out); }
    if cands.is_empty() {
        return Ok(out);
    }
    let by_id = clients_by_id(core);

    // Ask each client about its files right now.
    let mut per_client: HashMap<String, HashSet<String>> = HashMap::new();
    for c in &cands {
        for id in &c.clients {
            per_client
                .entry(id.clone())
                .or_default()
                .insert(c.sha.clone());
        }
    }
    let mut confirmed: HashMap<String, HashMap<String, FileState>> = HashMap::new();
    let mut apis = HashMap::new();
    for (id, hashes) in per_client {
        let Some(client) = by_id.get(&id) else {
            continue;
        };
        if !core.hydrus.is_online(&id) {
            continue;
        }
        let Ok(api) = Api::for_core(core, client) else { continue };
        let set = confirmed.entry(id.clone()).or_default();
        let hashes: Vec<_> = hashes.into_iter().collect();
        for chunk in hashes.chunks(CHUNK) {
            if paused() { return Ok(out); }
            match api.file_states(chunk).await {
                Ok(states) => {
                    let _ = crate::hydrus_push::record_states(core, &id, &states);
                    set.extend(
                        states
                            .into_iter()
                            .filter(|s| s.state == "present")
                            .map(|s| (s.hash.to_ascii_lowercase(), s)),
                    );
                }
                Err(e) => {
                    log::warn!("hydrus {}: clean-up lookup failed: {e}", client.name);
                    break;
                }
            }
        }
        apis.insert(id, api);
    }

    let root = core.download_root();
    let excluded = hydrus_dirs(core);
    let excluded_real = canonical_hydrus_dirs(core);
    // Local clients with incomplete shard maps must not degrade to
    // remote API-only deletion just because one shard was not learned.
    let local_clients: HashSet<_> = by_id.values().filter(|client|
        !client.storage_roots.is_empty() ||
        crate::hydrus_store::folder_map(core, &client.id).map_or(true, |map| !map.is_empty())
    ).map(|client| client.id.clone()).collect();
    let mut dirs: HashMap<PathBuf, Posts> = HashMap::new();
    // (passed, mapped byte verification) per client and SHA.
    let mut verified: HashMap<(String, String), (bool, bool)> = HashMap::new();
    for c in cands {
        if paused() { break; }
        // Verify each destination's actual mapped bytes just once per hash
        // and client during this cleanup, including legacy "done" rows.
        // Remote clients without any mapping retain the explicit API-only
        // cleanup setting; a mapped but unavailable file does not qualify.
        let mut ok = true;
        for id in &c.clients {
            if paused() { ok = false; break; }
            let Some(state) = confirmed.get(id).and_then(|s| s.get(&c.sha)) else { ok = false; break; };
            let key = (id.clone(), c.sha.clone());
            let passed = if let Some((passed, _)) = verified.get(&key) {
                *passed
            } else {
                let Some(api) = apis.get(id) else { ok = false; break; };
                let Some(client) = by_id.get(id) else { ok = false; break; };
                let proof = match crate::hydrus_push::verify_import_destination(core, api, client, &c.sha, Some(state)).await {
                    Ok(note) if note == crate::hydrus_push::VERIFIED_IMPORT => {
                        out.destination_verified += 1;
                        (true, true)
                    }
                    Ok(_) if !local_clients.contains(id) => {
                        out.destination_api_only += 1;
                        (true, false)
                    }
                    Ok(_) => {
                        log::warn!("clean-up: {} kept (Hydrus {} has local storage but this shard is unmapped)", c.dest, client.name);
                        (false, false)
                    }
                    Err(e) => {
                        log::warn!("clean-up: {} kept (Hydrus {}: {e})", c.dest, client.name);
                        (false, false)
                    }
                };
                verified.insert(key, proof);
                proof.0
            };
            if !passed { ok = false; break; }
        }
        if !ok { out.kept += 1; continue; }

        // One actual shard per target hash, not every folder in the map:
        // a mapped shard can itself be a junction. Its true location must
        // never be treated as an Argonaut source.
        let mut target_shards = Vec::new();
        let mut shard_unavailable = false;
        for id in &c.clients {
            if let Some(shard) = crate::hydrus_store::mapped_shard(core, id, &c.sha)? {
                match shard.canonicalize() {
                    Ok(dir) => target_shards.push(dir),
                    Err(_) => { shard_unavailable = true; break; }
                }
            }
        }
        if shard_unavailable { out.kept += 1; continue; }

        // Serialize the source hash and unlink of one pathname with
        // finishing downloads; prioritize correctness on failing storage.
        let _save = core.content_commit.lock().await;
        let path = Path::new(&c.dest);
        let current_root = core.download_root();
        let canonical = path.canonicalize().ok();
        if paused() || current_root != root || !crate::download::managed_file(&current_root, path)
            || excluded.iter().any(|dir| path.starts_with(dir))
            || canonical.as_ref().is_none_or(|real| excluded_real.iter().chain(&target_shards).any(|dir| real.starts_with(dir))) {
            out.kept += 1;
            continue;
        }
        let dest = c.dest.clone();
        let sha = c.sha.clone();
        let same = tokio::task::spawn_blocking(move || crate::library_verify::verify_path(Path::new(&dest), &current_root, &sha))
            .await.ok() == Some(crate::library_verify::Outcome::Matched);
        if paused() { break; }
        if !same {
            log::warn!("clean-up: {} changed or unreadable since it was sent, kept", c.dest);
            out.kept += 1;
            continue;
        }

        // Re-read all aliases and routes after the long API and hash work.
        // A new target or pending alias is never covered by stale proof.
        let resolver = crate::hydrus_push::Targets::load(core);
        let mut conn = core.db.conn()?;
        let tx = conn.write_transaction()?;
        let Some((clients, posts)) = alias_targets(&tx, &resolver, &c.dest, &c.sha)? else {
            out.kept += 1;
            continue;
        };
        // A remote-only proof cannot cover a client whose local mapping
        // or roots were added while the source was hashed. No FS calls
        // are made inside this database write transaction.
        let current_clients = clients_by_id(core);
        let mut valid = true;
        for id in &clients {
            match verified.get(&(id.clone(), c.sha.clone())) {
                Some((true, true)) => {},
                Some((true, false)) => {
                    let configured = current_clients.get(id).is_some_and(|c| !c.storage_roots.is_empty());
                    let mapped: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM hydrus_folders WHERE client_id=?1)",
                        [id], |r| r.get(0))?;
                    if configured || mapped { valid = false; break; }
                }
                _ => { valid = false; break; }
            }
        }
        if !valid { out.kept += 1; continue; }
        let removed = std::fs::remove_file(&c.dest);
        if removed.as_ref().map_or_else(|e| e.kind() == std::io::ErrorKind::NotFound, |_| true) {
            tx.execute(&format!("UPDATE library_files SET missing_at=?2, checked_at=?2 WHERE dest=?1 COLLATE {}",
                crate::download::PATH_COLLATION), params![c.dest, crate::db::now()])?;
            tx.commit()?;
        }
        match removed {
            Ok(()) => {
                out.files += 1;
                out.bytes += c.size;
                if let Some(dir) = Path::new(&c.dest).parent() {
                    dirs.entry(dir.to_path_buf()).or_default().extend(posts);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                log::warn!("clean-up: could not delete {}: {e}", c.dest);
                out.failed += 1;
            }
        }
    }
    if targeted && !dirs.is_empty() && !paused() {
        // Only inspect the affected directory and ancestors. A full pending
        // queue scan per import is expensive on large libraries.
        for (dir, posts) in dirs.drain() {
            if paused() { break; }
            match tidy_after_import(core, &dir, &posts, &root, &excluded_real).await {
                Ok(n) => out.folders += n,
                Err(e) => log::warn!("clean-up: kept post metadata because the queue could not be checked: {e}"),
            }
        }
    }
    if !dirs.is_empty() && !paused() {
        // Read after Hydrus requests and file checks, not from the earlier
        // candidate snapshot. If the queue cannot be read, keep metadata.
        let pending = core.db.conn().and_then(|conn| Pending::load(&conn, &root));
        match pending {
            Ok(pending) => for (dir, posts) in dirs {
                if posts.is_disjoint(&pending.posts) {
                    let post_ids = posts.into_iter().map(|(_, id)| id).collect();
                    out.folders += tidy(&dir, &root, &post_ids, &pending.folders);
                }
            },
            Err(e) => log::warn!("clean-up: kept post metadata because the queue could not be read: {e}"),
        }
    }
    if out.files > 0 {
        log::info!(
            "clean-up: deleted {} files ({} bytes) Hydrus has, {} folders; {} mapped destination checks, {} API-only confirmations",
            out.files,
            out.bytes,
            out.folders,
            out.destination_verified,
            out.destination_api_only
        );
    }
    Ok(out)
}

/// Whether a folder holds nothing but link files and post metadata.
fn only_leftovers(dir: &Path, post_ids: &BTreeSet<String>) -> Option<Vec<PathBuf>> {
    let mut files = Vec::new();
    for e in std::fs::read_dir(dir).ok()? {
        let e = e.ok()?;
        let p = e.path();
        if !e.file_type().ok()?.is_file() {
            return None;
        }
        let name = e.file_name().to_string_lossy().into_owned();
        let leftover = LEFTOVER_EXTS.contains(&ext_of(&name).as_str())
            || name == "post.json"
            || post_ids
                .iter()
                .any(|id| name == format!("{}.json", crate::paths::sanitize(id)));
        if !leftover {
            return None;
        }
        files.push(p);
    }
    Some(files)
}

#[derive(Default)]
struct Pending {
    posts: BTreeSet<(String, String)>,
    folders: HashSet<PathBuf>,
}

impl Pending {
    fn load(conn: &r2d2_sqlite::rusqlite::Connection, root: &Path) -> Result<Self> {
        let mut pending = Self::default();
        let mut stmt = conn.prepare("SELECT service, post_id, dest FROM downloads WHERE status != 'done'")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            pending.posts.insert((row.get(0)?, row.get(1)?));
            let dest: String = row.get(2)?;
            // A custom path template can put different posts in the same
            // folder. Keep that folder and any parent containing its queue.
            let path = Path::new(&dest);
            for dir in path.ancestors().skip(1).take_while(|d| d.starts_with(root) && *d != root) {
                pending.folders.insert(dir.to_owned());
            }
        }
        Ok(pending)
    }
}

/// Use the same locked post-folder guard after an incremental clean-up.
async fn tidy_after_import(core: &Arc<Core>, dir: &Path, posts: &Posts, root: &Path,
                           excluded_real: &[PathBuf]) -> Result<i64> {
    let _save = core.content_commit.lock().await;
    if core.download_root() != root || !core.settings().hydrus.clean_up
        || crate::hydrus_push::imports_paused(core)? { return Ok(0); }
    let mut conn = core.db.conn()?;
    let tx = conn.write_transaction()?;
    let removed = tidy_targeted(&tx, dir, root, posts, excluded_real)?;
    tx.commit()?;
    Ok(removed)
}

/// Indexed prefix search for any unfinished download under a directory.
fn pending_under(conn: &r2d2_sqlite::rusqlite::Connection, dir: &Path) -> Result<bool> {
    let base = dir.to_str().ok_or_else(|| crate::error::Error::other("non-Unicode cleanup path"))?;
    // Windows accepts either separator. Escape LIKE wildcards in the path
    // itself so a post name containing '%' cannot authorize removal.
    let pattern = |p: &str, sep: char| format!("{}{sep}%", p.replace('!', "!!").replace('%', "!%").replace('_', "!_"));
    let normalized = if cfg!(windows) { base.replace('\\', "/") } else { base.to_owned() };
    let dest = if cfg!(windows) { "replace(dest,char(92),'/')" } else { "dest" };
    let mut st = conn.prepare_cached(&format!(
        "SELECT EXISTS(SELECT 1 FROM downloads WHERE status!='done' AND {dest} LIKE ?1 ESCAPE '!')",
    ))?;
    Ok(st.query_row([pattern(&normalized, '/')], |r| r.get(0))?)
}

fn tidy_targeted(conn: &r2d2_sqlite::rusqlite::Connection, dir: &Path, root: &Path, posts: &Posts,
                 excluded_real: &[PathBuf]) -> Result<i64> {
    let Some(real_root) = root.canonicalize().ok() else { return Ok(0); };
    for (service, post) in posts {
        let pending: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM downloads WHERE service=?1 AND post_id=?2 AND status!='done')",
            params![service, post], |r| r.get(0),
        )?;
        if pending { return Ok(0); }
    }
    let mut removed = 0;
    let mut d = dir.to_path_buf();
    let mut ids: BTreeSet<String> = posts.iter().map(|(_, id)| id.clone()).collect();
    while d.starts_with(root) && d != root {
        let Some(real) = d.canonicalize().ok() else { break; };
        if real == real_root || !real.starts_with(&real_root)
            || excluded_real.iter().any(|p| real.starts_with(p) || p.starts_with(&real))
            || !std::fs::symlink_metadata(&d).is_ok_and(|m| m.file_type().is_dir() && !m.file_type().is_symlink()) {
            break;
        }
        let Some(files) = only_leftovers(&d, &ids) else { break; };
        if pending_under(conn, &d)? { break; }
        for f in files { let _ = std::fs::remove_file(f); }
        if std::fs::remove_dir(&d).is_err() { break; }
        removed += 1;
        ids.clear();
        let Some(parent) = d.parent() else { break; };
        d = parent.to_path_buf();
    }
    Ok(removed)
}

/// Remove `dir` and the folders above it (up to `root`) when only link
/// files and post metadata are left. Returns folders removed.
fn tidy(dir: &Path, root: &Path, post_ids: &BTreeSet<String>, pending: &HashSet<PathBuf>) -> i64 {
    let mut removed = 0;
    let mut d = dir.to_path_buf();
    let mut ids = post_ids.clone();
    while d.starts_with(root) && d != root && !pending.contains(&d) {
        let Some(files) = only_leftovers(&d, &ids) else {
            break;
        };
        for f in files {
            let _ = std::fs::remove_file(f);
        }
        if std::fs::remove_dir(&d).is_err() {
            break;
        }
        removed += 1;
        // Above the post folder only link files count as leftovers.
        ids.clear();
        match d.parent() {
            Some(p) => d = p.to_path_buf(),
            None => break,
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tidies_only_leftover_folders() {
        let tmp = std::env::temp_dir().join(format!("argonaut-tidy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let creator = tmp.join("creator");
        let post = creator.join("post");
        let other = creator.join("other");
        std::fs::create_dir_all(&post).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(post.join("123.desktop"), "x").unwrap();
        std::fs::write(post.join("post.json"), "{}").unwrap();
        std::fs::write(other.join("keep.png"), "x").unwrap();
        std::fs::write(creator.join("Name.url"), "x").unwrap();
        let ids: BTreeSet<String> = ["123".to_string()].into();
        // The post folder goes; the creator folder stays (another post is in it).
        assert_eq!(tidy(&post, &tmp, &ids, &HashSet::new()), 1);
        assert!(!post.exists());
        assert!(creator.join("Name.url").exists());
        // Once the other post is gone too, the creator folder goes, but never the root.
        std::fs::remove_file(other.join("keep.png")).unwrap();
        assert_eq!(tidy(&other, &tmp, &BTreeSet::new(), &HashSet::new()), 2);
        assert!(!creator.exists());
        assert!(tmp.exists());
        // A folder with other files stays.
        let p2 = tmp.join("p2");
        std::fs::create_dir_all(&p2).unwrap();
        std::fs::write(p2.join("notes.txt"), "x").unwrap();
        assert_eq!(tidy(&p2, &tmp, &BTreeSet::new(), &HashSet::new()), 0);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn keeps_metadata_until_the_last_queued_file_finishes() {
        let tmp = std::env::temp_dir().join(format!("argonaut-pending-tidy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let post = tmp.join("creator").join("post_%");
        std::fs::create_dir_all(&post).unwrap();
        std::fs::write(post.join("post.json"), r#"{"password":"fixture"}"#).unwrap();
        std::fs::write(post.join("123.url"), "fixture link").unwrap();
        let db = r2d2_sqlite::rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(include_str!("schema.sql")).unwrap();
        db.execute(
            "INSERT INTO downloads (site, service, creator_id, creator_name, post_id, url,
                                    dest, name, created_at, updated_at)
             VALUES ('cumst', 'patreon', 'creator', 'Creator', '123', 'file', ?1, 'later.mp4', 0, 0)",
            [post.join("later.mp4").to_string_lossy().as_ref()],
        ).unwrap();
        let ids = ["123".to_string()].into();
        let pending = Pending::load(&db, &tmp).unwrap();
        assert!(pending.posts.contains(&("patreon".into(), "123".into())));
        assert_eq!(tidy(&post, &tmp, &ids, &pending.folders), 0);
        assert!(post.join("post.json").exists());
        assert!(post.join("123.url").exists());
        let posts = [("patreon".into(), "123".into())].into();
        assert!(pending_under(&db, &post).unwrap());
        assert_eq!(tidy_targeted(&db, &post, &tmp, &posts, &[]).unwrap(), 0);
        assert!(post.join("post.json").exists());
        db.execute("UPDATE downloads SET status = 'done'", []).unwrap();
        let pending = Pending::load(&db, &tmp).unwrap();
        assert!(pending.posts.is_empty());
        assert!(!pending_under(&db, &post).unwrap());
        assert_eq!(tidy_targeted(&db, &post, &tmp, &posts, &[]).unwrap(), 2);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
