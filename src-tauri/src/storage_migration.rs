//! One-time data name migration. Runs before the normal database is opened.
//! Legacy filenames stay isolated here so existing profiles keep their library.
use std::{fs, path::{Path, PathBuf}, time::{Duration, Instant}};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use crate::error::{Error, Result};

pub(crate) const DATA_DIR: &str = "Argonaut-data";
pub(crate) const DB_FILE: &str = "argonaut.db";
pub(crate) const IDENTIFIER: &str = "com.cuddlebear92.argonaut";

// Legacy names from earlier StashDDL installs. Do not use these for new files.
const OLD_DIR: &str = "StashDDL-data";
const OLD_DB: &str = "stashddl.db";
const LEGACY_IDENTIFIER: &str = "com.cuddlebear92.stashddl";
const SIDECARS: &[&str] = &["-wal", "-shm", "-journal"];

/// Rebuildable leftovers that can sit in an OS identifier folder. A folder
/// that contains only these is a cache, not a library.
const CACHE_DIRS: &[&str] = &[
    "EBWebView",
    "thumbs",
    "cache",
    "WebKit",
    "webkit",
    "GPUCache",
    "Code Cache",
    "DawnCache",
    "DawnGraphiteCache",
    "DawnWebGPUCache",
    "GrShaderCache",
    "ShaderCache",
    "GraphiteDawnCache",
];
const CACHE_FILES: &[&str] = &["desktop.ini", "Thumbs.db", ".DS_Store"];

#[cfg(not(test))]
const RETRY_DELAYS_MS: &[u64] = &[0, 50, 100, 200, 400, 800, 1600];
const PREVIOUS_RUNTIME_WAIT: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DirKind {
    Missing,
    Empty,
    CacheOnly,
    UserData,
}

#[cfg(test)]
thread_local! {
    static FAIL_RENAME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn entry(path: &Path, directory: bool) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(m) => {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if m.file_attributes() & 0x400 != 0 {
                    return Err(Error::other(format!("not moving a Windows reparse point: {}", path.display())));
                }
            }
            if m.file_type().is_symlink() || (if directory { !m.is_dir() } else { !m.is_file() }) {
                return Err(Error::other(format!("unexpected file type at {}", path.display())));
            }
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn name_eq(name: &str, expected: &str) -> bool {
    name.eq_ignore_ascii_case(expected)
}

fn is_cache_dir_name(name: &str) -> bool {
    CACHE_DIRS.iter().any(|expected| name_eq(name, expected))
}

fn is_cache_file_name(name: &str) -> bool {
    CACHE_FILES.iter().any(|expected| name_eq(name, expected))
}

fn classify_identifier_dir(path: &Path) -> Result<DirKind> {
    if !entry(path, true)? {
        return Ok(DirKind::Missing);
    }
    let mut saw_any = false;
    let mut cache_only = true;
    for item in fs::read_dir(path)? {
        let item = item?;
        saw_any = true;
        let name = item.file_name();
        let name = name.to_string_lossy();
        let meta = fs::symlink_metadata(item.path())?;
        if meta.file_type().is_symlink() {
            cache_only = false;
            continue;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes() & 0x400 != 0 {
                cache_only = false;
                continue;
            }
        }
        if meta.is_dir() {
            if !is_cache_dir_name(&name) {
                cache_only = false;
            }
        } else if meta.is_file() {
            if !is_cache_file_name(&name) {
                cache_only = false;
            }
        } else {
            cache_only = false;
        }
    }
    Ok(if !saw_any {
        DirKind::Empty
    } else if cache_only {
        DirKind::CacheOnly
    } else {
        DirKind::UserData
    })
}

fn refuse_sidecars(root: &Path, name: &str) -> Result<()> {
    for suffix in SIDECARS {
        if entry(&root.join(format!("{name}{suffix}")), false)? {
            return Err(Error::other(format!("database sidecar {name}{suffix} is still present; close all copies of the app")));
        }
    }
    Ok(())
}

// A saved path mentioning the old directory may belong to media the app
// would otherwise mark as missing. Do not rewrite user paths on startup.
fn check_portable_paths(conn: &Connection, data_root: &Path) -> Result<()> {
    // Resolve a custom root once to catch a junction or short-name alias.
    // Do not probe every saved path or traverse remote download folders.
    let settings: Option<String> = conn.query_row(
        "SELECT value FROM settings WHERE key = 'app'", [], |r| r.get(0),
    ).optional()?;
    if let Some(settings) = settings {
        let settings: serde_json::Value = serde_json::from_str(&settings)
            .map_err(|_| Error::other("could not check the download root in the old settings"))?;
        if let Some(root) = settings.get("downloadRoot").and_then(|v| v.as_str()).filter(|p| !p.trim().is_empty()) {
            let parent = data_root.parent().ok_or_else(|| Error::other("portable data has no parent folder"))?;
            let root = parent.join(root);
            let data = data_root.canonicalize()?;
            let resolved = root.ancestors().find_map(|p| p.canonicalize().ok());
            if resolved.as_deref().is_some_and(|p| p.starts_with(&data)) {
                return Err(Error::other("the download folder is inside the data folder; move it before migrating"));
            }
        }
    }
    for (table, field) in [
        ("settings", "value"),
        ("downloads", "dest"),
        ("library_files", "dest"),
        ("library_files", "extracted_to"),
        ("archive_download_requests", "staging"),
    ] {
        let exists: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
            [table, field], |r| r.get(0),
        )?;
        // Older releases may not contain every column.
        if exists && conn.query_row::<bool, _, _>(
            &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE instr(lower({field}), 'stashddl-data') > 0)"),
            [], |r| r.get(0),
        )? {
            return Err(Error::other("a saved setting or file points into StashDDL-data; this profile needs a manual path review before its folder is renamed"));
        }
    }
    Ok(())
}

