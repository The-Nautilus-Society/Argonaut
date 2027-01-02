//! Read-only bitrot check. Repair uses the verified download queue.
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use parking_lot::Mutex;
use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::core::Core;
use crate::error::{Error, Result};

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Verification {
    run_id: u64,
    running: bool,
    repairing: bool,
    cancelled: bool,
    total: u64,
    checked: u64,
    matched: u64,
    mismatched: u64,
    archive_mismatched: u64,
    missing: u64,
    unreadable: u64,
    unverified: u64,
    changed: u64,
    repairable: usize,
    examples: Vec<String>,
    unreadable_examples: Vec<String>,
    error: Option<String>,
}

#[derive(Clone)]
struct Target {
    id: i64,
    dest: PathBuf,
    expected: String,
}

#[derive(Default)]
struct Run {
    status: Verification,
    repairs: Vec<Target>,
}

static RUN: LazyLock<Mutex<Run>> = LazyLock::new(Default::default);
static CANCEL: AtomicBool = AtomicBool::new(false);

pub fn status() -> Verification {
    RUN.lock().status.clone()
}

pub fn cancel() {
    let state = RUN.lock();
    if state.status.running {
        CANCEL.store(true, Ordering::Relaxed);
    }
}

pub fn start(core: Arc<Core>) -> Verification {
    {
        let mut state = RUN.lock();
        if state.status.running || state.status.repairing {
            return state.status.clone();
        }
        CANCEL.store(false, Ordering::Relaxed);
        let run_id = state.status.run_id + 1;
        *state = Run { status: Verification { run_id, running: true, ..Default::default() }, repairs: Vec::new() };
    }
    tauri::async_runtime::spawn_blocking(move || {
        let result = scan(&core);
        let mut state = RUN.lock();
        state.status.running = false;
        state.status.cancelled = CANCEL.load(Ordering::Relaxed);
        if let Err(e) = result {
            state.status.error = Some(e.to_string());
        }
    });
    status()
}

fn download_root(core: &Core) -> Result<PathBuf> {
    let path = crate::storage::absolute_root(&core.dirs, &core.settings().download_root);
    let root = path.canonicalize().map_err(|e| Error::other(format!("Download folder is unavailable: {e}")))?;
    if !root.is_dir() {
        return Err(Error::other("The download folder is not a directory"));
    }
    Ok(root)
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Outcome { Matched, Mismatch, Missing, Unreadable, NoBaseline, Changed, Cancelled }

fn absent(e: io::Error) -> Outcome {
    if e.kind() == io::ErrorKind::NotFound { Outcome::Missing } else { Outcome::Unreadable }
}

fn inspect(path: &Path, root: &Path, expected: Option<&str>, buf: &mut [u8], cancelled: impl Fn() -> bool) -> Outcome {
    let canonical = match path.canonicalize() {
        Ok(path) if path.starts_with(root) => path,
        Ok(_) => return Outcome::Unreadable,
        Err(e) => return absent(e),
    };
    let before = match fs::metadata(&canonical) {
        Ok(m) if m.is_file() => m,
        Ok(_) => return Outcome::Unreadable,
        Err(e) => return absent(e),
    };
    let Some(expected) = expected.filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit())) else {
        return Outcome::NoBaseline;
    };
    let mut file = match File::open(&canonical) {
        Ok(f) => f,
        Err(e) => return absent(e),
    };
    let mut hash = Sha256::new();
    loop {
        if cancelled() { return Outcome::Cancelled; }
        match file.read(buf) {
            Ok(0) => break,
            Ok(n) => hash.update(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Outcome::Unreadable,
        }
    }
    let Ok(after) = fs::metadata(&canonical) else { return Outcome::Changed; };
    if before.len() != after.len() || before.modified().ok() != after.modified().ok() {
        return Outcome::Changed;
    }
    if hex::encode(hash.finalize()).eq_ignore_ascii_case(expected) { Outcome::Matched } else { Outcome::Mismatch }
}


// Shared byte check for trusted local paths selected by the Hydrus sender.
pub(crate) fn verify_path(path: &Path, root: &Path, expected: &str) -> Outcome {
    let root = match root.canonicalize() {
        Ok(path) if path.is_dir() => path,
        // A temporarily inaccessible root is not proof that its file is gone.
        _ => return Outcome::Unreadable,
    };
    let mut buf = vec![0; 256 * 1024];
    inspect(path, &root, Some(expected), &mut buf, || false)
}

