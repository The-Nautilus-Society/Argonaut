//! `argonaut://` links: open a post or creator in the app from outside it,
//! and the small link files written into download folders that use them.
//!
//! - `argonaut://post/{site}/{service}/{creator_id}/{post_id}`
//! - `argonaut://creator/{site}/{service}/{creator_id}`
//!
//! The scheme is registered by the installers and again at every start (so
//! the portable exe works too). A link opened while the app runs is handed to
//! the running instance by the single-instance plugin.

use std::path::Path;

use parking_lot::Mutex;
use tauri::{Emitter, Manager};

use crate::core::Rt;
use crate::sites::SiteId;

pub const SCHEME: &str = "argonaut";
const LEGACY_SCHEME: &str = "stashddl";

/// A route opened before the window was ready to listen, kept for it to take.
#[derive(Default)]
pub struct Pending(pub Mutex<Option<String>>);

fn enc(s: &str) -> String {
    urlencoding::encode(s).into_owned()
}

pub fn post_link(site: SiteId, service: &str, creator_id: &str, post_id: &str) -> String {
    format!(
        "{SCHEME}://post/{}/{}/{}/{}",
        site.as_str(),
        enc(service),
        enc(creator_id),
        enc(post_id)
    )
}

pub fn creator_link(site: SiteId, service: &str, creator_id: &str) -> String {
    format!(
        "{SCHEME}://creator/{}/{}/{}",
        site.as_str(),
        enc(service),
        enc(creator_id)
    )
}

/// Decode either the current share link or a legacy StashDDL link. A share link
/// carries only the page identity and does not require a site lookup.
pub fn target(url: &str) -> Option<crate::links::OpenTarget> {
    let (scheme, rest) = url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case(LEGACY_SCHEME) && !scheme.eq_ignore_ascii_case(SCHEME) {
        return None;
    }
    let rest = rest.trim_start_matches('/').split(['?', '#']).next()?.trim_end_matches('/');
    let parts: Vec<String> = rest
        .split('/')
        .map(|p| urlencoding::decode(p).map(|c| c.into_owned()).ok())
        .collect::<Option<_>>()?;
    let kind = parts.first()?.as_str();
    if !matches!((kind, parts.len()), ("post", 5) | ("creator", 4))
        || parts[1..].iter().any(|p| p.is_empty() || p.chars().any(char::is_control))
    {
        return None;
    }
    Some(crate::links::OpenTarget {
        site: SiteId::parse(&parts[1]).ok()?,
        service: parts[2].clone(),
        creator_id: parts[3].clone(),
        post_id: parts.get(4).cloned(),
    })
}

/// The app route (React Router path) for either app link scheme.
pub fn route(url: &str) -> Option<String> {
    let t = target(url)?;
    let identity = format!("{}/{}/{}", t.site.as_str(), enc(&t.service), enc(&t.creator_id));
    Some(match t.post_id {
        Some(post) => format!("/p/{identity}/{}", enc(&post)),
        None => format!("/c/{identity}"),
    })
}

// ---- the http stand-in ---------------------------------------------------------

/// The fixed loopback port of the http stand-in for `argonaut://` links,
/// for programs that won't take a custom scheme (Hydrus, if it refuses
/// one). Fixed, so links stored elsewhere keep working after a restart.
pub const HTTP_PORT: u16 = 47264;
/// Settings key: the stand-in was needed once, so it's served from then on.
const HTTP_LINKS_KEY: &str = "http_app_links";

/// `http://127.0.0.1:<port>/open/post/…` for an `argonaut://post/…` link.
pub fn http_link(link: &str) -> Option<String> {
    let rest = link.strip_prefix("argonaut://").or_else(|| link.strip_prefix("stashddl://"))?;
    Some(format!("http://127.0.0.1:{HTTP_PORT}/open/{rest}"))
}

/// The app route for a stand-in link's path (`/open/post/…`).
fn http_route(path: &str) -> Option<String> {
    route(&format!("{SCHEME}://{}", path.strip_prefix("/open/")?))
}