fn settle_database(root: &Path, name: &str, check_paths: bool) -> Result<()> {
    // No CREATE: a failed probe must not make a new library. SQLite itself
    // recovers a hot rollback journal rather than the migration deleting it.
    let path = root.join(name);
    #[cfg(windows)]
    local_parent(&path)?;
    let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    crate::db::add_functions(&conn)?;
    conn.busy_timeout(Duration::from_secs(2))?;
    conn.execute_batch("PRAGMA locking_mode=EXCLUSIVE; BEGIN EXCLUSIVE;")?;
    // A real read both identifies an app DB and exercises recovery.
    conn.query_row("SELECT COUNT(*) FROM settings", [], |r| r.get::<_, i64>(0))?;
    if check_paths {
        check_portable_paths(&conn, root)?;
    }
    conn.execute_batch("COMMIT;")?;
    let (busy, log, checkpointed): (i64, i64, i64) = conn.query_row(
        "PRAGMA wal_checkpoint(TRUNCATE)", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if busy != 0 || log != checkpointed {
        return Err(Error::other("the old database is still in use; close all copies of the app and retry"));
    }
    conn.close().map_err(|(_, e)| e)?;
    // An exclusive connection can leave stale SHM after truncation/close.
    // Let a normal SQLite connection change modes and remove its own files.
    // This transition fails BUSY if another SQLite connection is using WAL.
    let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    crate::db::add_functions(&conn)?;
    conn.busy_timeout(Duration::from_secs(2))?;
    let journal_mode: String = conn.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))?;
    if !journal_mode.eq_ignore_ascii_case("delete") {
        return Err(Error::other("SQLite did not release the old journal mode"));
    }
    conn.close().map_err(|(_, e)| e)?;
    refuse_sidecars(root, name)
}

#[cfg(windows)]
fn local_parent(path: &Path) -> Result<PathBuf> {
    let parent = path.parent().ok_or_else(|| Error::other("migration path has no parent"))?.canonicalize()?;
    if matches!(parent.components().next(),
        Some(std::path::Component::Prefix(p)) if matches!(p.kind(),
            std::path::Prefix::UNC(..) | std::path::Prefix::VerbatimUNC(..))) {
        return Err(Error::other("database rename on a network share has not been verified"));
    }
    Ok(parent)
}

