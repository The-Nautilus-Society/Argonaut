//! Reading files straight from a Hydrus client's file storage.
//!
//! Hydrus keeps each file as `<sha256><ext>` in a folder named after the
//! first hex characters of its hash (`f3a/` for "3a…", or `f3ab/` with a
//! finer split). Those folders can be spread over several drives, and each
//! moves as a whole, so The Argonaut keeps a small map of prefix -> folder per
//! client (at most 256 or 4096 entries). Normal lookups never list the folders' files:
//! a Hydrus collection can hold millions of them, and only the files
//! The Argonaut knows are ever looked up, one path check each.
//!
//! The map is learnt from Hydrus (its storage locations, or the paths of
//! files it reports) and from storage folders the user gives. Once known it
//! works without the API, so files keep playing while Hydrus is closed. A
//! folder that can't be reached (unplugged drive, NAS offline) stays in the
//! map, is reported as unreachable, and is used again once it is back. A
//! folder moved to another known root is found there again.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use r2d2_sqlite::rusqlite::{params, OptionalExtension};

use crate::core::Core;
use crate::error::Result;
use crate::hydrus::{Api, HydrusClient};

/// `f3a` / `f3ab` -> `3a` / `3ab`; `None` for other names (thumbnail
/// folders `t3a`, anything else).
pub fn prefix_of_folder(name: &str) -> Option<String> {
    let rest = name.strip_prefix('f')?;
    ((2..=3).contains(&rest.len()) && rest.chars().all(|c| c.is_ascii_hexdigit()))
        .then(|| rest.to_ascii_lowercase())
}

/// The prefix -> folder map of a client.
pub fn folder_map(core: &Core, client_id: &str) -> Result<BTreeMap<String, String>> {
    let conn = core.db.conn()?;
    let mut st = conn.prepare("SELECT prefix, dir FROM hydrus_folders WHERE client_id = ?1")?;
    let rows = st
        .query_map([client_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<std::result::Result<BTreeMap<_, _>, _>>()?;
    Ok(rows)
}

fn put(core: &Core, client_id: &str, prefix: &str, dir: &str) -> Result<bool> {
    let n = core.db.conn()?.execute(
        "INSERT INTO hydrus_folders (client_id, prefix, dir) VALUES (?1, ?2, ?3)
         ON CONFLICT(client_id, prefix) DO UPDATE SET dir = excluded.dir WHERE dir != excluded.dir",
        params![client_id, prefix, dir],
    )?;
    Ok(n > 0)
}

/// The folder a hash's file is in, by the longest matching prefix.
fn dir_for<'a>(map: &'a BTreeMap<String, String>, sha256: &str) -> Option<&'a String> {
    let h = sha256.to_ascii_lowercase();
    map.get(h.get(..3).unwrap_or(""))
        .or_else(|| map.get(h.get(..2).unwrap_or("")))
}

/// Learn the folder of one file from its full path (as Hydrus reports it).
pub fn learn_from_path(core: &Core, client_id: &str, file_path: &str) -> Result<bool> {
    let p = Path::new(file_path);
    let Some(dir) = p.parent() else {
        return Ok(false);
    };
    let Some(prefix) = prefix_of_dir(dir)
    else {
        return Ok(false);
    };
    put(core, client_id, &prefix, &dir.to_string_lossy())
}

/// A direct fXX/fXXX folder or a finer nested fXX/X subfolder.
fn prefix_of_dir(dir: &Path) -> Option<String> {
    let name = dir.file_name()?.to_str()?;
    if let Some(prefix) = prefix_of_folder(name) {
        return Some(prefix);
    }
    if name.len() != 1 || !name.as_bytes()[0].is_ascii_hexdigit() {
        return None;
    }
    let parent = prefix_of_folder(dir.parent()?.file_name()?.to_str()?)?;
    (parent.len() == 2).then(|| format!("{parent}{}", name.to_ascii_lowercase()))
}

