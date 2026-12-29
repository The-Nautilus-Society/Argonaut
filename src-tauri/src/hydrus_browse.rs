//! Read-only, paged view of a selected Hydrus client. No library records or
//! sync state are written: only the current search and its loaded page hashes
//! live in memory.
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use serde::Serialize;
use serde_json::Value;
use parking_lot::Mutex;
use tauri::State;
use crate::{core::Core, error::{Error, Result}, hydrus::{Api, HydrusClient}};
use std::sync::Arc;

const LIMIT: usize = 20_000;
const PAGE: usize = 64;
type S<'a> = State<'a, Arc<Core>>;

struct Session {
    id: u64,
    client: HydrusClient,
    hashes: Vec<String>,
    loaded: HashMap<String, String>,
    limit: usize,
}

pub(crate) struct Browse {
    active: Mutex<Option<Session>>,
    // Search/page calls are serialized. A new search invalidates the old
    // search, including its media grants. No old query can overwrite a new one.
    request: tokio::sync::Mutex<()>,
    generation: AtomicU64,
    changed: tokio::sync::Notify,
    pub(crate) thumbs: tokio::sync::Semaphore,
    paths: Arc<tokio::sync::Semaphore>,
}

impl Default for Browse {
    fn default() -> Self {
        Self { active: Mutex::new(None), request: tokio::sync::Mutex::new(()),
            generation: AtomicU64::new(0), changed: tokio::sync::Notify::new(), thumbs: tokio::sync::Semaphore::new(6),
            paths: Arc::new(tokio::sync::Semaphore::new(8)) }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    hash: String,
    ext: String,
    mime: String,
    size: Option<u64>,
    width: Option<u64>,
    height: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Page {
    session: u64,
    offset: usize,
    total: usize,
    limited: bool,
    limit: usize,
    previous: Option<usize>,
    next: Option<usize>,
    items: Vec<Entry>,
}

#[derive(Serialize)]
pub struct Suggestion { value: String, count: u64 }

fn current_client(core: &Core, id: &str) -> Result<HydrusClient> {
    core.settings.read().hydrus.clients.iter()
        .find(|c| c.id == id && c.enabled).cloned()
        .ok_or_else(|| Error::other("Choose an enabled Hydrus client in Settings."))
}

fn same_connection(a: &HydrusClient, b: &HydrusClient) -> bool {
    a.id == b.id && a.url == b.url && a.access_key == b.access_key && a.storage_roots == b.storage_roots && b.enabled
}

impl Browse {
    fn invalidate(&self) -> u64 {
        let id = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.changed.notify_waiters();
        id
    }

    async fn while_current<T>(&self, id: u64, future: impl std::future::Future<Output = Result<T>>) -> Result<T> {
        let cancel = self.changed.notified();
        tokio::pin!(cancel);
        cancel.as_mut().enable();
        if self.generation.load(Ordering::Acquire) != id { return Err(expired()); }
        tokio::select! {
            result = future => result,
            _ = &mut cancel => Err(expired())
        }
    }
}

fn expired() -> Error { Error::other("This Hydrus search has expired. Run the search again.") }

fn valid_hash(s: &str) -> bool { s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()) }

fn safe_ext(s: &str) -> bool {
    s.strip_prefix('.').is_some_and(|e| !e.is_empty() && e.len() <= 12 && e.bytes().all(|c| c.is_ascii_alphanumeric()))
}

fn domain_query(file: &str, tag: &str) -> Result<Vec<(&'static str, String)>> {
    let mut q = vec![];
    for (key, v) in [("file_service_key", file), ("tag_service_key", tag)] {
        if v.is_empty() { continue; }
        if v.len() > 128 || v.len() % 2 != 0 || !v.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(Error::other("Invalid Hydrus service key."));
        }
        q.push((key, v.to_string()));
    }
    Ok(q)
}