fn retry_delays() -> &'static [u64] {
    #[cfg(test)]
    {
        &[0, 0, 0]
    }
    #[cfg(not(test))]
    {
        RETRY_DELAYS_MS
    }
}

fn move_new_with_retry(from: &Path, to: &Path) -> Result<()> {
    let mut last = None;
    for (attempt, delay) in retry_delays().iter().enumerate() {
        if *delay > 0 {
            std::thread::sleep(Duration::from_millis(*delay));
        }
        match move_new(from, to) {
            Ok(()) => return Ok(()),
            Err(e) => {
                log::warn!(
                    "rename {} -> {} failed on attempt {}: {e}",
                    from.display(),
                    to.display(),
                    attempt + 1
                );
                last = Some(e);
            }
        }
    }
    Err(last.unwrap_or_else(|| Error::other("rename failed")))
}

#[cfg(windows)]
fn move_new(from: &Path, to: &Path) -> Result<()> {
    #[cfg(test)]
    if FAIL_RENAME.with(|flag| flag.get()) {
        return Err(Error::other(rename_failure(from, to, 0x8007_0005u32 as i32, "Access is denied.")));
    }
    use std::os::windows::ffi::OsStrExt;
    use windows::{core::PCWSTR, Win32::Storage::FileSystem::MoveFileW};
    let wide = |p: &Path| -> Result<Vec<u16>> {
        // Canonicalizing only the existing parent gives Win32 a verbatim
        // (long-path safe) path even though the destination doesn't exist.
        let name = p.file_name().ok_or_else(|| Error::other("migration path has no file name"))?;
        Ok(local_parent(p)?.join(name).as_os_str().encode_wide().chain(Some(0)).collect())
    };
    let wide_from = wide(from)?;
    let wide_to = wide(to)?;
    // MoveFileW fails if the destination already exists. Do not use the
    // replacing MoveFileEx form or a copy+delete fallback.
    unsafe { MoveFileW(PCWSTR(wide_from.as_ptr()), PCWSTR(wide_to.as_ptr())) }
        .map_err(|e| Error::other(rename_failure(from, to, e.code().0, &e)))
}

#[cfg(any(windows, test))]
fn rename_failure(from: &Path, to: &Path, code: i32, error: impl std::fmt::Display) -> String {
    // The Windows binding wraps GetLastError in a FACILITY_WIN32 HRESULT.
    let hint = match code as u32 {
        // Access denied / sharing / lock violation.
        0x8007_0005 | 0x8007_0020 | 0x8007_0021 =>
            "\nFully quit all copies of The Argonaut, including in the system tray, then try again. If it still fails, restart Windows and retry before changing permissions on these paths or their parent folder",
        _ => "",
    };
    format!("Windows could not rename \"{}\" to \"{}\": {error}{hint}", from.display(), to.display())
}

#[cfg(not(windows))]
fn move_new(from: &Path, to: &Path) -> Result<()> {
    #[cfg(test)]
    if FAIL_RENAME.with(|flag| flag.get()) {
        return Err(Error::other(format!(
            "could not rename \"{}\" to \"{}\": Access is denied. Fully quit all copies of The Argonaut, then try again.",
            from.display(),
            to.display()
        )));
    }
    if to.try_exists()? {
        return Err(Error::other(format!("destination already exists: {}", to.display())));
    }
    fs::rename(from, to).map_err(|e| {
        Error::other(format!(
            "could not rename \"{}\" to \"{}\": {e}. Fully quit all copies of The Argonaut, then try again.",
            from.display(),
            to.display()
        ))
    })
}

fn locate_db(root: &Path) -> Result<Option<&'static str>> {
    let old = entry(&root.join(OLD_DB), false)?;
    let new = entry(&root.join(DB_FILE), false)?;
    if old && new {
        return Err(Error::other("both database names exist; neither can safely be chosen"));
    }
    if !old {
        refuse_sidecars(root, OLD_DB)?;
    }
    if !new {
        refuse_sidecars(root, DB_FILE)?;
    }
    Ok(if old { Some(OLD_DB) } else if new { Some(DB_FILE) } else { None })
}