// Verify only a recorded local file, never an arbitrary path from the UI and
// never a Hydrus copy. The saved SHA-256 remains the expected identity.
pub fn verify_file(core: &Core, id: i64, member: Option<&str>) -> Result<Outcome> {
    let root = download_root(core)?;
    let (dest, expected) = {
        let conn = core.db.conn()?;
        let row = if let Some(rel) = member {
            conn.query_row(
                "SELECT l.extracted_to, a.sha256 FROM archive_files a JOIN library_files l ON l.id=a.archive_id
                 WHERE a.archive_id=?1 AND a.rel_path=?2 AND l.extracted_to IS NOT NULL",
                params![id, rel], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
            ).optional()?
        } else {
            conn.query_row(
                "SELECT dest, sha256 FROM library_files WHERE id=?1 AND dest <> ''
                 AND (extracted_to IS NULL OR extracted_to <> dest)",
                [id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
            ).optional()?
        };
        row.ok_or_else(|| Error::other("No recorded local file or indexed archive member"))?
    };
    let (dest, root) = if let Some(rel) = member {
        let rel = Path::new(rel);
        if rel.as_os_str().is_empty() || !rel.components().all(|part| matches!(part, Component::Normal(_))) {
            return Ok(Outcome::Unreadable);
        }
        let folder = match Path::new(&dest).canonicalize() {
            Ok(path) if path.starts_with(&root) && path.is_dir() => path,
            Ok(_) => return Ok(Outcome::Unreadable),
            Err(e) => return Ok(absent(e)),
        };
        (folder.join(rel), folder)
    } else {
        (PathBuf::from(dest), root)
    };
    let mut buf = vec![0; 256 * 1024];
    Ok(inspect(&dest, &root, expected.as_deref(), &mut buf, || false))
}

fn scanned(outcome: Outcome, path: &Path, member: bool, repair: Option<Target>) {
    let mut state = RUN.lock();
    let summary = &mut state.status;
    if outcome == Outcome::Cancelled { return; }
    summary.checked += 1;
    match outcome {
        Outcome::Matched => summary.matched += 1,
        Outcome::Missing => summary.missing += 1,
        Outcome::Unreadable => {
            summary.unreadable += 1;
            if summary.unreadable_examples.len() < 20 {
                summary.unreadable_examples.push(path.to_string_lossy().into_owned());
            }
        },
        Outcome::NoBaseline => summary.unverified += 1,
        Outcome::Changed => summary.changed += 1,
        Outcome::Cancelled => unreachable!(),
        Outcome::Mismatch => {
            summary.mismatched += 1;
            if member { summary.archive_mismatched += 1; }
            if summary.examples.len() < 20 { summary.examples.push(path.to_string_lossy().into_owned()); }
            if let Some(target) = repair { state.repairs.push(target); }
        }
    }
    state.status.repairable = state.repairs.len();
}

fn scan(core: &Core) -> Result<()> {
    let root = download_root(core)?;
    let job = crate::activity::start("library-verify", "Verifying library SHA-256");
    let (last, total): (i64, i64) = core.db.conn()?.query_row(
        "SELECT COALESCE(MAX(id), 0),
           (SELECT COUNT(*) FROM library_files WHERE dest <> '' AND (extracted_to IS NULL OR dest <> extracted_to)) +
           (SELECT COUNT(*) FROM archive_files a JOIN library_files l ON l.id = a.archive_id WHERE l.extracted_to IS NOT NULL)
         FROM library_files", [], |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let total = total.max(0) as u64;
    RUN.lock().status.total = total;
    job.progress(0, total);
    let mut buf = vec![0; 256 * 1024];
    let cancelled = || CANCEL.load(Ordering::Relaxed);
    let mut after_id = 0;
    while !cancelled() {
        let batch = {
            let conn = core.db.conn()?;
            let mut st = conn.prepare_cached(
                "SELECT id, dest, sha256 FROM library_files
                 WHERE id > ?1 AND id <= ?2 AND dest <> '' AND (extracted_to IS NULL OR dest <> extracted_to)
                 ORDER BY id LIMIT 128",
            )?;
            let rows = st.query_map(params![after_id, last], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        if batch.is_empty() { break; }
        if download_root(core)? != root { return Err(Error::other("The download folder changed; verification stopped")); }
        for (id, dest, expected) in batch {
            if cancelled() { break; }
            after_id = id;
            let dest = PathBuf::from(dest);
            let outcome = inspect(&dest, &root, expected.as_deref(), &mut buf, cancelled);
            let target = (outcome == Outcome::Mismatch).then(|| Target { id, dest: dest.clone(), expected: expected.unwrap() });
            scanned(outcome, &dest, false, target);
            job.progress(RUN.lock().status.checked, total);
        }
    }
    let (mut after_archive, mut after_rel) = (0, String::new());
    while !cancelled() {
        let batch = {
            let conn = core.db.conn()?;
            let mut st = conn.prepare_cached(
                "SELECT a.archive_id, a.rel_path, l.extracted_to, a.sha256
                 FROM archive_files a JOIN library_files l ON l.id = a.archive_id
                 WHERE (a.archive_id, a.rel_path) > (?1, ?2) AND a.archive_id <= ?3 AND l.extracted_to IS NOT NULL
                 ORDER BY a.archive_id, a.rel_path LIMIT 128",
            )?;
            let rows = st.query_map(params![after_archive, after_rel, last], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?))
            })?.collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        if batch.is_empty() { break; }
        if download_root(core)? != root { return Err(Error::other("The download folder changed; verification stopped")); }
        for (id, rel, folder, expected) in batch {
            if cancelled() { break; }
            after_archive = id;
            after_rel = rel;
            let rel = Path::new(&after_rel);
            let folder = Path::new(&folder);
            if rel.as_os_str().is_empty() || !rel.components().all(|part| matches!(part, Component::Normal(_))) {
                scanned(Outcome::Unreadable, rel, true, None);
                continue;
            }
            let dest = folder.join(rel);
            let outcome = inspect(&dest, &root, expected.as_deref(), &mut buf, cancelled);
            scanned(outcome, &dest, true, None);
            job.progress(RUN.lock().status.checked, total);
        }
    }
    Ok(())
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedDuplicatePreview {
    recorded_groups: i64,
    recorded_paths: i64,
    additional_paths: i64,
    potential_bytes: i64,
    conflicting_paths: i64,
    conflicting_size_groups: i64,
    unknown_size_groups: i64,
    extra_logical_references: i64,
    examples: Vec<Vec<String>>,
    cancelled: bool,
}

// 0 = idle, 1 = running, 2 = cancellation requested. A single background
// database read at a time; no filesystem lookups, hashes or writes.
static RECORDED_SCAN: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

struct RecordedScanGuard;
impl Drop for RecordedScanGuard {
    fn drop(&mut self) {
        RECORDED_SCAN.store(0, Ordering::Release);
    }
}

fn recorded_duplicate_summary(conn: &rusqlite::Connection, root: &str, windows: bool) -> Result<RecordedDuplicatePreview> {
    let root = if windows {
        let root = root.replace('\\', "/").to_ascii_lowercase();
        if let Some(unc) = root.strip_prefix("//?/unc/") { format!("//{unc}") }
        else { root.strip_prefix("//?/").unwrap_or(&root).to_owned() }
    } else { root.to_owned() };
    let (mut summary, examples): (RecordedDuplicatePreview, String) = conn.query_row(
        include_str!("recorded_duplicate_audit.sql"),
        params![root.trim_end_matches('/'), windows],
        |row| Ok((RecordedDuplicatePreview {
            recorded_groups: row.get(0)?,
            recorded_paths: row.get(1)?,
            additional_paths: row.get(2)?,
            potential_bytes: row.get(3)?,
            conflicting_paths: row.get(4)?,
            conflicting_size_groups: row.get(5)?,
            unknown_size_groups: row.get(6)?,
            extra_logical_references: row.get(7)?,
            ..Default::default()
        }, row.get(8)?)),
    )?;
    summary.examples = serde_json::from_str(&examples)?;
    Ok(summary)
}

pub fn cancel_recorded_duplicates() {
    let _ = RECORDED_SCAN.compare_exchange(1, 2, Ordering::AcqRel, Ordering::Acquire);
}

/// A fast, read-only estimate using only saved SHA-256 and byte counts.
/// Does not open the download root, so it also works with an offline NAS.
/// Keep physical-byte verification as a separate explicit action below.
pub fn preview_recorded_duplicates(core: &Core) -> Result<RecordedDuplicatePreview> {
    if RECORDED_SCAN.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return Err(Error::other("A saved hash check is already running"));
    }
    let _guard = RecordedScanGuard;
    let _work = crate::activity::start("duplicate-preview", "Checking saved duplicate hashes");
    let root = core.download_root();
    // Read the current database snapshot, not download folders. Always remove
    // the progress handler before the pooled connection is returned.
    let mut conn = core.db.conn()?;
    conn.progress_handler(1_000, Some(|| RECORDED_SCAN.load(Ordering::Acquire) == 2))?;
    let result = recorded_duplicate_summary(&conn, &root.to_string_lossy(), cfg!(windows));
    conn.progress_handler(0, None::<fn() -> bool>)?;
    if RECORDED_SCAN.load(Ordering::Acquire) == 2 {
        return Ok(RecordedDuplicatePreview { cancelled: true, ..Default::default() });
    }
    result
}

#[derive(Default,Serialize)]
#[serde(rename_all="camelCase")]
pub struct DuplicatePreview {
    candidate_groups: usize,
    verified_groups: usize,
    verified_paths: usize,
    additional_paths: usize,
    potential_bytes: u64,
    unavailable_or_changed: usize,
    examples: Vec<Vec<String>>,
}

/// Read-only audit of already indexed hashes, including archive members.
/// Extra pathnames can already be hard links, so reported bytes are an
/// upper bound on recoverable space, not a promise of physical savings.
pub fn preview_duplicates(core: &Core) -> Result<DuplicatePreview> {
    let root=download_root(core)?;
    let work=crate::activity::start("duplicate-preview","Checking exact duplicate files");
    let groups: Vec<String> = {
        let conn=core.db.conn()?;
        let mut q=conn.prepare(
            "SELECT lower(sha) FROM (
                 SELECT sha256 sha, COUNT(DISTINCT dest) n FROM library_files
                   WHERE length(sha256)=64 AND missing_at IS NULL AND (extracted_to IS NULL OR dest<>extracted_to)
                   GROUP BY sha256
                 UNION ALL
                 SELECT m.sha256 sha, COUNT(*) n FROM archive_files m JOIN library_files a ON a.id=m.archive_id
                   WHERE length(m.sha256)=64 AND a.extracted_to IS NOT NULL AND a.extracted_missing_at IS NULL GROUP BY m.sha256
             ) GROUP BY lower(sha) HAVING SUM(n)>1",
        )?;
        let rows=q.query_map([],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<_>>()?;
        rows
    };
    let mut out=DuplicatePreview { candidate_groups: groups.len(), ..Default::default() };
    let mut buf=vec![0;256*1024];
    let total=groups.len() as u64;
    work.progress(0,total);
    for (i,sha) in groups.into_iter().enumerate() {
        if download_root(core)? != root { return Err(Error::other("The download folder changed; duplicate preview stopped")); }
        let mut candidates=std::collections::HashSet::new();
        {
            let conn=core.db.conn()?;
            let mut q=conn.prepare_cached("SELECT dest FROM library_files WHERE sha256 IN (?1,upper(?1))
                AND missing_at IS NULL AND (extracted_to IS NULL OR dest<>extracted_to)")?;
            for path in q.query_map([&sha],|r|r.get::<_,String>(0))? {
                candidates.insert(PathBuf::from(path?));
            }
            let mut q=conn.prepare_cached("SELECT a.extracted_to,m.rel_path FROM archive_files m
                JOIN library_files a ON a.id=m.archive_id WHERE m.sha256 IN (?1,upper(?1))
                  AND a.extracted_to IS NOT NULL AND a.extracted_missing_at IS NULL")?;
            for row in q.query_map([&sha],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))? {
                let (folder,rel)=row?;
                let rel=Path::new(&rel);
                if !rel.as_os_str().is_empty() && rel.components().all(|c|matches!(c,Component::Normal(_))) {
                    candidates.insert(PathBuf::from(folder).join(rel));
                } else { out.unavailable_or_changed+=1; }
            }
        }
        let mut unique=std::collections::HashSet::new();
        let mut matched=Vec::<(PathBuf,u64)>::new();
        for path in candidates {
            if !crate::download::managed_file(&root,&path) {
                out.unavailable_or_changed+=1;
                continue;
            }
            let Ok(canonical)=path.canonicalize() else { out.unavailable_or_changed+=1;continue };
            if !unique.insert(canonical) { continue; }
            if inspect(&path,&root,Some(&sha),&mut buf,||false)!=Outcome::Matched {
                out.unavailable_or_changed+=1;
                continue;
            }
            if let Ok(meta)=fs::metadata(&path) { matched.push((path,meta.len())); }
            else { out.unavailable_or_changed+=1; }
        }
        if matched.len()>1 {
            matched.sort_by(|a,b|a.0.cmp(&b.0));
            out.verified_groups+=1;
            out.verified_paths+=matched.len();
            out.additional_paths+=matched.len()-1;
            out.potential_bytes=matched.iter().skip(1).fold(out.potential_bytes,|n,x|n.saturating_add(x.1));
            if out.examples.len()<20 {
                out.examples.push(matched.iter().take(8).map(|x|x.0.to_string_lossy().into_owned()).collect());
            }
        }
        work.progress(i as u64+1,total);
    }
    Ok(out)
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepairResult { queued: usize, skipped: usize, failed: usize }

pub fn queue_repairs(core: &Core, run_id: u64) -> Result<RepairResult> {
    let root = download_root(core)?;
    let targets = {
        let mut state = RUN.lock();
        if state.status.running || state.status.repairing || state.status.run_id != run_id {
            return Err(Error::other("Wait for the current library verification"));
        }
        state.status.repairing = true;
        state.repairs.clone()
    };
    let job = crate::activity::start("library-verify", "Queuing verified library repairs");
    let mut buf = vec![0; 256 * 1024];
    let mut queued = std::collections::HashSet::new();
    let mut result = RepairResult::default();
    let total = targets.len() as u64;
    for (i, t) in targets.into_iter().enumerate() {
        let mut try_queue = || -> Result<bool> {
            let current: Option<String> = core.db.conn()?.query_row(
                "SELECT dest FROM library_files WHERE id = ?1 AND sha256 = ?2 COLLATE NOCASE",
                params![t.id, t.expected], |r| r.get(0),
            ).optional()?;
            if !current.as_deref().is_some_and(|path| Path::new(path) == t.dest.as_path()) {
                return Ok(false);
            }
            if inspect(&t.dest, &root, Some(&t.expected), &mut buf, || false) != Outcome::Mismatch {
                return Ok(false);
            }
            crate::download::queue_verified_repair(core, t.id, &t.expected, &t.dest)
        };
        match try_queue() {
            Ok(true) => { result.queued += 1; queued.insert(t.id); }
            Ok(false) => result.skipped += 1,
            Err(e) => { result.failed += 1; log::warn!("library repair {} could not be queued: {e}", t.id); }
        }
        job.progress(i as u64 + 1, total);
    }
    let mut state = RUN.lock();
    state.status.repairing = false;
    state.repairs.retain(|repair| !queued.contains(&repair.id));
    state.status.repairable = state.repairs.len();
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorded_duplicates_are_database_only_and_exclude_conflicts() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE library_files(id INTEGER, dest TEXT, sha256 TEXT, size INTEGER,
                missing_at INTEGER, extracted_to TEXT, extracted_missing_at INTEGER);
             CREATE TABLE archive_files(archive_id INTEGER, rel_path TEXT, sha256 TEXT, size INTEGER);"
        ).unwrap();
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let c = "c".repeat(64);
        let d = "d".repeat(64);
        let e = "e".repeat(64);
        let f = "f".repeat(64);
        // No directory or file is created. The drive can be entirely offline.
        let insert = |id: i64, path: &str, sha: &str, size: Option<i64>, missing: Option<i64>| {
            conn.execute("INSERT INTO library_files VALUES(?1,?2,?3,?4,?5,NULL,NULL)",
                params![id, path, sha, size, missing]).unwrap();
        };
        insert(1, r"X:\library\post-a\part1.rar", &a, Some(100), None);
        insert(2, r"x:/LIBRARY/Post-A/part1.rar", &a.to_uppercase(), Some(100), None); // alias, not a second copy
        insert(3, r"X:\library\post-b\part1.rar", &a, Some(100), None);
        insert(4, r"X:\library\post-c\part1.rar", &b, Some(100), None); // same basename/size, different SHA
        insert(5, r"X:\library\missing.rar", &a, Some(100), Some(1));
        insert(6, r"Y:\hydrus\copy.rar", &a, Some(100), None);
        insert(7, r"X:\library\conflict.bin", &a, Some(100), None);
        insert(8, r"x:/library/conflict.bin", &b, Some(100), None); // exclude contradictory path
        insert(9, r"X:\library\wrong1.bin", &c, Some(10), None);
        insert(10, r"X:\library\wrong2.bin", &c, Some(20), None); // exclude inconsistent sizes
        insert(11, r"X:\library\unknown1.bin", &d, None, None);
        insert(12, r"X:\library\unknown2.bin", &d, Some(20), None);
        insert(13, r"X:\library\bad1.bin", &"z".repeat(64), Some(20), None);
        insert(14, r"X:\library\bad2.bin", &"z".repeat(64), Some(20), None);
        insert(15, r"X:\library\member.bin", &e, Some(40), None);
        insert(16, r"X:\library\already-hashed.bin", &f, Some(90), None);
        insert(17, r"\\?\X:\library\already-hashed.bin", &f, Some(90), None); // long path alias
        conn.execute("INSERT INTO library_files VALUES(20,?1,?2,100,NULL,?3,NULL)",
            params![r"X:\library\extracted", a, "x:/LIBRARY/extracted"]).unwrap(); // same Windows directory, not a file
        conn.execute("INSERT INTO library_files VALUES(21,?1,?2,100,NULL,?1,1)",
            params![r"X:\library\missing-extracted", a]).unwrap();
        for (id, rel, sha, size) in [
            (20, "member.bin", &e, 40), (20, "../bad.bin", &e, 40),
            (20, "/outside.bin", &e, 40), (20, r"Z:\outside.bin", &e, 40),
            (21, "gone.bin", &e, 40)
        ] {
            conn.execute("INSERT INTO archive_files VALUES(?1,?2,?3,?4)", params![id, rel, sha, size]).unwrap();
        }
        let report = recorded_duplicate_summary(&conn, r"X:\library", true).unwrap();
        assert_eq!(report.recorded_groups, 3); // a, d, e
        assert_eq!(report.recorded_paths, 6);
        assert_eq!(report.additional_paths, 3);
        assert_eq!(report.potential_bytes, 140);
        assert_eq!(report.conflicting_paths, 1);
        assert_eq!(report.conflicting_size_groups, 1);
        assert_eq!(report.unknown_size_groups, 1);
        assert_eq!(report.extra_logical_references, 2);
        assert_eq!(report.examples.len(), 3);
        assert!(report.examples.iter().all(|g| g.len() == 2));
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM library_files", [], |r| r.get::<_, i64>(0)).unwrap(), 19);
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM archive_files", [], |r| r.get::<_, i64>(0)).unwrap(), 5);
    }

    #[test]
    fn recorded_duplicate_entry_point_works_with_offline_download_root() {
        let tmp = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&tmp.path().join("fixture.db")).unwrap();
        let root = tmp.path().join("not-mounted");
        let app = tauri::test::mock_app();
        let settings = crate::settings::Settings { download_root: root.to_string_lossy().into_owned(), ..Default::default() };
        let core = Core::new(app.handle().clone(), db.clone(),
            Arc::new(crate::http::Http::new(db.clone()).unwrap()), settings, crate::storage::Dirs::for_test(tmp.path()));
        let sha = "a".repeat(64);
        for i in 0..2 {
            let path = root.join(format!("copy{i}.bin"));
            let key = format!("fixture{i}");
            db.conn().unwrap().execute("INSERT INTO library_files(site,service,creator_id,post_id,url,dest,name,sha256,size,completed_at)
                VALUES('pawchive','patreon','fixture',?1,?1,?2,'file.bin',?3,500,0)",
                params![key, path.to_string_lossy(), sha]).unwrap();
        }
        assert!(!root.exists());
        let result = serde_json::to_value(preview_recorded_duplicates(&core).unwrap()).unwrap();
        assert_eq!(result["recordedGroups"], 1);
        assert_eq!(result["recordedPaths"], 2);
        assert_eq!(result["additionalPaths"], 1);
        assert_eq!(result["potentialBytes"], 500);
        assert_eq!(result["cancelled"], false);
        assert!(!root.exists());
        assert_eq!(db.conn().unwrap().query_row("SELECT COUNT(*) FROM library_files", [], |r| r.get::<_, i64>(0)).unwrap(), 2);
    }


    #[test]
    fn targeted_verification_reads_only_selected_recorded_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("library");
        fs::create_dir_all(&root).unwrap();
        let db = crate::db::Db::open(&tmp.path().join("fixture.db")).unwrap();
        let app = tauri::test::mock_app();
        let settings = crate::settings::Settings { download_root: root.to_string_lossy().into_owned(), ..Default::default() };
        let core = Core::new(app.handle().clone(), db.clone(),
            Arc::new(crate::http::Http::new(db.clone()).unwrap()), settings, crate::storage::Dirs::for_test(tmp.path()));
        let expected = hex::encode(Sha256::digest(b"original"));
        let file = root.join("file.bin");
        let outside = tmp.path().join("outside.bin");
        let extracted = root.join("extracted");
        fs::create_dir(&extracted).unwrap();
        let member = extracted.join("member.bin");
        for path in [&file, &outside, &member] {
            fs::write(path, b"original").unwrap();
        }
        let conn = db.conn().unwrap();
        for (id, dest) in [(1, &file), (2, &outside), (3, &extracted)] {
            let key = format!("fixture{id}");
            conn.execute(
                "INSERT INTO library_files(id,site,service,creator_id,post_id,url,dest,name,sha256,size,completed_at)
                 VALUES(?1,'pawchive','patreon','fixture',?2,?2,?3,'file.bin',?4,8,0)",
                params![id, key, dest.to_string_lossy(), expected],
            ).unwrap();
        }
        conn.execute("UPDATE library_files SET extracted_to=dest WHERE id=3", []).unwrap();
        conn.execute(
            "INSERT INTO archive_files(archive_id,rel_path,size,sha256) VALUES(3,'member.bin',8,?1)",
            [&expected],
        ).unwrap();
        drop(conn);
        assert_eq!(verify_file(&core, 1, None).unwrap(), Outcome::Matched);
        assert_eq!(verify_file(&core, 2, None).unwrap(), Outcome::Unreadable);
        assert_eq!(verify_file(&core, 3, Some("member.bin")).unwrap(), Outcome::Matched);
        assert!(verify_file(&core, 3, Some("../outside.bin")).is_err());
        assert!(verify_file(&core, 3, None).is_err());
        fs::write(&file, b"changed!").unwrap();
        fs::write(&member, b"changed!").unwrap();
        assert_eq!(verify_file(&core, 1, None).unwrap(), Outcome::Mismatch);
        assert_eq!(verify_file(&core, 3, Some("member.bin")).unwrap(), Outcome::Mismatch);
        fs::remove_file(&member).unwrap();
        assert_eq!(verify_file(&core, 3, Some("member.bin")).unwrap(), Outcome::Missing);
        let conn = db.conn().unwrap();
        assert_eq!(conn.query_row("SELECT sha256 FROM library_files WHERE id=1", [], |r| r.get::<_,String>(0)).unwrap(), expected);
        assert_eq!(conn.query_row("SELECT sha256 FROM archive_files WHERE archive_id=3", [], |r| r.get::<_,String>(0)).unwrap(), expected);
        assert_eq!(fs::read(&file).unwrap(), b"changed!");
        assert_eq!(fs::read(&outside).unwrap(), b"original");
    }

    #[test]
    fn compares_bytes_without_replacing_the_baseline() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("fixture.bin");
        let expected = hex::encode(Sha256::digest(b"original"));
        let root = tmp.path().canonicalize().unwrap();
        let mut buf = [0; 3];
        let mut check = |expected| inspect(&path, &root, expected, &mut buf, || false);
        assert_eq!(check(Some(expected.as_str())), Outcome::Missing);
        fs::write(&path, b"original").unwrap();
        assert_eq!(check(Some(expected.as_str())), Outcome::Matched);
        assert_eq!(check(None), Outcome::NoBaseline);
        fs::write(&path, b"OriginAl").unwrap();
        assert_eq!(check(Some(expected.as_str())), Outcome::Mismatch);
        assert_eq!(fs::read(&path).unwrap(), b"OriginAl");
        assert_eq!(inspect(&path, &root, Some(&expected), &mut buf, || true), Outcome::Cancelled);
    }
}