/// Find shard directories only, never enumerate their files here. Hydrus
/// can split fXX into sixteen nested hex digits.
fn folders_in_root(root: &Path, finer: bool) -> Vec<(String, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut folders = Vec::new();
    for e in rd.flatten() {
        if !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Some(prefix) = e.file_name().to_str().and_then(prefix_of_folder) else {
            continue;
        };
        let path = e.path();
        if finer && prefix.len() == 2 {
            // Probe sixteen names, rather than reading a potentially huge fXX.
            for x in b"0123456789abcdef" {
                let name = (*x as char).to_string();
                for child_name in [name.clone(), name.to_ascii_uppercase()] {
                    let child = path.join(child_name);
                    if child.is_dir() {
                        folders.push((format!("{prefix}{name}"), child));
                        break;
                    }
                }
            }
        }
        folders.push((prefix, path));
    }
    folders
}

/// Roots worth looking in: the user's storage folders and the parents of
/// every folder already in the map.
fn known_roots(c: &HydrusClient, map: &BTreeMap<String, String>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    c.storage_roots
        .iter()
        .map(PathBuf::from)
        .chain(
            map.values()
                .filter_map(|d| {
                    let dir = Path::new(d);
                    let parent = dir.parent()?;
                    if dir.file_name()?.to_str()?.len() == 1 {
                        parent.parent().map(Path::to_path_buf)
                    } else {
                        Some(parent.to_path_buf())
                    }
                }),
        )
        .filter(|r| seen.insert(r.clone()))
        .collect()
}

/// Bring the map up to date without the API: add the user's storage
/// folders, find moved folders under the known roots, and count the ones
/// that can't be reached. Returns `(folders, unreachable)`.
pub fn refresh(core: &Core, c: &HydrusClient) -> Result<(i64, i64)> {
    refresh_folders(core, c, false)
}

fn refresh_folders(core: &Core, c: &HydrusClient, finer: bool) -> Result<(i64, i64)> {
    let mut map = folder_map(core, &c.id)?;
    let roots = known_roots(c, &map);
    let discover = if finer { roots.clone() } else { c.storage_roots.iter().map(PathBuf::from).collect() };
    for root in &discover {
        for (prefix, dir) in folders_in_root(root, finer) {
            if map.get(&prefix).map(|d| Path::new(d).is_dir()) != Some(true) {
                put(core, &c.id, &prefix, &dir.to_string_lossy())?;
                map.insert(prefix, dir.to_string_lossy().into());
            }
        }
    }
    let mut unreachable = 0;
    for (prefix, dir) in &map {
        if Path::new(dir).is_dir() { continue; }
        let found = roots.iter().find_map(|root| {
            let direct = root.join(format!("f{prefix}"));
            if direct.is_dir() { return Some(direct); }
            if prefix.len() == 3 {
                let nested = root.join(format!("f{}", &prefix[..2])).join(&prefix[2..]);
                if nested.is_dir() { return Some(nested); }
            }
            None
        });
        if let Some(path) = found {
            put(core, &c.id, prefix, &path.to_string_lossy())?;
        } else {
            unreachable += 1;
        }
    }
    Ok((map.len() as i64, unreachable))
}

