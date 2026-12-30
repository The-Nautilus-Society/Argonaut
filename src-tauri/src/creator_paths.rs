//! Stable local routing for the default shared creator folder. This is
//! intentionally not part of shared creator profiles or provider aliases.
use std::path::{Component, Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};

use crate::{db::Db, error::{Error, Result}, paths, settings::{Settings, DEFAULT_CREATOR_TEMPLATE}, sites::{Post, SiteId}};

fn default_layout(s: &Settings) -> bool { s.creator_template == DEFAULT_CREATOR_TEMPLATE }

fn path_key(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if !cfg!(windows) {
        return if cfg!(target_os="macos") { raw.trim_end_matches('/').to_ascii_lowercase() }
               else { raw.trim_end_matches('/').to_owned() };
    }
    let raw = raw.replace('\\', "/").to_ascii_lowercase();
    let raw = if let Some(unc) = raw.strip_prefix("//?/unc/") { format!("//{unc}") }
        else { raw.strip_prefix("//?/").unwrap_or(&raw).to_owned() };
    raw.trim_end_matches('/').to_owned()
}

fn service_dir(s: &Settings, service: &str) -> PathBuf {
    PathBuf::from(&s.download_root).join(paths::sanitize(service))
}

fn pinned(conn: &Connection, s: &Settings, service: &str, id: &str) -> Result<Option<PathBuf>> {
    let folder: Option<String> = conn.query_row(
        "SELECT folder FROM creator_folder_paths WHERE root=?1 AND service=?2 AND creator_id=?3",
        params![path_key(Path::new(&s.download_root)), service, id], |r| r.get(0),
    ).optional()?;
    match folder {
        Some(name) if paths::sanitize(&name) == name && name != "_" => Ok(Some(service_dir(s,service).join(name))),
        Some(_) => Err(Error::other("Invalid saved creator folder")),
        None => Ok(None),
    }
}

fn taken_by_other(conn: &Connection, dir: &Path, service: &str, id: &str) -> Result<bool> {
    // The prefix range uses the dest indexes; never scan the entire
    // library per creator. Windows has an additional NOCASE index and both
    // separator spellings are checked, including extended path aliases.
    let mut prefixes = Vec::new();
    let raw = dir.to_string_lossy();
    if cfg!(windows) {
        let key = path_key(dir);
        let native = key.replace('/', "\\");
        for stem in [key.clone(), native.clone(), raw.trim_end_matches(['/', '\\']).to_owned()] {
            for separator in ['/', '\\'] {
                let prefix = format!("{stem}{separator}");
                if !prefixes.contains(&prefix) { prefixes.push(prefix); }
            }
        }
        let extended = if let Some(unc) = native.strip_prefix("\\\\") { format!("\\\\?\\UNC\\{unc}") }
            else { format!("\\\\?\\{native}") };
        prefixes.push(format!("{extended}\\"));
    } else {
        prefixes.push(format!("{}/",raw.trim_end_matches('/')));
    }
    let collation = if cfg!(any(windows,target_os="macos")) { "NOCASE" } else { "BINARY" };
    let sql = format!("SELECT EXISTS(SELECT 1 FROM downloads
        WHERE dest COLLATE {collation}>=?1 AND dest COLLATE {collation}<?2 AND (service<>?3 OR creator_id<>?4))
        OR EXISTS(SELECT 1 FROM library_files
        WHERE dest COLLATE {collation}>=?1 AND dest COLLATE {collation}<?2 AND missing_at IS NULL
            AND (service<>?3 OR creator_id<>?4))");
    let mut stmt = conn.prepare_cached(&sql)?;
    for prefix in prefixes {
        let mut upper = prefix.clone();
        let last = upper.pop().unwrap_or('/');
        upper.push(if last == '/' { '0' } else { ']' });
        if stmt.query_row(params![prefix,upper,service,id], |r| r.get::<_,bool>(0))? { return Ok(true); }
    }
    Ok(false)
}

