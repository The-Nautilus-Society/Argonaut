//! Local, independent Hydrus thumbnail lookup. Hydrus owns these files.
//! No API call, original-file membership assumption, or per-hash database index.
use std::collections::HashSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, atomic::{AtomicBool, Ordering}};
use std::time::Duration;

use crate::core::Core;
use crate::error::{Error, Result};
use crate::hydrus::HydrusClient;

static LOOKUPS: LazyLock<tokio::sync::Semaphore> = LazyLock::new(|| tokio::sync::Semaphore::new(8));
static PROCESSING: AtomicBool = AtomicBool::new(false);
static CANCEL: AtomicBool = AtomicBool::new(false);

fn valid_sha(sha: &str) -> bool {
    sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

fn mapped_root(dir: &Path) -> Option<PathBuf> {
    let name = dir.file_name()?.to_str()?;
    if name.len() == 1 {
        return Some(dir.parent()?.parent()?.to_owned());
    }
    dir.parent().map(Path::to_owned)
}

fn roots_for(core: &Core, client: &HydrusClient, sha: Option<&str>) -> Vec<PathBuf> {
    // Only look at f-prefix mapping rows for the requested hash in the
    // gallery. The full map is tiny and consulted only for explicit processing.
    let mut roots: Vec<PathBuf> = client.storage_roots.iter().map(PathBuf::from).collect();
    if let Ok(conn) = core.db.conn() {
        let sql = if sha.is_some() {
            "SELECT dir FROM hydrus_folders WHERE client_id=?1 AND prefix IN (?2,?3)"
        } else {
            "SELECT dir FROM hydrus_folders WHERE client_id=?1 AND (?2='' AND ?3='')"
        };
        let (first, second) = sha.map(|h| (&h[..2], &h[..3])).unwrap_or(("", ""));
        if let Ok(mut st) = conn.prepare_cached(sql) {
            if let Ok(rows) = st.query_map(rusqlite::params![client.id, first, second], |r| r.get::<_, String>(0)) {
                roots.extend(rows.flatten().filter_map(|p| mapped_root(Path::new(&p))));
            };
        };
    }
    let mut seen = HashSet::new();
    roots.retain(|r| seen.insert(r.clone()));
    roots
}

fn paths(root: &Path, sha: &str) -> [PathBuf; 3] {
    let file = format!("{sha}.thumbnail");
    let shard = root.join(format!("t{}", &sha[..2]));
    [
        shard.join(&file),
        shard.join(&sha[2..3]).join(&file),
        root.join(format!("t{}", &sha[..3])).join(&file),
    ]
}

// Hydrus's dimensions vary across settings and generations. Inspect bytes,
// not the .thumbnail extension. A bounded complete decode rejects corrupt
// images before the gallery chooses them, without re-encoding the source.
fn usable(path: &Path) -> bool {
    if !std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) { return false; }
    let Ok(file) = std::fs::File::open(path) else { return false };
    let Ok(meta) = file.metadata() else { return false };
    const MAX_BYTES: u64 = 32 * 1024 * 1024;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_BYTES {
        return false;
    }
    let mut bytes = Vec::new();
    if file.take(MAX_BYTES + 1).read_to_end(&mut bytes).is_err() || bytes.len() as u64 > MAX_BYTES {
        return false;
    }
    let Ok(format) = image::guess_format(&bytes) else { return false };
    if !matches!(format, image::ImageFormat::Jpeg | image::ImageFormat::Png | image::ImageFormat::WebP) {
        return false;
    }
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    reader.decode().is_ok_and(|img| img.width() > 0 && img.height() > 0)
}

fn find(roots: &[PathBuf], sha: &str) -> Option<PathBuf> {
    if !valid_sha(sha) { return None; }
    let sha = sha.to_ascii_lowercase();
    roots.iter().flat_map(|r| paths(r, &sha)).find(|p| usable(p))
}

/// Exact hash lookup for any configured client, even disabled or API-less.
pub(crate) fn thumbnail_in_client(core: &Core, client_id: &str, sha: &str) -> Option<PathBuf> {
    if !valid_sha(sha) { return None; }
    let sha = sha.to_ascii_lowercase();
    let client = core.settings().hydrus.clients.into_iter().find(|c| c.id == client_id)?;
    find(&roots_for(core, &client, Some(&sha)), &sha)
}