/// Hydrus returns all search identifiers in one answer, not pages. Bound that
/// answer at the source. Preserve an explicit smaller limit.
fn predicates(text: &str) -> Result<(Vec<String>, usize)> {
    if text.len() > 8_000 { return Err(Error::other("Hydrus query is too long.")); }
    let mut tags = Vec::new();
    let mut limit = None;
    for tag in text.lines().map(str::trim).filter(|s| !s.is_empty()) {
        let lower = tag.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("system:limit") {
            let n = rest.trim().strip_prefix('=').unwrap_or(rest.trim()).trim().parse::<usize>()
                .map_err(|_| Error::other("Use system:limit=NUMBER (between 1 and 20000)."))?;
            if n == 0 || n > LIMIT || limit.replace(n).is_some() {
                return Err(Error::other("Use a single system:limit between 1 and 20000."));
            }
        } else {
            tags.push(tag.to_string());
        }
    }
    if tags.is_empty() { tags.push("system:everything".into()); }
    let limit = limit.unwrap_or(LIMIT);
    tags.push(format!("system:limit={limit}"));
    Ok((tags, limit))
}

fn hashes_from(v: &Value, limit: usize) -> Result<Vec<String>> {
    let ids = v.get("hashes").and_then(Value::as_array)
        .ok_or_else(|| Error::other("Hydrus returned no search result list."))?;
    let mut seen = HashSet::new();
    Ok(ids.iter().filter_map(Value::as_str).filter(|s| valid_hash(s))
        .map(str::to_ascii_lowercase).filter(|s| seen.insert(s.clone())).take(limit).collect())
}

fn entries_from(v: &Value, wanted: &[String]) -> Result<Vec<Entry>> {
    let list = v.get("metadata").and_then(Value::as_array)
        .ok_or_else(|| Error::other("Hydrus returned no metadata list."))?;
    let mut found = HashMap::new();
    for row in list {
        let Some(hash) = row.get("hash").and_then(Value::as_str).filter(|s| valid_hash(s)).map(str::to_ascii_lowercase) else { continue };
        if !wanted.contains(&hash) { continue; }
        let Some(mime) = row.get("mime").and_then(Value::as_str) else { continue };
        let ext = row.get("ext").and_then(Value::as_str).filter(|s| safe_ext(s)).unwrap_or(".bin");
        found.insert(hash.clone(), Entry {
            hash, ext: ext.to_ascii_lowercase(), mime: mime.to_string(),
            size: row.get("size").and_then(Value::as_u64), width: row.get("width").and_then(Value::as_u64),
            height: row.get("height").and_then(Value::as_u64),
        });
    }
    Ok(wanted.iter().filter_map(|hash| found.remove(hash)).collect())
}

fn browse_error(e: Error) -> Error {
    match e {
        Error::Unauthorized(_) => Error::other("Hydrus denied this query. Check Search for Files permission and allowed tags."),
        e => e,
    }
}

async fn page(core: &Core, id: u64, offset: usize) -> Result<Page> {
    let (client, wanted, total, limit) = {
        let guard = core.hydrus_browse.active.lock();
        let s = guard.as_ref().filter(|s| s.id == id).ok_or_else(expired)?;
        let client = current_client(core, &s.client.id)?;
        if !same_connection(&s.client, &client) || (offset != 0 && (offset >= s.hashes.len() || offset % PAGE != 0)) {
            return Err(expired());
        }
        (client, s.hashes.iter().skip(offset).take(PAGE).cloned().collect::<Vec<_>>(), s.hashes.len(), s.limit)
    };
    let items = if wanted.is_empty() { Vec::new() } else {
        let api = Api::for_core(core, &client)?;
        let query = [
            ("hashes", serde_json::to_string(&wanted)?),
            ("only_return_basic_information", "true".into()),
            ("include_services_object", "false".into()),
        ];
        let v = core.hydrus_browse.while_current(id, api.get_bounded("/get_files/file_metadata", &query, 1024 * 1024)).await.map_err(browse_error)?;
        entries_from(&v, &wanted)?
    };
    if core.hydrus_browse.generation.load(Ordering::Acquire) != id { return Err(expired()); }
    let mut guard = core.hydrus_browse.active.lock();
    let s = guard.as_mut().filter(|s| s.id == id).ok_or_else(expired)?;
    if !same_connection(&s.client, &current_client(core, &s.client.id)?) { return Err(expired()); }
    for item in &items { s.loaded.insert(item.hash.clone(), item.ext.clone()); }
    Ok(Page { session: id, offset, total, limited: total >= limit, limit,
        previous: (offset > 0).then(|| offset.saturating_sub(PAGE)),
        next: (offset + PAGE < total).then_some(offset + PAGE), items })
}