/// Rebuild a client's map from scratch: from Hydrus's storage locations if
/// it can say, the user's storage folders, and files Hydrus reports.
pub async fn rebuild(core: &Arc<Core>, c: &HydrusClient) -> Result<(i64, i64)> {
    let api = Api::for_core(core, c)?;
    let mut learnt: BTreeMap<String, String> = BTreeMap::new();
    if let Ok(Some(locations)) = api.storage_locations().await {
        for (path, prefixes) in locations {
            for p in prefixes {
                let dir = Path::new(&path).join(&p);
                if let Some(prefix) = prefix_of_dir(&dir) {
                    learnt.insert(prefix, dir.to_string_lossy().into());
                }
            }
        }
    }
    {
        let conn = core.db.conn()?;
        // Keep what was there if nothing new could be learnt (Hydrus closed,
        // drive unplugged): a rebuild then only adds.
        if !learnt.is_empty() {
            conn.execute("DELETE FROM hydrus_folders WHERE client_id = ?1", [&c.id])?;
        }
    }
    for (prefix, dir) in &learnt {
        put(core, &c.id, prefix, dir)?;
    }
    // Ask Hydrus where a few files it has are, for prefixes still unknown.
    let map = folder_map(core, &c.id)?;
    let samples: Vec<String> = {
        let conn = core.db.conn()?;
        let mut st = conn.prepare(
            "SELECT sha256 FROM hydrus_files WHERE client_id = ?1 AND state = 'present' ORDER BY checked_at DESC LIMIT 2000",
        )?;
        let rows = st
            .query_map([&c.id], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut seen = HashSet::new();
        rows.into_iter()
            .filter(|h| {
                dir_for(&map, h).is_none() && seen.insert(h.get(..2).unwrap_or("").to_string())
            })
            .collect()
    };
    for h in samples {
        match api.file_path(&h).await {
            Ok(Some(p)) => {
                learn_from_path(core, &c.id, &p)?;
            }
            Ok(None) => {}
            Err(_) => break,
        }
    }
    let r = refresh_folders(core, c, true)?;
    if core
        .hydrus
        .set_progress(&c.id, |p| (p.folders, p.folders_unreachable) = r)
    {
        crate::hydrus::emit_status(core);
    }
    Ok(r)
}

/// Where a Hydrus client keeps a file, if it has it and the folder is
/// reachable right now.
pub fn file_in_client(core: &Core, client_id: &str, sha256: &str) -> Option<PathBuf> {
    let conn = core.db.conn().ok()?;
    file_in_client_on(&conn, client_id, sha256)
}

/// Existing trusted local shard mapping for this hash. Never asks the API to
/// reveal an arbitrary path, and does not enumerate a storage directory.
pub(crate) fn mapped_shard(core: &Core, client_id: &str, sha256: &str) -> Result<Option<PathBuf>> {
    if !valid_hash(sha256) { return Ok(None); }
    let hash = sha256.to_ascii_lowercase();
    let conn = core.db.conn()?;
    let dir: Option<String> = conn.query_row(
        "SELECT dir FROM hydrus_folders WHERE client_id=?1 AND prefix IN (?2,?3)
         ORDER BY prefix DESC LIMIT 1",
        params![client_id, &hash[..3], &hash[..2]], |r| r.get(0),
    ).optional()?;
    Ok(dir.map(PathBuf::from))
}

fn file_in_client_on(
    conn: &r2d2_sqlite::rusqlite::Connection,
    client_id: &str,
    sha256: &str,
) -> Option<PathBuf> {
    let hash = sha256.to_ascii_lowercase();
    let ext: Option<String> = conn
        .prepare_cached("SELECT ext FROM hydrus_files WHERE client_id = ?1 AND sha256 = ?2 AND state IN ('present', 'trashed')").ok()?
        .query_row(
            params![client_id, hash],
            |r| r.get(0),
        )
        .optional()
        .ok()
        .flatten()
        .flatten();
    let ext = ext?;
    let dir: String = conn.prepare_cached(
        "SELECT dir FROM hydrus_folders WHERE client_id = ?1 AND prefix IN (?2, ?3)
         ORDER BY prefix DESC LIMIT 1",
    ).ok()?.query_row(params![client_id, hash.get(..3).unwrap_or(""), hash.get(..2).unwrap_or("")], |r| r.get(0)).ok()?;
    let path = Path::new(&dir).join(format!("{hash}{ext}"));
    path.is_file().then_some(path)
}

/// A separate local-only scan. Counts distinct known library hashes. Missing
/// or unreadable mapped shards count as unavailable, never as checked misses.
#[derive(Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskMatchReport {
    pub checked: usize,
    pub matched: usize,
    pub unavailable: usize,
}

fn valid_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Use the short extension in the overwhelmingly common lowercase case. For
/// unusual hash casing keep the exact filename so Linux can reopen it too.
fn disk_filename(sha: &str, suffix: &str) -> String {
    if suffix.starts_with('.') {
        format!("{sha}{suffix}")
    } else {
        suffix.to_owned()
    }
}