pub(crate) fn preferred_for_hash(core: &Core, sha: &str) -> Option<PathBuf> {
    if !valid_sha(sha) { return None; }
    let settings = core.settings().hydrus;
    if !settings.prefer_thumbnails { return None; }
    let sha = sha.to_ascii_lowercase();
    settings.clients.iter().find_map(|c| find(&roots_for(core, c, Some(&sha)), &sha))
}

pub(crate) fn preferred_for_id(core: &Core, id: i64) -> Option<PathBuf> {
    if !core.settings().hydrus.prefer_thumbnails { return None; }
    let sha: String = core.db.conn().ok()?.query_row(
        "SELECT sha256 FROM library_files WHERE id=?1", [id], |r| r.get(0),
    ).ok()?;
    preferred_for_hash(core, &sha)
}

/// A slow/unplugged NAS must not stall the media server or fill its blocking
/// pool. Hold the permit until the actual filesystem operation completes,
/// including if the caller elects to use the fallback after the timeout.
async fn bounded(lookup: impl FnOnce() -> Option<PathBuf> + Send + 'static) -> Option<String> {
    let permit = tokio::time::timeout(Duration::from_millis(750), LOOKUPS.acquire()).await.ok()?.ok()?;
    let task = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        lookup().map(|p| p.to_string_lossy().into_owned())
    });
    tokio::time::timeout(Duration::from_millis(750), task).await.ok()?.ok()?
}

pub(crate) async fn preferred(core: &Arc<Core>, key: String) -> Option<String> {
    if !core.settings().hydrus.prefer_thumbnails { return None; }
    let core = core.clone();
    bounded(move || if valid_sha(&key) {
        preferred_for_hash(&core, &key)
    } else {
        preferred_for_id(&core, key.parse().ok()?)
    }).await
}

pub(crate) async fn preferred_post_cover(core: &Arc<Core>, service: String, post_id: String) -> Option<String> {
    if !core.settings().hydrus.prefer_thumbnails { return None; }
    let core = core.clone();
    bounded(move || {
        let hashes = {
            let conn = core.db.conn().ok()?;
            let mut st = conn.prepare_cached(
                "SELECT sha256 FROM library_files WHERE service=?1 AND post_id=?2 AND revision IS NULL AND sha256 IS NOT NULL ORDER BY quality IS NOT NULL, id LIMIT 16"
            ).ok()?;
            let rows = st.query_map(rusqlite::params![service, post_id], |r| r.get::<_, String>(0)).ok()?
                .collect::<rusqlite::Result<Vec<_>>>().ok()?;
            rows
        };
        hashes.iter().find_map(|sha| preferred_for_hash(&core, sha))
    }).await
}

pub(crate) async fn for_client(core: &Arc<Core>, id: String, sha: String) -> Option<String> {
    let core = core.clone();
    bounded(move || thumbnail_in_client(&core, &id, &sha)).await
}

#[derive(Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub checked: u64,
    pub matched: u64,
    pub missing: u64,
    pub unavailable: u64,
    pub reclaimable: u64,
    pub bytes: u64,
    pub removed: u64,
    pub failed: u64,
    pub cancelled: bool,
}

struct ProcessGuard;
impl Drop for ProcessGuard {
    fn drop(&mut self) { PROCESSING.store(false, Ordering::Release); }
}
pub fn cancel() { CANCEL.store(true, Ordering::Release); }