#[tauri::command]
pub async fn hydrus_browse_search(core: S<'_>, client_id: String, text: String, file_service: String, tag_service: String) -> Result<Page> {
    search(&core, &client_id, &text, &file_service, &tag_service).await
}

async fn search(core: &Core, client_id: &str, text: &str, file_service: &str, tag_service: &str) -> Result<Page> {
    // Allocate at request entry, not completion. Superseded queued requests
    // return quickly instead of performing more work against a busy database.
    let id = core.hydrus_browse.invalidate();
    let _request = core.hydrus_browse.request.lock().await;
    if core.hydrus_browse.generation.load(Ordering::Acquire) != id { return Err(expired()); }
    *core.hydrus_browse.active.lock() = None;
    let client = current_client(core, client_id)?;
    let (tags, limit) = predicates(text)?;
    let mut q = domain_query(file_service, tag_service)?;
    q.extend([("tags", serde_json::to_string(&tags)?), ("return_hashes", "true".into()),
        ("return_file_ids", "false".into()), ("file_sort_asc", "false".into())]);
    let api = Api::for_core(core, &client)?;
    let value = core.hydrus_browse.while_current(id, api.get_bounded("/get_files/search_files", &q, 2 * 1024 * 1024)).await.map_err(browse_error)?;
    let hashes = hashes_from(&value, limit)?;
    if core.hydrus_browse.generation.load(Ordering::Acquire) != id
        || !same_connection(&client, &current_client(core, client_id)?) { return Err(expired()); }
    *core.hydrus_browse.active.lock() = Some(Session { id, client, hashes, loaded: HashMap::new(), limit });
    page(core, id, 0).await
}

#[tauri::command]
pub async fn hydrus_browse_page(core: S<'_>, session: u64, offset: usize) -> Result<Page> {
    let _request = core.hydrus_browse.request.lock().await;
    if core.hydrus_browse.generation.load(Ordering::Acquire) != session { return Err(expired()); }
    page(&core, session, offset).await
}

#[tauri::command]
pub fn hydrus_browse_cancel(core: S<'_>) {
    core.hydrus_browse.invalidate();
    *core.hydrus_browse.active.lock() = None;
}

#[tauri::command]
pub async fn hydrus_browse_suggest(core: S<'_>, client_id: String, text: String, file_service: String, tag_service: String) -> Result<Vec<Suggestion>> {
    let client = current_client(&core, &client_id)?;
    let text = text.trim();
    if text.len() < 2 || text.len() > 200 || text.starts_with("system:") { return Ok(vec![]); }
    let mut q = domain_query(&file_service, &tag_service)?;
    q.extend([("search", text.to_string()), ("tag_display_type", "display".into())]);
    let api = Api::for_core(&core, &client)?;
    let v = api.get_bounded("/add_tags/search_tags", &q, 1024 * 1024).await.map_err(browse_error)?;
    if !same_connection(&client, &current_client(&core, &client_id)?) { return Err(expired()); }
    let rows = v.get("tags").and_then(Value::as_array).ok_or_else(|| Error::other("Hydrus returned no suggestions list."))?;
    Ok(rows.iter().filter_map(|row| {
        let value = row.get("value")?.as_str()?;
        let value = if text.starts_with('-') && !value.starts_with('-') { format!("-{value}") } else { value.to_string() };
        Some(Suggestion { value, count: row.get("count").and_then(Value::as_u64).unwrap_or(0) })
    }).take(30).collect())
}