fn match_filename(name: &str) -> Option<(String, String)> {
    let (raw, ext) = name.rsplit_once('.')?;
    if !valid_hash(raw) || ext.is_empty() || ext.len() > 16
        || !ext.bytes().all(|b| b.is_ascii_alphanumeric())
        || ext.eq_ignore_ascii_case("thumbnail")
    {
        return None;
    }
    let hash = raw.to_ascii_lowercase();
    let suffix = if hash == raw { format!(".{ext}") } else { name.to_owned() };
    Some((hash, suffix))
}

fn scan_dir(dir: &Path, wanted: &HashSet<String>) -> std::io::Result<HashMap<String, String>> {
    let mut hits = HashMap::<String, String>::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((sha, suffix)) = name.to_str().and_then(match_filename) else {
            continue;
        };
        if wanted.contains(&sha) && entry.file_type()?.is_file() {
            // A deterministic extension choice if there are multiple old aliases.
            hits.entry(sha).and_modify(|old| {
                if suffix < *old { *old = suffix.clone(); }
            }).or_insert(suffix);
        }
    }
    Ok(hits)
}

/// Scan one indexed hash prefix at a time, and each corresponding shard only
/// once. No file contents, API calls, file writes or membership updates.
pub fn match_mapped_files(core: &Core, c: &HydrusClient) -> Result<DiskMatchReport> {
    refresh_folders(core, c, true)?;
    let map = folder_map(core, &c.id)?;
    let mut conn = core.db.conn()?;
    let mut report = DiskMatchReport::default();
    for prefix in 0..256 {
        let prefix = format!("{prefix:02x}");
        let mut candidates = HashSet::new();
        {
            let mut st = conn.prepare_cached(
                "SELECT DISTINCT sha256 FROM library_files WHERE sha256 >= ?1 AND sha256 < ?2"
            )?;
            // Include case variants without a full table scan or a new index.
            let variants: HashSet<_> = [prefix.clone(), prefix.to_ascii_uppercase(),
                format!("{}{}", prefix[..1].to_ascii_uppercase(), &prefix[1..]),
                format!("{}{}", &prefix[..1], prefix[1..].to_ascii_uppercase())].into_iter().collect();
            for p in variants {
                let rows = st.query_map(params![p, format!("{p}g")], |r| r.get::<_, String>(0))?;
                for row in rows {
                    let sha = row?;
                    if valid_hash(&sha) {
                        candidates.insert(sha.to_ascii_lowercase());
                    }
                }
            }
        }
        let mut by_dir = HashMap::<&str, HashSet<String>>::new();
        for sha in candidates {
            match dir_for(&map, &sha) {
                Some(dir) => { by_dir.entry(dir).or_default().insert(sha); }
                None => report.unavailable += 1,
            }
        }
        for (dir, wanted) in by_dir {
            match scan_dir(Path::new(dir), &wanted) {
                Ok(hits) => {
                    report.checked += wanted.len();
                    report.matched += hits.len();
                    let tx = conn.transaction()?;
                    {
                        let mut remove = tx.prepare_cached("DELETE FROM hydrus_disk_matches WHERE client_id = ?1 AND sha256 = ?2")?;
                        let mut record = tx.prepare_cached(
                            "INSERT INTO hydrus_disk_matches(client_id,sha256,suffix) VALUES (?1,?2,?3)
                            ON CONFLICT(client_id,sha256) DO UPDATE SET suffix=excluded.suffix WHERE suffix != excluded.suffix"
                        )?;
                        for sha in wanted {
                            if let Some(suffix) = hits.get(&sha) {
                                record.execute(params![c.id, sha, suffix])?;
                            } else {
                                remove.execute(params![c.id, sha])?;
                            }
                        }
                    }
                    tx.commit()?;
                }
                Err(_) => report.unavailable += wanted.len(),
            }
        }
    }
    Ok(report)
}