/// Only an exact content-addressed, application-generated cache file can be
/// reclaimed. Require a readable local original for every active library row;
/// never touch remote cache files, archive members, fallback-only entries, or
/// a redirected/symlinked cache target.
fn redundant(core: &Core, sha: &str) -> Option<(PathBuf, u64)> {
    let root = crate::media::library_thumbs_dir(core);
    let path = root.join(&sha[..2]).join(format!("{sha}.webp"));
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || !std::fs::symlink_metadata(path.parent()?).ok()?.is_dir()
        || !std::fs::symlink_metadata(&root).ok()?.is_dir() {
        return None;
    }
    let conn = core.db.conn().ok()?;
    // Retain the shared cache if an indexed extracted member refers to it.
    let shared = conn.prepare_cached("SELECT 1 FROM archive_files WHERE sha256=?1 LIMIT 1").ok()?.exists([sha]).ok()?;
    if shared { return None; }
    let mut st = conn.prepare_cached(
        "SELECT dest, name, missing_at IS NULL AND extracted_to IS NULL FROM library_files WHERE sha256=?1"
    ).ok()?;
    let rows = st.query_map([sha], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, bool>(2)?))).ok()?
        .collect::<rusqlite::Result<Vec<_>>>().ok()?;
    drop(st);
    drop(conn);
    let resolved = path.canonicalize().ok()?;
    if rows.is_empty() || !rows.iter().all(|(dest, name, saved)| {
        *saved && Path::new(dest).is_file() && std::fs::File::open(dest).is_ok_and(|f| f.metadata().is_ok_and(|m| m.is_file() && m.len() > 0))
            && Path::new(dest).canonicalize().is_ok_and(|p| p != resolved) && matches!(
            crate::sites::MediaKind::from_name(name), crate::sites::MediaKind::Image | crate::sites::MediaKind::Video)
    }) { return None; }
    Some((path, meta.len()))
}