/// Only hashes in a successful metadata page from the currently configured
/// client may be served from local disk or the API. No path or URL from IPC.
pub(crate) fn media_grant(core: &Core, id: u64, hash: &str) -> Option<(HydrusClient, String)> {
    if !valid_hash(hash) || core.hydrus_browse.generation.load(Ordering::Acquire) != id { return None; }
    let guard = core.hydrus_browse.active.lock();
    let s = guard.as_ref().filter(|s| s.id == id)?;
    let client = current_client(core, &s.client.id).ok()?;
    if !same_connection(&s.client, &client) { return None; }
    Some((client, s.loaded.get(hash)?.clone()))
}

fn inside(dir: &Path, filename: &str) -> Option<PathBuf> {
    let root = dir.canonicalize().ok()?;
    let entry = dir.join(filename);
    if !std::fs::symlink_metadata(&entry).ok()?.file_type().is_file() { return None; }
    let path = entry.canonicalize().ok()?;
    (path.starts_with(root) && path.is_file()).then_some(path)
}

/// The exact API metadata extension, no folder enumeration or catalog writes.
/// Thumbnail reuse follows Hydrus's sibling tXX naming; the general mapped
/// thumbnail helper can resolve moved thumbnail roots too.
fn mapped_media(core: &Core, client: &HydrusClient, hash: &str, ext: &str, thumbnail: bool) -> Option<PathBuf> {
    if !valid_hash(hash) || !safe_ext(ext) { return None; }
    let conn = core.db.conn().ok()?;
    let mut st = conn.prepare_cached("SELECT dir FROM hydrus_folders WHERE client_id=?1 AND prefix IN (?2,?3) ORDER BY prefix DESC").ok()?;
    let dirs = st.query_map(r2d2_sqlite::rusqlite::params![client.id, &hash[..3], &hash[..2]], |r| r.get::<_, String>(0)).ok()?
        .collect::<std::result::Result<Vec<_>, _>>().ok()?;
    drop(st);
    drop(conn);

    let filename = if thumbnail { format!("{hash}.thumbnail") } else { format!("{hash}{ext}") };
    for dir in dirs.iter().map(PathBuf::from) {
        if !thumbnail {
            if let Some(path) = inside(&dir, &filename) { return Some(path); }
            if dir.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.len() == 3) {
                if let Some(path) = inside(&dir.join(&hash[2..3]), &filename) { return Some(path); }
            }
        } else {
            let name = dir.file_name()?.to_str()?;
            let root = if name.len() == 1 { dir.parent()?.parent()? } else { dir.parent()? };
            let t2 = root.join(format!("t{}", &hash[..2]));
            let t3 = root.join(format!("t{}", &hash[..3]));
            for candidate in [t2.join(&hash[2..3]), t3, t2] {
                if let Some(path) = inside(&candidate, &filename) {
                    if crate::media::sniff_image_extension(&path).is_some() { return Some(path); }
                }
            }
        }
    }
    // Mapped roots can be configured but not yet refreshed. Probe only exact
    // paths; normal browse does not scan either the files or the directories.
    let prefix = if thumbnail { 't' } else { 'f' };
    for root in &client.storage_roots {
        let root = Path::new(root);
        let p2 = root.join(format!("{prefix}{}", &hash[..2]));
        let p3 = root.join(format!("{prefix}{}", &hash[..3]));
        for dir in [p2.join(&hash[2..3]), p3, p2] {
            if let Some(path) = inside(&dir, &filename) {
                if !thumbnail || crate::media::sniff_image_extension(&path).is_some() { return Some(path); }
            }
        }
    }
    None
}