/// Cached signal for the gallery; never a network or filesystem request.
pub fn disk_match_on(conn: &r2d2_sqlite::rusqlite::Connection, clients: &[HydrusClient], sha: &str) -> bool {
    let sha = sha.to_ascii_lowercase();
    let Ok(mut st) = conn.prepare_cached("SELECT 1 FROM hydrus_disk_matches WHERE client_id = ?1 AND sha256 = ?2") else {
        return false;
    };
    clients.iter().any(|c| st.exists(params![c.id, sha]).unwrap_or(false))
}

/// Recheck the current mapping and exact filename before playing. A cached
/// match can be stale or offline, and is never authority for cleanup.
pub fn mapped_copy_on(conn: &r2d2_sqlite::rusqlite::Connection, clients: &[HydrusClient], sha: &str) -> Option<String> {
    let sha = sha.to_ascii_lowercase();
    if !valid_hash(&sha) { return None; }
    let mut st = conn.prepare_cached(
        "SELECT m.suffix, f.dir FROM hydrus_disk_matches m JOIN hydrus_folders f
         ON f.client_id=m.client_id WHERE m.client_id=?1 AND m.sha256=?2
         AND f.prefix IN (?3,?4) ORDER BY f.prefix DESC LIMIT 1"
    ).ok()?;
    clients.iter().find_map(|c| {
        let (suffix, dir): (String, String) = st.query_row(params![c.id, sha, &sha[..3], &sha[..2]],
            |r| Ok((r.get(0)?, r.get(1)?))).ok()?;
        let filename = disk_filename(&sha, &suffix);
        if match_filename(&filename)?.0 != sha { return None; }
        let path = Path::new(&dir).join(filename);
        std::fs::symlink_metadata(&path).ok()?.is_file().then(|| path.to_string_lossy().into_owned())
    })
}

/// Whether a configured Hydrus client has this file (from lookups).
pub fn known_in_hydrus_on(
    conn: &r2d2_sqlite::rusqlite::Connection,
    clients: &[crate::hydrus::HydrusClient],
    sha256: &str,
) -> bool {
    if clients.is_empty() {
        return false;
    }
    let sha = sha256.to_ascii_lowercase();
    let Ok(mut st) = conn.prepare_cached(
        "SELECT 1 FROM hydrus_files WHERE client_id = ?1 AND sha256 = ?2 AND state = 'present'",
    ) else {
        return false;
    };
    clients.iter().any(|c| st.exists(params![c.id, sha]).unwrap_or(false))
}

/// Whether any Hydrus client has this file: `Some(path)` with the path
/// when its storage folder can be reached right now, `Some(None)` when it
/// has it but the folder can't be reached (drive unplugged, never mapped).
pub fn hydrus_copy_on(
    conn: &r2d2_sqlite::rusqlite::Connection,
    clients: &[HydrusClient],
    sha256: &str,
) -> Option<Option<String>> {
    if clients.is_empty() {
        return None;
    }
    if let Some(p) = clients
        .iter()
        .find_map(|c| file_in_client_on(conn, &c.id, sha256))
    {
        return Some(Some(p.to_string_lossy().into_owned()));
    }
    known_in_hydrus_on(conn, clients, sha256).then(|| mapped_copy_on(conn, clients, sha256))
}