/// Bounded read-only processing of known Argonaut library identities. No
/// directory tree walk and no persistent per-file cache; later lookups
/// always check the exact path again (including replacements and new files).
/// Cleanup is a separate explicit, confirmed operation.
pub fn process(core: &Core, client_id: &str, reclaim: bool) -> Result<Report> {
    if PROCESSING.swap(true, Ordering::AcqRel) {
        return Err(Error::other("Already processing Hydrus thumbnails"));
    }
    let _guard = ProcessGuard;
    CANCEL.store(false, Ordering::Release);
    let settings = core.settings().hydrus;
    if reclaim && !settings.prefer_thumbnails {
        return Err(Error::other("Enable and save Hydrus thumbnail preference before reclaiming cache"));
    }
    let client = settings.clients.into_iter().find(|c| c.id == client_id).ok_or(Error::NotFound)?;
    let roots = roots_for(core, &client, None);
    if roots.is_empty() { return Err(Error::other("Save a Hydrus storage root before processing thumbnails")); }
    // Legacy/provider inputs may have noncanonical SHA spelling. Preserve
    // their shared fallback cache instead of inferring all references are
    // covered by a binary-index lookup. Keep this exceptional set bounded.
    let ambiguous = {
        let conn = core.db.conn()?;
        let mut st = conn.prepare_cached(
            "SELECT DISTINCT lower(sha256) FROM library_files WHERE length(sha256)=64 AND sha256 != lower(sha256) LIMIT 4097"
        )?;
        let values = st.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<HashSet<_>>>()?;
        (values.len() <= 4096).then_some(values)
    };
    let total: i64 = core.db.conn()?.query_row(
        "SELECT count(DISTINCT sha256) FROM library_files WHERE sha256 IS NOT NULL AND length(sha256)=64", [], |r| r.get(0),
    )?;
    let total = u64::try_from(total).map_err(|_| Error::other("Invalid negative thumbnail count"))?;
    let job = crate::activity::start("hydrus-thumbnails", "Processing Hydrus thumbnails");
    let mut report = Report::default();
    job.progress(0, total);
    let mut after = String::new();
    loop {
        if CANCEL.load(Ordering::Acquire) { report.cancelled = true; break; }
        let hashes = {
            let conn = core.db.conn()?;
            let mut st = conn.prepare_cached(
                "SELECT DISTINCT sha256 FROM library_files WHERE sha256>?1 AND length(sha256)=64 ORDER BY sha256 LIMIT 256"
            )?;
            let rows = st.query_map([&after], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        if hashes.is_empty() { break; }
        let available: Vec<_> = roots.iter().filter(|r| r.is_dir()).cloned().collect();
        let all_reachable = !roots.is_empty() && available.len() == roots.len();
        for sha in hashes {
            if CANCEL.load(Ordering::Acquire) { report.cancelled = true; break; }
            after = sha.clone();
            report.checked += 1;
            if let Some(hydrus) = find(&available, &sha) {
                report.matched += 1;
                // Lowercase exact SHA is the managed cache's canonical name.
                if sha == sha.to_ascii_lowercase() && ambiguous.as_ref().is_some_and(|set| !set.contains(&sha)) {
                    if let Some((path, bytes)) = redundant(core, &sha) {
                        report.reclaimable += 1;
                        report.bytes += bytes;
                        if reclaim {
                            // Recheck both sources, and saved mappings, before
                            // removing this regenerable cache artifact.
                            let same = thumbnail_in_client(core, client_id, &sha).as_ref() == Some(&hydrus);
                            if same && core.settings().hydrus.prefer_thumbnails
                                && redundant(core, &sha).as_ref().is_some_and(|(p, n)| p == &path && *n == bytes) {
                                if std::fs::remove_file(&path).is_ok() { report.removed += 1; } else { report.failed += 1; }
                            } else { report.failed += 1; }
                        }
                    }
                }
            } else if all_reachable { report.missing += 1; } else { report.unavailable += 1; }
            if report.checked % 32 == 0 {
                job.progress(report.checked, total.max(report.checked));
                job.detail(format!("{} · {} matched · {} missing · {} unavailable", client.name, report.matched, report.missing, report.unavailable));
            }
        }
        if report.cancelled { break; }
    }
    job.progress(report.checked, total.max(report.checked));
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(path: &Path, format: image::ImageFormat, w: u32, h: u32) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(w, h, image::Rgb([22, 88, 111])));
        img.save_with_format(path, format).unwrap();
    }
    #[test]
    fn mixed_sizes_split_roots_replace_and_fallback() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        let roots = vec![a.path().to_owned(), b.path().to_owned()];
        let jpg = format!("17a{}", "0".repeat(61));
        let png = format!("17b{}", "1".repeat(61));
        let webp = format!("17c{}", "2".repeat(61));
        let corrupt = paths(a.path(), &jpg)[0].clone();
        std::fs::create_dir_all(corrupt.parent().unwrap()).unwrap();
        std::fs::write(&corrupt, b"\xff\xd8\xffcorrupt").unwrap();
        let good = paths(b.path(), &jpg)[1].clone();
        fixture(&good, image::ImageFormat::Jpeg, 72, 44);
        let transparent = paths(b.path(), &png)[2].clone();
        std::fs::create_dir_all(transparent.parent().unwrap()).unwrap();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(355, 181, image::Rgba([1, 2, 3, 0])))
            .save_with_format(&transparent, image::ImageFormat::Png).unwrap();
        let modern = paths(a.path(), &webp)[0].clone();
        fixture(&modern, image::ImageFormat::WebP, 191, 333);
        assert_eq!(find(&roots, &jpg), Some(good.clone()));
        assert_eq!(find(&roots, &png), Some(transparent.clone()));
        assert_eq!(find(&roots, &webp), Some(modern.clone()));
        assert_eq!(find(&roots, "../secret"), None);
        std::fs::write(&good, b"bad thumb").unwrap();
        assert_eq!(find(&roots, &jpg), None);
        fixture(&good, image::ImageFormat::Png, 9, 7);
        assert_eq!(find(&roots, &jpg), Some(good.clone()));
        std::fs::remove_file(&good).unwrap();
        assert_eq!(find(&roots, &jpg), None);
        assert!(corrupt.exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn actual_media_routes_and_reclaim_require_usable_exact_match() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("thumb-root");
        std::fs::create_dir_all(&root).unwrap();
        let local = dir.path().join("local.png");
        fixture(&local, image::ImageFormat::Png, 32, 17);
        let sha = crate::download::sha256_of(&local).unwrap();
        let hydrus = paths(&root, &sha)[1].clone();
        fixture(&hydrus, image::ImageFormat::Jpeg, 123, 48);
        let source = std::fs::read(&local).unwrap();
        let expected = std::fs::read(&hydrus).unwrap();
        let app = tauri::test::mock_app();
        let db = crate::db::Db::open(&dir.path().join("test.db")).unwrap();
        let http = Arc::new(crate::http::Http::new(db.clone()).unwrap());
        let mut settings = crate::settings::Settings::default();
        settings.hydrus.prefer_thumbnails = true;
        settings.hydrus.clients.push(crate::hydrus::HydrusClient {
            id: "offline".into(), name: "Offline".into(), enabled: false,
            storage_roots: vec![root.to_string_lossy().into_owned()], ..Default::default()
        });
        let core = Arc::new(crate::core::Core::new(app.handle().clone(), db, http, settings,
            crate::storage::Dirs::for_test(dir.path())));
        core.db.conn().unwrap().execute(
            "INSERT INTO library_files(id,site,service,creator_id,post_id,url,dest,name,sha256,completed_at)
             VALUES (7,'kemono','patreon','1','1','u',?1,'local.png',?2,0)",
            rusqlite::params![local.to_string_lossy(), sha],
        ).unwrap();
        let cache = crate::media::library_thumbs_dir(&core).join(&sha[..2]).join(format!("{sha}.webp"));
        fixture(&cache, image::ImageFormat::WebP, 10, 10);
        assert_eq!(preferred_for_id(&core, 7), Some(hydrus.clone()));
        let bases = crate::media::start(core.clone()).await.unwrap();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for route in ["t/7".to_owned(), "tl/7".to_owned(), "ht/7".to_owned(), format!("tc/{sha}")] {
            let response = client.get(format!("{}/{route}", bases[0])).send().await.unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::OK);
            assert_eq!(response.headers().get("content-type").unwrap().to_str().unwrap(), "image/jpeg");
            assert_eq!(response.bytes().await.unwrap().as_ref(), &expected[..]);
        }
        let report = process(&core, "offline", false).unwrap();
        assert_eq!((report.checked, report.matched, report.reclaimable, report.removed), (1, 1, 1, 0));
        assert!(cache.is_file());
        // Never reclaim a shared archive fallback, or one shared with a
        // legacy noncanonical library identity.
        {
            let conn = core.db.conn().unwrap();
            conn.execute("INSERT INTO archive_files(archive_id,rel_path,size,sha256) VALUES(99,'member.png',1,?1)", [&sha]).unwrap();
        }
        assert_eq!(process(&core, "offline", true).unwrap().removed, 0);
        {
            let conn = core.db.conn().unwrap();
            conn.execute("DELETE FROM archive_files WHERE archive_id=99", []).unwrap();
            conn.execute(
                "INSERT INTO library_files(id,site,service,creator_id,post_id,url,dest,name,sha256,completed_at)
                 VALUES (8,'kemono','patreon','1','2','gone','/gone/missing.png','missing.png',?1,0)",
                [sha.to_ascii_uppercase()],
            ).unwrap();
        }
        assert_eq!(process(&core, "offline", true).unwrap().removed, 0);
        core.db.conn().unwrap().execute("DELETE FROM library_files WHERE id=8", []).unwrap();
        assert!(cache.is_file());
        let report = process(&core, "offline", true).unwrap();
        assert_eq!((report.removed, report.failed), (1, 0));
        assert!(!cache.exists());
        assert_eq!(std::fs::read(&hydrus).unwrap(), expected);
        assert_eq!(std::fs::read(&local).unwrap(), source);
        assert_eq!(process(&core, "offline", true).unwrap().removed, 0);
        // The external root disappears; local image fallback remains, and no
        // new API permission, key or file-membership record was needed.
        std::fs::remove_file(&hydrus).unwrap();
        let response = client.get(format!("{}/ht/7", bases[0])).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
        let response = client.get(format!("{}/tl/7", bases[0])).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(response.bytes().await.unwrap().as_ref(), &source[..]);
    }

    #[test]
    fn large_known_hash_set_without_enumerating_shard_files() {
        let root = tempfile::tempdir().unwrap();
        let roots = [root.path().to_owned()];
        let hash = format!("0ab{}", "0".repeat(61));
        let thumb = paths(root.path(), &hash)[1].clone();
        fixture(&thumb, image::ImageFormat::Png, 16, 23);
        let start = std::time::Instant::now();
        let matched = (0..10_000u64).filter(|n| find(&roots, &format!("0ab{n:061x}")).is_some()).count();
        assert_eq!(matched, 1);
        eprintln!("10,000 deterministic thumbnail lookups: {:?}", start.elapsed());
    }
}