/// Bound wait time and the number of underlying filesystem probes. A slow
/// NAS request may outlive the timeout, so its blocking task retains the
/// permit until it really exits. No file is written or changed.
pub(crate) async fn read_mapped(core: &Arc<Core>, client: HydrusClient, hash: String, ext: String, thumbnail: bool) -> Option<PathBuf> {
    let core = core.clone();
    tokio::time::timeout(std::time::Duration::from_secs(2), async move {
        let permit = core.hydrus_browse.paths.clone().acquire_owned().await.ok()?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            mapped_media(&core, &client, &hash, &ext, thumbnail)
        }).await.ok().flatten()
    }).await.ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn search_is_bounded_and_preserves_predicates() {
        let (tags, limit) = predicates("creator:two words\n-system:inbox\nsystem:height > 800").unwrap();
        assert_eq!(tags, ["creator:two words", "-system:inbox", "system:height > 800", "system:limit=20000"]);
        assert_eq!(limit, LIMIT);
        assert_eq!(predicates("system:limit = 42").unwrap().0, ["system:everything", "system:limit=42"]);
        assert!(predicates("system:limit=10000000").is_err());
        assert!(predicates("system:limit=0").is_err());
        assert!(predicates("system:limit=5\nsystem:limit=6").is_err());
        assert!(domain_query("abc/../", "").is_err());
        assert_eq!(domain_query("a1", "b2").unwrap().len(), 2);
    }

    #[test]
    fn bounded_large_search_and_ordered_page() {
        let input = (0..50_000).map(|n| format!("{n:064x}")).collect::<Vec<_>>();
        let ts = std::time::Instant::now();
        let ids = hashes_from(&serde_json::json!({"hashes": input}), LIMIT).unwrap();
        assert_eq!(ids.len(), LIMIT);
        let wanted = &ids[PAGE..PAGE * 2];
        let metadata = wanted.iter().rev().map(|hash| serde_json::json!({"hash": hash, "mime": "image/png", "ext": ".png"})).collect::<Vec<_>>();
        let page = entries_from(&serde_json::json!({"metadata": metadata}), wanted).unwrap();
        assert_eq!(page.iter().map(|f| &f.hash).collect::<Vec<_>>(), wanted.iter().collect::<Vec<_>>());
        assert!(entries_from(&serde_json::json!({}), wanted).is_err());
        assert!(!safe_ext(".jpg/../../foo"));
        eprintln!("bounded 50k identifier fixture and 64-item metadata page: {:?}", ts.elapsed());
    }
    // A real HTTP transport + the same Core/media routes that the packaged
    // application uses. The server only holds synthetic file hashes and bytes.
    async fn fake(prefix: &'static str, count: usize) -> (String, Vec<String>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let hashes = (0..count).map(|n| format!("{prefix}{n:062x}")).collect::<Vec<_>>();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let served = hashes.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let served = served.clone();
                tokio::spawn(async move {
                    let (read, mut write) = socket.into_split();
                    let mut read = BufReader::new(read);
                    let mut line = String::new();
                    if read.read_line(&mut line).await.unwrap_or(0) == 0 { return; }
                    let Some(path) = line.split_whitespace().nth(1) else { return };
                    let target = url::Url::parse(&format!("http://localhost{path}")).unwrap();
                    let mut key = false;
                    loop {
                        line.clear();
                        if read.read_line(&mut line).await.unwrap_or(0) == 0 || line.trim().is_empty() { break; }
                        if line.to_ascii_lowercase().contains("hydrus-client-api-access-key: fixture-good") { key = true; }
                    }
                    let q = target.query_pairs().into_owned().collect::<HashMap<_, _>>();
                    let mut code = "200 OK";
                    let (mime, body) = if !key {
                        code = "403 Forbidden";
                        ("application/json", b"{\"error\":\"fixture denied\"}".to_vec())
                    } else {
                        match target.path() {
                            "/get_files/search_files" => {
                                let tags: Vec<String> = serde_json::from_str(q.get("tags").unwrap()).unwrap();
                                assert!(tags.iter().any(|s| s.starts_with("system:limit=")));
                                assert_eq!(q.get("return_hashes").map(String::as_str), Some("true"));
                                assert_eq!(q.get("return_file_ids").map(String::as_str), Some("false"));
                                let result = if tags.contains(&"creator:empty".into()) { vec![] } else { served.clone() };
                                ("application/json", serde_json::to_vec(&serde_json::json!({"hashes":result})).unwrap())
                            }
                            "/get_files/file_metadata" => {
                                let hashes: Vec<String> = serde_json::from_str(q.get("hashes").unwrap()).unwrap();
                                assert!(hashes.len() <= PAGE);
                                assert!(hashes.iter().all(|h| served.contains(h)));
                                assert_eq!(q.get("only_return_basic_information").map(String::as_str), Some("true"));
                                let metadata = hashes.iter().rev().map(|h| serde_json::json!({"hash":h,"mime":"image/png","ext":".png","size":123})).collect::<Vec<_>>();
                                ("application/json", serde_json::to_vec(&serde_json::json!({"metadata":metadata})).unwrap())
                            }
                            "/get_files/file" | "/get_files/thumbnail" => {
                                assert!(q.get("hash").is_some_and(|h| served.contains(h)));
                                ("image/png", b"remote fixture bytes".to_vec())
                            }
                            _ => {
                                code = "404 Not Found";
                                ("application/json", b"{}".to_vec())
                            }
                        }
                    };
                    let header = format!("HTTP/1.1 {code}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                    let _ = write.write_all(header.as_bytes()).await;
                    let _ = write.write_all(&body).await;
                });
            }
        });
        (url, hashes)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn read_only_search_pages_and_real_media_routes() {
        let tmp = tempfile::tempdir().unwrap();
        let (url_a, hashes_a) = fake("3a", 70).await;
        let (url_b, hashes_b) = fake("4b", 1).await;
        let app = tauri::test::mock_app();
        let db = crate::db::Db::open(&tmp.path().join("browse.db")).unwrap();
        let http = Arc::new(crate::http::Http::new(db.clone()).unwrap());
        let root = tmp.path().join("client_files");
        std::fs::create_dir_all(root.join("f3a")).unwrap();
        std::fs::create_dir_all(root.join("t3a")).unwrap();
        let original = root.join("f3a").join(format!("{}.png", hashes_a[0]));
        let thumb = root.join("t3a").join(format!("{}.thumbnail", hashes_a[0]));
        let original_bytes = b"local original";
        image::RgbImage::from_pixel(4, 4, image::Rgb([30, 40, 50])).save_with_format(&thumb, image::ImageFormat::Png).unwrap();
        let thumb_bytes = std::fs::read(&thumb).unwrap();
        std::fs::write(&original, original_bytes).unwrap();
        let mut settings = crate::settings::Settings::default();
        settings.hydrus.clients = vec![
            HydrusClient { id: "a".into(), url: url_a, access_key: "fixture-good".into(),
                storage_roots: vec![root.to_string_lossy().into_owned()], ..Default::default() },
            HydrusClient { id: "b".into(), url: url_b, access_key: "fixture-good".into(), ..Default::default() },
        ];
        let core = Arc::new(Core::new(app.handle().clone(), db, http, settings, crate::storage::Dirs::for_test(tmp.path())));
        let page_a = search(&core, "a", "system:inbox", "", "").await.unwrap();
        assert_eq!(page_a.total, 70);
        assert_eq!(page_a.items.len(), PAGE);
        assert_eq!(page_a.next, Some(64));
        assert_eq!(page_a.items[0].hash, hashes_a[0]);
        assert!(media_grant(&core, page_a.session, &hashes_a[64]).is_none());
        let second = page(&core, page_a.session, 64).await.unwrap();
        assert_eq!(second.previous, Some(0));
        assert_eq!(second.items.len(), 6);
        assert!(second.next.is_none());
        assert!(media_grant(&core, page_a.session, &hashes_b[0]).is_none());
        assert!(media_grant(&core, page_a.session, "../bad").is_none());
        let urls = crate::media::start(core.clone()).await.unwrap();
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let original_url = format!("{}/hb/{}/{}", urls[0], page_a.session, hashes_a[0]);
        let thumb_url = format!("{}/hbt/{}/{}", urls[0], page_a.session, hashes_a[0]);
        let other_url = format!("{}/hb/{}/{}", urls[0], page_a.session, hashes_a[1]);
        assert_eq!(http.get(&original_url).send().await.unwrap().bytes().await.unwrap().as_ref(), original_bytes);
        let thumbnail = http.get(&thumb_url).send().await.unwrap();
        assert_eq!(thumbnail.headers()["content-type"], "image/png");
        assert_eq!(thumbnail.bytes().await.unwrap().as_ref(), thumb_bytes.as_slice());
        assert_eq!(http.get(&other_url).send().await.unwrap().bytes().await.unwrap().as_ref(), b"remote fixture bytes");
        // Simulate saturated probes from slow storage. API fallback works even
        // if the mapped file exists; the next request uses it once slots free.
        let held = core.hydrus_browse.paths.clone().acquire_many_owned(8).await.unwrap();
        let started = std::time::Instant::now();
        assert_eq!(http.get(&original_url).send().await.unwrap().bytes().await.unwrap().as_ref(), b"remote fixture bytes");
        assert!(started.elapsed() < std::time::Duration::from_secs(8));
        drop(held);
        core.http.local_hydrus_network.set_paused(true);
        assert_eq!(http.get(&original_url).send().await.unwrap().bytes().await.unwrap().as_ref(), original_bytes);
        assert_eq!(http.get(&other_url).send().await.unwrap().status().as_u16(), 503);
        assert!(matches!(page(&core, page_a.session, 64).await, Err(Error::NetworkPaused)));
        core.http.local_hydrus_network.set_paused(false);
        assert!(page(&core, page_a.session, 64).await.is_ok());
        let b = search(&core, "b", "creator:two words", "", "").await.unwrap();
        assert_eq!(b.items[0].hash, hashes_b[0]);
        assert!(media_grant(&core, page_a.session, &hashes_a[0]).is_none());
        assert_eq!(http.get(&original_url).send().await.unwrap().status().as_u16(), 404);
        core.settings.write().hydrus.clients[1].access_key = "changed".into();
        assert!(media_grant(&core, b.session, &hashes_b[0]).is_none());
        core.settings.write().hydrus.clients[1].access_key = "fixture-good".into();
        let empty = search(&core, "b", "creator:empty", "", "").await.unwrap();
        assert_eq!(empty.total, 0);
        core.settings.write().hydrus.clients[1].access_key = "denied".into();
        assert!(search(&core, "b", "system:everything", "", "").await.err().unwrap().to_string().contains("denied this query"));
        let conn = core.db.conn().unwrap();
        for table in ["library_files", "hydrus_files", "hydrus_sync"] {
            let count: i64 = conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row.get(0)).unwrap();
            assert_eq!(count, 0, "{table} should not be written");
        }
    }

    #[tokio::test]
    async fn cancel_interrupts_the_old_request() {
        let browse = Browse::default();
        let old = browse.invalidate();
        let (first, second) = tokio::join!(
            browse.while_current(old, async {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                Ok(())
            }),
            async {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                browse.invalidate()
            }
        );
        assert!(first.is_err());
        assert_ne!(old, second);
    }
}