/// Serve the stand-in links from now on (and at later starts).
pub fn want_http_links(app: &tauri::AppHandle<Rt>, db: &crate::db::Db) {
    if db.get_setting(HTTP_LINKS_KEY).ok().flatten().is_none() {
        let _ = db.set_setting(HTTP_LINKS_KEY, "1");
    }
    serve_http_links(app.clone());
}

/// At start: serve the stand-in links if they were ever handed out.
pub fn start(app: &tauri::AppHandle<Rt>, db: &crate::db::Db) {
    if db.get_setting(HTTP_LINKS_KEY).ok().flatten().is_some() {
        serve_http_links(app.clone());
    }
}

fn serve_http_links(app: tauri::AppHandle<Rt>) {
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    tauri::async_runtime::spawn(async move {
        let listener = match tokio::net::TcpListener::bind(("127.0.0.1", HTTP_PORT)).await {
            Ok(l) => l,
            Err(e) => {
                log::warn!("app links: port {HTTP_PORT} is taken ({e}); http app links won't open");
                return;
            }
        };
        log::info!("app links on http://127.0.0.1:{HTTP_PORT}/open/");
        loop {
            let Ok((sock, _)) = listener.accept().await else {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                continue;
            };
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                if let Some(r) = answer(sock).await {
                    handle(&app, &[format!("{SCHEME}://{}", r)]);
                }
            });
        }
    });
}

/// Answer one request; the link to open, if it was a valid one.
async fn answer(sock: tokio::net::TcpStream) -> Option<String> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let (rd, mut w) = sock.into_split();
    let mut rd = BufReader::new(rd).take(16 * 1024);
    let mut line = String::new();
    rd.read_line(&mut line).await.ok()?;
    // Skip the headers.
    loop {
        let mut h = String::new();
        if rd.read_line(&mut h).await.ok()? == 0 || h.trim().is_empty() {
            break;
        }
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    let ok = method == "GET" && http_route(path).is_some();
    let (status, body) = if ok {
        ("200 OK", "<!doctype html><meta charset=utf-8><title>The Argonaut</title>\
             <p style=\"font:16px system-ui;margin:2em\">Opened in The Argonaut. You can close this tab.</p>")
    } else {
        ("404 Not Found", "This link does not open in The Argonaut.")
    };
    let _ = w
        .write_all(
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
                 Content-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await;
    ok.then(|| path.strip_prefix("/open/").map(str::to_string)).flatten()
}

/// Open the links in the app window (from a link click or a second launch).
pub fn handle(app: &tauri::AppHandle<Rt>, urls: &[String]) {
    let Some(r) = urls.iter().find_map(|u| route(u)) else {
        return;
    };
    log::info!("opening link: {r}");
    if let Some(p) = app.try_state::<Pending>() {
        *p.0.lock() = Some(r.clone());
    }
    let _ = app.emit("open-route", r);
    crate::tray::show_main(app);
}

/// Write `<dir>/<stem>.<ext>` pointing at `url`, as the platform's own link
/// file type, so a double-click opens it. Leaves an identical file alone.
pub fn write_link_file(dir: &Path, stem: &str, url: &str, title: &str) -> std::io::Result<()> {
    let stem = crate::paths::sanitize(stem);
    let ext = if cfg!(windows) { "url" } else if cfg!(target_os = "macos") { "webloc" } else { "desktop" };
    let body = link_body(ext, url, title).expect("supported shortcut format");
    let path = dir.join(format!("{stem}.{ext}"));
    std::fs::create_dir_all(dir)?;
    match read_owned_link(&path) {
        Ok(Some((old, old_url))) if route(&old_url) == route(url) && route(url).is_some() => {
            if old != body { replace_owned_link(&path, &old, &body)?; }
        }
        Ok(_) => {
            use std::io::Write;
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut f) => f.write_all(body.as_bytes())?,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {},
                Err(e) => return Err(e),
            }
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

fn link_body(ext: &str, url: &str, title: &str) -> Option<String> {
    Some(match ext {
        "url" => format!("[InternetShortcut]\r\nURL={url}\r\n"),
        "webloc" => format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
                 \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n\t<key>URL</key>\n\t\
                 <string>{}</string>\n</dict>\n</plist>\n",
                url.replace('&', "&amp;")
            ),
        "desktop" => {
        let name = title.replace(['\n', '\r'], " ");
            format!("[Desktop Entry]\nType=Link\nName={name}\nURL={url}\nIcon=argonaut\n")
        },
        _ => return None,
    })
}

fn is_redirect(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() { return true; }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 { return true; }
    }
    false
}