fn migrate(root: &Path, legacy_root: Option<&Path>) -> Result<()> {
    let current_exists = entry(root, true)?;
    let old_root = legacy_root.filter(|p| *p != root);
    if let Some(old) = old_root {
        if entry(old, true)? {
            if current_exists {
                return Err(Error::other("both portable data folders exist; neither was changed"));
            }
            // Do not create an empty DB over a directory that looks like a
            // lost legacy profile. Resolve missing files before retrying.
            let name = locate_db(old)?.ok_or_else(|| Error::other("the old portable folder has no database"))?;
            settle_database(old, name, true)?;
            move_new_with_retry(old, root)?;
        }
    }
    match locate_db(root)? {
        // Handles both installed mode and a restart between the two moves.
        Some(OLD_DB) => {
            settle_database(root, OLD_DB, old_root.is_some())?;
            move_new_with_retry(&root.join(OLD_DB), &root.join(DB_FILE))?;
        }
        Some(_) => {}
        // A truly fresh directory may be missing or empty. Never replace
        // evidence of a previous library with a newly-created empty DB.
        None if entry(root, true)? && fs::read_dir(root)?.next().transpose()?.is_some() => {
            return Err(Error::other("this data folder is populated but has no live database"));
        }
        None => {}
    }
    Ok(())
}

pub(crate) fn prepare(app_dir: &Path, system_data: &Path, portable: bool) -> Result<PathBuf> {
    let root = if portable { app_dir.join(DATA_DIR) } else { system_data.to_owned() };
    let legacy = portable.then(|| app_dir.join(OLD_DIR));
    migrate(&root, legacy.as_deref()).map_err(|e| {
        Error::other(format!("The Argonaut could not safely migrate {}: {e}. No new library was created.", root.display()))
    })?;
    Ok(root)
}

fn remove_cache_only_dir(path: &Path) -> Result<()> {
    match classify_identifier_dir(path)? {
        DirKind::Missing => Ok(()),
        DirKind::Empty => {
            fs::remove_dir(path)?;
            Ok(())
        }
        DirKind::CacheOnly => {
            fs::remove_dir_all(path)?;
            Ok(())
        }
        DirKind::UserData => Err(Error::other(format!(
            "refusing to replace user data at {}",
            path.display()
        ))),
    }
}

fn migrate_user_identifier_dir(legacy: &Path, current: &Path) -> Result<()> {
    match classify_identifier_dir(current)? {
        DirKind::Missing => {}
        DirKind::Empty | DirKind::CacheOnly => remove_cache_only_dir(current)?,
        DirKind::UserData => {
            return Err(Error::other(format!(
                "both {} and {} exist; neither was changed",
                legacy.display(),
                current.display()
            )));
        }
    }
    if let Some(parent) = current.parent() {
        fs::create_dir_all(parent)?;
    }
    move_new_with_retry(legacy, current).map_err(|e| {
        Error::other(format!(
            "The Argonaut could not safely migrate {}: {e}. No new library was created.",
            current.display()
        ))
    })
}

/// Move an OS folder from the legacy identifier to the current one.
/// Cache-only leftovers never block startup. Portable mode never blocks on
/// these OS folders, because the library lives beside the executable.
#[cfg(test)]
fn migrate_identifier_dir(current: &Path) -> Result<()> {
    migrate_os_identifier_dir(current, false)
}