fn legacy_folders(conn: &Connection, s: &Settings, service: &str, id: &str, name: &str) -> Result<Vec<PathBuf>> {
    let base = service_dir(s,service);
    let prefix = format!("{}/",path_key(&base));
    let mut candidates = Vec::<(i64, PathBuf)>::new();
    let mut stmt = conn.prepare_cached(
        "SELECT id,creator_name,dest FROM downloads WHERE site=?1 AND service=?2 AND creator_id=?3
         ORDER BY id LIMIT 64",
    )?;
    for site in SiteId::ALL {
        for row in stmt.query_map(params![site.as_str(),service,id], |r| Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?)))? {
            let (rowid, earlier_name, dest) = row?;
            let dest = Path::new(&dest);
            if !path_key(dest).starts_with(&prefix) { continue; }
            let mut rel = dest.components().skip(base.components().count());
            let Some(Component::Normal(component)) = rel.next() else { continue; };
            if !rel.clone().all(|c| matches!(c, Component::Normal(_))) || rel.next().is_none() { continue; }
            let Some(component) = component.to_str() else { continue; };
            if paths::sanitize(component) != component || component == "_" { continue; }
            // A real intended destination, not a physical path borrowed from
            // another post. Only recognizable default-layout folders qualify.
            let old = paths::sanitize(if earlier_name.trim().is_empty() { id } else { &earlier_name });
            let named = paths::identity_component(&earlier_name,id,false);
            let named_extra = paths::identity_component(&earlier_name,id,true);
            let matches = |expected: &str| {
                if cfg!(any(windows,target_os="macos")) { expected.eq_ignore_ascii_case(component) } else { expected == component }
            };
            if matches(&old) || matches(&named) || matches(&named_extra) {
                candidates.push((rowid,base.join(component)));
            }
        }
    }
    let preferred = paths::sanitize(name);
    let preferred_id = paths::identity_component(name,id,false);
    candidates.sort_by_key(|(rowid,dir)| {
        let folder = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
        (!(folder.eq_ignore_ascii_case(&preferred) || folder.eq_ignore_ascii_case(&preferred_id)), *rowid)
    });
    let mut dirs = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (_,dir) in candidates {
        if seen.insert(dir.clone()) && !taken_by_other(conn,&dir,service,id)? { dirs.push(dir); }
    }
    // Cleared queue: a matching owned creator shortcut can independently
    // establish the old folder; a shared library path by itself cannot.
    if dirs.is_empty() {
        let legacy = base.join(paths::sanitize(if name.trim().is_empty() { id } else { name }));
        let mut possible = std::collections::BTreeSet::new();
        // Discover older spellings after queue history was cleared, but
        // never accept a library path as proof: the file may belong to a
        // different creator. Only an exact owned creator shortcut can pin it.
        let mut stmt = conn.prepare_cached("SELECT dest FROM library_files
            WHERE site=?1 AND service=?2 AND creator_id=?3 AND missing_at IS NULL LIMIT 64")?;
        for site in SiteId::ALL {
            for row in stmt.query_map(params![site.as_str(),service,id], |r| r.get::<_,String>(0))? {
                let dest = row?;
                let dest = Path::new(&dest);
                if !path_key(dest).starts_with(&prefix) { continue; }
                let mut rel = dest.components().skip(base.components().count());
                let Some(Component::Normal(folder)) = rel.next() else { continue; };
                if !rel.clone().all(|c| matches!(c,Component::Normal(_))) || rel.next().is_none() { continue; }
                let Some(folder) = folder.to_str() else { continue; };
                if paths::sanitize(folder)==folder && folder!="_" { possible.insert(base.join(folder)); }
            }
        }
        possible.remove(&legacy);
        for legacy in std::iter::once(legacy).chain(possible.into_iter().take(7)) {
            if crate::deeplink::owned_creator_folder(Path::new(&s.download_root), &legacy, service, id)
                && !taken_by_other(conn,&legacy,service,id)? { dirs.push(legacy); }
        }
    }
    // If multiple earlier names are proven, prefer a directory that still
    // exists over a historical intended destination. Within each group the
    // preferred display name/oldest reservation remains first.
    if dirs.len() > 1 { dirs.sort_by_cached_key(|dir| !dir.is_dir()); }
    Ok(dirs)
}