/// A library file's copy in any Hydrus client (first in settings order),
/// for playing it when The Argonaut's own copy isn't on disk.
pub fn library_file_in_hydrus(core: &Core, library_id: i64) -> Option<String> {
    let sha: String = core
        .db
        .conn()
        .ok()?
        .query_row(
            "SELECT sha256 FROM library_files WHERE id = ?1",
            [library_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()
        .ok()
        .flatten()
        .flatten()?;
    core.settings()
        .hydrus
        .clients
        .iter()
        .find_map(|c| file_in_client(core, &c.id, &sha))
        .map(|p| p.to_string_lossy().into_owned())
        .or_else(|| {
            let conn = core.db.conn().ok()?;
            mapped_copy_on(&conn, &core.settings().hydrus.clients, &sha)
        })
}

/// Hydrus's thumbnail of a library file, from its storage: `tXX/<hash>.thumbnail`
/// next to the file's `fXX` folder (where Hydrus keeps them unless they
/// were moved apart).
pub fn library_thumb_in_hydrus(core: &Core, library_id: i64) -> Option<String> {
    let file = PathBuf::from(library_file_in_hydrus(core, library_id)?);
    let dir = file.parent()?;
    let name = dir.file_name()?.to_str()?;
    let prefix = prefix_of_folder(name)?;
    let sha = file.file_stem()?.to_str()?;
    let thumb = dir
        .parent()?
        .join(format!("t{prefix}"))
        .join(format!("{sha}.thumbnail"));
    thumb
        .is_file()
        .then(|| thumb.to_string_lossy().into_owned())
}

/// A file only Hydrus has, that can't be read now: its storage folder
/// can't be reached and no client that has it is online.
#[cfg(test)]
fn unreachable(core: &Core, library_id: i64) -> bool {
    library_file_in_hydrus(core, library_id).is_none()
        && api_source_for_library(core, library_id).is_none()
}

/// A client that can send a library file's bytes through its API right
/// now (online and has it), for when no copy on disk can be reached.
pub fn api_source_for_library(
    core: &Core,
    library_id: i64,
) -> Option<(crate::hydrus::Api, String)> {
    let conn = core.db.conn().ok()?;
    let sha: String = conn
        .query_row(
            "SELECT sha256 FROM library_files WHERE id = ?1",
            [library_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()
        .ok()
        .flatten()
        .flatten()?;
    api_source_for_hash_on(core, &conn, &sha)
}

pub(crate) fn api_source_for_hash_on(
    core: &Core,
    conn: &r2d2_sqlite::rusqlite::Connection,
    sha256: &str,
) -> Option<(Api, String)> {
    let sha = sha256.to_ascii_lowercase();
    let mut st = conn.prepare_cached(
        "SELECT 1 FROM hydrus_files WHERE client_id = ?1 AND sha256 = ?2 AND state = 'present'",
    ).ok()?;
    let c = core
        .settings()
        .hydrus
        .clients
        .into_iter()
        .find(|c| c.enabled && core.hydrus.is_online(&c.id)
            && st.exists(params![c.id, sha]).unwrap_or(false))?;
    Some((crate::hydrus::Api::for_core(core, &c).ok()?, sha))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_names() {
        assert_eq!(prefix_of_folder("f3a").as_deref(), Some("3a"));
        assert_eq!(prefix_of_folder("f3AB").as_deref(), Some("3ab"));
        assert_eq!(prefix_of_folder("t3a"), None);
        assert_eq!(prefix_of_folder("f3"), None);
        assert_eq!(prefix_of_folder("fzz"), None);
        let map: BTreeMap<String, String> = [
            ("3a".to_string(), "A".to_string()),
            ("3bc".to_string(), "B".to_string()),
        ]
        .into();
        assert_eq!(dir_for(&map, "3A00ff").map(String::as_str), Some("A"));
        assert_eq!(dir_for(&map, "3bcd").map(String::as_str), Some("B"));
        assert_eq!(dir_for(&map, "3b00"), None);
    }

    #[test]
    fn offline_filename_matching() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("f3a").join("b");
        std::fs::create_dir_all(&dir).unwrap();
        let sha = format!("3ab{}", "0".repeat(61));
        let other = format!("3ab{}", "1".repeat(61));
        let invalid = format!("3ab{}", "2".repeat(61));
        std::fs::write(dir.join(format!("{}.JPEG", sha.to_ascii_uppercase())), b"not rehashed").unwrap();
        std::fs::write(dir.join(format!("{other}.thumbnail")), b"not media").unwrap();
        std::fs::create_dir(dir.join(format!("{invalid}.jpg"))).unwrap();
        std::fs::write(dir.join(format!("{other}extra.jpg")), b"bad filename").unwrap();
        let wanted = [sha.clone(), other, invalid].into_iter().collect();
        let hits = scan_dir(&dir, &wanted).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(disk_filename(&sha, &hits[&sha]), format!("{}.JPEG", sha.to_ascii_uppercase()));
        assert_eq!(prefix_of_dir(&dir).as_deref(), Some("3ab"));
        assert!(folders_in_root(tmp.path(), true).contains(&("3ab".to_string(), dir.clone())));
        assert!(!folders_in_root(tmp.path(), false).contains(&("3ab".to_string(), dir)));
    }

    #[test]
    fn offline_scan_large_shard() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut wanted = HashSet::new();
        for n in 0..20_000u32 {
            let sha = format!("3a{n:062x}");
            std::fs::write(dir.join(format!("{sha}.jpg")), []).unwrap();
            if n % 10 == 0 { wanted.insert(sha); }
        }
        let start = std::time::Instant::now();
        let hits = scan_dir(dir, &wanted).unwrap();
        assert_eq!(hits.len(), wanted.len());
        eprintln!("20,000 filenames, 2,000 wanted hashes: {:?}", start.elapsed());
    }

    #[tokio::test]
    async fn offline_storage_evidence_remains_separate_and_rechecked() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        let db = crate::db::Db::open(&tmp.path().join("offline.db")).unwrap();
        let http = Arc::new(crate::http::Http::new(db.clone()).unwrap());
        let core = Arc::new(Core::new(
            app.handle().clone(), db, http, crate::settings::Settings::default(),
            crate::storage::Dirs::for_test(tmp.path()),
        ));
        let root = tmp.path().join("client_files");
        let second = tmp.path().join("second_root");
        let shard = root.join("f3a").join("b");
        let other_shard = second.join("f9e");
        std::fs::create_dir_all(&shard).unwrap();
        std::fs::create_dir_all(&other_shard).unwrap();
        let c = HydrusClient {
            id: "offline".into(),
            url: "http://127.0.0.1:9".into(),
            storage_roots: vec![root.to_string_lossy().into(), second.to_string_lossy().into()],
            ..Default::default()
        };
        let mut settings = core.settings();
        settings.hydrus.clients = vec![c.clone()];
        core.update_settings(settings).unwrap();
        let sha = format!("3ab{}", "0".repeat(61));
        let absent = format!("3ab{}", "1".repeat(61));
        let trash = format!("9e{}", "2".repeat(62));
        let unmapped = format!("8b{}", "3".repeat(62));
        let actual = shard.join(format!("{sha}.jpeg"));
        std::fs::write(&actual, b"one").unwrap();
        std::fs::write(other_shard.join(format!("{trash}.png")), b"two").unwrap();
        let conn = core.db.conn().unwrap();
        for h in [&sha, &absent, &trash, &unmapped] {
            conn.execute(
                "INSERT INTO library_files(site,service,creator_id,post_id,url,dest,name,sha256,completed_at,missing_at)
                 VALUES ('kemono','patreon','1','1',?1,'/gone/file.jpg','file.jpg',?1,0,1)",
                [h],
            ).unwrap();
        }
        conn.execute("INSERT INTO hydrus_files(client_id,sha256,state,ext,checked_at)
            VALUES ('offline',?1,'trashed','.png',0)", [&trash]).unwrap();
        let first = match_mapped_files(&core, &c).unwrap();
        assert_eq!((first.checked, first.matched, first.unavailable), (3, 2, 1));
        let again = match_mapped_files(&core, &c).unwrap();
        assert_eq!((again.checked, again.matched, again.unavailable), (3, 2, 1));
        let clients = [c.clone()];
        assert!(disk_match_on(&conn, &clients, &sha));
        assert_eq!(mapped_copy_on(&conn, &clients, &sha).as_deref(), actual.to_str());
        assert!(!known_in_hydrus_on(&conn, &clients, &sha));
        let files = core.local_files(crate::sites::SiteId::Kemono, "patreon", "1", "1").unwrap();
        let mapped = files.iter().find(|f| f.sha256.as_deref() == Some(sha.as_str())).unwrap();
        assert!(mapped.mapped_hydrus && mapped.hydrus_only && !mapped.in_hydrus && !mapped.unreachable);
        assert_eq!(library_file_in_hydrus(&core, mapped.id).as_deref(), actual.to_str());
        assert!(!known_in_hydrus_on(&conn, &clients, &trash));
        let count: i64 = conn.query_row("SELECT count(*) FROM hydrus_files", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 1);
        let sync_count: i64 = conn.query_row("SELECT count(*) FROM hydrus_sync", [], |r| r.get(0)).unwrap();
        assert_eq!(sync_count, 0);
        // Exact hash with a changed extension: evidence becomes stale until rescan.
        let alias = shard.join(format!("{sha}.jpg"));
        std::fs::rename(&actual, &alias).unwrap();
        assert!(mapped_copy_on(&conn, &clients, &sha).is_none());
        let report = match_mapped_files(&core, &c).unwrap();
        assert_eq!(report.matched, 2);
        assert_eq!(mapped_copy_on(&conn, &clients, &sha).as_deref(), alias.to_str());
        // Drive unavailable retains evidence but will not supply a missing path.
        std::fs::rename(&second, tmp.path().join("unplugged")).unwrap();
        std::fs::remove_file(&alias).unwrap();
        assert!(mapped_copy_on(&conn, &clients, &sha).is_none());
        let removed = match_mapped_files(&core, &c).unwrap();
        assert_eq!((removed.checked, removed.matched, removed.unavailable), (2, 0, 2));
        assert!(!disk_match_on(&conn, &clients, &sha));
        assert!(disk_match_on(&conn, &clients, &trash));
    }

    #[tokio::test]
    async fn thumbnails_and_unreachable_files() {
        let tmp = std::env::temp_dir().join(format!("argonaut-hstore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let app = tauri::test::mock_app();
        let db = crate::db::Db::open(&tmp.join("t.db")).unwrap();
        let http = Arc::new(crate::http::Http::new(db.clone()).unwrap());
        let core = Arc::new(Core::new(
            app.handle().clone(),
            db,
            http,
            crate::settings::Settings::default(),
            crate::storage::Dirs::for_test(&tmp),
        ));
        let mut s = core.settings();
        s.hydrus.clients = vec![HydrusClient {
            id: "h1".into(),
            // Nothing listens here: never online.
            url: "http://127.0.0.1:9".into(),
            ..Default::default()
        }];
        core.update_settings(s).unwrap();
        let sha = format!("3a{}", "0".repeat(62));
        let store = tmp.join("client_files");
        std::fs::create_dir_all(store.join("f3a")).unwrap();
        std::fs::create_dir_all(store.join("t3a")).unwrap();
        std::fs::write(store.join("f3a").join(format!("{sha}.mp4")), "video").unwrap();
        std::fs::write(store.join("t3a").join(format!("{sha}.thumbnail")), "jpg").unwrap();
        let conn = core.db.conn().unwrap();
        conn.execute(
            "INSERT INTO hydrus_files (client_id, sha256, state, ext, checked_at) VALUES ('h1', ?1, 'present', '.mp4', 0)",
            [&sha],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO library_files (site, service, creator_id, post_id, url, dest, name, sha256, completed_at)
             VALUES ('kemono', 'patreon', '1', '1', 'u', '/gone/a.mp4', 'a.mp4', ?1, 0)",
            [&sha],
        )
        .unwrap();
        let id = conn.last_insert_rowid();
        drop(conn);
        put(&core, "h1", "3a", &store.join("f3a").to_string_lossy()).unwrap();
        assert!(library_thumb_in_hydrus(&core, id)
            .unwrap()
            .ends_with(".thumbnail"));
        assert!(!unreachable(&core, id));
        // The drive is unplugged and Hydrus is closed: not reachable (but
        // not missing).
        std::fs::remove_dir_all(&store).unwrap();
        assert!(library_thumb_in_hydrus(&core, id).is_none());
        assert!(unreachable(&core, id));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