/// Only the precise formats that this app writes. Never modify a web link,
/// different app target, arbitrary customized shortcut, or symlink.
fn read_owned_link(path: &Path) -> std::io::Result<Option<(String, String)>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if !meta.is_file() || is_redirect(&meta) || meta.len() > 16 * 1024 { return Ok(None); }
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::InvalidData => return Ok(None),
        Err(e) => return Err(e),
    };
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let url = if ext == "webloc" {
        text.lines().find_map(|line| line.trim().strip_prefix("<string>")?.strip_suffix("</string>"))
            .map(|u| u.replace("&amp;", "&"))
    } else {
        text.lines().find_map(|line| line.strip_prefix("URL=")).map(str::to_owned)
    };
    let Some(url) = url.filter(|u| route(u).is_some()) else { return Ok(None) };
    let title = text.lines().find_map(|line| line.strip_prefix("Name=")).unwrap_or("");
    if link_body(ext, &url, title).as_deref() != Some(text.as_str()) { return Ok(None); }
    Ok(Some((text, url)))
}

fn replace_owned_link(path: &Path, old: &str, new: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))?;
    temp.write_all(new.as_bytes())?;
    temp.as_file().sync_all()?;
    let meta = std::fs::symlink_metadata(path)?;
    if is_redirect(&meta) || !meta.is_file() || !std::fs::read_to_string(path).is_ok_and(|s| s == old) {
        return Err(std::io::Error::other("shortcut changed during migration"));
    }
    temp.as_file().set_permissions(meta.permissions())?;
    temp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Validate each directory below the configured root, without following
/// reparse points or symlinks. An offline directory is retryable.
pub(crate) fn managed_link_dir(root: &Path, dir: &Path) -> std::io::Result<bool> {
    let Ok(relative) = dir.strip_prefix(root) else { return Ok(false) };
    for ancestor in root.ancestors().filter(|p| p.has_root()) {
        let meta = std::fs::symlink_metadata(ancestor)?;
        if is_redirect(&meta) || !meta.is_dir() { return Ok(false); }
    }
    let mut current = root.to_path_buf();
    for component in relative.components() {
        if !matches!(component, std::path::Component::Normal(_)) { return Ok(false); }
        current.push(component);
        let meta = std::fs::symlink_metadata(&current)?;
        if is_redirect(&meta) || !meta.is_dir() { return Ok(false); }
    }
    Ok(dir != root)
}

/// A legacy folder can be adopted after queue history was cleared only
/// when an app-owned creator shortcut identifies this exact platform ID.
pub(crate) fn owned_creator_folder(root: &Path, dir: &Path, service: &str, creator_id: &str) -> bool {
    if !managed_link_dir(root, dir).unwrap_or(false) { return false; }
    let Ok(entries) = std::fs::read_dir(dir) else { return false; };
    let mut found = false;
    // A configured flat post layout can contain many files. Don't scan the
    // whole directory merely to guess ownership; no evidence means no adoption.
    for entry in entries.take(64).flatten() {
        let path = entry.path();
        if !path.extension().and_then(|ext| ext.to_str()).is_some_and(|e| matches!(e,"url"|"desktop"|"webloc")) {
            continue;
        }
        if let Ok(Some((_, url))) = read_owned_link(&path) {
            if let Some(page) = target(&url) {
                if page.post_id.is_none() {
                    if page.service != service || page.creator_id != creator_id { return false; }
                    found = true;
                }
            }
        }
    }
    found
}

pub(crate) fn migrate_link(path: &Path, expected: &str) -> std::io::Result<bool> {
    let Some((body, url)) = read_owned_link(path)? else { return Ok(false) };
    if !url.starts_with("stashddl://") || route(&url) != route(expected) || route(expected).is_none() {
        return Ok(false);
    }
    // Preserve name, newline style, and native file format byte-for-byte.
    let new = if body.contains("\nURL=stashddl://") {
        body.replacen("\nURL=stashddl://", "\nURL=argonaut://", 1)
    } else { body.replacen("<string>stashddl://", "<string>argonaut://", 1) };
    replace_owned_link(path, &body, &new)?;
    Ok(true)
}