fn try_pin(conn: &Connection, s: &Settings, service: &str, id: &str, dir: &Path) -> Result<Option<PathBuf>> {
    if let Ok(meta) = std::fs::symlink_metadata(dir) {
        // The configured root itself may be an intentional alias (e.g.
        // macOS /var). Do not pin a redirect or a folder outside that root.
        if !meta.is_dir() || meta.file_type().is_symlink() { return Ok(None); }
        #[cfg(windows)] {
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes() & 0x400 != 0 { return Ok(None); }
        }
        if !Path::new(&s.download_root).canonicalize().ok().zip(dir.canonicalize().ok())
            .is_some_and(|(root,target)| target != root && target.starts_with(root)) {
            return Ok(None);
        }
    }
    let folder = dir.file_name().and_then(|f| f.to_str()).ok_or_else(|| Error::other("Invalid creator folder"))?;
    let folder_key = format!("{}/{}", paths::sanitize(service).to_lowercase(),folder.to_lowercase());
    conn.execute(
        "INSERT OR IGNORE INTO creator_folder_paths(root,service,creator_id,folder,folder_key) VALUES(?1,?2,?3,?4,?5)",
        params![path_key(Path::new(&s.download_root)),service,id,folder,folder_key],
    )?;
    // Either this insert won, or a concurrent download already pinned the
    // same creator. A folder reserved for a different ID cannot be reused.
    pinned(conn,s,service,id)
}

fn resolve(conn: &Connection, s: &Settings, service: &str, id: &str, name: &str) -> Result<PathBuf> {
    if let Some(dir) = pinned(conn,s,service,id)? { return Ok(dir); }
    let display = crate::creator_profiles::preferred_profile_name(conn, service, id)?
        .filter(|n| !n.trim().is_empty()).unwrap_or_else(|| name.to_owned());
    for dir in legacy_folders(conn,s,service,id,&display)? {
        if let Some(dir) = try_pin(conn,s,service,id,&dir)? { return Ok(dir); }
    }
    for extra in [false,true] {
        let dir = service_dir(s,service).join(paths::identity_component(&display,id,extra));
        if taken_by_other(conn,&dir,service,id)? { continue; }
        if let Some(dir) = try_pin(conn,s,service,id,&dir)? { return Ok(dir); }
    }
    Err(Error::other("Creator folder belongs to another account; choose a different folder pattern"))
}

/// Queueing, on-disk take-in, and explicit rearranging share this path.
pub(crate) fn post_paths(db: &Db, s: &Settings, post: &Post, name: &str) -> Result<paths::PostPaths> {
    if !default_layout(s) { return Ok(paths::post_paths(s,post,name)); }
    post_paths_on(&**db.conn()?, s, post, name)
}

pub(crate) fn post_paths_on(conn: &Connection, s: &Settings, post: &Post, name: &str) -> Result<paths::PostPaths> {
    if !default_layout(s) { return Ok(paths::post_paths(s,post,name)); }
    let dir = resolve(conn,s,&post.service,&post.creator_id,name)?;
    Ok(paths::post_paths_at(s,post,name,Some(dir)))
}

/// Folder opening never creates a map or infers a creator folder from a
/// shared library file which may physically belong to a different creator.
pub(crate) fn existing(db: &Db, s: &Settings, service: &str, id: &str, name: &str) -> Result<Option<PathBuf>> {
    let conn = db.conn()?;
    if let Some(dir) = pinned(&conn,s,service,id)?.filter(|p| p.is_dir()) { return Ok(Some(dir)); }
    Ok(legacy_folders(&conn,s,service,id,name)?.into_iter().find(|p| p.is_dir()))
}