pub(crate) fn migrate_os_identifier_dir(current: &Path, portable: bool) -> Result<()> {
    let Some(name) = current.file_name().and_then(|n| n.to_str()) else {
        return Ok(());
    };
    if name != IDENTIFIER {
        return Ok(());
    }
    let legacy = current.with_file_name(LEGACY_IDENTIFIER);
    let kind = match classify_identifier_dir(&legacy) {
        Ok(kind) => kind,
        Err(e) if portable => {
            log::warn!(
                "portable mode: could not inspect {}: {e}",
                legacy.display()
            );
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    match kind {
        DirKind::Missing => return Ok(()),
        DirKind::Empty => {
            let _ = fs::remove_dir(&legacy);
            return Ok(());
        }
        DirKind::CacheOnly => {
            log::info!(
                "leaving rebuildable cache folder {} in place; the new profile will start fresh",
                legacy.display()
            );
            return Ok(());
        }
        DirKind::UserData => {}
    }
    if portable {
        log::info!(
            "portable mode: leaving OS identifier folder {} untouched",
            legacy.display()
        );
        return Ok(());
    }
    migrate_user_identifier_dir(&legacy, current)
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from)
}

fn push_legacy_candidate(out: &mut Vec<PathBuf>, base: Option<PathBuf>) {
    if let Some(base) = base {
        out.push(base.join(LEGACY_IDENTIFIER));
    }
}

fn legacy_os_profile_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    #[cfg(windows)]
    {
        push_legacy_candidate(&mut out, env_path("LOCALAPPDATA"));
        push_legacy_candidate(&mut out, env_path("APPDATA"));
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = env_path("HOME") {
            out.push(home.join("Library/Application Support").join(LEGACY_IDENTIFIER));
            out.push(home.join("Library/Caches").join(LEGACY_IDENTIFIER));
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let home = env_path("HOME");
        push_legacy_candidate(
            &mut out,
            env_path("XDG_DATA_HOME").or_else(|| home.as_ref().map(|h| h.join(".local/share"))),
        );
        push_legacy_candidate(
            &mut out,
            env_path("XDG_CACHE_HOME").or_else(|| home.as_ref().map(|h| h.join(".cache"))),
        );
        push_legacy_candidate(
            &mut out,
            env_path("XDG_CONFIG_HOME").or_else(|| home.as_ref().map(|h| h.join(".config"))),
        );
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push(dir.join(OLD_DIR));
            if dir.join("TheArgonaut.exe.old").exists()
                || dir.join("stashddl.exe.old").exists()
                || dir.join("argonaut.old").exists()
            {
                out.push(dir.to_path_buf());
            }
        }
    }
    out
}

fn legacy_profile_may_exist() -> bool {
    legacy_os_profile_candidates().into_iter().any(|path| path.exists())
}

fn process_name_is_argonaut(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "theargonaut.exe" | "stashddl.exe" | "theargonaut" | "stashddl" | "argonaut"
    )
}

fn update_relaunch_leftover() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    let Some(dir) = exe.parent() else { return false };
    dir.join("TheArgonaut.exe.old").exists()
        || dir.join("stashddl.exe.old").exists()
        || dir.join("argonaut.old").exists()
}

fn process_holds_legacy_webview(name: &str, cmd: &[std::ffi::OsString]) -> bool {
    let mut blob = name.to_ascii_lowercase();
    for arg in cmd {
        blob.push(' ');
        blob.push_str(&arg.to_string_lossy().to_ascii_lowercase());
    }
    blob.contains(LEGACY_IDENTIFIER)
}

fn previous_runtime_busy() -> bool {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let me = sysinfo::Pid::from_u32(std::process::id());
    let wait_for_other_app = update_relaunch_leftover();
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always),
    );
    sys.processes().iter().any(|(pid, process)| {
        if *pid == me {
            return false;
        }
        let name = process.name().to_string_lossy();
        (wait_for_other_app && process_name_is_argonaut(&name))
            || process_holds_legacy_webview(&name, process.cmd())
    })
}

