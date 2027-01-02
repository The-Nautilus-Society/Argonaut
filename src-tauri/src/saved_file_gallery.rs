//! Local per-file galleries, independent of the remote post lists.
use std::{path::Path, sync::Arc};

use r2d2_sqlite::rusqlite::{params, params_from_iter, types::Value};
use crate::file_search::{HashQuery, path_query};
use serde::Serialize;

use crate::{core::Core, error::{Error, Result}, sites::{MediaKind, SiteId}};

type Cursor = (i64, i64, String);

#[derive(Serialize)]
pub struct SavedFilePage {
    items: Vec<File>,
    next: Option<Cursor>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct File {
    id: i64,
    member: String,
    name: String,
    dest: String,
    kind: MediaKind,
    completed_at: i64,
    archive_name: Option<String>,
    sha256: Option<String>,
    sources: Vec<Source>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Source {
    site: String,
    service: String,
    creator_id: String,
    post_id: String,
    booru_url: Option<String>,
    booru_label: Option<&'static str>,
}

const FILES_SQL: &str =
    "WITH loose AS (
        SELECT f.id,'' member,f.name,f.dest,f.completed_at,NULL archive_name,f.post_id,f.sha256
        FROM library_files f WHERE f.missing_at IS NULL AND (f.extracted_to IS NULL OR f.extracted_to!=f.dest)
        AND (?1='all' OR (?1='boorus' AND f.post_id LIKE 'booru-%') OR (?1=f.site AND f.post_id NOT LIKE 'booru-%'))
        AND (f.completed_at,f.id,'')<(?2,?3,?4) /*loose*/
        AND NOT EXISTS (SELECT 1 FROM library_files d WHERE d.dest=f.dest AND d.missing_at IS NULL
          AND (d.extracted_to IS NULL OR d.extracted_to!=d.dest)
          AND (?1='all' OR (?1='boorus' AND d.post_id LIKE 'booru-%') OR (?1=d.site AND d.post_id NOT LIKE 'booru-%'))
          AND (d.completed_at,d.id)>(f.completed_at,f.id) /*duplicate*/)
        ORDER BY f.completed_at DESC,f.id DESC LIMIT ?5
    ), members AS (
        SELECT f.id,a.rel_path member,a.rel_path name,f.extracted_to dest,f.completed_at,f.name archive_name,f.post_id,a.sha256
        /*members_from*/
        WHERE f.extracted_to IS NOT NULL AND f.extracted_missing_at IS NULL
        AND lower(a.rel_path) NOT IN ('thumbs.db','desktop.ini','.ds_store')
        AND lower(a.rel_path) NOT LIKE '%/thumbs.db' AND lower(a.rel_path) NOT LIKE '%/desktop.ini' AND lower(a.rel_path) NOT LIKE '%/.ds_store'
        AND (?1='all' OR (?1='boorus' AND f.post_id LIKE 'booru-%') OR (?1=f.site AND f.post_id NOT LIKE 'booru-%'))
        AND (f.completed_at,f.id,a.rel_path)<(?2,?3,?4) /*members*/
        ORDER BY f.completed_at DESC,f.id DESC,a.rel_path DESC LIMIT ?5
    )
    SELECT * FROM loose UNION ALL SELECT * FROM members ORDER BY completed_at DESC,id DESC,member DESC LIMIT ?5";

fn source(r: &rusqlite::Row<'_>) -> rusqlite::Result<Source> {
    let post_id: String = r.get(3)?;
    let (booru_url, booru_label) = crate::boorus::parse_queue_post_id(&post_id)
        .map_or((None, None), |(b, id)| (Some(b.post_url(&id)), Some(b.label())));
    Ok(Source { site: r.get(0)?, service: r.get(1)?, creator_id: r.get(2)?, post_id, booru_url, booru_label })
}

// Escape literal path characters; '%' and '_' in a folder name are not wildcards.
fn like_text(value: &str) -> String {
    value.replace('!', "!!").replace('%', "!%").replace('_', "!_")
}

fn glob_text(value: &str) -> String {
    value.chars().map(|c| match c {
        '*' => "[*]".into(), '?' => "[?]".into(), '[' => "[[]".into(), c => c.to_string(),
    }).collect::<Vec<String>>().join("")
}

fn file_search_sql(search: &str) -> (String, Vec<Value>) {
    let search = search.trim();
    let mut sql = FILES_SQL.to_owned();
    let mut args = Vec::new();
    let mut member_from = "FROM library_files f CROSS JOIN archive_files a ON a.archive_id=f.id";
    let (loose, duplicate, members) = if let Some(hash) = HashQuery::parse(search) {
        // Hash columns are normalized when recorded. Keep equality indexable
        // and accept older all-uppercase stored hashes as well.
        let column = hash.column();
        args.push(Value::Text(hash.value().into()));
        member_from = "FROM archive_files a CROSS JOIN library_files f ON f.id=a.archive_id";
        let condition = |alias| format!("AND {alias}.{column} IN (?6,upper(?6))");
        (condition("f"),condition("d"),condition("a"))
    } else if let Some((path, windows)) = path_query(search) {
        if windows {
            let canonical = path.replace('\\', "/");
            let canonical = canonical.trim_end_matches('/');
            let back = canonical.replace('/', "\\");
            let prefix = |p: &str, sep: char| format!("{}{sep}%", like_text(p));
            for value in [like_text(canonical), prefix(canonical,'/'), like_text(&back), prefix(&back,'\\')] {
                args.push(Value::Text(value));
            }
            let condition = |alias| format!("AND ({alias}.dest LIKE ?6 ESCAPE '!' OR {alias}.dest LIKE ?7 ESCAPE '!' OR {alias}.dest LIKE ?8 ESCAPE '!' OR {alias}.dest LIKE ?9 ESCAPE '!')");
            args.push(Value::Text(canonical.into()));
            let root = "rtrim(replace(f.extracted_to,char(92),'/'),'/')";
            let full = format!("{root} || '/' || replace(a.rel_path,char(92),'/')");
            (condition("f"),condition("d"),format!(
                "AND (({root}) LIKE ?6 ESCAPE '!' OR ({root}) LIKE ?7 ESCAPE '!' OR substr(?10,1,length({root})+1)=({root} || '/') COLLATE NOCASE)
                 AND (({full}) LIKE ?6 ESCAPE '!' OR ({full}) LIKE ?7 ESCAPE '!')"))
        } else {
            let path = path.trim_end_matches('/');
            let literal = glob_text(path);
            args.push(Value::Text(literal.clone()));
            args.push(Value::Text(format!("{literal}/*")));
            let condition = |alias| format!("AND ({alias}.dest GLOB ?6 OR {alias}.dest GLOB ?7)");
            args.push(Value::Text(path.into()));
            let root = "rtrim(f.extracted_to,'/')";
            let full = format!("{root} || '/' || a.rel_path");
            (condition("f"),condition("d"),format!(
                "AND (({root}) GLOB ?6 OR ({root}) GLOB ?7 OR substr(?8,1,length({root})+1)=({root} || '/'))
                 AND (({full}) GLOB ?6 OR ({full}) GLOB ?7)"))
        }
    } else if !search.is_empty() {
        args.push(Value::Text(format!("%{}%",like_text(search))));
        ("AND f.name LIKE ?6 ESCAPE '!'".into(), "AND d.name LIKE ?6 ESCAPE '!'".into(), "AND a.rel_path LIKE ?6 ESCAPE '!'".into())
    } else { (String::new(),String::new(),String::new()) };
    sql = sql.replace("/*loose*/",&loose).replace("/*duplicate*/",&duplicate)
        .replace("/*members*/",&members).replace("/*members_from*/",member_from);
    (sql,args)
}

type Candidate = (i64, String, String, String, i64, Option<String>, String, Option<String>);

fn candidates(conn: &rusqlite::Connection, site: &str, search: &str, cursor: Cursor, limit: usize) -> Result<Vec<Candidate>> {
    let (sql, extra) = file_search_sql(search);
    let mut args = vec![Value::Text(site.into()),Value::Integer(cursor.0),Value::Integer(cursor.1),
        Value::Text(cursor.2),Value::Integer((limit+1) as i64)];
    args.extend(extra);
    let mut query = conn.prepare_cached(&sql)?;
    let rows = query.query_map(params_from_iter(args), |r| {
        Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?,r.get(7)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn read(core: &Core, site: &str, search: &str, cursor: Option<Cursor>, limit: usize) -> Result<SavedFilePage> {
    let cursor = cursor.unwrap_or_else(|| (i64::MAX, i64::MAX, String::new()));
    let mut candidates = { let conn = core.db.conn()?; candidates(&conn, site, search, cursor, limit)? };
    let next = if candidates.len() > limit {
        candidates.pop();
        candidates.last().map(|r| (r.4, r.0, r.1.clone()))
    } else { None };

    // A bounded page may contain stale records or a Hydrus-only copy.
    // Probe only its candidates, without holding a database connection or
    // walking an archive folder (which may be on a slow drive).
    let files = candidates.into_iter().filter_map(|(id, member, mut name, mut dest, completed_at, archive_name, post_id, sha256)| {
        if member.is_empty() {
            if !Path::new(&dest).is_file() { return None; }
            if let Some(saved) = crate::boorus::resolved_saved_name(&post_id, &name, &dest) { name = saved; }
        } else {
            let (path, _) = crate::media::checked_member_paths(Path::new(&dest), &member)?;
            dest = path.to_string_lossy().into_owned();
        }
        let kind = MediaKind::from_name(&name);
        Some(File { id, member, name, dest, kind, completed_at, archive_name, sha256, sources: Vec::new() })
    }).collect::<Vec<_>>();
    if files.is_empty() { return Ok(SavedFilePage { items: files, next }); }

    let conn = core.db.conn()?;
    let mut by_dest = conn.prepare_cached(
        "SELECT DISTINCT site,service,creator_id,post_id FROM library_files
         WHERE dest=?1 AND missing_at IS NULL AND (?2 IS NULL OR sha256 IS NULL OR sha256=?2 COLLATE NOCASE)
         ORDER BY site,service,creator_id,post_id",
    )?;
    let mut by_archive = conn.prepare_cached("SELECT site,service,creator_id,post_id FROM library_files WHERE id=?1")?;
    let items = files.into_iter().map(|mut f| -> Result<_> {
        f.sources = if f.member.is_empty() {
            by_dest.query_map(params![f.dest, f.sha256], source)?.collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            by_archive.query_map([f.id], source)?.collect::<rusqlite::Result<Vec<_>>>()?
        };
        Ok(f)
    }).collect::<Result<_>>()?;
    Ok(SavedFilePage { items, next })
}

#[tauri::command]
pub async fn saved_file_gallery(
    core: tauri::State<'_, Arc<Core>>,
    site: String,
    cursor: Option<Cursor>,
    limit: usize,
    search: Option<String>,
) -> Result<SavedFilePage> {
    if !matches!(site.as_str(), "all" | "boorus") { SiteId::parse(&site)?; }
    let core = core.inner().clone();
    tauri::async_runtime::spawn_blocking(move || read(&core, &site, search.as_deref().unwrap_or(""), cursor, limit.clamp(1, 96)))
        .await.map_err(|err| Error::other(err.to_string()))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_file_search_matches_paths_and_hashes_before_pagination() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE library_files (
            id INTEGER PRIMARY KEY, name TEXT, dest TEXT, completed_at INTEGER, post_id TEXT,
            sha256 TEXT, md5 TEXT, site TEXT, missing_at INTEGER, extracted_to TEXT, extracted_missing_at INTEGER);
            CREATE INDEX library_files_dest_nocase ON library_files(dest COLLATE NOCASE);
            CREATE INDEX library_files_sha256 ON library_files(sha256);
            CREATE INDEX library_files_md5 ON library_files(md5);
            CREATE TABLE archive_files (archive_id INTEGER, rel_path TEXT, sha256 TEXT, md5 TEXT);
            CREATE INDEX archive_files_sha ON archive_files(sha256);
            CREATE INDEX archive_files_md5 ON archive_files(md5);
            INSERT INTO library_files VALUES
            (1,'one.mp4','W:\\Media_100%\\one.mp4',1,'p1',NULL,NULL,'kemono',NULL,NULL,NULL),
            (2,'other.mp4','W:\\Media_100%old\\other.mp4',2,'p2',NULL,NULL,'kemono',NULL,NULL,NULL),
            (3,'member.zip','W:\\Media_100%\\member.zip',3,'p3',NULL,NULL,'pawchive',NULL,'W:\\Media_100%\\member',NULL),
            (4,'latest.mp4','W:/Else/latest.mp4',4,'p4',NULL,NULL,'kemono',NULL,NULL,NULL),
            (5,'literal.mp4','/home/demo/[a]/literal.mp4',5,'p5',NULL,NULL,'kemono',NULL,NULL,NULL),
            (6,'false.mp4','/home/demo/a/false.mp4',6,'p6',NULL,NULL,'kemono',NULL,NULL,NULL);
            INSERT INTO archive_files VALUES (3,'sub/clip.mp4',NULL,NULL);").unwrap();
        let md5 = "ab".repeat(16);
        let sha = "cd".repeat(32);
        conn.execute("UPDATE library_files SET md5=?1,sha256=?2 WHERE id=1", params![md5,sha]).unwrap();
        conn.execute("UPDATE archive_files SET md5=?1,sha256=?2", params![md5,sha]).unwrap();
        let query = |search:&str,site:&str,limit| candidates(&conn,site,search,(i64::MAX,i64::MAX,String::new()),limit)
            .unwrap().into_iter().map(|r|(r.0,r.1)).collect::<Vec<_>>();
        assert_eq!(query(r#""w:\Media_100%\one.mp4""#, "all", 5), vec![(1,String::new())]);
        assert_eq!(query("W:/Media_100%/member/sub/clip.mp4", "all", 5), vec![(3,"sub/clip.mp4".into())]);
        assert_eq!(query("W:/Media_100%", "all", 10), vec![(3,"sub/clip.mp4".into()),(3,String::new()),(1,String::new())]);
        assert_eq!(query("/home/demo/[a]", "all", 5), vec![(5,String::new())]);
        assert_eq!(query(&format!("SHA256:{}",sha.to_uppercase()), "all", 1), vec![(3,"sub/clip.mp4".into()),(1,String::new())]);
        assert_eq!(query(&format!("md5:{md5}"), "kemono", 5), vec![(1,String::new())]);
        assert_eq!(query("W:", "all", 10).len(), 5);
    }
}