/// Metadata lookup is not a download operation. Prefer the pinned location;
/// preserve a pre-migration post's own metadata if it remains under a known
/// old name. The fallback does not create a directory or pin a creator.
pub(crate) fn recorded_post_paths(db: &Db, s: &Settings, post: &Post, name: &str) -> Result<Option<paths::PostPaths>> {
    if !default_layout(s) { return Ok(Some(paths::post_paths(s,post,name))); }
    let conn = db.conn()?;
    let mapped = pinned(&conn,s,&post.service,&post.creator_id)?
        .map(|dir| paths::post_paths_at(s,post,name,Some(dir)));
    drop(conn);
    if let Some(pp) = mapped.as_ref().filter(|p| p.metadata.is_file()) {
        return Ok(Some(paths::post_paths_at(s,post,name,Some(pp.creator_dir.clone()))));
    }
    let mut legacy = s.clone();
    legacy.creator_template = crate::settings::LEGACY_SHARED_CREATOR_TEMPLATE.into();
    let old = paths::post_paths(&legacy,post,name);
    let matches = std::fs::read(&old.metadata).ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_some_and(|meta| meta["service"].as_str()==Some(post.service.as_str())
            && meta["creator"]["id"].as_str()==Some(post.creator_id.as_str())
            && meta["id"].as_str()==Some(post.id.as_str()));
    if matches { return Ok(Some(old)); }
    Ok(mapped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use crate::sites::{MediaFile, MediaKind};

    fn settings(root: &Path) -> Settings {
        Settings { download_root: root.to_string_lossy().into_owned(), ..Default::default() }
    }

    fn queued(db: &Db, site: SiteId, service: &str, id: &str, name: &str, path: &Path) {
        let conn = db.conn().unwrap();
        conn.execute(
            "INSERT INTO downloads(site,service,creator_id,creator_name,post_id,url,dest,name,status,created_at,updated_at)
             VALUES(?1,?2,?3,?4,?5,?5,?5,'fixture.bin','done',0,0)",
            params![site.as_str(),service,id,name,path.to_string_lossy()],
        ).unwrap();
    }

    #[test]
    fn stable_id_folders_follow_preference_not_mirror_spelling() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Db::open(&tmp.path().join("db.sqlite")).unwrap();
        let root = tmp.path().join("root");
        let mut s = settings(&root);
        let mut p = paths::tests::post();
        db.conn().unwrap().execute(
            "INSERT INTO creator_profile_names VALUES('patreon','123','shared','text','Shared Name'),
             ('patreon','123','user','text','Chosen Name')", [],
        ).unwrap();
        let a = post_paths(&db,&s,&p,"Mirror Name").unwrap();
        assert_eq!(a.creator_dir,root.join("patreon").join("Chosen Name [123]"));
        db.conn().unwrap().execute("UPDATE creator_profile_names SET value='Renamed' WHERE source='user'", []).unwrap();
        p.site = SiteId::Pawchive;
        p.id = "1000".into();
        let b = post_paths(&db,&s,&p,"Different Mirror").unwrap();
        assert_eq!(a.creator_dir,b.creator_dir);
        // A different platform account remains distinct, even if the name matches.
        p.creator_id = "456".into();
        let other = post_paths(&db,&s,&p,"Chosen Name").unwrap();
        assert_eq!(other.creator_dir,root.join("patreon").join("Chosen Name [456]"));
        p.service = "fanbox".into();
        p.creator_id = "123".into();
        assert_eq!(post_paths(&db,&s,&p,"Chosen Name").unwrap().creator_dir,
            root.join("fanbox").join("Chosen Name [123]"));
        // A custom site-specific or ID-only template remains literally as written.
        s.creator_template = "{site}/{service}/{creator_id}".into();
        assert_eq!(post_paths(&db,&s,&p,"Any").unwrap().creator_dir,root.join("pawchive").join("fanbox").join("123"));
        s.creator_template = "{service}/{creator}".into();
        assert_eq!(post_paths(&db,&s,&p,"Any").unwrap().creator_dir,root.join("fanbox").join("Any"));
        // Root changes do not leak the previous root's pinned path.
        p.service = "patreon".into();
        s = settings(&tmp.path().join("new-root"));
        assert_eq!(post_paths(&db,&s,&p,"New Name").unwrap().creator_dir,
            PathBuf::from(&s.download_root).join("patreon").join("Renamed [123]"));
        assert!(!root.exists()); // mapping alone never creates or moves media
    }

    #[test]
    fn multiple_proven_legacy_names_pin_one_without_moving_others() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Db::open(&tmp.path().join("db.sqlite")).unwrap();
        let root = tmp.path().join("root");
        let s = settings(&root);
        let p = paths::tests::post();
        let first = root.join("patreon").join("Old First").join("Post [999]").join("a.bin");
        let chosen = root.join("patreon").join("Preferred").join("Post [999]").join("b.bin");
        for file in [&first,&chosen] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file,b"fixture").unwrap();
        }
        queued(&db, SiteId::Kemono, "patreon", "123", "Old First", &first);
        queued(&db, SiteId::Pawchive, "patreon", "123", "Preferred", &chosen);
        db.conn().unwrap().execute("INSERT INTO creator_profile_names VALUES('patreon','123','user','text','Preferred')", []).unwrap();
        let a = post_paths(&db,&s,&p,"Third Name").unwrap();
        assert_eq!(a.creator_dir,root.join("patreon").join("Preferred"));
        assert!(first.is_file() && chosen.is_file());
        assert!(!root.join("patreon").join("Preferred [123]").exists());

        // Same display name in another account is not a claim to this folder.
        let mut other = p.clone();
        other.creator_id = "777".into();
        let conflict = root.join("patreon").join("Old First").join("Post [888]").join("other.bin");
        queued(&db,SiteId::Pawchive,"patreon","777","Old First",&conflict);
        let b = post_paths(&db,&s,&other,"Old First").unwrap();
        assert_eq!(b.creator_dir,root.join("patreon").join("Old First [777]"));
        assert!(first.is_file());
    }

    #[test]
    fn borrowed_physical_path_is_not_a_creator_folder_claim() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Db::open(&tmp.path().join("db.sqlite")).unwrap();
        let root = tmp.path().join("root");
        let s = settings(&root);
        let p = paths::tests::post();
        let unrelated = root.join("patreon").join("Different Owner").join("Post [999]").join("copy.bin");
        std::fs::create_dir_all(unrelated.parent().unwrap()).unwrap();
        std::fs::write(&unrelated,b"shared").unwrap();
        db.conn().unwrap().execute(
            "INSERT INTO library_files(site,service,creator_id,post_id,url,dest,name,completed_at)
             VALUES('pawchive','patreon','123','999','fixture',?1,'copy.bin',0)",
            [unrelated.to_string_lossy()],
        ).unwrap();
        assert!(existing(&db,&s,"patreon","123","Different Owner").unwrap().is_none());
        let result = post_paths(&db,&s,&p,"Different Owner").unwrap();
        assert_eq!(result.creator_dir,root.join("patreon").join("Different Owner [123]"));
        assert_eq!(std::fs::read(unrelated).unwrap(),b"shared");
    }

    #[test]
    fn cleared_queue_legacy_path_requires_exact_creator_shortcut() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap().join("root");
        let db = Db::open(&temp.path().join("db.sqlite")).unwrap();
        let s = settings(&root);
        let post = paths::tests::post();
        let old = root.join("patreon").join("Old Display");
        let file = old.join("Post [999]").join("own.bin");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file,b"fixture").unwrap();
        db.conn().unwrap().execute(
            "INSERT INTO library_files(site,service,creator_id,post_id,url,dest,name,completed_at)
             VALUES('kemono','patreon','123','999','fixture',?1,'own.bin',0)",
            [file.to_string_lossy()],
        ).unwrap();
        crate::deeplink::write_link_file(&old,"Old Display",
            &crate::deeplink::creator_link(SiteId::Kemono,"patreon","123"),"Old Display").unwrap();
        assert_eq!(post_paths(&db,&s,&post,"Changed Display").unwrap().creator_dir,old);
    }

    #[test]
    fn actual_queue_uses_same_pinned_folder_across_mirrors() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Db::open(&tmp.path().join("db.sqlite")).unwrap();
        let root = tmp.path().join("root");
        let mut s = settings(&root);
        s.write_metadata = false;
        s.write_link_files = false;
        s.share_download_load = false;
        s.download_earlier_versions = false;
        let app = tauri::test::mock_app();
        let core = crate::core::Core::new(app.handle().clone(),db.clone(),Arc::new(crate::http::Http::new(db.clone()).unwrap()),s,
            crate::storage::Dirs::for_test(tmp.path()));
        let mut p = paths::tests::post();
        p.files = vec![MediaFile {
            preview_only:false, alternates:vec![], url:"https://example.test/fixture-a.bin".into(),
            name:"fixture-a.bin".into(), kind:MediaKind::Other, thumb_url:None, thumbhash:None,
            sha256:None, md5:None, uploaded:None, size:Some(3), width:None, height:None, duration_ms:None,
        }];
        assert_eq!(core.enqueue_post(&p,"First",0).unwrap(),1);
        p.site = SiteId::Pawchive;
        p.id = "1000".into();
        p.files[0].url = "https://example.test/fixture-b.bin".into();
        assert_eq!(core.enqueue_post(&p,"Second",0).unwrap(),1);
        let conn = db.conn().unwrap();
        let mut q = conn.prepare("SELECT dest FROM downloads ORDER BY id").unwrap();
        let dests = q.query_map([],|r|r.get::<_,String>(0)).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap();
        assert_eq!(dests.len(),2);
        assert!(dests.iter().all(|p| Path::new(p).starts_with(root.join("patreon").join("First [123]"))));
    }
}