/// After an update relaunch the previous copy and its WebView2 helpers can
/// still hold the old identifier folder. Wait briefly before migrating.
pub(crate) fn wait_for_previous_runtime() {
    if !legacy_profile_may_exist() {
        return;
    }
    let deadline = Instant::now() + PREVIOUS_RUNTIME_WAIT;
    while previous_runtime_busy() {
        if Instant::now() >= deadline {
            log::warn!(
                "a previous Argonaut or WebView process still appears to be running; identifier migration will retry"
            );
            return;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

/// A mode switch may have an old database in the *other* profile. It has
/// already run the basename migration; settle its WAL before backing it up.
pub(crate) fn settle_switch_target(root: &Path) -> Result<()> {
    settle_database(root, DB_FILE, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(dir: &Path, name: &str) -> Connection {
        fs::create_dir_all(dir).unwrap();
        let conn = Connection::open(dir.join(name)).unwrap();
        conn.execute_batch("CREATE TABLE settings(key TEXT, value TEXT);
            INSERT INTO settings VALUES ('probe', 'preserve me');").unwrap();
        conn
    }

    fn expect_saved(dir: &Path) {
        let conn = Connection::open_with_flags(dir.join(DB_FILE), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let s: String = conn.query_row("SELECT value FROM settings", [], |r| r.get(0)).unwrap();
        assert_eq!(s, "preserve me");
    }

    #[test]
    fn rename_failure_identifies_paths_and_suggests_retry_only_for_lock_or_access() {
        let from = Path::new("C:/portable/StashDDL-data");
        let to = Path::new("C:/portable/Argonaut-data");
        for code in [0x8007_0005_u32, 0x8007_0020, 0x8007_0021, 0x8007_00b7] {
            let message = rename_failure(from, to, code as i32, "system error");
            assert!(message.contains("C:/portable/StashDDL-data"));
            assert!(message.contains("C:/portable/Argonaut-data"));
            assert!(message.contains("system error"));
            assert_eq!(message.contains("system tray"), code != 0x8007_00b7);
        }
    }

    #[test]
    fn identifier_folder_moves_once_and_refuses_two_populated_roots() {
        let temp = tempfile::tempdir().unwrap();
        let legacy = temp.path().join(LEGACY_IDENTIFIER);
        let current = temp.path().join(IDENTIFIER);
        drop(fixture(&legacy, OLD_DB));
        migrate_identifier_dir(&current).unwrap();
        assert!(!legacy.exists());
        assert!(current.join(OLD_DB).is_file());
        migrate_identifier_dir(&current).unwrap();
        fs::create_dir(&legacy).unwrap();
        fs::write(legacy.join("keep.txt"), "legacy").unwrap();
        assert!(migrate_identifier_dir(&current).is_err());
        assert!(legacy.join("keep.txt").is_file());
        assert!(current.join(OLD_DB).is_file());
        fs::remove_dir_all(&current).unwrap();
        fs::create_dir(&current).unwrap();
        migrate_identifier_dir(&current).unwrap();
        assert!(!legacy.exists());
        assert_eq!(fs::read_to_string(current.join("keep.txt")).unwrap(), "legacy");
    }

    fn cache_only_legacy(dir: &Path) {
        fs::create_dir_all(dir.join("EBWebView").join("Default")).unwrap();
        fs::write(dir.join("EBWebView").join("Local State"), "{}").unwrap();
        fs::create_dir_all(dir.join("thumbs")).unwrap();
        fs::write(dir.join("thumbs").join("old.jpg"), "thumb").unwrap();
    }

    #[test]
    fn cache_only_identifier_folder_never_blocks_startup() {
        let temp = tempfile::tempdir().unwrap();
        let legacy = temp.path().join(LEGACY_IDENTIFIER);
        let current = temp.path().join(IDENTIFIER);
        cache_only_legacy(&legacy);
        migrate_identifier_dir(&current).unwrap();
        assert!(legacy.join("EBWebView").join("Local State").is_file());
        assert!(!current.exists());
        fs::create_dir_all(current.join("EBWebView")).unwrap();
        migrate_identifier_dir(&current).unwrap();
        assert!(legacy.exists());
        assert!(current.join("EBWebView").is_dir());
    }

    #[test]
    fn locked_cache_folder_is_skipped_and_locked_library_is_kept() {
        let temp = tempfile::tempdir().unwrap();
        let legacy = temp.path().join(LEGACY_IDENTIFIER);
        let current = temp.path().join(IDENTIFIER);
        cache_only_legacy(&legacy);
        FAIL_RENAME.with(|flag| flag.set(true));
        migrate_identifier_dir(&current).unwrap();
        FAIL_RENAME.with(|flag| flag.set(false));
        assert!(legacy.join("thumbs").join("old.jpg").is_file());
        assert!(!current.exists());

        fs::remove_dir_all(&legacy).unwrap();
        drop(fixture(&legacy, OLD_DB));
        FAIL_RENAME.with(|flag| flag.set(true));
        assert!(migrate_identifier_dir(&current).is_err());
        FAIL_RENAME.with(|flag| flag.set(false));
        assert!(legacy.join(OLD_DB).is_file());
        assert!(!current.exists());
        migrate_identifier_dir(&current).unwrap();
        assert!(current.join(OLD_DB).is_file());
        assert!(!legacy.exists());
    }

    #[test]
    fn portable_mode_does_not_migrate_or_block_on_os_identifier_folders() {
        let temp = tempfile::tempdir().unwrap();
        let legacy = temp.path().join(LEGACY_IDENTIFIER);
        let current = temp.path().join(IDENTIFIER);
        drop(fixture(&legacy, OLD_DB));
        fs::create_dir(&current).unwrap();
        fs::write(current.join("keep.txt"), "new").unwrap();
        migrate_os_identifier_dir(&current, true).unwrap();
        assert!(legacy.join(OLD_DB).is_file());
        assert_eq!(fs::read_to_string(current.join("keep.txt")).unwrap(), "new");

        let portable_root = tempfile::tempdir().unwrap();
        drop(fixture(&portable_root.path().join(OLD_DIR), OLD_DB));
        prepare(portable_root.path(), temp.path(), true).unwrap();
        assert!(portable_root.path().join(DATA_DIR).join(DB_FILE).is_file());
    }

    #[test]
    fn both_identifier_folders_with_user_data_are_left_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let legacy = temp.path().join(LEGACY_IDENTIFIER);
        let current = temp.path().join(IDENTIFIER);
        drop(fixture(&legacy, OLD_DB));
        drop(fixture(&current, DB_FILE));
        assert!(migrate_identifier_dir(&current).is_err());
        assert!(legacy.join(OLD_DB).is_file());
        assert!(current.join(DB_FILE).is_file());
    }

    #[test]
    fn user_data_replaces_a_cache_only_new_identifier_folder() {
        let temp = tempfile::tempdir().unwrap();
        let legacy = temp.path().join(LEGACY_IDENTIFIER);
        let current = temp.path().join(IDENTIFIER);
        drop(fixture(&legacy, OLD_DB));
        cache_only_legacy(&current);
        migrate_identifier_dir(&current).unwrap();
        assert!(current.join(OLD_DB).is_file());
        assert!(!legacy.exists());
        assert!(!current.join("EBWebView").exists());
    }

    #[test]
    fn portable_migration_and_partial_restart_keep_files_and_database() {
        for renamed in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let old = temp.path().join(OLD_DIR);
            let new = temp.path().join(DATA_DIR);
            let source = if renamed { &new } else { &old };
            drop(fixture(source, OLD_DB));
            fs::write(source.join("keep.txt"), "fixture").unwrap();
            prepare(temp.path(), temp.path(), true).unwrap();
            expect_saved(&new);
            assert_eq!(fs::read_to_string(new.join("keep.txt")).unwrap(), "fixture");
            assert!(!old.exists());
            assert!(!new.join(OLD_DB).exists());
            prepare(temp.path(), temp.path(), true).unwrap();
            expect_saved(&new);
        }
    }

    #[test]
    fn installed_renames_only_database() {
        let temp = tempfile::tempdir().unwrap();
        drop(fixture(temp.path(), OLD_DB));
        assert_eq!(prepare(temp.path(), temp.path(), false).unwrap(), temp.path());
        expect_saved(temp.path());
        assert!(!temp.path().join(OLD_DB).exists());
    }

    #[test]
    fn collision_and_referenced_paths_leave_old_folder_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let old = temp.path().join(OLD_DIR);
        let new = temp.path().join(DATA_DIR);
        let c = fixture(&old, OLD_DB);
        c.execute("INSERT INTO settings VALUES ('app', ?1)", [r#"{"downloadRoot":"sTaShDdL-DaTa/Downloads"}"#]).unwrap();
        drop(c);
        assert!(prepare(temp.path(), temp.path(), true).is_err());
        assert!(old.join(OLD_DB).exists());
        assert!(!new.exists());
        fs::create_dir(&new).unwrap();
        assert!(prepare(temp.path(), temp.path(), true).is_err());
        assert!(old.join(OLD_DB).exists());
        assert!(!new.join(DB_FILE).exists());
    }

    #[test]
    fn app_refuses_dual_names_missing_db_and_orphan_sidecar() {
        let temp = tempfile::tempdir().unwrap();
        let old = temp.path().join(OLD_DIR);
        drop(fixture(temp.path(), OLD_DB));
        drop(fixture(temp.path(), DB_FILE));
        assert!(prepare(temp.path(), temp.path(), false).is_err());
        assert!(temp.path().join(OLD_DB).exists());
        assert!(temp.path().join(DB_FILE).exists());
        fs::create_dir(&old).unwrap();
        assert!(prepare(temp.path(), temp.path(), true).is_err());
        assert!(!temp.path().join(DATA_DIR).exists());
        fs::write(old.join(format!("{OLD_DB}-journal")), b"not an empty profile").unwrap();
        assert!(prepare(temp.path(), temp.path(), true).is_err());
        assert!(!temp.path().join(DATA_DIR).exists());
    }

    // A short-lived child leaves a committed WAL without the last-close
    // checkpoint. This is normally a no-op when run by the parent suite.
    #[test]
    fn leave_wal_or_journal() {
        let Ok(dir) = std::env::var("ARGONAUT_MIGRATION_TEST_DIR") else { return };
        let c = fixture(Path::new(&dir), OLD_DB);
        if std::env::var_os("ARGONAUT_MIGRATION_TEST_JOURNAL").is_some() {
            c.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA cache_size=1;
                BEGIN IMMEDIATE; UPDATE settings SET value = 'not committed';
                INSERT INTO settings VALUES ('dirty', randomblob(1048576));").unwrap();
        } else {
            c.execute_batch("PRAGMA journal_mode=WAL;
                UPDATE settings SET value = 'committed in WAL';").unwrap();
        }
        std::process::exit(0);
    }

    #[test]
    fn recovers_committed_wal_and_hot_rollback_journal() {
        for journal in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let old = temp.path().join(OLD_DIR);
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child.args(["--exact", "storage_migration::tests::leave_wal_or_journal"]);
            child.env("ARGONAUT_MIGRATION_TEST_DIR", &old);
            if journal {
                child.env("ARGONAUT_MIGRATION_TEST_JOURNAL", "1");
            }
            assert!(child.status().unwrap().success());
            let suffix = if journal { "-journal" } else { "-wal" };
            assert!(fs::metadata(old.join(format!("{OLD_DB}{suffix}"))).unwrap().len() > 0);
            let new = prepare(temp.path(), temp.path(), true).unwrap();
            let c = Connection::open_with_flags(new.join(DB_FILE), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            let value: String = c.query_row("SELECT value FROM settings", [], |r| r.get(0)).unwrap();
            assert_eq!(value, if journal { "preserve me" } else { "committed in WAL" });
            assert!(!old.exists());
        }
    }

    #[test]
    fn active_writer_never_creates_second_database_name() {
        let temp = tempfile::tempdir().unwrap();
        let old = temp.path().join(OLD_DIR);
        let conn = fixture(&old, OLD_DB);
        conn.execute_batch("PRAGMA journal_mode=WAL; BEGIN IMMEDIATE;
            INSERT INTO settings VALUES ('active', 'pending');").unwrap();
        assert!(prepare(temp.path(), temp.path(), true).is_err());
        assert!(old.join(OLD_DB).exists());
        assert!(!temp.path().join(DATA_DIR).exists());
        conn.execute_batch("ROLLBACK;").unwrap();
        drop(conn);
        prepare(temp.path(), temp.path(), true).unwrap();
        expect_saved(&temp.path().join(DATA_DIR));
    }
}