/// Write the link file as `<stem>` and remove one written earlier under
/// `old_stem` (e.g. the creator's id) that points at the same `url`.
pub fn write_link_file_renamed(
    dir: &Path,
    old_stem: &str,
    stem: &str,
    url: &str,
    title: &str,
) -> std::io::Result<()> {
    write_link_file(dir, stem, url, title)?;
    let (old, new) = (
        crate::paths::sanitize(old_stem),
        crate::paths::sanitize(stem),
    );
    let ext = if cfg!(windows) { "url" } else if cfg!(target_os = "macos") { "webloc" } else { "desktop" };
    let new_path = dir.join(format!("{new}.{ext}"));
    if old != new && read_owned_link(&new_path)?.is_some_and(|(_, actual)| route(&actual) == route(url) && route(url).is_some()) {
        for ext in ["url", "webloc", "desktop"] {
            let p = dir.join(format!("{old}.{ext}"));
            // Only a recognized shortcut to the same page, including legacy links.
            if read_owned_link(&p).is_ok_and(|link| link.is_some_and(|(_, old)| route(&old) == route(url) && route(url).is_some())) {
                let _ = std::fs::remove_file(p);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_links_stand_in_for_app_links() {
        let l = post_link(SiteId::Kemono, "patreon", "123", "a b");
        let h = http_link(&l).unwrap();
        assert_eq!(h, format!("http://127.0.0.1:{HTTP_PORT}/open/post/kemono/patreon/123/a%20b"));
        let path = h.split_once(&HTTP_PORT.to_string()).unwrap().1;
        assert_eq!(http_route(path), route(&l));
        assert_eq!(http_route("/open/post/kemono/patreon"), None);
        assert_eq!(http_route("/favicon.ico"), None);
    }

    #[tokio::test]
    async fn http_links_answer_and_open() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let get = |path: &'static str| async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut c = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            c.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut out = String::new();
            c.read_to_string(&mut out).await.unwrap();
            out
        };
        let client = tokio::spawn(get("/open/creator/kemono/patreon/9"));
        let (sock, _) = l.accept().await.unwrap();
        assert_eq!(answer(sock).await.as_deref(), Some("creator/kemono/patreon/9"));
        assert!(client.await.unwrap().starts_with("HTTP/1.1 200 OK"));
        let client = tokio::spawn(get("/elsewhere"));
        let (sock, _) = l.accept().await.unwrap();
        assert_eq!(answer(sock).await, None);
        assert!(client.await.unwrap().starts_with("HTTP/1.1 404"));
    }

    #[test]
    fn links_round_trip_to_routes() {
        let l = post_link(SiteId::Kemono, "patreon", "123", "456");
        assert_eq!(l, "argonaut://post/kemono/patreon/123/456");
        assert_eq!(route(&l).as_deref(), Some("/p/kemono/patreon/123/456"));
        let c = creator_link(SiteId::Cumst, "onlyfans", "some name");
        assert_eq!(route(&c).as_deref(), Some("/c/cumst/onlyfans/some%20name"));
        // Windows may pass the link with a trailing slash.
        assert_eq!(
            route("stashddl://creator/coomer/fansly/9/").as_deref(),
            Some("/c/coomer/fansly/9")
        );
        assert_eq!(route("stashddl://post/nosuchsite/a/b/c"), None);
        assert_eq!(route("stashddl://post/kemono/a/b"), None);
        assert_eq!(route("https://kemono.cr/patreon/user/1"), None);
        assert_eq!(
            route("argonaut://post/pawchive/patreon/some%20name/a%2Fb").as_deref(),
            Some("/p/pawchive/patreon/some%20name/a%2Fb")
        );
        let target = target("argonaut://creator/pawchive/patreon/123/").unwrap();
        assert_eq!(target.site, SiteId::Pawchive);
        assert_eq!(target.creator_id, "123");
        assert_eq!(target.post_id, None);
        assert_eq!(route("argonaut://post/pawchive/patreon/123"), None);
        assert_eq!(route("argonaut://post/pawchive/patreon/123/%00"), None);
    }

    #[test]
    fn migration_only_changes_matching_managed_shortcuts_in_all_formats() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let dir = root.join("creator").join("post");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(managed_link_dir(&root, &dir).unwrap());
        assert!(managed_link_dir(&root, &dir.join("offline")).is_err());
        for ext in ["url", "desktop", "webloc"] {
            for expected in ["argonaut://post/kemono/patreon/123/456", "argonaut://creator/kemono/patreon/123"] {
                let file = dir.join(format!("fixture.{ext}"));
                let legacy = expected.replacen("argonaut://", "stashddl://", 1);
                let body = link_body(ext, &legacy, "Example").unwrap();
                std::fs::write(&file, &body).unwrap();
                assert!(!migrate_link(&file, "argonaut://creator/kemono/patreon/foreign").unwrap());
                assert_eq!(std::fs::read_to_string(&file).unwrap(), body);
                assert!(migrate_link(&file, expected).unwrap());
                assert_eq!(std::fs::read_to_string(&file).unwrap(), link_body(ext, expected, "Example").unwrap());
                assert!(!migrate_link(&file, expected).unwrap());
                let web = link_body(ext, "https://example.invalid", "Example").unwrap();
                std::fs::write(&file, &web).unwrap();
                assert!(!migrate_link(&file, expected).unwrap());
                assert_eq!(std::fs::read_to_string(&file).unwrap(), web);
            }
        }
        #[cfg(unix)] {
            let alias = root.join("alias");
            std::os::unix::fs::symlink(&dir, &alias).unwrap();
            assert!(!managed_link_dir(&root, &alias).unwrap());
            let file = dir.join("target.url");
            let expected = "argonaut://creator/kemono/patreon/123";
            let body = link_body("url", "stashddl://creator/kemono/patreon/123", "Example").unwrap();
            std::fs::write(&file, &body).unwrap();
            let alias = dir.join("alias.url");
            std::os::unix::fs::symlink(&file, &alias).unwrap();
            assert!(!migrate_link(&alias, expected).unwrap());
            assert_eq!(std::fs::read_to_string(file).unwrap(), body);
        }
    }

    #[test]
    fn link_file_is_written_once() {
        let dir = std::env::temp_dir().join(format!("argonaut-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write_link_file(
            &dir,
            "456",
            "stashddl://post/kemono/patreon/123/456",
            "A post",
        )
        .unwrap();
        write_link_file(
            &dir,
            "456",
            "stashddl://post/kemono/patreon/123/456",
            "A post",
        )
        .unwrap();
        let files: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(files.len(), 1);
        let body = std::fs::read_to_string(files[0].path()).unwrap();
        assert!(body.contains("stashddl://post/kemono/patreon/123/456"));
        if cfg!(windows) {
            assert_eq!(
                body,
                "[InternetShortcut]\r\nURL=stashddl://post/kemono/patreon/123/456\r\n"
            );
        }
        assert_eq!(
            route("stashddl://post/kemono/patreon/123/456").as_deref(),
            route("argonaut://post/kemono/patreon/123/456").as_deref()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn creator_link_is_renamed_from_its_id() {
        let dir = std::env::temp_dir().join(format!("argonaut-link-ren-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let url = "stashddl://creator/pawchive/patreon/9919437";
        write_link_file(&dir, "9919437", url, "9919437").unwrap();
        // Another link with an id-like name that isn't ours stays.
        write_link_file(
            &dir,
            "1234",
            "stashddl://creator/pawchive/patreon/1234",
            "x",
        )
        .unwrap();
        write_link_file_renamed(&dir, "9919437", "Afrobull", url, "Afrobull").unwrap();
        let names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            names.iter().any(|n| n.starts_with("Afrobull.")),
            "{names:?}"
        );
        assert!(
            !names.iter().any(|n| n.starts_with("9919437.")),
            "{names:?}"
        );
        assert!(names.iter().any(|n| n.starts_with("1234.")), "{names:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
