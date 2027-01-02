//! Sending library files to Hydrus, with their tags, URLs and notes.
//!
//! The library is the queue: every finished file that hasn't been sent to
//! the target client yet is pending, so nothing is lost while Hydrus is
//! closed or the laptop is away from home; it all goes out once the client
//! is back online. For each batch of files:
//!
//! 1. Hydrus is asked what it knows about them (by SHA-256).
//! 2. Files it doesn't have are imported: straight from disk when Hydrus
//!    runs on this computer, otherwise uploaded. Files the user deleted in
//!    Hydrus are left alone.
//! 3. Tags, URLs and notes are sent for every file it has, also the ones
//!    it had already, so earlier imports get the metadata they lack.
//!
//! Work goes one file at a time and slows down when Hydrus answers slowly.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use r2d2_sqlite::rusqlite::{params, OptionalExtension};
use serde_json::Value;

use crate::core::Core;
use crate::download::sha256_of;
use crate::error::{Error, Result};
use crate::hydrus::{Api, FileState, HydrusClient};
use crate::sites::{Post, SiteId, DM_PREFIX};

/// Bump when the tags/URLs/notes/dates sent for a file change, so files
/// sent before get the new mapping. 2: modified times per domain.
/// 3: the `embed description` note.
pub const META_VERSION: i64 = 3;
/// Files per round (fewer while Hydrus is busy).
const BATCH: usize = 25;
const BATCH_BUSY: usize = 5;
/// Hydrus's default local tag service, "my tags".
const MY_TAGS: &str = "6c6f63616c2074616773";
/// Archives: extracted, and the media inside sent instead.
const ARCHIVE_EXTS: &[&str] = &["zip", "rar", "7z", "tar", "gz", "tgz", "bz2", "xz", "lzh"];

/// Where files go: a post's own pick, else its creator's, else the
/// site's default, else the default client (when sending is on).
#[derive(Debug, Clone, Default)]
pub struct Targets {
    clients: Vec<HydrusClient>,
    global: Vec<String>,
    sites: std::collections::BTreeMap<String, Vec<String>>,
    /// (site, service, creator id) → clients
    creators: HashMap<(String, String, String), Vec<String>>,
    /// (service, post id) → clients
    posts: HashMap<(String, String), Vec<String>>,
}

/// Where a file's clients come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TargetSource {
    Post,
    Creator,
    Site,
    Default,
    None,
}

impl Targets {
    pub fn load(core: &Core) -> Targets {
        let h = core.settings().hydrus;
        let mut t = Targets {
            global: if h.always_push && h.clients.iter().any(|c| c.id == h.default_client) {
                vec![h.default_client.clone()]
            } else {
                Vec::new()
            },
            sites: h.site_clients.clone(),
            clients: h.clients,
            ..Default::default()
        };
        if t.clients.is_empty() {
            return t;
        }
        let rows: Vec<(String, String, String, String, String)> = core
            .db
            .conn()
            .ok()
            .and_then(|conn| {
                let mut st = conn
                    .prepare(
                        "SELECT site, service, creator_id, post_id, clients FROM hydrus_targets",
                    )
                    .ok()?;
                let rows = st
                    .query_map([], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                    })
                    .ok()?
                    .flatten()
                    .collect();
                Some(rows)
            })
            .unwrap_or_default();
        for (site, service, creator_id, post_id, clients) in rows {
            let ids: Vec<String> = serde_json::from_str(&clients).unwrap_or_default();
            let ids: Vec<String> = ids
                .into_iter()
                .filter(|id| t.clients.iter().any(|c| &c.id == id))
                .collect();
            if post_id.is_empty() {
                t.creators.insert((site, service, creator_id), ids);
            } else {
                t.posts.insert((service, post_id), ids);
            }
        }
        t
    }

    /// The client ids a post's files go to, and why.
    pub fn resolve(
        &self,
        site: &str,
        service: &str,
        creator_id: &str,
        post_id: &str,
    ) -> (&[String], TargetSource) {
        if let Some(v) = self.posts.get(&(service.to_string(), post_id.to_string())) {
            return (v, TargetSource::Post);
        }
        self.for_creator(site, service, creator_id)
    }

    /// A creator's clients (no post pick), and why.
    pub fn for_creator(
        &self,
        site: &str,
        service: &str,
        creator_id: &str,
    ) -> (&[String], TargetSource) {
        let key = (
            site.to_string(),
            service.to_string(),
            creator_id.to_string(),
        );
        if let Some(v) = self.creators.get(&key) {
            return (v, TargetSource::Creator);
        }
        if let Some(v) = self.sites.get(site) {
            return (v, TargetSource::Site);
        }
        if !self.global.is_empty() {
            return (&self.global, TargetSource::Default);
        }
        (&[], TargetSource::None)
    }

    pub fn ids(&self, site: &str, service: &str, creator_id: &str, post_id: &str) -> &[String] {
        self.resolve(site, service, creator_id, post_id).0
    }

    pub fn clients(
        &self,
        site: &str,
        service: &str,
        creator_id: &str,
        post_id: &str,
    ) -> Vec<HydrusClient> {
        let ids = self.ids(site, service, creator_id, post_id);
        self.clients
            .iter()
            .filter(|c| ids.contains(&c.id))
            .cloned()
            .collect()
    }

    /// Whether anything goes to this client.
    pub fn uses(&self, id: &str) -> bool {
        let id = id.to_string();
        self.global.contains(&id)
            || self.sites.values().any(|v| v.contains(&id))
            || self.creators.values().any(|v| v.contains(&id))
            || self.posts.values().any(|v| v.contains(&id))
    }

    /// Clients that something goes to, in settings order.
    pub fn used_clients(&self) -> Vec<HydrusClient> {
        self.clients
            .iter()
            .filter(|c| self.uses(&c.id))
            .cloned()
            .collect()
    }
}

/// The Hydrus clients a post's files go to.
pub fn targets_for(
    core: &Core,
    site: &str,
    service: &str,
    creator_id: &str,
    post_id: &str,
) -> Vec<HydrusClient> {
    Targets::load(core).clients(site, service, creator_id, post_id)
}

/// A creator's (post id "") or a post's own pick.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetPick {
    pub site: String,
    pub service: String,
    pub creator_id: String,
    pub post_id: String,
    pub clients: Vec<String>,
}

pub fn picks(core: &Core) -> Result<Vec<TargetPick>> {
    let conn = core.db.conn()?;
    let mut st = conn.prepare(
        "SELECT site, service, creator_id, post_id, clients FROM hydrus_targets ORDER BY site, service, creator_id, post_id",
    )?;
    let rows = st
        .query_map([], |r| {
            Ok(TargetPick {
                site: r.get(0)?,
                service: r.get(1)?,
                creator_id: r.get(2)?,
                post_id: r.get(3)?,
                clients: serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or_default(),
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn save_pick(
    conn: &r2d2_sqlite::rusqlite::Connection,
    site: &str,
    service: &str,
    creator_id: &str,
    post_id: &str,
    clients: Option<&[String]>,
) -> Result<()> {
    match clients {
        None => conn.execute(
            "DELETE FROM hydrus_targets WHERE site = ?1 AND service = ?2 AND creator_id = ?3 AND post_id = ?4",
            params![site, service, creator_id, post_id],
        )?,
        Some(ids) => conn.execute(
            "INSERT INTO hydrus_targets (site, service, creator_id, post_id, clients, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(site, service, creator_id, post_id) DO UPDATE SET clients = excluded.clients,
               updated_at = excluded.updated_at",
            params![site, service, creator_id, post_id, serde_json::to_string(ids)?, now()],
        )?,
    };
    Ok(())
}

/// Sibling pairs (`bad` -> `good`) for every creator in My creators: each
/// linked site's `<service> id:<id>` and every name the creator goes by
/// lead to one `creator:<name>` (their name in Hydrus, else the row's).
pub fn creator_siblings(core: &Core) -> Result<Vec<(String, String)>> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut seen = HashSet::new();
    let managed: Vec<_> = core
        .managed_creators()?
        .into_iter()
        .map(|c| {
            let own = creator_tags(core, c.site.as_str(), &c.service, &c.creator_id);
            (c, own)
        })
        .collect();
    let conn = core.db.conn()?;
    let mut names = conn.prepare_cached(
        "SELECT name, display_name FROM creators WHERE site = ?1 AND service = ?2 AND id = ?3",
    )?;
    for (c, own) in managed {
        let target_name = own.hydrus_name.clone().unwrap_or_else(|| c.name.clone());
        let Some(good) = clean_tag(&format!("creator:{target_name}")) else {
            continue;
        };
        let mut bad: Vec<String> = Vec::new();
        for m in &c.sites {
            bad.push(format!("{} id:{}", c.service, m.creator_id));
            if let Ok((n, d)) = names
                .query_row(params![m.site.as_str(), c.service, m.creator_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                })
            {
                for n in [Some(n), d].into_iter().flatten() {
                    if n != m.creator_id {
                        bad.push(format!("creator:{n}"));
                    }
                }
            }
        }
        if own.hydrus_name.is_some() {
            bad.push(format!("creator:{}", c.name));
        }
        for b in bad.iter().filter_map(|b| clean_tag(b)) {
            if b != good && seen.insert(b.clone()) {
                out.push((b, good.clone()));
            }
        }
    }
    Ok(out)
}

/// The siblings as Hydrus imports them from a .txt (tags → manage tag
/// siblings → import): the worse tag, then the better, line by line, as in
/// `kemono.party_siblings.txt`.
pub fn siblings_txt(pairs: &[(String, String)]) -> String {
    let mut s = String::new();
    for (bad, good) in pairs {
        s.push_str(bad);
        s.push('\n');
        s.push_str(good);
        s.push('\n');
    }
    s
}

/// A client's tag service or tag rules changed: its files get their tags
/// again (Hydrus keeps the ones sent before; nothing is removed).
pub fn tag_rules_changed(
    core: &Core,
    old: &crate::hydrus::HydrusSettings,
    new: &crate::hydrus::HydrusSettings,
) {
    let Ok(conn) = core.db.conn() else { return };
    for c in &new.clients {
        let before = old.clients.iter().find(|o| o.id == c.id);
        if before.is_some_and(|o| {
            o.tag_service != c.tag_service
                || o.tag_rules != c.tag_rules
                || o.file_domains != c.file_domains
                || o.presets != c.presets
        }) {
            let _ = conn.execute(
                "UPDATE hydrus_sync SET meta_version = 0 WHERE client_id = ?1 AND state = 'done'",
                [&c.id],
            );
            core.hydrus.push_wake.notify_one();
        }
    }
}

/// A creator's own tag options for Hydrus.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CreatorTags {
    /// Client id -> tag service key, over the client's own.
    pub tag_services: std::collections::BTreeMap<String, String>,
    /// Added to every file of theirs.
    pub extra_tags: Vec<String>,
    /// Their name in Hydrus (`creator:<name>`), when not the site's: also
    /// the name their siblings lead to.
    pub hydrus_name: Option<String>,
    /// Client id -> config id ("default": the client's default config),
    /// over the configs picked by site and service.
    pub presets: std::collections::BTreeMap<String, String>,
}

/// The configs a file goes through in a client: the creator's pick, else
/// the configs for its site and service (all of them when several fit),
/// else the default. Each as the client with that config's file domains,
/// tag service and tag rules.
pub fn configs_for(c: &HydrusClient, own: &CreatorTags, site: &str, service: &str) -> Vec<HydrusClient> {
    let base = HydrusClient {
        presets: Vec::new(),
        ..c.clone()
    };
    let apply = |p: &crate::hydrus::HydrusPreset| {
        let mut x = base.clone();
        if !p.file_domains.is_empty() {
            x.file_domains = p.file_domains.clone();
        }
        if !p.tag_service.is_empty() {
            x.tag_service = p.tag_service.clone();
        }
        x.tag_rules = p.tag_rules.clone();
        x.page = p.page;
        x.page_name = p.page_name.clone();
        x.inbox_page = p.inbox_page;
        x.inbox_page_name = p.inbox_page_name.clone();
        x.archived_page = p.archived_page;
        x.archived_page_name = p.archived_page_name.clone();
        x
    };
    match own.presets.get(&c.id).map(String::as_str) {
        Some("default") => return vec![base],
        Some(id) => {
            if let Some(p) = c.presets.iter().find(|p| p.id == id) {
                return vec![apply(p)];
            }
        }
        None => {}
    }
    let picked: Vec<HydrusClient> = c
        .presets
        .iter()
        .filter(|p| p.matches(site, service))
        .map(apply)
        .collect();
    if picked.is_empty() {
        vec![base]
    } else {
        picked
    }
}

/// Hydrus's own "my files" domain.
const MY_FILES: &str = "6c6f63616c2066696c6573";

/// The file domains a file goes into: those of all its configs (a config
/// without any: Hydrus's default, "my files"). Empty: Hydrus's default.
fn domains_of(configs: &[HydrusClient]) -> Vec<String> {
    if configs.iter().all(|x| x.file_domains.is_empty()) {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    for x in configs {
        let list: Vec<String> = if x.file_domains.is_empty() {
            vec![MY_FILES.to_string()]
        } else {
            x.file_domains.clone()
        };
        for d in list {
            if !out.contains(&d) {
                out.push(d);
            }
        }
    }
    out
}

pub fn creator_tags(core: &Core, site: &str, service: &str, creator_id: &str) -> CreatorTags {
    let Ok(conn) = core.db.conn() else {
        return CreatorTags::default();
    };
    conn.query_row(
        "SELECT tag_services, extra_tags, hydrus_name, presets FROM hydrus_creator_tags WHERE site = ?1 AND service = ?2 AND creator_id = ?3",
        params![site, service, creator_id],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        },
    )
    .map(|(s, t, n, p)| CreatorTags {
        tag_services: serde_json::from_str(&s).unwrap_or_default(),
        extra_tags: serde_json::from_str(&t).unwrap_or_default(),
        hydrus_name: n,
        presets: p.and_then(|p| serde_json::from_str(&p).ok()).unwrap_or_default(),
    })
    .unwrap_or_default()
}

/// Save a creator's tag options on each of its linked sites; files already
/// sent get their tags again.
pub fn set_creator_tags(
    core: &Core,
    site: SiteId,
    service: &str,
    creator_id: &str,
    mut opts: CreatorTags,
) -> Result<()> {
    opts.tag_services.retain(|_, v| !v.trim().is_empty());
    opts.presets.retain(|_, v| !v.trim().is_empty());
    opts.hydrus_name = opts
        .hydrus_name
        .as_deref()
        .map(|n| n.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|n| !n.is_empty());
    let mut seen = HashSet::new();
    opts.extra_tags = opts
        .extra_tags
        .iter()
        .filter_map(|t| clean_tag(t))
        .filter(|t| seen.insert(t.clone()))
        .collect();
    let group = core.creator_group(site, service, creator_id)?;
    let mut conn = core.db.conn()?;
    let tx = conn.transaction()?;
    for (s, id) in &group {
        if opts == CreatorTags::default() {
            tx.execute(
                "DELETE FROM hydrus_creator_tags WHERE site = ?1 AND service = ?2 AND creator_id = ?3",
                params![s.as_str(), service, id],
            )?;
        } else {
            tx.execute(
                "INSERT INTO hydrus_creator_tags (site, service, creator_id, tag_services, extra_tags, hydrus_name, presets, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(site, service, creator_id) DO UPDATE SET tag_services = excluded.tag_services,
                   extra_tags = excluded.extra_tags, hydrus_name = excluded.hydrus_name,
                   presets = excluded.presets, updated_at = excluded.updated_at",
                params![
                    s.as_str(),
                    service,
                    id,
                    serde_json::to_string(&opts.tag_services)?,
                    serde_json::to_string(&opts.extra_tags)?,
                    opts.hydrus_name,
                    serde_json::to_string(&opts.presets)?,
                    now()
                ],
            )?;
        }
        tx.execute(
            "UPDATE hydrus_sync SET meta_version = 0 WHERE state = 'done' AND library_id IN
               (SELECT id FROM library_files WHERE site = ?1 AND service = ?2 AND creator_id = ?3)",
            params![s.as_str(), service, id],
        )?;
    }
    tx.commit()?;
    core.hydrus.push_wake.notify_one();
    Ok(())
}

/// Set (or with `None`, clear) a creator's own clients, on each of its
/// linked sites.
pub fn set_creator_pick(
    core: &Core,
    site: SiteId,
    service: &str,
    creator_id: &str,
    clients: Option<Vec<String>>,
) -> Result<()> {
    let group = core.creator_group(site, service, creator_id)?;
    {
        let mut conn = core.db.conn()?;
        let tx = conn.transaction()?;
        for (s, id) in &group {
            save_pick(&tx, s.as_str(), service, id, "", clients.as_deref())?;
        }
        tx.commit()?;
    }
    targets_changed(core);
    Ok(())
}

/// Set (or clear) one post's own clients.
pub fn set_post_pick(
    core: &Core,
    site: SiteId,
    service: &str,
    creator_id: &str,
    post_id: &str,
    clients: Option<Vec<String>>,
) -> Result<()> {
    if post_id.is_empty() {
        return Err(Error::Other("no post".into()));
    }
    {
        let conn = core.db.conn()?;
        // One pick per post, whichever site it was set on.
        conn.execute(
            "DELETE FROM hydrus_targets WHERE service = ?1 AND post_id = ?2",
            params![service, post_id],
        )?;
        if clients.is_some() {
            save_pick(
                &conn,
                site.as_str(),
                service,
                creator_id,
                post_id,
                clients.as_deref(),
            )?;
        }
    }
    targets_changed(core);
    Ok(())
}

/// A client's files of one creator. Counts are delivery records, not unique
/// bytes: a file routed to two clients contributes once to each client.
#[derive(Debug, Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientCounts {
    pub client_id: String,
    pub sent: i64,
    pub waiting: i64,
    /// Retry is a subset of waiting, not an extra file.
    pub retrying: i64,
    pub held: i64,
    pub deleted: i64,
    /// Held or explicitly deleted in Hydrus.
    pub not_sent: i64,
}

/// Where a creator's files go, and how far along each client is.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatorHydrus {
    pub site: String,
    pub service: String,
    pub creator_id: String,
    pub clients: Vec<String>,
    pub source: TargetSource,
    pub post_picks: i64,
    pub counts: Vec<ClientCounts>,
}

/// Every creator in the library or with a pick: its clients and counts.
/// Resolve post overrides before counting, exactly like the sender.
pub fn creator_overview(core: &Core) -> Result<Vec<CreatorHydrus>> {
    let targets = Targets::load(core);
    type Key = (String, String, String);
    let mut per: HashMap<Key, BTreeMap<String, ClientCounts>> = HashMap::new();
    let conn = core.db.conn()?;
    // Most files share their creator's destination. Only explicitly
    // overridden posts need their own SQL group; no per-file Rust scan.
    let (prefix, post, join, group) = if targets.posts.is_empty() {
        ("", "''", "", "")
    } else {
        ("WITH overrides AS (SELECT DISTINCT service, post_id FROM hydrus_targets WHERE post_id <> '') ",
         "COALESCE(o.post_id, '')",
         "LEFT JOIN overrides o ON o.service=l.service AND o.post_id=l.post_id",
         ", o.post_id")
    };
    let sql = format!(
        "{prefix}SELECT l.site, l.service, l.creator_id, {post},
            COALESCE(SUM(s.state='done'),0), COALESCE(SUM(s.state='retry'),0),
            COALESCE(SUM(s.state='skipped'),0), COALESCE(SUM(s.state='deleted'),0), COUNT(*)
         FROM library_files l
         LEFT JOIN hydrus_sync s ON s.client_id=?1 AND s.library_id=l.id
         {join}
         WHERE l.quality IS NULL
         GROUP BY l.site,l.service,l.creator_id{group}"
    );
    for c in &targets.clients {
        let mut stmt = conn.prepare_cached(&sql)?;
        let mut rows = stmt.query([&c.id])?;
        while let Some(r) = rows.next()? {
            let k: Key = (r.get(0)?, r.get(1)?, r.get(2)?);
            let post: String = r.get(3)?;
            let ids = if post.is_empty() {
                targets.for_creator(&k.0, &k.1, &k.2).0
            } else {
                targets.ids(&k.0, &k.1, &k.2, &post)
            };
            // Preserve the creator key even when no file is routed.
            let counts = per.entry(k).or_default();
            if !ids.contains(&c.id) { continue; }
            let sent: i64 = r.get(4)?;
            let retrying: i64 = r.get(5)?;
            let held: i64 = r.get(6)?;
            let deleted: i64 = r.get(7)?;
            let total: i64 = r.get(8)?;
            let x = counts.entry(c.id.clone()).or_insert_with(|| ClientCounts { client_id: c.id.clone(), ..Default::default() });
            x.sent += sent;
            x.retrying += retrying;
            x.held += held;
            x.deleted += deleted;
            x.not_sent += held + deleted;
            x.waiting += (total - sent - held - deleted).max(0);
        }
    }
    drop(conn);
    let mut post_picks: HashMap<Key, i64> = HashMap::new();
    for p in picks(core)? {
        let k = (p.site, p.service, p.creator_id);
        if !p.post_id.is_empty() {
            *post_picks.entry(k.clone()).or_default() += 1;
        }
        per.entry(k).or_default();
    }
    let mut out: Vec<CreatorHydrus> = per.into_iter().map(|(k, mut counts)| {
        let (ids, source) = targets.for_creator(&k.0, &k.1, &k.2);
        for id in ids {
            counts.entry(id.clone()).or_insert_with(|| ClientCounts { client_id: id.clone(), ..Default::default() });
        }
        CreatorHydrus {
            clients: ids.to_vec(), source,
            post_picks: post_picks.get(&k).copied().unwrap_or(0),
            counts: counts.into_values().collect(),
            site: k.0, service: k.1, creator_id: k.2,
        }
    }).collect();
    out.sort_by(|a, b| (&a.site, &a.service, &a.creator_id).cmp(&(&b.site, &b.service, &b.creator_id)));
    Ok(out)
}

/// Booru coverage is a separate, overlapping view of known files, not an
/// additional import queue. Each SHA counts once per board and destination.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BooruHydrus {
    pub booru: String,
    pub label: String,
    pub counts: Vec<ClientCounts>,
}

// Start at known library rows, not the potentially enormous Booru cache.
// Separate exact-hash probes let SQLite use both Booru hash indexes.
const BOORU_LIBRARY_MATCHES: &str = "
    WITH matches AS (
        SELECT l.id, b.booru FROM library_files l
        CROSS JOIN booru_posts b ON b.sha256 = lower(l.sha256)
        WHERE l.quality IS NULL AND length(l.sha256)=64
        UNION
        SELECT l.id, b.booru FROM library_files l
        CROSS JOIN booru_posts b ON b.md5 = lower(l.md5)
        WHERE l.quality IS NULL AND length(l.md5)=32 AND length(l.sha256)=64
          AND (b.sha256 IS NULL OR b.sha256=lower(l.sha256))
          AND (b.md5_ok IS NULL OR b.md5_ok IN (1,'1'))
        UNION
        SELECT id, NULL FROM library_files
        WHERE quality IS NULL AND post_id LIKE 'booru-%'
    )
    SELECT l.id, l.site, l.service, l.creator_id, l.post_id, lower(l.sha256),
           m.booru, s.state, h.state
    FROM matches m JOIN library_files l ON l.id=m.id
    LEFT JOIN hydrus_sync s ON s.client_id=?1 AND s.library_id=l.id
    LEFT JOIN hydrus_files h ON h.client_id=?1 AND h.sha256=lower(l.sha256)
";

// Existing Hydrus-only files may also be in the index. These are present
// hashes, never remote-only unacquired listings. For MD5-only cross-board
// matches demand a previously verified MD5-to-SHA link.
const BOORU_HYDRUS_MATCHES: &str = "
    SELECT h.sha256, b.booru FROM hydrus_files h
    CROSS JOIN booru_posts b ON b.sha256=h.sha256
    WHERE h.client_id=?1 AND h.state='present'
    UNION
    SELECT h.sha256, b.booru FROM hydrus_files h
    CROSS JOIN booru_posts known ON known.sha256=h.sha256
    CROSS JOIN booru_posts b ON b.md5=known.md5
    WHERE h.client_id=?1 AND h.state='present' AND known.md5_ok IN (1,'1')
      AND length(known.md5)=32 AND (b.md5_ok IS NULL OR b.md5_ok IN (1,'1'))
      AND (b.sha256 IS NULL OR b.sha256=h.sha256)
";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CoverageState { Held, Waiting, Retry, Sent, Deleted }

fn coverage_state(sync: Option<&str>, membership: Option<&str>) -> CoverageState {
    match membership {
        Some("present") => return CoverageState::Sent,
        Some("deleted" | "trashed") => return CoverageState::Deleted,
        _ => {}
    }
    match sync {
        Some("done") if membership.is_none() => CoverageState::Sent,
        Some("deleted") if membership.is_none() => CoverageState::Deleted,
        Some("skipped") => CoverageState::Held,
        Some("retry") => CoverageState::Retry,
        _ => CoverageState::Waiting,
    }
}

/// Overall import coverage counts each known SHA-256 once, even when
/// several creators or Boorus reference it. A hash is complete only when
/// every destination required by its aliases is complete.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OverallHydrus {
    pub overall: ClientCounts,
    pub clients: Vec<ClientCounts>,
    pub unhashed: i64,
}

const OVERALL_HASH_ROWS: &str = "
    SELECT l.id, l.site, l.service, l.creator_id, l.post_id, lower(l.sha256),
           c.value, s.state, h.state
    FROM library_files l
    CROSS JOIN json_each(?1) c
    LEFT JOIN hydrus_sync s ON s.client_id=c.value AND s.library_id=l.id
    LEFT JOIN hydrus_files h ON h.client_id=c.value AND h.sha256=lower(l.sha256)
    WHERE l.quality IS NULL
    ORDER BY lower(l.sha256), l.id";

fn count_coverage(counts: &mut ClientCounts, state: CoverageState) {
    match state {
        CoverageState::Sent => counts.sent += 1,
        CoverageState::Deleted => { counts.deleted += 1; counts.not_sent += 1; }
        CoverageState::Held => { counts.held += 1; counts.not_sent += 1; }
        CoverageState::Waiting => counts.waiting += 1,
        CoverageState::Retry => { counts.waiting += 1; counts.retrying += 1; }
    }
}

fn flush_hash(result: &mut OverallHydrus, states: &mut HashMap<String, CoverageState>) {
    if states.is_empty() { return; }
    // Any outstanding eligible delivery keeps this hash outstanding.
    // A retry takes precedence over waiting, then held/deleted.
    let mut overall = CoverageState::Sent;
    for client in &mut result.clients {
        if let Some(state) = states.remove(&client.client_id) {
            count_coverage(client, state);
            fn rank(s: CoverageState) -> u8 {
                match s {
                    CoverageState::Sent => 0, CoverageState::Deleted => 1,
                    CoverageState::Held => 2, CoverageState::Waiting => 3, CoverageState::Retry => 4,
                }
            }
            if rank(state) > rank(overall) { overall = state; }
        }
    }
    count_coverage(&mut result.overall, overall);
}

fn overall_counts_on(
    conn: &r2d2_sqlite::rusqlite::Connection,
    targets: &Targets,
) -> Result<OverallHydrus> {
    let mut result = OverallHydrus {
        overall: ClientCounts::default(),
        clients: targets.clients.iter().map(|c| ClientCounts {
            client_id: c.id.clone(), ..Default::default()
        }).collect(),
        unhashed: 0,
    };
    if result.clients.is_empty() { return Ok(result); }
    let ids = serde_json::to_string(&targets.clients.iter().map(|c| &c.id).collect::<Vec<_>>())?;
    let mut stmt = conn.prepare_cached(OVERALL_HASH_ROWS)?;
    let mut rows = stmt.query([ids])?;
    // Rows for one normalized hash are contiguous: bounded aggregation
    // memory, independent of library size or number of Booru links.
    let mut hash = None::<String>;
    let mut states = HashMap::new();
    let mut last_unhashed = None;
    while let Some(r) = rows.next()? {
        let id: i64 = r.get(0)?;
        let site: String = r.get(1)?;
        let service: String = r.get(2)?;
        let creator: String = r.get(3)?;
        let post: String = r.get(4)?;
        let sha: Option<String> = r.get(5)?;
        let client: String = r.get(6)?;
        if !targets.ids(&site, &service, &creator, &post).contains(&client) { continue; }
        let Some(sha) = sha.filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit())) else {
            if last_unhashed != Some(id) {
                result.unhashed += 1;
                last_unhashed = Some(id);
            }
            continue;
        };
        if hash.as_ref() != Some(&sha) {
            flush_hash(&mut result, &mut states);
            hash = Some(sha);
        }
        let sync: Option<String> = r.get(7)?;
        let membership: Option<String> = r.get(8)?;
        let state = coverage_state(sync.as_deref(), membership.as_deref());
        states.entry(client).and_modify(|s: &mut CoverageState| *s = (*s).max(state)).or_insert(state);
    }
    flush_hash(&mut result, &mut states);
    Ok(result)
}

pub fn overall_overview(core: &Core) -> Result<OverallHydrus> {
    let targets = Targets::load(core);
    let conn = core.db.conn()?;
    overall_counts_on(&conn, &targets)
}

fn booru_counts_on(
    conn: &r2d2_sqlite::rusqlite::Connection,
    targets: &Targets,
) -> Result<BTreeMap<String, Vec<ClientCounts>>> {
    let mut out: BTreeMap<String, Vec<ClientCounts>> = BTreeMap::new();
    let mut library = conn.prepare_cached(BOORU_LIBRARY_MATCHES)?;
    let mut hydrus = conn.prepare_cached(BOORU_HYDRUS_MATCHES)?;
    for c in &targets.clients {
        // Unknown-hash legacy records retain their own identity until hashed.
        let mut files: HashMap<(String, String), CoverageState> = HashMap::new();
        let mut rows = library.query([&c.id])?;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let site: String = r.get(1)?;
            let service: String = r.get(2)?;
            let creator: String = r.get(3)?;
            let post: String = r.get(4)?;
            if !targets.ids(&site, &service, &creator, &post).contains(&c.id) { continue; }
            let sha: Option<String> = r.get(5)?;
            let board: Option<String> = r.get(6)?;
            let board = board.or_else(|| crate::boorus::parse_queue_post_id(&post)
                .map(|(b, _)| b.key().to_owned()));
            let Some(board) = board else { continue };
            let key = sha.filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
                .unwrap_or_else(|| format!("library:{id}"));
            let sync: Option<String> = r.get(7)?;
            let membership: Option<String> = r.get(8)?;
            let state = coverage_state(sync.as_deref(), membership.as_deref());
            files.entry((board, key)).and_modify(|s| *s = (*s).max(state)).or_insert(state);
        }
        let mut rows = hydrus.query([&c.id])?;
        while let Some(r) = rows.next()? {
            let sha: String = r.get(0)?;
            let board: String = r.get(1)?;
            if sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                // A known present hash on this client is stronger evidence
                // than an old delivery state for one of its aliases.
                files.insert((board, sha.to_ascii_lowercase()), CoverageState::Sent);
            }
        }
        let mut boards: BTreeMap<String, ClientCounts> = BTreeMap::new();
        for ((board, _), state) in files {
            let counts = boards.entry(board).or_insert_with(|| ClientCounts {
                client_id: c.id.clone(), ..Default::default()
            });
            count_coverage(counts, state);
        }
        for (board, counts) in boards {
            out.entry(board).or_default().push(counts);
        }
    }
    Ok(out)
}

pub fn booru_overview(core: &Core) -> Result<Vec<BooruHydrus>> {
    let targets = Targets::load(core);
    let conn = core.db.conn()?;
    let mut counts = booru_counts_on(&conn, &targets)?;
    for board in core.settings().boorus.active() {
        counts.entry(board.key().to_owned()).or_default();
    }
    let mut out: Vec<_> = counts.into_iter().map(|(booru, counts)| BooruHydrus {
        label: crate::boorus::Booru::parse(&booru)
            .map(|b| b.label().to_owned()).unwrap_or_else(|| booru.clone()),
        booru, counts,
    }).collect();
    out.sort_by_cached_key(|r| r.label.to_lowercase());
    Ok(out)
}

const IMPORT_PAUSE_KEY: &str = "hydrus_import_paused";

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PriorityCreator {
    pub site: String,
    pub service: String,
    pub creator_id: String,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncControls {
    pub paused: bool,
    pub priorities: Vec<PriorityCreator>,
    pub booru_priorities: Vec<String>,
}

pub(crate) fn imports_paused(core: &Core) -> Result<bool> {
    Ok(core.db.get_setting(IMPORT_PAUSE_KEY)?.as_deref() == Some("1"))
}

pub fn set_import_paused(core: &Core, paused: bool) -> Result<()> {
    core.db.set_setting(IMPORT_PAUSE_KEY, if paused { "1" } else { "0" })?;
    core.hydrus.push_wake.notify_one();
    Ok(())
}

pub fn sync_controls(core: &Core) -> Result<SyncControls> {
    let paused = imports_paused(core)?;
    let conn = core.db.conn()?;
    let mut stmt = conn.prepare_cached(
        "SELECT site, service, creator_id FROM hydrus_creator_priorities ORDER BY site, service, creator_id",
    )?;
    let priorities = stmt.query_map([], |r| Ok(PriorityCreator {
        site: r.get(0)?, service: r.get(1)?, creator_id: r.get(2)?,
    }))?.collect::<std::result::Result<Vec<_>, _>>()?;
    let mut boards = conn.prepare_cached("SELECT booru FROM hydrus_booru_priorities ORDER BY booru")?;
    let booru_priorities = boards.query_map([], |r| r.get(0))?.collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(SyncControls { paused, priorities, booru_priorities })
}

/// Priority follows the creator's linked site identities, just like routing.
pub fn set_creator_priority(core: &Core, site: SiteId, service: &str, creator_id: &str, priority: bool) -> Result<()> {
    let group = core.creator_group(site, service, creator_id)?;
    let mut conn = core.db.conn()?;
    let tx = conn.transaction()?;
    for (site, id) in group {
        tx.execute(if priority {
            "INSERT OR IGNORE INTO hydrus_creator_priorities(site,service,creator_id) VALUES(?1,?2,?3)"
        } else {
            "DELETE FROM hydrus_creator_priorities WHERE site=?1 AND service=?2 AND creator_id=?3"
        }, params![site.as_str(), service, id])?;
    }
    tx.commit()?;
    core.hydrus.push_wake.notify_one();
    Ok(())
}

/// Site priority applies only to already known local library records.
pub fn set_booru_priority(core: &Core, booru: crate::boorus::Booru, priority: bool) -> Result<()> {
    core.db.conn()?.execute(if priority {
        "INSERT OR IGNORE INTO hydrus_booru_priorities(booru) VALUES(?1)"
    } else {
        "DELETE FROM hydrus_booru_priorities WHERE booru=?1"
    }, [booru.key()])?;
    core.hydrus.push_wake.notify_one();
    Ok(())
}

/// A post's metadata changed (title, tags, text, dates, an earlier
/// version found): its files that were sent get their tags, notes and
/// dates again. Tags and notes the user added in Hydrus are kept, since
/// nothing is removed there.
pub fn post_changed(core: &Core, p: &Post) {
    let Ok(conn) = core.db.conn() else { return };
    let n = conn
        .execute(
            "UPDATE hydrus_sync SET meta_version = 0
             WHERE state = 'done' AND library_id IN (
               SELECT id FROM library_files
               WHERE site = ?1 AND service = ?2 AND creator_id = ?3 AND post_id = ?4)",
            params![p.site.as_str(), p.service, p.creator_id, p.id],
        )
        .unwrap_or(0);
    if n > 0 {
        core.hydrus.push_wake.notify_one();
    }
}

/// After a change to where files go: files passed over for a client are
/// looked at again.
pub fn targets_changed(core: &Core) {
    if let Ok(conn) = core.db.conn() {
        let _ = conn.execute("DELETE FROM hydrus_sync WHERE state = 'other'", []);
    }
    core.hydrus.push_wake.notify_one();
}

/// Before a download: whether the Hydrus clients it goes to have the file
/// already (`Error::InHydrus`) or the user deleted it there
/// (`Error::DeletedInHydrus`, when that means "skip"). Uses what is known
/// from earlier lookups, and asks clients that are online. A client that
/// can't be asked doesn't hold the download up.
#[allow(clippy::too_many_arguments)]
pub async fn precheck(
    core: &Core,
    site: &str,
    service: &str,
    creator_id: &str,
    post_id: &str,
    sha256: Option<&str>,
    md5: Option<&str>,
    url: Option<&str>,
) -> Option<Error> {
    let sha256 = sha256
        .filter(|h| h.len() == 64)
        .map(str::to_ascii_lowercase);
    let md5 = md5.filter(|h| h.len() == 32).map(str::to_ascii_lowercase);
    let url = url.filter(|u| (u.starts_with("https://") || u.starts_with("http://"))
        && crate::external::detect(u) != Some(crate::external::Host::Filen));
    if sha256.is_none() && md5.is_none() && url.is_none() {
        return None;
    }
    let mut targets = targets_for(core, site, service, creator_id, post_id);
    // No client receives this file: with "check every client" on, any
    // enabled client that has it is enough.
    let any = targets.is_empty() && core.settings().hydrus.check_all_clients;
    if any {
        targets = core.settings().hydrus.clients.into_iter().filter(|c| c.enabled).collect();
    }
    if targets.is_empty() {
        return None;
    }
    if sha256.is_none() && md5.is_none() {
        return precheck_url(core, &targets, url?, any).await;
    }
    // An archive whose images and videos Hydrus has (from another post).
    if let Some(h) = sha256.as_deref() {
        let ids: Vec<String> = targets.iter().map(|c| c.id.clone()).collect();
        if archive_in_hydrus(core, h, &ids) {
            return Some(Error::InHydrus(h.to_string()));
        }
    }
    let mut found: Vec<(&'static str, String, String)> = Vec::new(); // (state, sha, client)
    for c in &targets {
        let cached = sha256.as_deref().and_then(|h| known_state(core, &c.id, h));
        let state = match cached {
            Some(s) if s.0 != "absent" => Some(s),
            _ if core.hydrus.is_online(&c.id) => {
                let Ok(api) = Api::for_core(core, c) else { return None };
                let r = match (&sha256, &md5) {
                    (Some(h), _) => api.file_states(std::slice::from_ref(h)).await,
                    (None, Some(m)) => api.file_states_md5(std::slice::from_ref(m)).await,
                    _ => return None,
                };
                let states = match r {
                    Ok(s) => s,
                    Err(_) if any => continue,
                    Err(_) => return None,
                };
                let _ = record_states(core, &c.id, &states);
                states
                    .into_iter()
                    .find(|s| s.hash.len() == 64)
                    .map(|s| (s.state, s.hash))
            }
            _ => None,
        };
        match state {
            Some((st, h)) if st != "absent" => found.push((st, h, c.name.clone())),
            _ if any => {}
            // One target lacks it: it has to be downloaded.
            _ => return None,
        }
    }
    verdict(core, found, any)
}

/// What the clients' answers mean: in Hydrus (every target has it, or with
/// `any` one client does), deleted there, or to be downloaded.
fn verdict(core: &Core, found: Vec<(&'static str, String, String)>, any: bool) -> Option<Error> {
    if any {
        if let Some(f) = found.iter().find(|f| f.0 == "present") {
            return Some(Error::InHydrus(f.1.clone()));
        }
    }
    let sha = found.first()?.1.clone();
    if found.iter().all(|f| f.0 == "present") {
        return Some(Error::InHydrus(sha));
    }
    if core.settings().hydrus.skip_deleted {
        if let Some(f) = found.iter().find(|f| f.0 != "present") {
            return Some(Error::DeletedInHydrus(sha, f.2.clone()));
        }
    }
    None
}

/// No hash known (a file on another host): whether Hydrus has a file from
/// this URL, as its own downloaders or The Argonaut told it.
async fn precheck_url(core: &Core, targets: &[HydrusClient], url: &str, any: bool) -> Option<Error> {
    let mut found: Vec<(&'static str, String, String)> = Vec::new();
    for c in targets {
        if !core.hydrus.is_online(&c.id) {
            if any {
                continue;
            }
            return None;
        }
        let api = Api::for_core(core, c).ok()?;
        let Ok(files) = api.url_files(url).await else {
            if any {
                continue;
            }
            return None;
        };
        let hit = files
            .iter()
            .find(|(st, _)| *st == 1 || *st == 2)
            .map(|(_, h)| ("present", h.clone()))
            .or_else(|| {
                files
                    .iter()
                    .find(|(st, _)| *st == 3)
                    .map(|(_, h)| ("deleted", h.clone()))
            });
        match hit {
            Some((st, h)) => {
                let _ = record_states(
                    core,
                    &c.id,
                    &[FileState {
                        hash: h.clone(),
                        state: st,
                        ext: None,
                        inbox: None,
                    }],
                );
                found.push((st, h, c.name.clone()));
            }
            None if any => {}
            None => return None,
        }
    }
    verdict(core, found, any)
}

fn known_state(core: &Core, client_id: &str, sha: &str) -> Option<(&'static str, String)> {
    let st: String = core
        .db
        .conn()
        .ok()?
        .query_row(
            "SELECT state FROM hydrus_files WHERE client_id = ?1 AND sha256 = ?2",
            params![client_id, sha],
            |r| r.get(0),
        )
        .ok()?;
    let st = match st.as_str() {
        "present" => "present",
        "trashed" => "trashed",
        "deleted" => "deleted",
        _ => "absent",
    };
    Some((st, sha.to_string()))
}

#[derive(Debug, Clone)]
struct Row {
    id: i64,
    site: String,
    service: String,
    creator_id: String,
    post_id: String,
    url: String,
    dest: String,
    name: String,
    sha256: Option<String>,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

const SEND_CANDIDATES: &str = "FROM library_files l
    LEFT JOIN hydrus_sync s ON s.client_id = ?1 AND s.library_id = l.id
    WHERE l.quality IS NULL
      AND (s.library_id IS NULL
           OR (s.state = 'retry' AND s.next_attempt_at <= ?2)
           OR (s.state = 'done' AND s.meta_version < ?3))";

// Same match rules as the coverage view. Separate hash probes use the
// Booru SHA/MD5 indexes; no scan of the remote-only catalog.
const PRIORITY_BOORU_MATCH: &str = "
      AND (EXISTS (SELECT 1 FROM hydrus_booru_priorities p
                   WHERE substr(l.post_id,1,length(p.booru)+7)='booru-'||p.booru||'-'
                     AND instr(substr(l.post_id,length(p.booru)+8),'-')=0)
        OR (length(l.sha256)=64 AND EXISTS (
              SELECT 1 FROM booru_posts b JOIN hydrus_booru_priorities p ON p.booru=b.booru
              WHERE b.sha256=lower(l.sha256)))
        OR (length(l.sha256)=64 AND length(l.md5)=32 AND EXISTS (
              SELECT 1 FROM booru_posts b JOIN hydrus_booru_priorities p ON p.booru=b.booru
              WHERE b.md5=lower(l.md5)
                AND (b.sha256 IS NULL OR b.sha256=lower(l.sha256))
                AND (b.md5_ok IS NULL OR b.md5_ok IN (1,'1')))))";

fn send_plan(core: &Core, targets: &Targets, client_id: &str) -> Result<u64> {
    let conn = core.db.conn()?;
    let candidates = SEND_CANDIDATES.replace("(s.state = 'retry' AND s.next_attempt_at <= ?2)", "s.state = 'retry'");
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT l.site, l.service, l.creator_id, l.post_id {candidates}"
    ))?;
    let mut rows = stmt.query(params![client_id, now(), META_VERSION])?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        let site: String = row.get(0)?;
        let service: String = row.get(1)?;
        let creator: String = row.get(2)?;
        let post: String = row.get(3)?;
        if targets.ids(&site, &service, &creator, &post).iter().any(|id| id == client_id) {
            count += 1;
        }
    }
    Ok(count)
}

/// Library files waiting for a client: never sent, due for another try,
/// or sent with an older mapping. Lower-quality stand-ins wait for the
/// original. Files that go to other clients are marked so they're passed
/// over until the picks change.
fn pending(core: &Core, targets: &Targets, client_id: &str, limit: usize) -> Result<Vec<Row>> {
    const PAGE: i64 = 500;
    let mut out = Vec::new();
    loop {
        let (rows, priority_page) = {
            let conn = core.db.conn()?;
            let query = |candidates: &str| -> Result<Vec<Row>> {
                let mut st = conn.prepare_cached(&format!(
                    "SELECT l.id, l.site, l.service, l.creator_id, l.post_id, l.url, l.dest, l.name, l.sha256
                     {candidates} ORDER BY l.id LIMIT ?4"
                ))?;
                let rows = st.query_map(params![client_id, now(), META_VERSION, PAGE], |r| {
                    Ok(Row {
                        id: r.get(0)?,
                        site: r.get(1)?,
                        service: r.get(2)?,
                        creator_id: r.get(3)?,
                        post_id: r.get(4)?,
                        url: r.get(5)?,
                        dest: r.get(6)?,
                        name: r.get(7)?,
                        sha256: r.get(8)?,
                    })
                })?.collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(rows)
            };
            // Drive this query from the small priority table and existing
            // library creator index; never sort every ordinary library row.
            let priority_candidates = SEND_CANDIDATES.replace("FROM library_files l",
                "FROM hydrus_creator_priorities p CROSS JOIN library_files l ON
                  l.site=p.site AND l.service=p.service AND l.creator_id=p.creator_id");
            let mut priority = query(&priority_candidates)?;
            if priority.is_empty() && conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM hydrus_booru_priorities)", [], |r| r.get::<_, bool>(0)
            )? {
                priority = query(&format!("{SEND_CANDIDATES}{PRIORITY_BOORU_MATCH}"))?;
            }
            if priority.is_empty() {
                (query(SEND_CANDIDATES)?, false)
            } else {
                // Separate batches keep ordinary archives from jumping ahead
                // of high-priority loose files during round's archive pass.
                (priority, true)
            }
        };
        let full_page = rows.len() as i64 == PAGE;
        let mut others = Vec::new();
        for r in rows {
            let goes_here = targets
                .ids(&r.site, &r.service, &r.creator_id, &r.post_id)
                .iter()
                .any(|id| id == client_id);
            if !goes_here {
                others.push(r.id);
            } else if out.len() < limit {
                out.push(r);
            }
        }
        if !others.is_empty() {
            let mut conn = core.db.conn()?;
            let tx = conn.transaction()?;
            for id in &others {
                tx.execute(
                    "INSERT INTO hydrus_sync (client_id, library_id, state, meta_version, attempts, next_attempt_at, error, updated_at)
                     VALUES (?1, ?2, 'other', 0, 0, 0, NULL, ?3)
                     ON CONFLICT(client_id, library_id) DO UPDATE SET state = 'other', updated_at = excluded.updated_at",
                    params![client_id, id, now()],
                )?;
            }
            tx.commit()?;
        }
        // Keep looking while this page was all for other clients.
        if priority_page {
            if !out.is_empty() {
                return Ok(out);
            }
            // A priority page routed entirely elsewhere has been marked
            // 'other'; look again, including the ordinary queue.
            continue;
        }
        if out.len() >= limit || others.is_empty() || !full_page {
            return Ok(out);
        }
    }
}

/// `(waiting, synced)` for a client.
fn counts(core: &Core, client_id: &str) -> Result<(i64, i64)> {
    let conn = core.db.conn()?;
    let waiting: i64 = conn.query_row(
        "SELECT COUNT(*) FROM library_files l
         LEFT JOIN hydrus_sync s ON s.client_id = ?1 AND s.library_id = l.id
         WHERE l.quality IS NULL
           AND (s.library_id IS NULL OR s.state = 'retry'
                OR (s.state = 'done' AND s.meta_version < ?2))",
        params![client_id, META_VERSION],
        |r| r.get(0),
    )?;
    let synced: i64 = conn.query_row(
        "SELECT COUNT(*) FROM hydrus_sync WHERE client_id = ?1 AND state = 'done'",
        [client_id],
        |r| r.get(0),
    )?;
    Ok((waiting, synced))
}

fn mark(core: &Core, client_id: &str, id: i64, state: &str, error: Option<&str>) -> Result<()> {
    let meta = if state == "done" { META_VERSION } else { 0 };
    core.db.conn()?.execute(
        "INSERT INTO hydrus_sync (client_id, library_id, state, meta_version, attempts, next_attempt_at, error, updated_at)
         VALUES (?1, ?2, ?3, ?4, 0, 0, ?5, ?6)
         ON CONFLICT(client_id, library_id) DO UPDATE SET state = excluded.state,
           meta_version = excluded.meta_version, attempts = 0, next_attempt_at = 0,
           error = excluded.error, updated_at = excluded.updated_at",
        params![client_id, id, state, meta, error, now()],
    )?;
    Ok(())
}

const IMPORT_RETRY: &str = "Import check failed: ";
const IMPORT_INTEGRITY: &str = "Import integrity failure: ";
const IMPORT_ATTEMPTS: i64 = 3;
pub(crate) const VERIFIED_IMPORT: &str = "Hydrus API confirms the expected SHA-256; mapped destination bytes verified";
const UNMAPPED_IMPORT: &str = "Hydrus API confirms the expected SHA-256; destination not verified (no local shard mapping)";

/// Existing per-item cooldown for transient errors. Stop repeatedly sending
/// the same file after bounded import failures; explicit Resend clears it.
fn retry_later(core: &Core, client_id: &str, id: i64, error: &str) -> Result<Option<&'static str>> {
    if error.starts_with(IMPORT_INTEGRITY) {
        mark(core, client_id, id, "skipped", Some(error))?;
        return Ok(Some("skipped"));
    }
    let conn = core.db.conn()?;
    let (previous, previous_error): (i64, Option<String>) = conn
        .query_row(
            "SELECT attempts, error FROM hydrus_sync WHERE client_id = ?1 AND library_id = ?2",
            params![client_id, id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional()?.unwrap_or_default();
    let import_failure = error.starts_with(IMPORT_RETRY);
    let attempts = if import_failure && !previous_error.as_deref().is_some_and(|e| e.starts_with(IMPORT_RETRY)) {
        1
    } else {
        previous.saturating_add(1)
    };
    if import_failure && attempts >= IMPORT_ATTEMPTS {
        conn.execute(
            "UPDATE hydrus_sync SET state='skipped', attempts=?3, next_attempt_at=0, error=?4, updated_at=?5
             WHERE client_id=?1 AND library_id=?2",
            params![client_id, id, attempts, format!("{error}; held after {attempts} attempts. Retry this file after fixing the issue."), now()],
        )?;
        return Ok(Some("skipped"));
    }
    let wait = (60i64.saturating_mul(attempts).saturating_mul(attempts)).min(6 * 3600);
    conn.execute(
        "INSERT INTO hydrus_sync (client_id, library_id, state, attempts, next_attempt_at, error, updated_at)
         VALUES (?1, ?2, 'retry', ?3, ?4, ?5, ?6)
         ON CONFLICT(client_id, library_id) DO UPDATE SET state = 'retry', attempts = excluded.attempts,
           next_attempt_at = excluded.next_attempt_at, error = excluded.error, updated_at = excluded.updated_at",
        params![client_id, id, attempts, now() + wait, error, now()],
    )?;
    Ok(None)
}

const FAILURE_PAGE_SIZE: i64 = 100;

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportFailure {
    library_id: i64,
    name: String,
    source_path: String,
    sha256: Option<String>,
    mapped_folder: Option<String>,
    state: String,
    attempts: i64,
    next_attempt_at: i64,
    updated_at: i64,
    error: String,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportFailures {
    rows: Vec<ImportFailure>,
    has_more: bool,
}

/// Read only the persisted failure rows. No API calls, file reads or NAS
/// directory scans: even an offline mapped folder is safe to show.
pub fn import_failures(core: &Core, client_id: &str, offset: i64) -> Result<ImportFailures> {
    let conn = core.db.conn()?;
    let mut stmt = conn.prepare_cached(
        "SELECT s.library_id, l.name, l.dest, l.sha256,
            (SELECT f.dir FROM hydrus_folders f WHERE f.client_id=s.client_id
             AND length(l.sha256)=64 AND f.prefix IN (lower(substr(l.sha256,1,2)),lower(substr(l.sha256,1,3)))
             ORDER BY f.prefix DESC LIMIT 1),
            s.state, s.attempts, s.next_attempt_at, s.updated_at, s.error
         FROM hydrus_sync s JOIN library_files l ON l.id=s.library_id
         WHERE s.client_id=?1 AND s.state IN ('retry','skipped') AND s.error IS NOT NULL
         ORDER BY s.updated_at DESC, s.library_id DESC LIMIT ?2 OFFSET ?3"
    )?;
    let mut rows = stmt.query_map(params![client_id, FAILURE_PAGE_SIZE + 1, offset.max(0)], |r| {
        Ok(ImportFailure {
            library_id: r.get(0)?, name: r.get(1)?, source_path: r.get(2)?, sha256: r.get(3)?,
            mapped_folder: r.get(4)?, state: r.get(5)?, attempts: r.get(6)?,
            next_attempt_at: r.get(7)?, updated_at: r.get(8)?, error: r.get(9)?,
        })
    })?.collect::<std::result::Result<Vec<_>, _>>()?;
    let has_more = rows.len() as i64 > FAILURE_PAGE_SIZE;
    rows.truncate(FAILURE_PAGE_SIZE as usize);
    Ok(ImportFailures { rows, has_more })
}

/// Re-send ordinary rows without clearing held failures or their cooldown.
pub fn resend_other_files(core: &Core, client_id: &str) -> Result<()> {
    core.db.conn()?.execute(
        "DELETE FROM hydrus_sync WHERE client_id=?1 AND NOT (state IN ('retry','skipped') AND error IS NOT NULL)",
        [client_id],
    )?;
    core.hydrus.push_wake.notify_one();
    Ok(())
}

/// Re-arm exactly one failed row; keep its error until the next attempt
/// settles and keep it in 'retry' so destination verification still runs
/// when Hydrus already knows the file. The normal sender respects routing,
/// enabled clients, network pause, and all integrity/cleanup safeguards.
pub fn retry_import(core: &Core, client_id: &str, library_id: i64) -> Result<bool> {
    let changed = core.db.conn()?.execute(
        "UPDATE hydrus_sync SET state='retry', attempts=0, next_attempt_at=0
         WHERE client_id=?1 AND library_id=?2 AND state IN ('retry','skipped') AND error IS NOT NULL
           AND EXISTS (SELECT 1 FROM library_files WHERE id=?2)",
        params![client_id, library_id],
    )? > 0;
    if changed {
        core.hydrus.push_wake.notify_one();
    }
    Ok(changed)
}

pub(crate) fn record_states(core: &Core, client_id: &str, states: &[FileState]) -> Result<()> {
    let conn = core.db.conn()?;
    let t = now();
    // Lookups by MD5 name unknown files by that MD5: only SHA-256 keys.
    for s in states.iter().filter(|s| s.hash.len() == 64) {
        conn.execute(
            "INSERT INTO hydrus_files (client_id, sha256, state, ext, checked_at) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(client_id, sha256) DO UPDATE SET state = excluded.state,
               ext = COALESCE(excluded.ext, ext), checked_at = excluded.checked_at",
            params![client_id, s.hash, s.state, s.ext, t],
        )?;
    }
    Ok(())
}

/// Refresh known states after importing. The API lookup is best-effort;
/// if it succeeds, surface errors recording the result locally.
async fn refresh_import_states(core: &Core, api: &Api, client_id: &str, imported: &[String]) -> Result<()> {
    if !imported.is_empty() {
        if let Ok(states) = api.file_states(imported).await {
            record_states(core, client_id, &states)?;
        }
    }
    Ok(())
}

/// Archives aren't sent as they are (the media inside is) nor cleaned up.
pub(crate) fn is_archive(path: &str) -> bool {
    ARCHIVE_EXTS.contains(&ext_of(path).as_str()) || crate::extract::is_archive(Path::new(path))
}

fn ext_of(name: &str) -> String {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// Hydrus can read The Argonaut's files itself when it runs on this computer.
fn is_local(url: &str) -> bool {
    url::Url::parse(url)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| h.trim_matches(['[', ']']).to_ascii_lowercase())
        })
        .is_some_and(|h| h == "localhost" || h == "::1" || h.starts_with("127."))
}

// ---- the mapping ----------------------------------------------------------------

/// Tags as Hydrus stores them: lower case, single spaces, no leading `-`
/// (which Hydrus reads as "not").
fn clean_tag(t: &str) -> Option<String> {
    let t = t
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let t = t.trim_start_matches('-').trim().to_string();
    // "title: x" -> "title:x"
    let t = match t.split_once(':') {
        Some((ns, rest)) => format!("{}:{}", ns.trim(), rest.trim()),
        None => t,
    };
    // A tag can't start with ':' or be only a namespace.
    if t.is_empty() || t.starts_with(':') || t.ends_with(':') {
        return None;
    }
    Some(t.chars().take(1024).collect())
}

/// A page number written in a file name: "033.jpg", "page 33", "pg_33",
/// "comic - page33". Never from the file's place in the post, since comics
/// come out in parts (the first file of a post can be page 33).
pub fn page_from_name(name: &str) -> Option<u32> {
    let stem = Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim();
    if !stem.is_empty() && stem.len() <= 4 && stem.chars().all(|c| c.is_ascii_digit()) {
        return stem.parse().ok().filter(|n| *n > 0);
    }
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(r"(?i)(?:^|[^a-z])(?:page|pg)[\s_.\-#]*0*(\d{1,4})(?:$|[^0-9])").unwrap()
    });
    re.captures(stem)
        .and_then(|c| c[1].parse().ok())
        .filter(|n| *n > 0)
}

/// The post on the service it was first published on, where the address
/// can be built from the ids.
pub fn original_post_url(service: &str, creator_id: &str, post_id: &str) -> Option<String> {
    if post_id.starts_with(DM_PREFIX) {
        return None;
    }
    let u = match service {
        "patreon" => format!("https://www.patreon.com/posts/{post_id}"),
        "fanbox" => format!("https://www.pixiv.net/fanbox/creator/{creator_id}/post/{post_id}"),
        "fantia" => format!("https://fantia.jp/posts/{post_id}"),
        "subscribestar" => format!("https://subscribestar.adult/posts/{post_id}"),
        "gumroad" => format!("https://gumroad.com/l/{post_id}"),
        "boosty" => format!("https://boosty.to/{creator_id}/posts/{post_id}"),
        "afdian" => format!("https://afdian.com/p/{post_id}"),
        "dlsite" => format!("https://www.dlsite.com/home/work/=/product_id/{post_id}.html"),
        "fansly" => format!("https://fansly.com/post/{post_id}"),
        "onlyfans" => format!("https://onlyfans.com/{post_id}/{creator_id}"),
        _ => return None,
    };
    Some(u)
}

/// Tags for a file, following the PTR tag guidelines and the Kemono &
/// Coomer Hydrus downloader:
/// - `<service> id:<creator id>` (e.g. `patreon id:43543630`), the stable
///   creator tag; names come from siblings to `creator:`
/// - `creator:<name>`
/// - `title:<post title>`
/// - the post's own tags, unnamespaced
/// - `filename:<name without extension>`
/// - `page:<n>` when the file name gives one
#[cfg(test)]
pub fn tags_for(
    service: &str,
    creator_id: &str,
    creator_name: Option<&str>,
    post: Option<&Post>,
    file_name: &str,
) -> Vec<String> {
    kinded_tags(service, creator_id, creator_name, post, file_name)
        .into_iter()
        .map(|(_, t)| t)
        .collect()
}

/// Ignore known machine-generated storage names, not merely long or
/// numbered artwork. Do not change the filename in the library itself.
fn descriptive_filename(stem: &str) -> bool {
    let lower = stem.trim().to_ascii_lowercase();
    let digest = |s: &str| matches!(s.len(), 32 | 40 | 64)
        && s.bytes().all(|b| b.is_ascii_hexdigit());
    if digest(&lower) {
        return false;
    }
    // A UUID is a storage identifier, not a descriptive name.
    if lower.len() == 36 {
        let uuid = lower.split('-').collect::<Vec<_>>();
        if uuid.len() == 5 && uuid.iter().zip([8, 4, 4, 4, 12]).all(|(part, len)|
            part.len() == len && part.bytes().all(|b| b.is_ascii_hexdigit())) {
            return false;
        }
    }
    // Common image CDN name: 1242x2208_<complete digest>.
    if let Some((size, hash)) = lower.split_once('_') {
        if let Some((w, h)) = size.split_once('x') {
            let dimension = |n: &str| (1..=5).contains(&n.len())
                && n.bytes().all(|b| b.is_ascii_digit());
            if dimension(w) && dimension(h) && digest(hash) {
                return false;
            }
        }
    }
    // Provider-generated video name: a long numeric-leading compact ID
    // followed by "_source". A normal title ending in "_source" stays.
    if let Some(id) = lower.strip_suffix("_source") {
        if (20..=28).contains(&id.len())
            && id.as_bytes().first().is_some_and(|b| b.is_ascii_digit())
            && id.bytes().all(|b| b.is_ascii_alphanumeric())
            && id.bytes().filter(|b| b.is_ascii_digit()).count() >= 3
            && id.bytes().filter(|b| b.is_ascii_alphabetic()).count() >= 6 {
            return false;
        }
    }
    !lower.is_empty()
}

/// `tags_for`, each with its kind (`crate::hydrus::TAG_KINDS`).
pub fn kinded_tags(
    service: &str,
    creator_id: &str,
    creator_name: Option<&str>,
    post: Option<&Post>,
    file_name: &str,
) -> Vec<(&'static str, String)> {
    let mut out: Vec<(&'static str, String)> = Vec::new();
    let mut add = |kind: &'static str, t: String| {
        if let Some(t) = clean_tag(&t) {
            if !out.iter().any(|x| x.1 == t) {
                out.push((kind, t));
            }
        }
    };
    add("creator id", format!("{service} id:{creator_id}"));
    if let Some(name) = creator_name.filter(|n| !n.trim().is_empty() && *n != creator_id) {
        add("creator", format!("creator:{name}"));
    }
    if let Some(p) = post {
        if !p.title.trim().is_empty() {
            add("title", format!("title:{}", p.title));
        }
        for t in &p.tags {
            // A site tag that looks namespaced ("art:x") stays as the site
            // wrote it, without becoming a Hydrus namespace.
            add("post tags", t.replace(':', " "));
        }
    }
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(file_name);
    if descriptive_filename(stem) {
        add("filename", format!("filename:{stem}"));
    }
    if let Some(n) = page_from_name(file_name) {
        add("page", format!("page:{n}"));
    }
    out
}

/// A tag in the namespace the user chose for its kind: `title:x` ->
/// `name:x`, `archive path:x` -> `zip path:x`.
fn renamed(kind: &crate::hydrus::TagKind, tag: &str, ns: &str) -> String {
    let usual = kind.namespace;
    if usual.is_empty() || ns == usual {
        return tag.to_string();
    }
    if let Some(rest) = tag.strip_prefix(usual) {
        if rest.starts_with(':') || rest.starts_with(' ') {
            return format!("{ns}{rest}");
        }
    }
    tag.to_string()
}

/// Which tag services each tag goes to for a client, by its kind's rule:
/// the client's (or the creator's) tag service unless the rule says
/// otherwise. Kinds that aren't objective never go to a tag repository,
/// whatever the rules say, nor to a service not known to be local.
/// Known writable tag services only. The built-in local tag key is the
/// safe default while the client has not reported a service list.
fn tag_repository(key: &str, known: &[crate::hydrus::HydrusService]) -> Option<bool> {
    match known.iter().find(|service| service.key == key) {
        Some(service) if service.kind == 5 && service.tag_service && !service.tag_repository => Some(false),
        Some(service) if service.kind == 0 && service.tag_service && service.tag_repository => Some(true),
        None if known.is_empty() && key == MY_TAGS => Some(false),
        _ => None,
    }
}

/// User-defined rules may also produce reserved credential namespaces. Never
/// pend those to a repository, regardless of the kind or renamed namespace.
fn private_tag_namespace(tag: &str) -> bool {
    let namespace = tag.split_once(':').map(|(ns, _)| ns.trim()).unwrap_or("");
    matches!(namespace, "password" | "password hex" | "credential" | "credentials" | "api key" | "access key" | "access token" | "token" | "secret" | "private key" | "session cookie")
}

fn route_tags(
    c: &HydrusClient,
    known: &[crate::hydrus::HydrusService],
    default_service: &str,
    tags: &[(&'static str, String)],
) -> (std::collections::BTreeMap<String, Vec<String>>, bool) {
    let mut out: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    let mut unavailable = false;
    for (kind_id, tag) in tags {
        let Some(kind) = crate::hydrus::tag_kind(kind_id) else { continue };
        let rule = c.tag_rules.get(*kind_id);
        let public_mirror_password = *kind_id == "public mirror password";
        if public_mirror_password && !rule.is_some_and(|r| r.services.as_ref().is_some_and(|s| !s.is_empty())) { continue; }
        let tag = match rule.and_then(|r| r.namespace.as_deref()) {
            Some(ns) => renamed(kind, tag, ns),
            None => tag.clone(),
        };
        let Some(tag) = clean_tag(&tag) else { continue };
        let services: Vec<String> = match rule.and_then(|r| r.services.clone()) {
            Some(v) => v,
            None => vec![default_service.to_string()],
        };
        for s in services {
            match tag_repository(&s, known) {
                Some(false) if public_mirror_password => continue,
                Some(false) => {}
                Some(true) => {
                    // Only the dedicated, verified archive-specific source may
                    // produce a repository password tag. Other credential
                    // tags remain blocked, even when renamed or opted in.
                    let verified_password_tag = public_mirror_password && tag.strip_prefix("password hex:")
                        .is_some_and(|v| !v.is_empty() && v.len() % 2 == 0 && v.bytes().all(|b| b.is_ascii_hexdigit()));
                    if !kind.public || (private_tag_namespace(&tag) && !verified_password_tag)
                        || (public_mirror_password && !verified_password_tag) {
                        continue;
                    }
                    if kind.requires_public_opt_in && !rule.is_some_and(|r| {
                        r.services.is_some() && r.public_services.contains(&s)
                    }) {
                        continue;
                    }
                }
                None => {
                    unavailable = true;
                    continue;
                }
            }
            let list = out.entry(s).or_default();
            if !list.contains(&tag) {
                list.push(tag.clone());
            }
        }
    }
    (out, unavailable)
}

/// The tags of the kinds that can be taken back, as last sent.
fn sent_tags(core: &Core, client_id: &str, library_id: i64) -> Option<std::collections::BTreeMap<String, Vec<String>>> {
    let conn = core.db.conn().ok()?;
    conn.query_row(
        "SELECT tags FROM hydrus_sent_tags WHERE client_id = ?1 AND library_id = ?2",
        params![client_id, library_id],
        |r| r.get::<_, String>(0),
    )
    .ok()
    .and_then(|t| serde_json::from_str(&t).ok())
}

fn save_sent_tags(core: &Core, client_id: &str, library_id: i64, tags: &std::collections::BTreeMap<String, Vec<String>>) {
    let Ok(conn) = core.db.conn() else { return };
    let _ = conn.execute(
        "INSERT INTO hydrus_sent_tags (client_id, library_id, tags) VALUES (?1, ?2, ?3)
         ON CONFLICT(client_id, library_id) DO UPDATE SET tags = excluded.tags",
        params![client_id, library_id, serde_json::to_string(tags).unwrap_or_default()],
    );
}

/// Tags sent before and not now, on the services `local` allows (a public
/// tag repository is never edited).
fn taken_back(
    before: &std::collections::BTreeMap<String, Vec<String>>,
    now: &std::collections::BTreeMap<String, Vec<String>>,
    local: impl Fn(&str) -> bool,
) -> std::collections::BTreeMap<String, Vec<String>> {
    let mut out = std::collections::BTreeMap::new();
    for (svc, list) in before {
        if !local(svc) {
            continue;
        }
        let keep = now.get(svc);
        let gone: Vec<String> = list.iter().filter(|t| !keep.is_some_and(|k| k.contains(t))).cloned().collect();
        if !gone.is_empty() {
            out.insert(svc.clone(), gone);
        }
    }
    out
}

/// The post's text as a note, named after its service ("patreon post"),
/// and its embed as `embed description`.
fn notes_for(service: &str, post: Option<&Post>) -> serde_json::Map<String, Value> {
    let mut notes = serde_json::Map::new();
    if let Some(p) = post {
        let text = match p.html.as_deref().filter(|h| !h.trim().is_empty()) {
            Some(h) => crate::passwords::html_to_text(h),
            None => p.text.clone(),
        };
        let text = text.trim();
        if !text.is_empty() {
            notes.insert(format!("{service} post"), Value::String(text.to_string()));
        }
        // An embedded link (a video, a game page…): its title, text and
        // address, as the Kemono & Coomer downloader's `embed description`.
        if let Some(e) = &p.embed {
            let parts: Vec<&str> = [
                e.subject.as_deref(),
                e.description.as_deref(),
                Some(e.url.as_str()),
            ]
            .into_iter()
            .flatten()
            .map(str::trim)
            .filter(|x| !x.is_empty())
            .collect();
            // A bare address says nothing the URLs don't.
            let has_text = [&e.subject, &e.description]
                .iter()
                .any(|x| x.as_deref().is_some_and(|x| !x.trim().is_empty()));
            if has_text {
                notes.insert(
                    "embed description".into(),
                    Value::String(parts.join("\n\n")),
                );
            }
        }
    }
    notes
}

fn creator_name(core: &Core, row: &Row, post: Option<&Post>) -> Option<String> {
    if let Some(n) = post
        .and_then(|p| p.creator_name.clone())
        .filter(|n| !n.trim().is_empty())
    {
        return Some(n);
    }
    let conn = core.db.conn().ok()?;
    conn.query_row(
        "SELECT COALESCE(NULLIF(display_name, ''), name) FROM creators WHERE site = ?1 AND service = ?2 AND id = ?3",
        params![row.site, row.service, row.creator_id],
        |r| r.get::<_, String>(0),
    )
    .ok()
    .or_else(|| {
        conn.query_row(
            "SELECT name FROM subscriptions WHERE site = ?1 AND service = ?2 AND creator_id = ?3",
            params![row.site, row.service, row.creator_id],
            |r| r.get::<_, String>(0),
        )
        .ok()
    })
}

// ---- sending ------------------------------------------------------------------

/// Per-client state kept while the app runs.
#[derive(Default)]
struct Session {
    /// Hydrus refused `argonaut://` URLs: send the others only.
    no_app_links: bool,
    /// This Hydrus can't set modified times (too old for the API call).
    no_times: bool,
    /// This Hydrus (or its API key) can't set file relationships.
    no_relationships: bool,
    review: ReviewPages,
    send_progress: SendProgress,
    job: Option<Arc<crate::activity::Running>>,
}

/// A pass counts source queue items separately from actual files confirmed
/// in Hydrus (an archive may contain hundreds of files).
#[derive(Default)]
struct SendProgress {
    done: u64,
    total: u64,
    // Compact exact hash keys: duplicate sources, presets and retries are
    // counted only once per client's pass.
    confirmed: HashSet<[u8; 32]>,
    imported: u64,
    skipped: u64,
    deferred: HashSet<i64>,
}

impl SendProgress {
    fn needs_plan(&self, batch: u64) -> bool {
        self.total.saturating_sub(self.done) < batch
    }

    fn plan(&mut self, remaining: u64) {
        self.total = self.done + remaining;
    }

    fn confirm(&mut self, sha: &str, new: bool) {
        let mut hash = [0u8; 32];
        if hex::decode_to_slice(sha, &mut hash).is_ok() && self.confirmed.insert(hash) && new {
            self.imported += 1;
        }
    }

    fn summary(&self) -> String {
        format!("{} confirmed ({} new, {} already present) · {} skipped · {} retrying",
            self.confirmed.len(), self.imported,
            self.confirmed.len() as u64 - self.imported, self.skipped, self.deferred.len())
    }

    fn detail(&self, job: &crate::activity::Running, client: &str, stage: &str) {
        job.detail(format!("{client} · {stage} · {}", self.summary()));
    }

    fn settle(&mut self, id: i64, state: Option<&str>, job: &crate::activity::Running) {
        if let Some(state) = state {
            self.deferred.remove(&id);
            self.done += 1;
            self.total = self.total.max(self.done);
            if state != "done" {
                self.skipped += 1;
            }
        } else {
            // Keep retrying items in the denominator. They aren't processed
            // just because their next attempt is deferred for a while.
            self.deferred.insert(id);
        }
        job.progress(self.done, self.total);
    }
}

const PAGE_NEW: u8 = 1;
const PAGE_INBOX: u8 = 2;
const PAGE_ARCHIVED: u8 = 4;
const PAGE_BATCH: usize = 16;
const PAGE_RETRY: Duration = Duration::from_secs(30);
const PAGE_INTERVAL: Duration = Duration::from_secs(2);

/// Page delivery is independent of imports and metadata. Each destination
/// has its own short batch and retry timer; one broken page does not hold
/// up the others. Pending review deliveries are in memory for this session.
#[derive(Default)]
struct ReviewPages {
    pages: BTreeMap<String, PageQueue>,
    // A saved config change must not continue delivering to an old tab.
    config: Vec<(String, [(bool, String); 3])>,
    endpoint: String,
}

#[derive(Default)]
struct PageQueue {
    pending: BTreeMap<String, u8>,
    key: Option<String>,
    last_flush: Option<Instant>,
    retry_after: Option<Instant>,
    warning: Option<&'static str>,
}

impl PageQueue {
    fn due(&self, force: bool, now: Instant) -> bool {
        !self.pending.is_empty()
            && self.retry_after.is_none_or(|t| now >= t)
            && (force || self.pending.len() >= PAGE_BATCH
                || self.last_flush.is_none_or(|t| now.duration_since(t) >= PAGE_INTERVAL))
    }

    async fn append(&mut self, api: &Api, name: &str, hashes: &[String]) -> Result<()> {
        if let Some(key) = self.key.clone() {
            match api.add_to_page(&key, hashes).await {
                Err(Error::Api { status: 404 | 400, .. }) => { self.key = None; }
                r => return r,
            }
        }
        let key = if let Some(key) = api.find_page(name).await? {
            api.add_to_page(&key, hashes).await?;
            key
        } else {
            api.new_page(name, hashes).await?
        };
        self.key = Some(key);
        Ok(())
    }

    fn retry(&mut self, c: &HydrusClient, e: &Error) {
        // No raw API response, URLs or access keys in warnings. A transient
        // 404/403 is not a permanent reason to disable all page delivery.
        let why = match e {
            Error::Unauthorized(_) => "manage pages permission missing; check the API key",
            Error::Api { status: 404, .. } => "review tab unavailable; check Hydrus version",
            Error::NetworkPaused => "network paused",
            _ => "Hydrus busy or review tab temporarily unavailable",
        };
        log::warn!("hydrus {}: review tabs: {why}; will retry", c.name);
        self.warning = Some(why);
        self.retry_after = Some(Instant::now() + PAGE_RETRY);
    }
}

impl ReviewPages {
    fn sync_config(&mut self, c: &HydrusClient) {
        let config: Vec<_> = std::iter::once((String::new(), [
            (c.page, c.page_name.clone()), (c.inbox_page, c.inbox_page_name.clone()), (c.archived_page, c.archived_page_name.clone()),
        ])).chain(c.presets.iter().map(|p| (p.id.clone(), [
            (p.page, p.page_name.clone()), (p.inbox_page, p.inbox_page_name.clone()), (p.archived_page, p.archived_page_name.clone()),
        ]))).collect();
        if self.config != config || self.endpoint != c.url {
            self.pages.clear();
            self.config = config;
            self.endpoint = c.url.clone();
        }
    }

    fn enqueue(&mut self, configs: &[HydrusClient], sha: &str, new: bool) {
        for c in configs {
            for (enabled, name, fallback, flag) in [
                (c.page && new, &c.page_name, crate::hydrus::DEFAULT_PAGE, PAGE_NEW),
                (c.inbox_page, &c.inbox_page_name, crate::hydrus::DEFAULT_INBOX_PAGE, PAGE_INBOX),
                (c.archived_page, &c.archived_page_name, crate::hydrus::DEFAULT_ARCHIVED_PAGE, PAGE_ARCHIVED),
            ] {
                if !enabled { continue; }
                let name = if name.trim().is_empty() { fallback } else { name.trim() };
                *self.pages.entry(name.to_owned()).or_default().pending.entry(sha.to_owned()).or_default() |= flag;
            }
        }
    }

    fn pending(&self) -> usize {
        self.pages.values().map(|p| p.pending.len()).sum()
    }

    fn status(&self) -> String {
        let pending = self.pending();
        let mut text = format!("{pending} review tab deliveries pending");
        if let Some(why) = self.pages.values().find_map(|p| p.warning) {
            text.push_str(&format!(" · {why}"));
        }
        text
    }

    fn ready(&self) -> bool {
        self.pages.values().any(|p| p.due(true, Instant::now()))
    }

    async fn flush(&mut self, api: &Api, c: &HydrusClient, force: bool) {
        if api.network.is_paused() { return; }
        let now = Instant::now();
        let batches: Vec<(String, Vec<String>)> = self.pages.iter_mut()
            .filter(|(_, page)| page.due(force, now))
            .map(|(name, page)| {
                page.last_flush = Some(now);
                page.retry_after = None;
                page.warning = None;
                (name.clone(), page.pending.keys().take(PAGE_BATCH).cloned().collect())
            }).collect();
        if batches.is_empty() { return; }
        // Recheck current membership/inbox status, especially after a
        // retry. Deduplicate metadata lookups across all ready destinations.
        let hashes: Vec<String> = batches.iter().flat_map(|(_, hashes)| hashes.iter().cloned())
            .collect::<HashSet<_>>().into_iter().collect();
        let mut states = HashMap::new();
        for chunk in hashes.chunks(50) {
            match api.file_states(chunk).await {
                Ok(found) => states.extend(found.into_iter().map(|s| (s.hash.clone(), s))),
                Err(e) => {
                    for (name, _) in &batches {
                        if let Some(page) = self.pages.get_mut(name) { page.retry(c, &e); }
                    }
                    return;
                }
            }
        }
        for (name, hashes) in batches {
            let Some(page) = self.pages.get_mut(&name) else { continue };
            let (eligible, discarded): (Vec<_>, Vec<_>) = hashes.into_iter().partition(|hash|
                page.pending.get(hash).is_some_and(|flags| review_matches(states.get(hash), *flags))
            );
            for hash in discarded { page.pending.remove(&hash); }
            if eligible.is_empty() { continue; }
            match page.append(api, &name, &eligible).await {
                Ok(()) => for hash in eligible { page.pending.remove(&hash); },
                Err(e) => page.retry(c, &e),
            }
        }
    }
}

fn review_matches(state: Option<&FileState>, flags: u8) -> bool {
    state.is_some_and(|s| s.state == "present" && (
        flags & PAGE_NEW != 0
        || (s.inbox == Some(true) && flags & PAGE_INBOX != 0)
        || (s.inbox == Some(false) && flags & PAGE_ARCHIVED != 0)
    ))
}

/// Confirm placement before allowing a local copy to be cleaned up. Older
/// clients remain usable with their default domain, but do not silently
/// substitute it when the user requested a particular service.
async fn confirm_domains(api: &Api, sha: &str, domains: &[String]) -> Result<()> {
    api.migrate_files(&[sha.to_owned()], domains).await.map_err(|e| match e {
        Error::Api { status: 404, .. } => Error::other(
            "Hydrus cannot confirm the selected file domains. Update Hydrus or clear the file domain selection to use its default.",
        ),
        e => e,
    })
}

/// Upload a file as a stream (it can be several GB).
async fn upload(api: &Api, path: &str, domains: &[String]) -> Result<crate::hydrus::Imported> {
    use tokio::io::AsyncReadExt;
    let file = tokio::fs::File::open(path).await?;
    let stream = futures_util::stream::unfold(Some(file), |state| async move {
        let mut f = state?;
        let mut buf = vec![0u8; 256 * 1024];
        match f.read(&mut buf).await {
            Ok(0) => None,
            Ok(n) => {
                buf.truncate(n);
                Some((Ok::<_, std::io::Error>(buf), Some(f)))
            }
            // Once the source read fails, never poll the damaged stream again.
            Err(e) => Some((Err(e), None)),
        }
    });
    api.add_file_stream(reqwest::Body::wrap_stream(stream), domains)
        .await
}

/// What a file inside an archive (or an archive itself) gets on top of the
/// post's metadata.
#[derive(Debug, Clone, Default)]
struct Extra {
    /// The file to import, when it isn't the library file itself.
    path: Option<String>,
    /// Its name, for the `filename:` and `page:` tags.
    name: Option<String>,
    /// (kind, tag)
    tags: Vec<(&'static str, String)>,
    notes: Vec<(String, String)>,
}

impl Extra {
    /// The password that opened an archive: a `password` note and the
    /// `password hex:` tag (the bytes as hex, so any password is a valid
    /// tag), as the Kemono & Coomer downloader names them.
    fn with_password(mut self, password: Option<&str>) -> Self {
        if let Some(p) = password.filter(|p| !p.is_empty()) {
            self.notes.push(("password".into(), p.to_string()));
            self.tags.push((
                "password",
                format!("password hex:{}", hex::encode(p.as_bytes())),
            ));
        }
        self
    }
    fn with_public_mirror_password(mut self, password: Option<&str>) -> Self {
        if let Some(p) = password.filter(|p| !p.is_empty()) {
            self.tags.push(("public mirror password", format!("password hex:{}", hex::encode(p.as_bytes()))));
        }
        self
    }

}

/// Import a file: by its path when Hydrus runs on this computer, else by
/// uploading it.
async fn import(
    api: &Api,
    c: &HydrusClient,
    path: &str,
    domains: &[String],
) -> Result<crate::hydrus::Imported> {
    if is_local(&c.url) {
        match api.add_file_path(path, domains).await? {
            // Hydrus couldn't read the path after all: upload it.
            r if r.status == 4 => upload(api, path, domains).await,
            r => Ok(r),
        }
    } else {
        upload(api, path, domains).await
    }
}

// Re-read the actual source on an import failure. This can distinguish
// source corruption from a failed decoder, transfer or destination write.
async fn import_failure(core: &Core, path: Option<&str>, sha: &str, reason: &str, vetoed: bool) -> Error {
    use crate::library_verify::Outcome;
    let outcome = if let Some(path) = path {
        let root = core.download_root();
        let (path, sha) = (PathBuf::from(path), sha.to_owned());
        tokio::task::spawn_blocking(move || crate::library_verify::verify_path(&path, &root, &sha)).await.ok()
    } else {
        // A cleaned-up archive member has no local source file; never
        // compare the enclosing archive itself to the member hash.
        Some(Outcome::Missing)
    };
    let (prefix, source) = match outcome {
        Some(Outcome::Mismatch) => (IMPORT_INTEGRITY, "local source SHA-256 differs from the saved hash"),
        Some(Outcome::Matched) => (if vetoed { "vetoed: " } else { IMPORT_RETRY }, "local source SHA-256 matches the saved hash"),
        Some(Outcome::Missing) => (IMPORT_RETRY, "local source not found"),
        Some(Outcome::Unreadable) => (IMPORT_RETRY, "local source unreadable or outside the download folder"),
        Some(Outcome::NoBaseline) => (IMPORT_RETRY, "no valid saved SHA-256 for the local source"),
        Some(Outcome::Changed) => (IMPORT_RETRY, "local source changed during verification"),
        _ => (IMPORT_RETRY, "local source verification could not be completed"),
    };
    // A proven destination mismatch remains terminal even when the local
    // source matches (or cannot be checked). Never report it as a retry success.
    let prefix = if reason.starts_with(IMPORT_INTEGRITY) { IMPORT_INTEGRITY } else { prefix };
    let reason = reason.strip_prefix(IMPORT_INTEGRITY).or_else(|| reason.strip_prefix(IMPORT_RETRY)).unwrap_or(reason);
    Error::other(format!("{prefix}{reason}; {source}"))
}

fn import_check_pending(core: &Core, client: &str, id: i64) -> Result<bool> {
    Ok(core.db.conn()?.query_row(
        // Earlier builds did not distinguish import errors from metadata
        // failures. Verify mapped destinations on pending retries too; this
        // never hashes all already-imported files merely to refresh metadata.
        "SELECT EXISTS(SELECT 1 FROM hydrus_sync WHERE client_id=?1 AND library_id=?2 AND state='retry')",
        params![client,id], |r| r.get(0),
    )?)
}

/// Verify only a destination whose storage shard is already mapped locally,
/// using the exact known digest and the extension Hydrus reports. No remote
/// download, folder scan or API-provided arbitrary path.
pub(crate) async fn verify_import_destination(core: &Core, api: &Api, c: &HydrusClient, sha: &str, known: Option<&FileState>) -> Result<&'static str> {
    use crate::library_verify::Outcome;
    let Some(folder) = crate::hydrus_store::mapped_shard(core, &c.id, sha)? else {
        return Ok(UNMAPPED_IMPORT);
    };
    let failed = |s: &str| Error::other(format!("{IMPORT_RETRY}{s}"));
    let states;
    let state = if let Some(state) = known.filter(|s| s.hash.eq_ignore_ascii_case(sha)) {
        Some(state)
    } else {
        states = match api.file_states(&[sha.to_owned()]).await {
            Ok(states) => states,
            Err(e @ (Error::Unauthorized(_) | Error::NetworkPaused)) => return Err(e),
            Err(e) => return Err(failed(&format!("could not confirm mapped destination metadata: {e}"))),
        };
        states.iter().find(|s| s.hash.eq_ignore_ascii_case(sha))
    };
    let ext = state.filter(|s| s.state == "present").and_then(|s| s.ext.as_deref())
        .and_then(|ext| ext.strip_prefix('.'))
        .filter(|ext| !ext.is_empty() && ext.len() <= 16 && ext.bytes().all(|b| b.is_ascii_alphanumeric())
            && !ext.eq_ignore_ascii_case("thumbnail"))
        .ok_or_else(|| failed("Hydrus did not confirm the mapped destination's file extension"))?;
    let hash = sha.to_ascii_lowercase();
    let path = folder.join(format!("{hash}.{ext}"));
    let outcome = tokio::task::spawn_blocking(move || crate::library_verify::verify_path(&path, &folder, &hash))
        .await.map_err(|_| failed("could not read mapped destination"))?;
    match outcome {
        Outcome::Matched => Ok(VERIFIED_IMPORT),
        Outcome::Mismatch => Err(Error::other(format!("{IMPORT_INTEGRITY}mapped Hydrus destination SHA-256 differs from the expected hash; any local copy kept"))),
        Outcome::Missing => Err(failed("mapped Hydrus destination file not found; any local copy kept")),
        Outcome::Unreadable => Err(failed("mapped Hydrus destination unavailable or unreadable; any local copy kept")),
        Outcome::Changed => Err(failed("mapped Hydrus destination changed while checking; any local copy kept")),
        _ => Err(failed("mapped Hydrus destination could not be verified; any local copy kept")),
    }
}

/// Send one file and its metadata. Returns the state to record.
#[allow(clippy::too_many_arguments)]
async fn send_one(
    core: &Arc<Core>,
    api: &Api,
    c: &HydrusClient,
    tag_service: &str,
    session: &mut Session,
    row: &Row,
    sha: &str,
    known: Option<&FileState>,
    times: Option<&HashMap<String, i64>>,
    extra: &Extra,
    job: &crate::activity::Running,
) -> Result<(&'static str, Option<&'static str>)> {
    // Archive-member metadata can be sent after its source was cleaned up.
    // In that case the archive path is not a valid member integrity baseline.
    let source_path = if extra.name.is_some() { extra.path.as_deref() } else { Some(row.dest.as_str()) };
    let path = source_path.unwrap_or(&row.dest);
    // The creator's own options: their name in Hydrus, their tag service
    // and config in this client, and extra tags.
    let own = creator_tags(core, &row.site, &row.service, &row.creator_id);
    let configs = configs_for(c, &own, &row.site, &row.service);
    let domains = domains_of(&configs);
    let file_name = extra.name.as_deref().unwrap_or(&row.name);
    let mut newly_imported = false;
    let verify_destination = match known.map(|k| k.state) {
        Some("deleted") | Some("trashed") => return Ok(("deleted", None)),
        Some("present") => import_check_pending(core, &c.id, row.id)?,
        _ => {
            let r = match import(api, c, path, &domains).await {
                Ok(r) => r,
                // A real connection failure pauses this client, not the rest
                // of its file queue. The round defers just this item first.
                Err(e @ (Error::NetworkPaused | Error::Unauthorized(_) | Error::Unreachable(_))) => return Err(e),
                Err(e) => return Err(import_failure(core, source_path, sha, &e.to_string(), false).await),
            };
            match r.status {
                1 | 2 => {}
                3 => return Ok(("deleted", None)),
                7 => {
                    let why = if r.note.is_empty() {
                        "turned down by Hydrus's import options"
                    } else {
                        &r.note
                    };
                    return Err(import_failure(core, source_path, sha, why, true).await);
                }
                _ => {
                    let why = if r.note.is_empty() { "Hydrus couldn't import the file" } else { &r.note };
                    return Err(import_failure(core, source_path, sha, why, false).await);
                }
            }
            if !r.hash.as_deref().is_some_and(|hash| hash.eq_ignore_ascii_case(sha)) {
                return Err(import_failure(core, source_path, sha,
                    "Hydrus did not confirm the expected SHA-256; metadata was not changed", false).await);
            }
            newly_imported = r.status == 1;
            true
        }
    };
    let verification = if verify_destination {
        session.send_progress.detail(job, &c.name, &format!("Verifying {file_name}"));
        let note = match verify_import_destination(core, api, c, sha, known.filter(|s| s.state == "present")).await {
            Ok(note) => note,
            Err(e @ (Error::NetworkPaused | Error::Unauthorized(_))) => return Err(e),
            Err(e) => return Err(import_failure(core, source_path, sha, &e.to_string(), false).await),
        };
        log::info!("hydrus {}: {}: {note}", c.name, file_name);
        Some(note)
    } else {
        None
    };
    confirm_domains(api, sha, &domains).await?;
    // The file is genuinely in Hydrus now, even when later metadata work
    // needs a retry. Show live numbers and route review tabs independently.
    session.send_progress.confirm(sha, newly_imported);
    session.review.enqueue(&configs, sha, newly_imported);
    session.send_progress.detail(job, &c.name, &format!("Sending {file_name}"));
    session.review.flush(api, c, false).await;
    if session.review.pending() > 0 {
        session.send_progress.detail(job, &c.name, &format!("Sending {file_name} · {}", session.review.status()));
    }
    let site = SiteId::parse(&row.site).ok();
    // A booru post's file (queued for a creator, or from Browse): no post
    // of the site's, so no site post, link or app link; its tags and link
    // are the booru posts'.
    let booru_file = crate::boorus::is_booru_post(&row.post_id);
    let post = match site.filter(|_| !booru_file) {
        Some(s) => core
            .cached_post(s, &row.service, &row.creator_id, &row.post_id)
            .ok()
            .flatten(),
        None => None,
    };
    let name = own
        .hydrus_name
        .clone()
        .or_else(|| creator_name(core, row, post.as_ref()));
    let mut tags = kinded_tags(
        &row.service,
        &row.creator_id,
        name.as_deref(),
        post.as_ref(),
        file_name,
    );
    if booru_file {
        // Its name is the booru post id; a search under "booru" is no creator id.
        tags.retain(|(k, _)| !matches!(*k, "filename" | "page") && !(*k == "creator id" && row.service == "booru"));
    }
    // The booru posts of this file (any booru, by its hashes): their tags
    // and links. Always for a booru post's own file; for other files when
    // Settings → Boorus says so.
    let booru_posts = if booru_file || core.settings().boorus.send_to_hydrus {
        booru_posts_of(core, row.id, sha)
    } else {
        Vec::new()
    };
    // A tag service rejecting its mappings must not suppress the file's URLs.
    // Also keep tags/notes working when an individual URL is rejected; the
    // row remains retryable until both parts have succeeded.
    let url_result = send_urls(core, api, c, session, row, sha, &booru_posts).await;
    if matches!(&url_result, Err(Error::NetworkPaused | Error::Unreachable(_))) {
        return url_result.map(|_| ("done", verification));
    }
    if core.db.conn().ok().is_some_and(|conn| crate::boorus::stored_hash_mismatch(&conn, row.id)) {
        tags.push(("booru mismatch", crate::boorus::HASH_MISMATCH_TAG.into()));
    }
    for bp in &booru_posts {
        for t in &bp.tags {
            if !tags.iter().any(|(_, x)| x == t) {
                tags.push(("booru tags", t.clone()));
            }
        }
    }
    tags.extend(extra.tags.iter().cloned());
    tags.extend(own.extra_tags.iter().map(|t| ("extra", t.clone())));
    // The post's own tags as the site gives them: what a file sent before
    // tag rules were tracked has.
    let site_tags: Vec<(&'static str, String)> = tags.iter().filter(|(k, _)| *k == "post tags").cloned().collect();
    // The tag rules' tags; post tags a line replaced aren't sent.
    if let Some(s) = site {
        let auto = core.stored_auto_tags(s, &row.service, &row.creator_id, &row.post_id);
        let gone: HashSet<String> = auto.replaced.iter().filter_map(|t| clean_tag(&t.replace(':', " "))).collect();
        tags.retain(|(k, t)| !(*k == "post tags" && gone.contains(t)));
        tags.extend(auto.for_file(&row.url).into_iter().map(|t| ("tag rules", t)));
    }
    // Versions a file rule paired (twin and pair lines): each file is
    // tagged with its word, and the two are alternates in Hydrus.
    let twins = post.as_ref().map(|p| file_twins(core, p, row)).unwrap_or_default();
    for (word, _) in &twins {
        if let Some(w) = word {
            tags.push(("version", format!("version:{}", w.to_lowercase())));
        }
    }
    // Through each config: its tag service (the creator's own one first)
    // and rules; the default config's tag service is `tag_service`.
    let known_services = core.hydrus.services(&c.id);
    let mut by_service: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    let mut unavailable_service = false;
    // Those of the kinds that can change under a file (tag rules, post
    // tags), to take back the ones no longer given.
    let changing: Vec<(&'static str, String)> =
        tags.iter().filter(|(k, _)| matches!(*k, "tag rules" | "post tags" | "booru mismatch")).cloned().collect();
    let mut tracked: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    let mut untracked: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for cfg in &configs {
        let cfg_service = if cfg.tag_service == c.tag_service {
            tag_service.to_string()
        } else {
            tag_service_of(core, cfg)
        };
        let default_service = own
            .tag_services
            .get(&c.id)
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or(cfg_service);
        let (routes, unavailable) = route_tags(cfg, &known_services, &default_service, &tags);
        unavailable_service |= unavailable;
        for (svc, list) in routes {
            let into = by_service.entry(svc).or_default();
            for t in list {
                if !into.contains(&t) {
                    into.push(t);
                }
            }
        }
        for (into, from) in [(&mut tracked, &changing), (&mut untracked, &site_tags)] {
            for (svc, list) in route_tags(cfg, &known_services, &default_service, from).0 {
                let into = into.entry(svc).or_default();
                for t in list {
                    if !into.contains(&t) {
                        into.push(t);
                    }
                }
            }
        }
    }
    let before = sent_tags(core, &c.id, row.id).unwrap_or(untracked);
    api.add_tags(sha, &by_service).await?;
    if unavailable_service {
        // Send valid selections, but do not remove any previously tracked
        // tags or mark this row done while a saved service is unavailable.
        return Err(Error::other("A configured Hydrus tag service is unavailable or not writable; check the client tag settings"));
    }
    let gone = taken_back(&before, &tracked, |key| tag_repository(key, &known_services) == Some(false));
    if !gone.is_empty() {
        api.remove_tags(sha, &gone).await?;
    }
    save_sent_tags(core, &c.id, row.id, &tracked);
    if !session.no_relationships {
        for (_, other) in &twins {
            let Some(other_sha) = other else { continue };
            if other_sha.eq_ignore_ascii_case(sha) {
                continue;
            }
            // Fails while the other one isn't in Hydrus yet; set when it is.
            match api.set_alternates(sha, other_sha).await {
                Ok(()) => {}
                Err(Error::Api { status: 403 | 401, message, .. }) => {
                    log::info!("hydrus {}: can't set file relationships ({message})", c.name);
                    session.no_relationships = true;
                }
                Err(e) => log::debug!("hydrus {}: alternates for {file_name}: {e}", c.name),
            }
        }
    }

    let mut notes = notes_for(&row.service, post.as_ref());
    for (k, v) in &extra.notes {
        notes.insert(k.clone(), Value::String(v.clone()));
    }
    api.set_notes(sha, &notes).await?;
    if !session.no_times {
        let empty = HashMap::new();
        let have = times.unwrap_or(&empty);
        for (domain, t) in dates_for(core, row, sha, post.as_ref()) {
            // Never move a date forward.
            if have.get(&domain).is_some_and(|h| *h <= t) {
                continue;
            }
            match api.set_modified_time(sha, &domain, t).await {
                Ok(()) => {}
                Err(Error::Api {
                    status, message, ..
                }) if status == 404 || status == 400 => {
                    log::info!("hydrus {}: can't set modified times ({message})", c.name);
                    session.no_times = true;
                    break;
                }
                Err(e @ (Error::NetworkPaused | Error::Unreachable(_) | Error::Unauthorized(_))) => return Err(e),
                Err(e) => {
                    log::warn!(
                        "hydrus {}: {}: setting the {domain} time: {e}",
                        c.name,
                        row.name
                    );
                    break;
                }
            }
        }
    }
    url_result?;
    Ok(("done", verification))
}

/// Do not persist expiring download authorisation or credentials as known
/// URLs. The owning public post still gets its own independently built link.
fn association_web_url(raw: &str) -> bool {
    if raw.chars().any(char::is_control) {
        return false;
    }
    let Ok(parsed) = url::Url::parse(raw) else { return false };
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host().is_none()
        || !parsed.username().is_empty() || parsed.password().is_some()
        || matches!(crate::external::detect(raw), Some(crate::external::Host::Filen | crate::external::Host::Patreon)) {
        return false;
    }
    // A fragment can carry an access key (for example a private share link).
    // Hydrus also strips fragments when normalising ordinary web URLs.
    if parsed.fragment().is_some() {
        return false;
    }
    !parsed.query_pairs().any(|(key, _)| {
        let key = key.to_ascii_lowercase();
        key.starts_with("x-amz-") || key.starts_with("x-goog-")
            || ["token", "signature", "password", "secret", "session", "credential"]
                .iter().any(|word| key.contains(*word))
            || matches!(key.as_str(), "auth" | "authorization" | "key" | "api_key" | "apikey" | "access_key" | "sig" | "sid" | "expires" | "policy" | "rlkey" | "hm")
    })
}

/// A successful mixed batch costs just one request. When Hydrus refuses it,
/// retry the app link by itself (without normalisation), then the web links.
async fn send_urls(
    core: &Core,
    api: &Api,
    c: &HydrusClient,
    session: &mut Session,
    row: &Row,
    sha: &str,
    booru_posts: &[crate::boorus::BooruPost],
) -> Result<()> {
    let site = SiteId::parse(&row.site).ok().filter(|_| !crate::boorus::is_booru_post(&row.post_id));
    let mut urls = Vec::new();
    if let Some(site) = site {
        urls.push(core.post_url(site, &row.service, &row.creator_id, &row.post_id));
    }
    if !crate::boorus::is_booru_post(&row.post_id) {
        urls.extend(original_post_url(&row.service, &row.creator_id, &row.post_id));
    }
    urls.extend(booru_posts.iter().map(|bp| bp.url.clone()));
    urls.push(row.url.clone());
    let mut seen = HashSet::new();
    urls.retain(|url| association_web_url(url) && seen.insert(url.clone()));

    if let Some(site) = site {
        let link = crate::deeplink::post_link(site, &row.service, &row.creator_id, &row.post_id);
        if session.no_app_links {
            urls.extend(crate::deeplink::http_link(&link));
        } else {
            let mut all = urls.clone();
            all.push(link.clone());
            match api.associate_urls(sha, &all, true).await {
                Ok(()) => return Ok(()),
                Err(Error::Api { status: 400, .. }) => {}
                Err(e) => return Err(e),
            }
            match api.associate_urls(sha, std::slice::from_ref(&link), false).await {
                Ok(()) => {}
                Err(Error::Api { status: 400, .. }) => {
                    // Only a refusal of the app link itself triggers the HTTP
                    // stand-in; a failing web URL cannot disable app links.
                    log::info!("hydrus {}: using HTTP stand-in for app links", c.name);
                    crate::deeplink::want_http_links(&core.app, &core.db);
                    let stand_in = crate::deeplink::http_link(&link).ok_or_else(|| Error::other("Invalid Argonaut app link"))?;
                    api.associate_urls(sha, &[stand_in], false).await?;
                    session.no_app_links = true;
                }
                Err(e) => return Err(e),
            }
        }
    }

    match api.associate_urls(sha, &urls, true).await {
        Ok(()) => Ok(()),
        Err(Error::Api { status: 400, .. }) => {
            // Hydrus normalises the entire list before writing anything.
            // Isolate URL class failures so one bad link doesn't lose all of
            // them. The row must remain retryable, not marked "done".
            let mut failed = urls.len() == 1;
            if urls.len() > 1 {
                for url in &urls {
                    match api.associate_urls(sha, std::slice::from_ref(url), true).await {
                        Ok(()) => {}
                        Err(Error::Api { status: 400, .. }) => failed = true,
                        Err(e) => return Err(e),
                    }
                }
            }
            if failed {
                // Never put the rejected URL (which may be echoed by Hydrus)
                // into the queue's stored error or a log.
                Err(Error::other("Hydrus rejected a URL; other valid URLs were sent"))
            } else {
                Ok(())
            }
        }
        Err(e) => Err(e),
    }
}

/// The booru posts known for a library file (by its MD5 and SHA-256).
fn booru_posts_of(core: &Core, library_id: i64, sha: &str) -> Vec<crate::boorus::BooruPost> {
    let Ok(conn) = core.db.conn() else { return Vec::new() };
    let md5: Option<String> = conn
        .query_row("SELECT md5 FROM library_files WHERE id = ?1 AND sha256 = ?2 COLLATE NOCASE", params![library_id, sha], |r| r.get(0))
        .ok()
        .flatten();
    crate::boorus::posts_by_hash(&conn, md5.as_deref(), Some(sha))
        .unwrap_or_default()
        .into_iter()
        .filter(|p| !p.via_hydrus)
        .collect()
}

/// A file's booru posts changed (a lookup found one): its tags and links
/// go to Hydrus again with the next round, for the files sent already.
pub fn booru_posts_changed(core: &Core, md5: Option<&str>, sha256: Option<&str>) {
    let Ok(conn) = core.db.conn() else { return };
    let _ = conn.execute(
        "UPDATE hydrus_sync SET meta_version = 0 WHERE state = 'done' AND library_id IN
           (SELECT id FROM library_files WHERE (?1 IS NOT NULL AND md5 = ?1 COLLATE NOCASE)
                                            OR (?2 IS NOT NULL AND sha256 = ?2 COLLATE NOCASE))",
        params![md5, sha256],
    );
}

/// The other versions of a downloaded file a file rule paired it with:
/// this file's word, and the other version's SHA-256 when it's downloaded.
fn file_twins(core: &Arc<Core>, post: &Post, row: &Row) -> Vec<(Option<String>, Option<String>)> {
    let Ok(conn) = core.db.conn() else {
        return vec![];
    };
    let p = core.with_cached_extras(&conn, post.clone());
    let url = row.url.as_str();
    let sha_of = |u: &str| -> Option<String> {
        conn.query_row(
            "SELECT sha256 FROM library_files WHERE site = ?1 AND service = ?2 AND creator_id = ?3
               AND post_id = ?4 AND COALESCE(original_url, url) = ?5 AND sha256 IS NOT NULL LIMIT 1",
            params![row.site, row.service, row.creator_id, row.post_id, u],
            |r| r.get(0),
        )
        .ok()
    };
    core.file_rules_of(&p)
        .pairs
        .into_iter()
        .filter_map(|x| {
            if x.url == url {
                Some((Some(x.word), sha_of(&x.twin)))
            } else if x.twin == url {
                Some((x.twin_word, sha_of(&x.url)))
            } else {
                None
            }
        })
        .collect()
}

/// The web domain a service's own posts are on, as Hydrus's downloaders
/// name it.
fn service_domain(service: &str) -> Option<&'static str> {
    Some(match service {
        "patreon" => "patreon.com",
        "fanbox" => "fanbox.cc",
        "fantia" => "fantia.jp",
        "subscribestar" => "subscribestar.adult",
        "gumroad" => "gumroad.com",
        "boosty" => "boosty.to",
        "afdian" => "afdian.com",
        "dlsite" => "dlsite.com",
        "fansly" => "fansly.com",
        "onlyfans" => "onlyfans.com",
        "candfans" => "candfans.jp",
        "discord" => "discord.com",
        _ => return None,
    })
}

/// A URL's host without "www.".
fn domain_of(url: &str) -> Option<String> {
    let host = url::Url::parse(url).ok()?.host_str()?.to_ascii_lowercase();
    Some(host.strip_prefix("www.").unwrap_or(&host).to_string())
}

/// The earliest date The Argonaut knows for a file on each web domain: the
/// source service's publish date (and its earlier versions'), when each
/// mirror added it, over every post the file is in, and when file hosts
/// say it was uploaded to them.
fn dates_for(
    core: &Core,
    row: &Row,
    sha: &str,
    post: Option<&Post>,
) -> std::collections::BTreeMap<String, i64> {
    const Y2000: i64 = 946_684_800;
    let latest = now() + 86_400;
    let mut out = std::collections::BTreeMap::new();
    let mut add = |domain: Option<String>, t: i64| {
        if let Some(d) = domain {
            if t > Y2000 && t <= latest {
                let e = out.entry(d).or_insert(t);
                *e = (*e).min(t);
            }
        }
    };
    // The same file in other posts (another site, an older post).
    let mut posts: Vec<Post> = post.cloned().into_iter().collect();
    let others: Vec<(String, String, String, String)> = core
        .db
        .conn()
        .ok()
        .and_then(|conn| {
            let mut st = conn
                .prepare_cached(
                    "SELECT DISTINCT site, service, creator_id, post_id FROM library_files
                     WHERE sha256 = ?1 LIMIT 20",
                )
                .ok()?;
            let rows = st
                .query_map([sha], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .ok()?
                .flatten()
                .collect();
            Some(rows)
        })
        .unwrap_or_default();
    for (site, service, creator_id, post_id) in others {
        if (&site, &service, &creator_id, &post_id)
            == (&row.site, &row.service, &row.creator_id, &row.post_id)
        {
            continue;
        }
        if let Ok(s) = SiteId::parse(&site) {
            if let Ok(Some(p)) = core.cached_post(s, &service, &creator_id, &post_id) {
                posts.push(p);
            }
        }
    }
    for p in &posts {
        let source = (!p.id.starts_with(DM_PREFIX))
            .then(|| service_domain(&p.service).map(String::from))
            .flatten();
        let mirror = domain_of(&core.post_url(p.site, &p.service, &p.creator_id, &p.id));
        add(source.clone(), p.published);
        add(mirror.clone(), p.added);
        for r in &p.revisions {
            add(source.clone(), r.edited);
            add(mirror.clone(), r.added);
        }
    }
    // When file hosts say they got the file.
    let uploads: Vec<(String, i64)> = core
        .db
        .conn()
        .ok()
        .and_then(|conn| {
            let mut st = conn
                .prepare_cached(
                    "SELECT url, uploaded FROM library_files
                     WHERE sha256 = ?1 AND uploaded IS NOT NULL LIMIT 20",
                )
                .ok()?;
            let rows = st
                .query_map([sha], |r| Ok((r.get(0)?, r.get(1)?)))
                .ok()?
                .flatten()
                .collect();
            Some(rows)
        })
        .unwrap_or_default();
    for (url, t) in uploads {
        add(domain_of(&url), t);
    }
    out
}

/// The tag service to use: the client's choice, else "my tags", else its
/// first local tag service.
pub(crate) fn tag_service_of(core: &Core, c: &HydrusClient) -> String {
    if !c.tag_service.is_empty() {
        return c.tag_service.clone();
    }
    let services = core.hydrus.services(&c.id);
    services
        .iter()
        .find(|s| s.key == MY_TAGS)
        .or_else(|| services.iter().find(|s| s.kind == 5))
        .map(|s| s.key.clone())
        .unwrap_or_else(|| MY_TAGS.to_string())
}

fn set_activity(core: &Arc<Core>, id: &str, activity: String) {
    if core.hydrus.set_progress(id, |p| p.activity = activity) {
        crate::hydrus::emit_status(core);
    }
}

fn update_counts(core: &Arc<Core>, id: &str) {
    if let Ok((waiting, synced)) = counts(core, id) {
        if core.hydrus.set_progress(id, |p| {
            p.pending = waiting;
            p.synced = synced;
        }) {
            crate::hydrus::emit_status(core);
        }
    }
}

/// One round for a client. `Ok(true)` when there may be more to do now.
async fn round(core: &Arc<Core>, c: &HydrusClient, session: &mut Session) -> Result<bool> {
    let busy = core.hydrus.is_busy(&c.id);
    let targets = Targets::load(core);
    let api = Api::for_core(core, c)?;
    session.review.sync_config(c);
    session.review.flush(&api, c, true).await;
    if imports_paused(core)? { return Ok(false); }
    let rows = pending(core, &targets, &c.id, if busy { BATCH_BUSY } else { BATCH })?;
    if rows.is_empty() {
        if counts(core, &c.id).is_ok_and(|(waiting, _)| waiting == 0) && session.review.pending() == 0 {
            session.send_progress = SendProgress::default();
            session.job = None;
        }
        return Ok(session.review.ready());
    }
    let tag_service = tag_service_of(core, c);

    let job = session.job.get_or_insert_with(|| Arc::new(crate::activity::start("hydrus-send", "Sending to Hydrus"))).clone();
    session.send_progress.detail(&job, &c.name, "Planning queue");
    let batch = rows.len() as u64;
    if session.send_progress.needs_plan(batch) {
        let core = core.clone();
        let id = c.id.clone();
        let count = tokio::task::spawn_blocking(move || send_plan(&core, &targets, &id)).await;
        match count {
            Ok(Ok(remaining)) => session.send_progress.plan(remaining.max(batch)),
            _ => session.send_progress.plan(batch),
        }
    }
    job.progress(session.send_progress.done, session.send_progress.total);

    // Files that can be sent, with their hashes; archives on their own.
    let mut ready: Vec<(Row, String)> = Vec::new();
    let mut archives: Vec<Row> = Vec::new();
    for (i, row) in rows.into_iter().enumerate() {
        if imports_paused(core)? { return Ok(false); }
        session.send_progress.detail(&job, &c.name, &format!("Preparing files {}/{batch}", i + 1));
        let p = Path::new(&row.dest);
        // An archive, or one deleted after extracting (`dest` is its folder).
        if p.is_dir() || is_archive(&row.name) || is_archive(&row.dest) {
            archives.push(row);
            continue;
        }
        if !p.is_file() {
            // Not downloaded because Hydrus had it, or cleaned up after
            // importing: still send the metadata.
            let in_hydrus = row
                .sha256
                .as_deref()
                .and_then(|h| known_state(core, &c.id, &h.to_ascii_lowercase()))
                .is_some_and(|s| s.0 == "present");
            if in_hydrus {
                let sha = row.sha256.clone().unwrap_or_default().to_ascii_lowercase();
                ready.push((row, sha));
            } else {
                match std::fs::metadata(p) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        let state = retry_later(core, &c.id, row.id, &format!("{IMPORT_RETRY}couldn't read local source metadata: {e}"))?;
                        session.send_progress.settle(row.id, state, &job);
                    }
                    _ => {
                        mark(core, &c.id, row.id, "skipped", Some("not on disk"))?;
                        session.send_progress.settle(row.id, Some("skipped"), &job);
                    }
                }
            }
            continue;
        }
        let sha = match row.sha256.clone().filter(|h| h.len() == 64) {
            Some(h) => h.to_ascii_lowercase(),
            None => {
                let dest = row.dest.clone();
                match tokio::task::spawn_blocking(move || sha256_of(Path::new(&dest))).await {
                    Ok(Ok(h)) => {
                        core.db.conn()?.execute(
                            "UPDATE library_files SET sha256 = ?2 WHERE id = ?1",
                            params![row.id, h],
                        )?;
                        h
                    }
                    _ => {
                        let state = retry_later(core, &c.id, row.id, &format!("{IMPORT_RETRY}couldn't read the local file to calculate its SHA-256"))?;
                        session.send_progress.settle(row.id, state, &job);
                        continue;
                    }
                }
            }
        };
        ready.push((row, sha));
    }
    for row in &archives {
        if imports_paused(core)? { return Ok(false); }
        session.send_progress.detail(&job, &c.name, &format!("Sending what's in {}", row.name));
        set_activity(core, &c.id, format!("Sending what's in {}", row.name));
        match send_archive(core, &api, c, &tag_service, session, row, &job).await {
            Ok(("paused", _)) => return Ok(false),
            Ok((state, note)) => {
                mark(core, &c.id, row.id, state, note.as_deref())?;
                session.send_progress.settle(row.id, Some(state), &job);
                if state == "done" {
                    drop_media_archive(core, row).await;
                }
            }
            Err(e @ Error::NetworkPaused) => return Err(e),
            Err(e @ Error::Unreachable(_)) => {
                let state = retry_later(core, &c.id, row.id, &e.to_string())?;
                session.send_progress.settle(row.id, state, &job);
                core.hydrus.lost(&c.id, "Stopped answering");
                return Err(e);
            }
            Err(Error::Unauthorized(m)) => {
                core.hydrus.recheck();
                return Err(Error::Unauthorized(m));
            }
            Err(e) => {
                log::warn!("hydrus {}: {}: {e}", c.name, row.name);
                let state = retry_later(core, &c.id, row.id, &e.to_string())?;
                session.send_progress.settle(row.id, state, &job);
            }
        }
    }
    if ready.is_empty() {
        session.review.flush(&api, c, true).await;
        update_counts(core, &c.id);
        return Ok(true);
    }

    session.send_progress.detail(&job, &c.name, &format!("Checking {} files", ready.len()));
    let hashes: Vec<String> = {
        let mut seen = HashSet::new();
        ready
            .iter()
            .map(|(_, h)| h.clone())
            .filter(|h| seen.insert(h.clone()))
            .collect()
    };
    let states = api.file_states(&hashes).await?;
    record_states(core, &c.id, &states)?;
    let known: HashMap<String, FileState> =
        states.into_iter().map(|s| (s.hash.clone(), s)).collect();

    // What Hydrus has as each file's dates, to only ever set older ones.
    let present: Vec<String> = known
        .values()
        .filter(|k| k.state == "present")
        .map(|k| k.hash.clone())
        .collect();
    let times = if session.no_times || present.is_empty() {
        HashMap::new()
    } else {
        api.modified_times(&present).await.unwrap_or_default()
    };
    let mut imported: Vec<String> = Vec::new();
    let mut left = counts(core, &c.id).map(|x| x.0).unwrap_or(0);
    for (row, sha) in &ready {
        if imports_paused(core)? { break; }
        session.send_progress.detail(&job, &c.name, &format!("Sending {}", row.name));
        set_activity(core, &c.id, format!("Sending {} ({left} left)", row.name));
        left = (left - 1).max(0);
        match send_one(
            core,
            &api,
            c,
            &tag_service,
            session,
            row,
            sha,
            known.get(sha),
            times.get(sha),
            &Extra::default(),
            &job,
        )
        .await
        {
            Ok((state, note)) => {
                mark(core, &c.id, row.id, state, note)?;
                session.send_progress.settle(row.id, Some(state), &job);
                if state == "done" {
                    let new = known.get(sha).map(|k| k.state) != Some("present");
                    if core.settings().hydrus.clean_up {
                        // Record the new file's state before querying all aliases,
                        // and reclaim this one path immediately. Cleanup failures
                        // do not turn a completed import into a retry.
                        let refreshed = if new {
                            refresh_import_states(core, &api, &c.id, std::slice::from_ref(sha)).await
                        } else { Ok(()) };
                        if let Err(e) = refreshed {
                            log::warn!("hydrus {}: refreshing completed import: {e}", c.name);
                        } else if let Err(e) = crate::hydrus_cleanup::after_import(core, &row.dest, sha).await {
                            log::warn!("hydrus {}: incremental clean-up: {e}", c.name);
                        }
                    } else if new {
                        imported.push(sha.clone());
                    }
                }
            }
            Err(e @ Error::NetworkPaused) => return Err(e),
            Err(e @ Error::Unreachable(_)) => {
                let state = retry_later(core, &c.id, row.id, &e.to_string())?;
                session.send_progress.settle(row.id, state, &job);
                core.hydrus.lost(&c.id, "Stopped answering");
                return Err(e);
            }
            Err(Error::Unauthorized(m)) => {
                core.hydrus.recheck();
                return Err(Error::Unauthorized(m));
            }
            Err(Error::Other(m)) if m.starts_with("vetoed: ") => {
                mark(core, &c.id, row.id, "skipped", Some(&m))?;
                session.send_progress.settle(row.id, Some("skipped"), &job);
            }
            Err(e) => {
                log::warn!("hydrus {}: {}: {e}", c.name, row.name);
                let state = retry_later(core, &c.id, row.id, &e.to_string())?;
                session.send_progress.settle(row.id, state, &job);
            }
        }
        if busy {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    session.send_progress.detail(&job, &c.name, "Finishing up");
    session.review.flush(&api, c, true).await;
    // What the new imports are stored as, and where.
    refresh_import_states(core, &api, &c.id, &imported).await?;
    learn_folders(core, &api, c, &hashes).await;
    update_counts(core, &c.id);
    Ok(!imports_paused(core)?)
}

// ---- archives -----------------------------------------------------------------

/// What Hydrus takes from an archive: images, videos, audio.
const MEDIA_EXTS: &[&str] = &[
    "jpg", "jpeg", "jpe", "png", "apng", "gif", "webp", "avif", "bmp", "tif", "tiff", "jxl",
    "heic", "heif", "mp4", "m4v", "webm", "mkv", "mov", "avi", "wmv", "flv", "mpg", "mpeg", "ogv",
    "mp3", "ogg", "oga", "opus", "flac", "wav", "m4a",
];
/// Files in archives that count for nothing: readmes, links, OS leftovers.
const NOISE_EXTS: &[&str] = &[
    "txt", "url", "nfo", "html", "htm", "md", "ini", "db", "ds_store",
];

/// Archives being extracted right now (by path), so two clients don't
/// extract the same one at once.
static EXTRACTING: std::sync::LazyLock<std::sync::Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(Default::default);

/// A file inside an extracted archive.
#[derive(Debug, Clone, PartialEq)]
struct Member {
    /// Relative to the folder, with `/` between parts.
    rel: String,
    sha: String,
}

/// What an archive holds, sorted.
#[derive(Debug, Default, PartialEq)]
struct Contents {
    media: Vec<Member>,
    /// Anything else worth keeping (PSD, PDF, project files…).
    other: Vec<String>,
    nested: Vec<String>,
}

fn sort_members(members: Vec<Member>) -> Contents {
    let mut out = Contents::default();
    for m in members {
        let lower = m.rel.to_lowercase();
        let name = lower.rsplit('/').next().unwrap_or(&lower);
        // macOS resource forks and dot files.
        if lower.starts_with("__macosx/") || lower.contains("/__macosx/") || name.starts_with('.') {
            continue;
        }
        let ext = ext_of(name);
        if MEDIA_EXTS.contains(&ext.as_str()) {
            out.media.push(m);
        } else if is_archive(name) {
            out.nested.push(m.rel);
        } else if !NOISE_EXTS.contains(&ext.as_str()) && name != "thumbs.db" {
            out.other.push(m.rel);
        }
    }
    out
}

/// The extracted files of an archive (library id), hashing the folder
/// first if that wasn't done when it was extracted.
async fn members_of(core: &Arc<Core>, id: i64, folder: Option<&Path>) -> Result<Vec<Member>> {
    let read = |core: &Core| -> Result<Vec<Member>> {
        let conn = core.db.conn()?;
        Ok(read_members(&conn, id)?)
    };
    let found = read(core)?;
    let Some(folder) = folder.filter(|_| found.is_empty()) else {
        return Ok(found);
    };
    let core2 = core.clone();
    let folder = folder.to_path_buf();
    tokio::task::spawn_blocking(move || crate::archives::index(&core2, id, &folder))
        .await
        .map_err(|e| Error::other(e.to_string()))??;
    read(core)
}

fn read_members(conn: &r2d2_sqlite::rusqlite::Connection, archive_id: i64) -> rusqlite::Result<Vec<Member>> {
    let mut st = conn.prepare_cached(
        "SELECT rel_path, sha256 FROM archive_files WHERE archive_id = ?1 ORDER BY rel_path",
    )?;
    let rows = st
        .query_map([archive_id], |r| {
            Ok(Member {
                rel: r.get(0)?,
                sha: r.get::<_, String>(1)?.to_ascii_lowercase(),
            })
        })?
        .collect();
    rows
}

/// A library archive with this SHA-256 that was extracted (its files are
/// known).
fn extracted_twin(core: &Core, sha256: &str) -> Option<i64> {
    let conn = core.db.conn().ok()?;
    extracted_twin_on(&conn, sha256)
}

fn extracted_twin_on(conn: &r2d2_sqlite::rusqlite::Connection, sha256: &str) -> Option<i64> {
    conn.query_row(
            "SELECT l.id FROM library_files l
             WHERE l.sha256 = ?1 COLLATE NOCASE
               AND EXISTS (SELECT 1 FROM archive_files a WHERE a.archive_id = l.id)
             LIMIT 1",
            [sha256],
            |r| r.get(0),
        )
        .ok()
}

/// Whether an archive (by its SHA-256) holds only images and videos, every
/// one of them in each of `clients` (present, or deleted there). Such an
/// archive counts as had: it isn't downloaded again.
pub(crate) fn archive_in_hydrus(core: &Core, sha256: &str, clients: &[String]) -> bool {
    if clients.is_empty() {
        return false;
    }
    extracted_twin(core, sha256).is_some_and(|id| media_archive_in_hydrus(core, id, clients))
}

/// Whether any client set up now has every image and video of this archive.
pub(crate) fn archive_in_any_client_on(
    conn: &r2d2_sqlite::rusqlite::Connection,
    clients: &[HydrusClient],
    sha256: &str,
) -> bool {
    !clients.is_empty() && extracted_twin_on(conn, sha256).is_some_and(|id| {
        clients.iter().any(|c| media_archive_in_hydrus_on(conn, id, std::slice::from_ref(&c.id)))
    })
}

/// What sending a library file ran into, for the post page: a skip
/// reason, the last error, or an archive's note.
pub fn note_for_on(conn: &r2d2_sqlite::rusqlite::Connection, library_id: i64) -> Option<String> {
    conn.prepare_cached(
        "SELECT error FROM hydrus_sync
         WHERE library_id = ?1 AND state IN ('skipped', 'retry', 'done') AND error IS NOT NULL
         ORDER BY updated_at DESC LIMIT 1",
    )
    .ok()?
    .query_row([library_id], |r| r.get(0))
    .ok()
}

/// The same, for an extracted archive by library id.
fn media_archive_in_hydrus(core: &Core, id: i64, clients: &[String]) -> bool {
    if clients.is_empty() {
        return false;
    }
    let Ok(conn) = core.db.conn() else {
        return false;
    };
    media_archive_in_hydrus_on(&conn, id, clients)
}

fn media_archive_in_hydrus_on(conn: &r2d2_sqlite::rusqlite::Connection, id: i64, clients: &[String]) -> bool {
    let contents = sort_members(read_members(conn, id).unwrap_or_default());
    if contents.media.is_empty() || !contents.other.is_empty() || !contents.nested.is_empty() {
        return false;
    }
    let Ok(mut st) = conn.prepare_cached(
        "SELECT 1 FROM hydrus_files WHERE client_id = ?1 AND sha256 = ?2
           AND state IN ('present', 'deleted', 'trashed')",
    ) else {
        return false;
    };
    contents.media.iter().all(|m| {
        clients
            .iter()
            .all(|c| st.exists(params![c, m.sha]).unwrap_or(false))
    })
}

fn archive_password(core: &Core, id: i64) -> Option<String> {
    core.db
        .conn()
        .ok()?
        .query_row(
            "SELECT password FROM archive_passwords WHERE archive_id = ?1",
            [id],
            |r| r.get(0),
        )
        .ok()
}

/// Only a proven password tied to the current archive hash is eligible.
fn public_mirror_password(core: &Core, id: i64, archive_sha: &str) -> Option<String> {
    core.db.conn().ok()?.query_row(
        "SELECT a.password FROM archive_passwords a JOIN library_files l ON l.id=a.archive_id
         WHERE a.archive_id=?1 AND length(a.public_mirror_sha)=64 AND a.public_mirror_sha=l.sha256 COLLATE NOCASE
           AND a.public_mirror_sha=?2 COLLATE NOCASE",
        params![id, archive_sha], |r| r.get(0)
    ).ok()
}

/// An archive was extracted (again): look at it afresh.
pub fn archive_changed(core: &Core, library_id: i64) {
    if let Ok(conn) = core.db.conn() {
        let _ = conn.execute(
            "DELETE FROM hydrus_sync WHERE library_id = ?1 AND state != 'other'",
            [library_id],
        );
    }
}

/// "3 other files kept (a.psd, b.pdf…)".
fn listing(what: &str, items: &[String]) -> String {
    let mut names: Vec<&str> = items
        .iter()
        .take(3)
        .map(|r| r.rsplit('/').next().unwrap_or(r))
        .collect();
    if items.len() > 3 {
        names.push("…");
    }
    format!("{} {what} ({})", items.len(), names.join(", "))
}

/// Send what an archive holds: extract it if that wasn't done yet, then
/// import its images and videos, each with the post's metadata plus
/// `archive:<name>`, its path inside and the password. Anything else in it
/// stays in the archive, which is kept (or also imported as it is, by the
/// settings). Returns the state to record and a note for the post page.
async fn send_archive(
    core: &Arc<Core>,
    api: &Api,
    c: &HydrusClient,
    tag_service: &str,
    session: &mut Session,
    row: &Row,
    job: &crate::activity::Running,
) -> Result<(&'static str, Option<String>)> {
    let skipped = |why: String| Ok(("skipped", Some(why)));
    if crate::extract::split_part(&row.name).is_some_and(|(_, _, part)| part > 1) || crate::extract::spanned_zip_part(&row.name).is_some() {
        return skipped("part of a split archive (sent with its first part)".into());
    }
    let path = Path::new(&row.dest);
    // The archive whose extracted files are sent: this one, or the same
    // archive elsewhere when this copy wasn't downloaded (Hydrus had
    // everything in it).
    let mut source = row.id;
    let folder = if path.is_dir() {
        Some(path.to_path_buf())
    } else if !path.is_file() {
        match row.sha256.as_deref().and_then(|h| extracted_twin(core, h)) {
            Some(id) => {
                source = id;
                crate::media::extracted_folder_of(core, id)
            }
            None => return skipped("not on disk".into()),
        }
    } else if !crate::extract::is_archive(path) {
        return skipped("an archive type The Argonaut can't open".into());
    } else if crate::extract::is_later_volume(path) {
        return skipped("part of a split archive (sent with its first part)".into());
    } else if let Some(f) = crate::media::extracted_folder_of(core, row.id) {
        Some(f)
    } else {
        if !EXTRACTING.lock().unwrap().insert(row.dest.clone()) {
            return Err(Error::other("being extracted"));
        }
        let r = crate::archives::extract_file(core, row.id, None, None).await;
        EXTRACTING.lock().unwrap().remove(&row.dest);
        match r {
            Ok(crate::extract::Outcome::Done { dest, .. }) => Some(PathBuf::from(dest)),
            Ok(crate::extract::Outcome::NeedsPassword { .. }) => {
                return skipped("needs a password: none from the post or the site opened it".into())
            }
            Err(e) => return skipped(format!("couldn't extract it: {e}")),
        }
    };
    let contents = sort_members(members_of(core, source, folder.as_deref()).await?);
    let password = archive_password(core, source);
    let archive_name = if path.is_dir() {
        row.name.clone()
    } else {
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| row.name.clone())
    };

    let hashes: Vec<String> = {
        let mut seen = HashSet::new();
        contents
            .media
            .iter()
            .map(|m| m.sha.clone())
            .filter(|h| seen.insert(h.clone()))
            .collect()
    };
    let mut known: HashMap<String, FileState> = HashMap::new();
    let mut times: HashMap<String, HashMap<String, i64>> = HashMap::new();
    for chunk in hashes.chunks(100) {
        let states = api.file_states(chunk).await?;
        record_states(core, &c.id, &states)?;
        let present: Vec<String> = states
            .iter()
            .filter(|k| k.state == "present")
            .map(|k| k.hash.clone())
            .collect();
        if !session.no_times && !present.is_empty() {
            times.extend(api.modified_times(&present).await.unwrap_or_default());
        }
        known.extend(states.into_iter().map(|s| (s.hash.clone(), s)));
    }

    let mut sent = 0usize;
    let mut imported = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let mut failed_count = 0usize;
    let mut terminal_failure = false;
    let mut import_retry = false;
    let mut verified = 0;
    let mut unverified = 0;
    let mut paused = false;
    for (i, m) in contents.media.iter().enumerate() {
        if imports_paused(core)? {
            paused = true;
            break;
        }
        session.send_progress.detail(job, &c.name, &format!("{} · Member {}/{}", row.name, i+1, contents.media.len()));
        let file = folder
            .as_ref()
            .map(|f| f.join(&m.rel))
            .filter(|f| f.is_file());
        // Cleaned up after an earlier import: metadata only.
        if file.is_none() && known.get(&m.sha).map(|k| k.state) != Some("present") {
            continue;
        }
        let name = m.rel.rsplit('/').next().unwrap_or(&m.rel).to_string();
        let mut extra = Extra {
            path: file.map(|f| f.to_string_lossy().into_owned()),
            name: Some(name),
            tags: vec![("archive", format!("archive:{archive_name}"))],
            notes: Vec::new(),
        };
        if m.rel.contains('/') {
            extra
                .tags
                .push(("archive", format!("archive path:{}", m.rel)));
        }
        let extra = extra.with_password(password.as_deref());
        match send_one(
            core,
            api,
            c,
            tag_service,
            session,
            row,
            &m.sha,
            known.get(&m.sha),
            times.get(&m.sha),
            &extra,
            job,
        )
        .await
        {
            Ok((state, note)) => {
                if state == "done" {
                    sent += 1;
                    verified += (note == Some(VERIFIED_IMPORT)) as usize;
                    unverified += (note == Some(UNMAPPED_IMPORT)) as usize;
                    if known.get(&m.sha).map(|k| k.state) != Some("present") {
                        imported.push(m.sha.clone());
                    }
                }
            }
            Err(e @ (Error::NetworkPaused | Error::Unreachable(_) | Error::Unauthorized(_))) => return Err(e),
            Err(e) => {
                log::warn!("hydrus {}: {} in {}: {e}", c.name, m.rel, row.name);
                let reason = e.to_string();
                terminal_failure |= reason.starts_with(IMPORT_INTEGRITY);
                import_retry |= reason.starts_with(IMPORT_RETRY);
                failed_count += 1;
                if failed.len() < 20 {
                    failed.push(format!("{} ({reason})", m.rel));
                }
            }
        }
    }
    refresh_import_states(core, api, &c.id, &imported).await?;
    if failed_count > 0 {
        let reason = format!("{failed_count} of its files didn't go in: {}{}",
            failed.join(", "), if failed_count > failed.len() { ", …" } else { "" });
        // Keep the archive and successful members; don't retry a proven
        // corrupt member on every pass. Explicit Resend can revisit it.
        if terminal_failure {
            return skipped(format!("{IMPORT_INTEGRITY}{reason}"));
        }
        let prefix = if import_retry { IMPORT_RETRY } else { "" };
        return Err(Error::other(format!("{prefix}{reason}")));
    }

    // A partially sent archive is still pending, not failed or completed.
    // Earlier member failures were handled above, and confirmed imports
    // were recorded before leaving.
    if paused || imports_paused(core)? {
        return Ok(("paused", None));
    }

    // The archive itself: imported as it is when it holds more than media
    // and the settings say so.
    let settings = core.settings().hydrus;
    let mut notes: Vec<String> = Vec::new();
    if !contents.media.is_empty() {
        notes.push(format!(
            "{sent} image{} and video{} from it sent",
            if sent == 1 { "" } else { "s" },
            if sent == 1 { "" } else { "s" }
        ));
    }
    if verified + unverified > 0 {
        notes.push(format!("Hydrus destination SHA-256: {verified} verified, {unverified} unverified (no local mapping)"));
    }
    if !contents.other.is_empty() {
        if settings.archive_other == "import" && path.is_file() {
            let sha = match row.sha256.clone().filter(|h| h.len() == 64) {
                Some(h) => h.to_ascii_lowercase(),
                None => {
                    let dest = row.dest.clone();
                    tokio::task::spawn_blocking(move || sha256_of(Path::new(&dest)))
                        .await
                        .map_err(|e| Error::other(e.to_string()))??
                }
            };
            let states = api.file_states(std::slice::from_ref(&sha)).await?;
            record_states(core, &c.id, &states)?;
            // Repository tags belong to the exact verified archive hash,
            // never to extracted members. The source may be an extracted twin.
            let public_password = public_mirror_password(core, source, &sha);
            let extra = Extra::default().with_password(password.as_deref()).with_public_mirror_password(public_password.as_deref());
            if imports_paused(core)? { return Ok(("paused", None)); }
            let (state, note) = send_one(
                core,
                api,
                c,
                tag_service,
                session,
                row,
                &sha,
                states.first(),
                None,
                &extra,
                job,
            )
            .await?;
            if state == "done" && states.first().map(|k| k.state) != Some("present") {
                refresh_import_states(core, api, &c.id, std::slice::from_ref(&sha)).await?;
            }
            notes.push(format!(
                "imported as it is for its {}",
                listing("other files", &contents.other)
            ));
            if let Some(note) = note { notes.push(note.to_owned()); }
        } else {
            notes.push(format!(
                "kept for its {}",
                listing("other files", &contents.other)
            ));
        }
    }
    if !contents.nested.is_empty() {
        notes.push(format!(
            "kept: has {}, not opened",
            listing("archives inside", &contents.nested)
        ));
    }
    if contents.media.is_empty() && contents.other.is_empty() && contents.nested.is_empty() {
        notes.push("nothing in it to send".into());
    }
    Ok(("done", Some(notes.join("; "))))
}

/// A destructive archive action needs stricter proof than deduplication,
/// which intentionally treats deleted and trashed files as already-known.
fn archive_drop_members(core: &Core, row: &Row, folder: &Path, targets: &[String]) -> Result<Option<Vec<Member>>> {
    if targets.is_empty() || crate::activity::archive_busy(row.id) {
        return Ok(None);
    }
    let conn = core.db.conn()?;
    let same: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM library_files WHERE id=?1 AND dest=?2 AND extracted_to=?3 AND quality IS NULL AND missing_at IS NULL)",
        params![row.id, row.dest, folder.to_string_lossy()], |r| r.get(0),
    )?;
    if !same { return Ok(None); }
    for id in targets {
        let done: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM hydrus_sync WHERE client_id=?1 AND library_id=?2 AND state='done')",
            params![id, row.id], |r| r.get(0),
        )?;
        if !done { return Ok(None); }
    }
    let contents = sort_members(read_members(&conn, row.id)?);
    if contents.media.is_empty() || !contents.other.is_empty() || !contents.nested.is_empty() {
        return Ok(None);
    }
    Ok(Some(contents.media))
}

/// Once every client an archive of only images and videos goes to has what
/// was inside, delete the archive (Settings); its extracted files stay.
async fn drop_media_archive(core: &Arc<Core>, row: &Row) {
    let settings = core.settings().hydrus;
    let allow = || core.settings().hydrus.drop_media_archives && !imports_paused(core).unwrap_or(true);
    if !allow() || !Path::new(&row.dest).is_file() { return; }
    let Some(folder) = crate::media::extracted_folder_of(core, row.id) else { return; };
    let resolver = Targets::load(core);
    let targets = resolver.ids(&row.site, &row.service, &row.creator_id, &row.post_id);
    let Ok(Some(members)) = archive_drop_members(core, row, &folder, targets) else { return; };
    let mut hashes: Vec<_> = members.iter().map(|m| m.sha.clone()).collect();
    hashes.sort_unstable();
    hashes.dedup();
    for id in targets {
        let Some(client) = settings.clients.iter().find(|c| &c.id == id) else { return; };
        if !core.hydrus.is_online(id) || !allow() { return; }
        let Ok(api) = Api::for_core(core, client) else { return; };
        for chunk in hashes.chunks(100) {
            let Ok(states) = api.file_states(chunk).await else { return; };
            if record_states(core, id, &states).is_err() { return; }
            // The normal loose-file round learns shard mappings after its
            // imports. Archive-only batches need the same opportunity now.
            learn_folders(core, &api, client, chunk).await;
            for sha in chunk {
                if !allow() { return; }
                let Some(state) = states.iter().find(|s| s.hash.eq_ignore_ascii_case(sha) && s.state == "present") else { return; };
                // No mapped byte proof means keep the archive, even when
                // Hydrus's API says it was previously imported.
                if !matches!(verify_import_destination(core, &api, client, sha, Some(state)).await, Ok(VERIFIED_IMPORT)) {
                    return;
                }
            }
        }
    }

    // The source, route and manifest may have changed while Hydrus was
    // queried. Never delete a different set of volumes from the original.
    let _save = core.content_commit.lock().await;
    if !allow() { return; }
    let current = Targets::load(core);
    let current_targets = current.ids(&row.site, &row.service, &row.creator_id, &row.post_id);
    if current_targets != targets
        || archive_drop_members(core, row, &folder, targets).ok().flatten().as_ref() != Some(&members) {
        return;
    }
    let root = core.download_root();
    let volumes = crate::extract::volumes(Path::new(&row.dest));
    if volumes.is_empty() { return; }
    let mut protected = Vec::new();
    for client in &core.settings().hydrus.clients {
        let Ok(map) = crate::hydrus_store::folder_map(core, &client.id) else { return; };
        for dir in map.into_values().chain(client.storage_roots.iter().cloned()) {
            if let Ok(path) = Path::new(&dir).canonicalize() { protected.push(path); }
        }
    }
    let Ok(conn) = core.db.conn() else { return; };
    let mut source = Vec::new();
    for path in &volumes {
        if !crate::download::managed_file(&root, path)
            || path.canonicalize().ok().is_none_or(|path| protected.iter().any(|dir| path.starts_with(dir))) {
            return;
        }
        let Ok((sha, count)) = conn.query_row(
            &format!("SELECT sha256,(SELECT count(*) FROM library_files WHERE dest=?1 COLLATE {}) FROM library_files
             WHERE dest=?1 AND site=?2 AND service=?3 AND creator_id=?4 AND post_id=?5
               AND missing_at IS NULL AND quality IS NULL", crate::download::PATH_COLLATION),
            params![path.to_string_lossy(), row.site, row.service, row.creator_id, row.post_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        ) else { return; };
        if count != 1 { return; }
        source.push((path.clone(), sha));
    }
    drop(conn);
    let checked = tokio::task::spawn_blocking(move || source.iter().all(|(path, sha)| {
        crate::library_verify::verify_path(path, &root, sha) == crate::library_verify::Outcome::Matched
    })).await.unwrap_or(false);
    // The existing archive setting retains local extracted members; require
    // those real files still match the archive index before deleting volumes.
    let dir = folder.clone();
    let manifest = members.clone();
    let local = tokio::task::spawn_blocking(move || manifest.iter().all(|member| {
        let Some((path, _)) = crate::media::checked_member_paths(&dir, &member.rel) else { return false; };
        crate::download::managed_file(&dir, &path)
            && crate::library_verify::verify_path(&path, &dir, &member.sha) == crate::library_verify::Outcome::Matched
    })).await.unwrap_or(false);
    if !checked || !local || !allow()
        || volumes != crate::extract::volumes(Path::new(&row.dest))
        || archive_drop_members(core, row, &folder, targets).ok().flatten().as_ref() != Some(&members)
        || Targets::load(core).ids(&row.site, &row.service, &row.creator_id, &row.post_id) != targets {
        return;
    }
    match core.after_extract(row.id, &folder.to_string_lossy(), true) {
        Ok(true) => log::info!("hydrus: deleted {} (all media members verified in Hydrus)", row.name),
        Ok(false) => {}
        Err(e) => log::warn!("hydrus: deleting {}: {e}", row.name),
    }
}

/// A URL-only repair of already-known files. No files are hashed, imported,
/// moved, or deleted, and the normal sync queue's completion state is unchanged.
#[derive(Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UrlRepair {
    pub checked: usize,
    pub refreshed: usize,
    pub failed: usize,
}

pub async fn repair_urls(core: &Arc<Core>, client_id: &str) -> Result<UrlRepair> {
    let c = core.settings().hydrus.clients.into_iter()
        .find(|c| c.id == client_id && c.enabled).ok_or(Error::NotFound)?;
    let api = Api::for_core(core, &c)?;
    let targets = Targets::load(core);
    let job = crate::activity::start("hydrus", "Repairing Hydrus URL associations");
    let mut result = UrlRepair::default();
    let mut session = Session::default();
    let mut after = 0i64;
    let valid_sha = |hash: &str| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit());
    loop {
        let candidates = {
            let conn = core.db.conn()?;
            let mut st = conn.prepare_cached(
                "SELECT id, site, service, creator_id, post_id, url, dest, name, sha256
                 FROM library_files WHERE id > ?1 AND quality IS NULL
                 ORDER BY id LIMIT 100",
            )?;
            let rows = st.query_map([after], |r| Ok(Row {
                id: r.get(0)?,
                site: r.get(1)?,
                service: r.get(2)?,
                creator_id: r.get(3)?,
                post_id: r.get(4)?,
                url: r.get(5)?,
                dest: r.get(6)?,
                name: r.get(7)?,
                sha256: r.get(8)?,
            }))?.collect::<std::result::Result<Vec<_>, _>>()?;
            let Some(last) = rows.last() else { break };
            after = last.id;
            let mut candidates = Vec::new();
            for row in rows {
                if !targets.ids(&row.site, &row.service, &row.creator_id, &row.post_id)
                    .iter().any(|id| id == client_id) {
                    continue;
                }
                // Archive members are indexed when extracted; use those
                // hashes as well, without opening or re-extracting anything.
                let mut hashes: HashSet<String> = row.sha256.iter()
                    .filter(|hash| valid_sha(hash))
                    .map(|hash| hash.to_ascii_lowercase()).collect();
                hashes.extend(sort_members(read_members(&conn, row.id)?).media
                    .into_iter().filter(|m| valid_sha(&m.sha)).map(|m| m.sha));
                candidates.extend(hashes.into_iter().map(|hash| (row.clone(), hash)));
            }
            candidates
        };
        for chunk in candidates.chunks(100) {
            let hashes: Vec<String> = chunk.iter().map(|(_, hash)| hash.clone()).collect::<HashSet<_>>().into_iter().collect();
            // Never trust the local storage filename or old API state as
            // current Hydrus membership for a metadata write.
            let present: HashSet<String> = api.file_states(&hashes).await?.into_iter()
                .filter(|state| state.state == "present").map(|state| state.hash).collect();
            for (row, sha) in chunk {
                result.checked += 1;
                if present.contains(sha) {
                    let booru_posts = if crate::boorus::is_booru_post(&row.post_id)
                        || core.settings().boorus.send_to_hydrus {
                        booru_posts_of(core, row.id, sha)
                    } else {
                        Vec::new()
                    };
                    match send_urls(core, &api, &c, &mut session, row, sha, &booru_posts).await {
                        Ok(()) => result.refreshed += 1,
                        Err(Error::Other(_)) => result.failed += 1,
                        Err(e) => return Err(e),
                    }
                    if core.hydrus.is_busy(client_id) {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                }
                job.detail(format!("{} · {} checked, {} refreshed, {} failed", c.name, result.checked, result.refreshed, result.failed));
            }
        }
    }
    Ok(result)
}

/// What "Find files Hydrus has" found.
#[derive(Debug, Default, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FoundInHydrus {
    /// Files not downloaded yet that were looked up.
    pub checked: usize,
    /// Of those, the ones every client they go to has: now in the library.
    pub found: usize,
    /// Looked up by URL (no hash known).
    pub by_url: usize,
}

/// Look up the files of cached posts that aren't in the library yet, by
/// hash where the site gives one (in batches) and else by URL, and record
/// the ones Hydrus already has (from its own downloaders, or an earlier
/// install) as downloaded, without downloading or hashing anything.
pub async fn find_in_hydrus(core: &Arc<Core>, client_id: &str) -> Result<FoundInHydrus> {
    /// URL lookups are one request each: at most this many per run.
    const MAX_URLS: usize = 2000;
    let c = core
        .settings()
        .hydrus
        .clients
        .into_iter()
        .find(|c| c.id == client_id)
        .ok_or(Error::NotFound)?;
    let api = Api::for_core(core, &c)?;
    let targets = Targets::load(core);
    let mut settings = core.settings();
    settings.download_root = core.download_root().to_string_lossy().into_owned();
    let mut out = FoundInHydrus::default();
    // (post, file index)
    let mut by_hash: Vec<(Arc<Post>, usize, String)> = Vec::new();
    let mut by_url: Vec<(Arc<Post>, usize)> = Vec::new();
    let mut after = (String::new(), String::new(), String::new(), String::new());
    loop {
        let page: Vec<(String, String, String, String, String)> = {
            let conn = core.db.conn()?;
            let mut st = conn.prepare_cached(
                "SELECT site, service, creator_id, id, data FROM posts
                 WHERE (site, service, creator_id, id) > (?1, ?2, ?3, ?4)
                 ORDER BY site, service, creator_id, id LIMIT 500",
            )?;
            let rows = st
                .query_map(params![after.0, after.1, after.2, after.3], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        let Some(last) = page.last() else { break };
        after = (
            last.0.clone(),
            last.1.clone(),
            last.2.clone(),
            last.3.clone(),
        );
        let conn = core.db.conn()?;
        let mut have = conn.prepare_cached(
            "SELECT 1 FROM library_files WHERE site = ?1 AND service = ?2 AND creator_id = ?3 AND post_id = ?4 AND url = ?5",
        )?;
        for (site, service, creator_id, id, data) in page {
            if !targets
                .ids(&site, &service, &creator_id, &id)
                .iter()
                .any(|x| x == client_id)
            {
                continue;
            }
            let Ok(post) = serde_json::from_str::<Post>(&data) else {
                continue;
            };
            let post = Arc::new(post);
            for (i, f) in post.files.iter().enumerate() {
                if have
                    .exists(params![site, service, creator_id, id, f.url])
                    .unwrap_or(true)
                {
                    continue;
                }
                match f.sha256.as_deref().filter(|h| h.len() == 64) {
                    Some(h) => by_hash.push((post.clone(), i, h.to_ascii_lowercase())),
                    None if f.url.starts_with("http") && by_url.len() < MAX_URLS
                        && crate::external::detect(&f.url) != Some(crate::external::Host::Filen) => {
                        by_url.push((post.clone(), i))
                    }
                    None => {}
                }
            }
        }
    }
    out.checked = by_hash.len() + by_url.len();
    let total = out.checked;
    let mut done = 0usize;

    // A hit counts when every client the file goes to has it.
    let in_all = |core: &Core, post: &Post, sha: &str| -> bool {
        let ids = targets.ids(
            post.site.as_str(),
            &post.service,
            &post.creator_id,
            &post.id,
        );
        !ids.is_empty()
            && ids
                .iter()
                .all(|id| known_state(core, id, sha).is_some_and(|s| s.0 == "present"))
    };
    for chunk in by_hash.chunks(100) {
        set_activity(
            core,
            client_id,
            format!("Looking for files ({done} of {total})"),
        );
        let hashes: Vec<String> = chunk.iter().map(|x| x.2.clone()).collect();
        let states = api.file_states(&hashes).await?;
        record_states(core, client_id, &states)?;
        for (post, i, sha) in chunk {
            if in_all(core, post, sha) {
                record_found(core, &settings, post, *i, sha)?;
                out.found += 1;
            }
        }
        done += chunk.len();
    }
    for (post, i) in &by_url {
        if done % 25 == 0 {
            set_activity(
                core,
                client_id,
                format!("Looking for files ({done} of {total})"),
            );
        }
        done += 1;
        out.by_url += 1;
        let url = &post.files[*i].url;
        let files = api.url_files(url).await?;
        let hit = files
            .iter()
            .find(|(st, _)| *st == 1 || *st == 2)
            .map(|(_, h)| h.to_ascii_lowercase());
        if let Some(sha) = hit {
            record_states(
                core,
                client_id,
                &[FileState {
                    hash: sha.clone(),
                    state: "present",
                    ext: None,
                    inbox: None,
                }],
            )?;
            if in_all(core, post, &sha) {
                record_found(core, &settings, post, *i, &sha)?;
                out.found += 1;
            }
        }
    }
    set_activity(core, client_id, String::new());
    update_counts(core, client_id);
    if out.found > 0 {
        core.hydrus.push_wake.notify_one();
    }
    log::info!(
        "hydrus {}: looked up {} files ({} by URL), {} already there",
        c.name,
        out.checked,
        out.by_url,
        out.found
    );
    Ok(out)
}

/// A file Hydrus has: into the library where it would have been
/// downloaded to (it plays from Hydrus), and out of the queue.
fn record_found(
    core: &Core,
    settings: &crate::settings::Settings,
    post: &Post,
    idx: usize,
    sha: &str,
) -> Result<()> {
    let f = &post.files[idx];
    let name = post
        .creator_name
        .clone()
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| post.creator_id.clone());
    let pp = crate::creator_paths::post_paths(&core.db, settings, post, &name)?;
    let dest = pp.post_dir.join(crate::paths::file_name(
        settings,
        post,
        f,
        idx,
        post.files.len(),
    ));
    let conn = core.db.conn()?;
    let (site, service, creator_id, post_id) = (
        post.site.as_str(),
        &post.service,
        &post.creator_id,
        &post.id,
    );
    conn.execute(
        "INSERT OR IGNORE INTO library_files
           (site, service, creator_id, post_id, url, dest, name, sha256, size, completed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            site,
            service,
            creator_id,
            post_id,
            f.url,
            dest.to_string_lossy(),
            f.name,
            sha,
            f.size,
            now()
        ],
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO library_posts (site, service, creator_id, post_id, file_count, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![site, service, creator_id, post_id, post.files.len() as i64, now()],
    )?;
    conn.execute(
        "UPDATE downloads SET status = 'done', error = NULL, sha256 = ?6, updated_at = ?7
         WHERE site = ?1 AND service = ?2 AND creator_id = ?3 AND post_id = ?4 AND url = ?5
           AND status IN ('queued', 'failed', 'paused')",
        params![site, service, creator_id, post_id, f.url, sha, now()],
    )?;
    Ok(())
}

/// Files whose state hasn't been checked for a day are looked up again (a
/// batch at a time), since files get deleted or imported in Hydrus outside
/// The Argonaut. A sent file deleted there is left alone from then on; one
/// imported again gets its metadata again.
async fn recheck_states(core: &Arc<Core>, c: &HydrusClient) -> Result<usize> {
    const BATCH: i64 = 200;
    let stale: Vec<String> = {
        let conn = core.db.conn()?;
        let mut st = conn.prepare_cached(
            "SELECT sha256 FROM hydrus_files WHERE client_id = ?1 AND checked_at < ?2
             ORDER BY checked_at LIMIT ?3",
        )?;
        let rows = st
            .query_map(params![c.id, now() - 86_400, BATCH], |r| r.get(0))?
            .collect::<std::result::Result<Vec<String>, _>>()?;
        rows
    };
    if stale.is_empty() {
        return Ok(0);
    }
    let api = Api::for_core(core, c)?;
    let states = api.file_states(&stale).await?;
    let was_present = present_of(core, &c.id, &stale)?;
    record_states(core, &c.id, &states)?;
    let gone_now: Vec<String> = states
        .iter()
        .filter(|s| s.state != "present" && s.state != "absent" && was_present.contains(&s.hash))
        .map(|s| s.hash.clone())
        .collect();
    let conn = core.db.conn()?;
    for s in &states {
        let gone = s.state != "present";
        conn.execute(
            if gone {
                "UPDATE hydrus_sync SET state = 'deleted', updated_at = ?3
                 WHERE client_id = ?1 AND state = 'done'
                   AND library_id IN (SELECT id FROM library_files WHERE sha256 = ?2)"
            } else {
                "DELETE FROM hydrus_sync WHERE client_id = ?1 AND state = 'deleted'
                   AND library_id IN (SELECT id FROM library_files WHERE sha256 = ?2)
                   AND ?3 > 0"
            },
            params![c.id, s.hash, now()],
        )?;
    }
    drop(conn);
    deleted_in_hydrus(core, c, &gone_now);
    Ok(states.len())
}

/// Which of these files the client had (as last checked).
fn present_of(core: &Core, client_id: &str, hashes: &[String]) -> Result<HashSet<String>> {
    let conn = core.db.conn()?;
    let mut st = conn.prepare_cached(
        "SELECT 1 FROM hydrus_files WHERE client_id = ?1 AND sha256 = ?2 AND state = 'present'",
    )?;
    let mut out = HashSet::new();
    for h in hashes {
        if st.exists(params![client_id, h])? {
            out.insert(h.clone());
        }
    }
    Ok(out)
}

/// Files the user trashed or deleted in Hydrus (that it had before): with
/// the settings on, they're blocked and/or deleted here too.
fn deleted_in_hydrus(core: &Core, c: &HydrusClient, hashes: &[String]) {
    if hashes.is_empty() {
        return;
    }
    let s = core.settings().hydrus;
    if s.block_hydrus_deleted {
        match core.block_hashes(hashes, &format!("hydrus:{}", c.name)) {
            Ok(n) if n > 0 => log::info!("hydrus {}: blocked {n} files deleted there", c.name),
            Ok(_) => {}
            Err(e) => log::warn!("hydrus {}: blocking deleted files: {e}", c.name),
        }
    }
    if s.delete_with_hydrus {
        match core.delete_library_by_hashes(hashes) {
            Ok(r) if r.files > 0 => {
                log::info!("hydrus {}: deleted {} files here that were deleted there", c.name, r.files);
                use tauri::Emitter;
                let _ = core.app.emit("library-changed", ());
            }
            Ok(_) => {}
            Err(e) => log::warn!("hydrus {}: deleting files deleted there: {e}", c.name),
        }
    }
}

/// Deletions both ways, every few minutes while the client is online:
/// files deleted here go to its trash (setting), and files newly in its
/// trash are handled as `deleted_in_hydrus` says. Files deleted from the
/// trash for good are found by the daily re-check.
async fn sync_deletions(core: &Arc<Core>, c: &HydrusClient) -> Result<()> {
    let s = core.settings().hydrus;
    let api = Api::for_core(core, c)?;
    if s.delete_in_hydrus {
        let queued: Vec<String> = {
            let conn = core.db.conn()?;
            let mut st =
                conn.prepare("SELECT sha256 FROM hydrus_to_trash WHERE client_id = ?1 LIMIT 200")?;
            let v = st.query_map([&c.id], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
            v
        };
        if !queued.is_empty() {
            let states = api.file_states(&queued).await?;
            let here: Vec<String> = states
                .iter()
                .filter(|x| x.state == "present")
                .map(|x| x.hash.clone())
                .collect();
            if !here.is_empty() {
                api.delete_files(&here).await?;
                log::info!("hydrus {}: moved {} files deleted here to its trash", c.name, here.len());
                let trashed: Vec<FileState> = here
                    .iter()
                    .map(|h| FileState { hash: h.clone(), state: "trashed", ext: None, inbox: None })
                    .collect();
                record_states(core, &c.id, &trashed)?;
            }
            let conn = core.db.conn()?;
            for h in &queued {
                conn.execute(
                    "DELETE FROM hydrus_to_trash WHERE client_id = ?1 AND sha256 = ?2",
                    params![c.id, h],
                )?;
            }
        }
    }
    if s.delete_with_hydrus || s.block_hydrus_deleted {
        let trash = api.trashed_hashes().await?;
        let newly: Vec<String> = present_of(core, &c.id, &trash)?.into_iter().collect();
        if !newly.is_empty() {
            let states: Vec<FileState> = newly
                .iter()
                .map(|h| FileState { hash: h.clone(), state: "trashed", ext: None, inbox: None })
                .collect();
            record_states(core, &c.id, &states)?;
            let conn = core.db.conn()?;
            for h in &newly {
                conn.execute(
                    "UPDATE hydrus_sync SET state = 'deleted', updated_at = ?3
                     WHERE client_id = ?1 AND state = 'done'
                       AND library_id IN (SELECT id FROM library_files WHERE sha256 = ?2)",
                    params![c.id, h, now()],
                )?;
            }
            drop(conn);
            deleted_in_hydrus(core, c, &newly);
            update_counts(core, &c.id);
        }
    }
    Ok(())
}

/// Ask where files are for storage folders not in the map yet (one file
/// per folder).
async fn learn_folders(core: &Arc<Core>, api: &Api, c: &HydrusClient, hashes: &[String]) {
    let Ok(map) = crate::hydrus_store::folder_map(core, &c.id) else {
        return;
    };
    let mut asked = HashSet::new();
    let mut changed = false;
    for h in hashes {
        let p2 = h.get(..2).unwrap_or("").to_string();
        let p3 = h.get(..3).unwrap_or("").to_string();
        if map.contains_key(&p2) || map.contains_key(&p3) || !asked.insert(p2) {
            continue;
        }
        if crate::hydrus_store::file_in_client(core, &c.id, h).is_some() {
            continue;
        }
        let present = core
            .db
            .conn()
            .ok()
            .and_then(|conn| {
                conn.query_row(
                    "SELECT state FROM hydrus_files WHERE client_id = ?1 AND sha256 = ?2",
                    params![c.id, h],
                    |r| r.get::<_, String>(0),
                )
                .ok()
            })
            .is_some_and(|s| s == "present");
        if !present {
            continue;
        }
        match api.file_path(h).await {
            Ok(Some(path)) => {
                changed |=
                    crate::hydrus_store::learn_from_path(core, &c.id, &path).unwrap_or(false);
            }
            _ => break,
        }
    }
    if changed {
        if let Ok(r) = crate::hydrus_store::refresh(core, c) {
            if core
                .hydrus
                .set_progress(&c.id, |p| (p.folders, p.folders_unreachable) = r)
            {
                crate::hydrus::emit_status(core);
            }
        }
    }
}

/// Keep sending to each client files go to while it is online.
pub fn spawn(core: Arc<Core>) {
    tauri::async_runtime::spawn(async move {
        let mut sessions: HashMap<String, Session> = HashMap::new();
        let mut last_deletions: HashMap<String, std::time::Instant> = HashMap::new();
        let mut sent_since_cleanup = true;
        let mut cleanup_cursor = 0;
        let mut last_cleanup = std::time::Instant::now();
        // Let the first status check run before anything is sent.
        tokio::time::sleep(Duration::from_secs(5)).await;
        loop {
            let mut more = false;
            let used = Targets::load(&core).used_clients();
            sessions.retain(|id, _| used.iter().any(|c| &c.id == id && c.enabled));
            for c in used.iter().filter(|c| c.enabled) {
                if Api::for_core(&core, c).is_ok_and(|api| api.network.is_paused()) {
                    if let Some(session) = sessions.get(&c.id) {
                        if let Some(job) = &session.job {
                            session.send_progress.detail(job, &c.name, "Paused");
                        }
                    }
                    set_activity(&core, &c.id, "Paused".into());
                    continue;
                }

                update_counts(&core, &c.id);
                let mut client_more = false;
                if core.hydrus.is_online(&c.id) {
                    let session = sessions.entry(c.id.clone()).or_default();
                    match round(&core, c, session).await {
                        Ok(m) => client_more = m,
                        Err(e) => {
                            log::warn!("hydrus {}: sending paused: {e}", c.name);
                        }
                    }
                }
                if !client_more
                    && core.hydrus.is_online(&c.id)
                    && last_deletions
                        .get(&c.id)
                        .is_none_or(|t: &std::time::Instant| t.elapsed() > Duration::from_secs(180))
                {
                    last_deletions.insert(c.id.clone(), std::time::Instant::now());
                    if let Err(e) = sync_deletions(&core, c).await {
                        log::info!("hydrus {}: syncing deletions: {e}", c.name);
                    }
                }
                if !client_more && core.hydrus.is_online(&c.id) {
                    match recheck_states(&core, c).await {
                        Ok(n) if n > 0 => update_counts(&core, &c.id),
                        Ok(_) => {}
                        Err(e) => log::info!("hydrus {}: re-checking files: {e}", c.name),
                    }
                }
                more |= client_more;
                if !client_more {
                    let waiting = counts(&core, &c.id).map(|x| x.0).unwrap_or(0);
                    let mut activity = if !core.hydrus.is_online(&c.id) {
                        format!("{waiting} items waiting for Hydrus")
                    } else if imports_paused(&core).unwrap_or(true) {
                        format!("Import paused · {waiting} items waiting")
                    } else if waiting > 0 {
                        format!("{waiting} items waiting to send or retry")
                    } else {
                        String::new()
                    };
                    if let Some(session) = sessions.get_mut(&c.id) {
                        let deliveries = session.review.pending();
                        if deliveries > 0 {
                            if !activity.is_empty() { activity.push_str(" · "); }
                            activity.push_str(&session.review.status());
                        }
                        if !activity.is_empty() {
                            if let Some(job) = &session.job {
                                session.send_progress.detail(job, &c.name, &activity);
                            }
                        } else {
                            session.job = None;
                        }
                    }
                    set_activity(&core, &c.id, activity);
                }
            }
            // Clients nothing goes to (any more) show no queue.
            for c in core.settings().hydrus.clients {
                if !used.iter().any(|u| u.id == c.id)
                    && core.hydrus.set_progress(&c.id, |p| {
                        p.pending = 0;
                        p.activity.clear();
                    })
                {
                    crate::hydrus::emit_status(&core);
                }
            }
            if more { sent_since_cleanup = true; }
            if core.settings().hydrus.clean_up && !used.is_empty() && !imports_paused(&core).unwrap_or(true) {
                // Clean up after sending, and hourly even while a deep
                // import queue is still busy. Never scan once per file.
                if (!more && sent_since_cleanup) || last_cleanup.elapsed() > Duration::from_secs(3600) {
                    sent_since_cleanup = false;
                    last_cleanup = std::time::Instant::now();
                    if !more { cleanup_cursor = 0; }
                    if let Err(e) = crate::hydrus_cleanup::run_automatic(&core, more.then_some(&mut cleanup_cursor)).await {
                        log::warn!("hydrus clean-up: {e}");
                    }
                }
            }
            if more {
                // Give the rest of the app (and Hydrus) room between rounds.
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(60)) => {}
                _ = core.hydrus.push_wake.notified() => {}
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overall_coverage_counts_unique_hashes_and_requires_all_routed_destinations() {
        let tmp = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&tmp.path().join("overall-hash.db")).unwrap();
        let conn = db.conn().unwrap();
        let a = "a".repeat(64);
        let b = "b".repeat(64);
        let c = "c".repeat(64);
        let a_upper = a.to_uppercase();
        for (id, creator, post, sha) in [
            (1,"one","1",Some(a.as_str())),
            (2,"two","booru-danbooru-4",Some(a_upper.as_str())),
            (3,"three","booru-gelbooru-8",Some(a.as_str())),
            (4,"one","2",Some(b.as_str())),
            (5,"one","3",Some(c.as_str())),
            (6,"one","4",None),
            (7,"unrouted","5",Some("malformed")),
        ] {
            conn.execute("INSERT INTO library_files(id,site,service,creator_id,post_id,url,dest,name,sha256,completed_at)
                VALUES(?1,'kemono','patreon',?2,?3,?4,?4,?4,?5,0)",
                params![id,creator,post,format!("file-{id}"),sha]).unwrap();
        }
        conn.execute("INSERT INTO hydrus_files(client_id,sha256,state,checked_at)
            VALUES('h1',?1,'present',0),('h1',?2,'present',0),('h1',?3,'trashed',0)",
            params![a,b,c]).unwrap();
        conn.execute("INSERT INTO hydrus_sync(client_id,library_id,state,updated_at)
            VALUES('h1',5,'done',0),('h2',2,'retry',0)", []).unwrap();
        let mut targets = Targets {
            clients: vec![HydrusClient { id:"h1".into(), ..Default::default() },
                HydrusClient { id:"h2".into(), ..Default::default() }],
            global: vec!["h1".into()], ..Default::default()
        };
        targets.posts.insert(("patreon".into(),"booru-danbooru-4".into()),vec!["h2".into()]);
        targets.creators.insert(("kemono".into(),"patreon".into(),"unrouted".into()),vec![]);
        let r = overall_counts_on(&conn, &targets).unwrap();
        assert_eq!((r.overall.sent,r.overall.waiting,r.overall.retrying,r.overall.deleted,r.unhashed),(1,1,1,1,1));
        assert_eq!((r.clients[0].sent,r.clients[0].deleted),(2,1));
        assert_eq!((r.clients[1].sent,r.clients[1].retrying),(0,1));
        conn.execute("INSERT INTO hydrus_files(client_id,sha256,state,checked_at) VALUES('h2',?1,'present',0)",[a]).unwrap();
        let r = overall_counts_on(&conn, &targets).unwrap();
        assert_eq!((r.overall.sent,r.overall.waiting,r.overall.deleted,r.overall.not_sent),(2,0,1,1));
        assert_eq!((r.clients[1].sent,r.clients[1].waiting),(1,0));
    }

    #[test]
    fn booru_coverage_deduplicates_per_site_and_respects_routing_and_hashes() {
        let tmp = tempfile::tempdir().unwrap();
        let db = crate::db::Db::open(&tmp.path().join("booru-sync.db")).unwrap();
        let conn = db.conn().unwrap();
        let sha = "a".repeat(64);
        let waiting = "b".repeat(64);
        let only_hydrus = "c".repeat(64);
        let conflict = "d".repeat(64);
        let md5 = "1".repeat(32);
        let md5_waiting = "2".repeat(32);
        let md5_hydrus = "3".repeat(32);
        for (n, post, hash, digest) in [
            (1, "booru-danbooru-1", &sha, &md5),
            (2, "booru-gelbooru-2", &sha, &md5),
            (3, "booru-danbooru-3", &waiting, &md5_waiting),
        ] {
            conn.execute("INSERT INTO library_files(id,site,service,creator_id,post_id,url,dest,name,sha256,md5,completed_at)
                VALUES(?1,'kemono','patreon','fixture',?2,?2,?2,'fixture',?3,?4,0)",
                params![n,post,hash,digest]).unwrap();
        }
        for (board, post, hash, digest, ok) in [
            ("danbooru","1",Some(sha.as_str()),md5.as_str(),Some(1)),
            ("gelbooru","2",None,md5.as_str(),None),
            ("gelbooru","22",None,md5.as_str(),None), // same bytes; no second count
            ("xbooru","4",Some(conflict.as_str()),md5.as_str(),Some(0)), // claimed MD5 is wrong
            ("e621","5",None,md5.as_str(),Some(0)), // known bad provider MD5
            ("danbooru","3",Some(waiting.as_str()),md5_waiting.as_str(),Some(1)),
            ("gelbooru","6",Some(only_hydrus.as_str()),md5_hydrus.as_str(),Some(1)),
            ("danbooru","7",None,md5_hydrus.as_str(),None),
        ] {
            conn.execute("INSERT INTO booru_posts(booru,post_id,url,sha256,md5,md5_ok,fetched_at)
                VALUES(?1,?2,'fixture',?3,?4,?5,0)",params![board,post,hash,digest,ok]).unwrap();
        }
        conn.execute("INSERT INTO hydrus_files(client_id,sha256,state,checked_at)
            VALUES('h1',?1,'present',0),('h1',?2,'present',0)",params![sha,only_hydrus]).unwrap();
        conn.execute("INSERT INTO hydrus_sync(client_id,library_id,state,updated_at)
            VALUES('h1',1,'done',0),('h1',3,'retry',0)",[]).unwrap();
        let mut targets = Targets {
            clients: vec![HydrusClient { id: "h1".into(), ..Default::default() },
                HydrusClient { id: "h2".into(), ..Default::default() }],
            global: vec!["h1".into()], ..Default::default()
        };
        // Known unrelated cache rows are never queued.
        let counts = booru_counts_on(&conn, &targets).unwrap();
        assert_eq!(counts.len(),2); // neither wrong hash association is credited
        let d = &counts["danbooru"][0];
        let g = &counts["gelbooru"][0];
        assert_eq!((d.client_id.as_str(),d.sent,d.waiting,d.retrying),("h1",2,1,1));
        assert_eq!((g.client_id.as_str(),g.sent,g.waiting),("h1",2,0));

        // Routed delivery goes to the selected client, not every configured client.
        targets.posts.insert(("patreon".into(),"booru-danbooru-3".into()),vec!["h2".into()]);
        let counts = booru_counts_on(&conn, &targets).unwrap();
        assert_eq!((counts["danbooru"][0].sent,counts["danbooru"][0].waiting),(2,0));
        assert_eq!((counts["danbooru"][1].client_id.as_str(),counts["danbooru"][1].waiting),("h2",1));
        assert_eq!(counts["gelbooru"].len(),1);

        conn.execute("UPDATE hydrus_files SET state='trashed' WHERE sha256=?1",[&sha]).unwrap();
        let counts=booru_counts_on(&conn,&targets).unwrap();
        assert_eq!((counts["danbooru"][0].sent,counts["danbooru"][0].deleted),(1,1));
        assert_eq!((counts["gelbooru"][0].sent,counts["gelbooru"][0].deleted),(1,1));
    }

    #[tokio::test]
    async fn import_priority_precedes_page_limit_and_pause_finishes_current_file() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        let db = crate::db::Db::open(&tmp.path().join("t.db")).unwrap();
        let fake = fake_hydrus(tmp.path().join("storage"), vec![], vec![]).await;
        let client = HydrusClient {
            id: "h1".into(), url: fake.url.clone(), access_key: "k".into(), ..Default::default()
        };
        let mut settings = crate::settings::Settings::default();
        settings.hydrus.clients = vec![client.clone()];
        settings.hydrus.default_client = client.id.clone();
        settings.hydrus.always_push = true;
        let core = Arc::new(Core::new(
            app.handle().clone(), db.clone(), Arc::new(crate::http::Http::new(db.clone()).unwrap()),
            settings, crate::storage::Dirs::for_test(tmp.path()),
        ));
        let root = core.dirs.data.join("fixture-imports");
        std::fs::create_dir_all(&root).unwrap();
        {
            let conn = core.db.conn().unwrap();
            for i in 0..525 {
                conn.execute(
                    "INSERT INTO library_files(site,service,creator_id,post_id,url,dest,name,completed_at)
                     VALUES('kemono','patreon','ordinary','1',?1,?1,?1,0)",
                    [format!("ordinary-{i}")],
                ).unwrap();
            }
            for name in ["priority-1.png", "priority-2.png"] {
                let path = root.join(name);
                std::fs::write(&path, name).unwrap();
                conn.execute(
                    "INSERT INTO library_files(site,service,creator_id,post_id,url,dest,name,sha256,completed_at)
                     VALUES('kemono','patreon','priority','1',?1,?2,?1,?3,0)",
                    params![name,path.to_string_lossy(),sha256_of(&path).unwrap()],
                ).unwrap();
            }
        }
        let targets = Targets::load(&core);
        assert_eq!(pending(&core, &targets, &client.id, 1).unwrap()[0].creator_id, "ordinary");
        set_creator_priority(&core, SiteId::parse("kemono").unwrap(), "patreon", "priority", true).unwrap();
        let rows = pending(&core, &targets, &client.id, 25).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.creator_id == "priority"));
        assert_eq!(sync_controls(&core).unwrap().priorities.len(), 1);
        let mut session = Session::default();
        set_import_paused(&core, true).unwrap();
        assert_eq!(db.get_setting(IMPORT_PAUSE_KEY).unwrap().as_deref(), Some("1"));
        assert!(!round(&core, &client, &mut session).await.unwrap());
        assert!(fake.have.lock().is_empty());
        set_import_paused(&core, false).unwrap();
        *fake.pause_after_import.lock() = Some(db.clone());
        assert!(!round(&core, &client, &mut session).await.unwrap());
        assert_eq!(fake.have.lock().len(), 1);
        assert!(sync_controls(&core).unwrap().paused);
        assert_eq!(pending(&core, &targets, &client.id, 25).unwrap()[0].name, "priority-2.png");
        set_import_paused(&core, false).unwrap();
        assert!(round(&core, &client, &mut session).await.unwrap());
        assert_eq!(fake.have.lock().len(), 2);
        assert_eq!(pending(&core, &targets, &client.id, 1).unwrap()[0].creator_id, "ordinary");
        set_creator_priority(&core, SiteId::parse("kemono").unwrap(), "patreon", "priority", false).unwrap();
        assert!(sync_controls(&core).unwrap().priorities.is_empty());
    }

    #[tokio::test]
    async fn booru_import_priority_matches_known_files_and_preserves_backoff() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        let db = crate::db::Db::open(&tmp.path().join("booru-priority.db")).unwrap();
        let client = HydrusClient { id: "h1".into(), ..Default::default() };
        let mut settings = crate::settings::Settings::default();
        settings.hydrus.clients = vec![client.clone()];
        settings.hydrus.default_client = client.id.clone();
        settings.hydrus.always_push = true;
        let core = Arc::new(Core::new(
            app.handle().clone(), db.clone(), Arc::new(crate::http::Http::new(db.clone()).unwrap()),
            settings, crate::storage::Dirs::for_test(tmp.path()),
        ));
        let sha = "a".repeat(64);
        let md5 = "b".repeat(32);
        let conflict = "c".repeat(64);
        let other_md5 = "d".repeat(32);
        let conn = core.db.conn().unwrap();
        for i in 0..510 {
            conn.execute(
                "INSERT INTO library_files(site,service,creator_id,post_id,url,dest,name,completed_at)
                 VALUES('kemono','patreon','ordinary','1',?1,?1,?1,0)", [format!("ordinary-{i}")],
            ).unwrap();
        }
        for (name, post, hash, md) in [
            ("direct", "booru-danbooru-1", None, None),
            ("matched", "2", Some(sha.as_str()), None),
            ("conflicting-md5", "3", Some(conflict.as_str()), Some(md5.as_str())),
            ("md5-match", "4", Some(conflict.as_str()), Some(other_md5.as_str())),
            ("different", "booru-gelbooru-1", None, None),
        ] {
            conn.execute(
                "INSERT INTO library_files(site,service,creator_id,post_id,url,dest,name,sha256,md5,completed_at)
                 VALUES('kemono','patreon','fixture',?1,?2,?2,?2,?3,?4,0)", params![post,name,hash,md],
            ).unwrap();
        }
        conn.execute(
            "INSERT INTO booru_posts(booru,post_id,url,sha256,md5,md5_ok,fetched_at)
             VALUES('danbooru','7','https://example.invalid/7',?1,?2,1,0)", params![sha,md5],
        ).unwrap();
        conn.execute(
            "INSERT INTO booru_posts(booru,post_id,url,md5,fetched_at)
             VALUES('danbooru','8','https://example.invalid/8',?1,0)", [&other_md5],
        ).unwrap();
        drop(conn);
        let targets = Targets::load(&core);
        let board = crate::boorus::Booru::parse("danbooru").unwrap();
        set_booru_priority(&core, board, true).unwrap();
        assert_eq!(sync_controls(&core).unwrap().booru_priorities, vec!["danbooru"]);
        let rows = pending(&core, &targets, &client.id, 25).unwrap();
        assert_eq!(rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), vec!["direct", "matched", "md5-match"]);
        core.db.conn().unwrap().execute(
            "INSERT INTO hydrus_sync(client_id,library_id,state,meta_version,attempts,next_attempt_at,updated_at)
             VALUES(?1,?2,'retry',0,1,?3,0)", params![client.id,rows[0].id,now()+3600],
        ).unwrap();
        assert_eq!(pending(&core, &targets, &client.id, 25).unwrap()[0].name, "matched");
        set_booru_priority(&core, board, false).unwrap();
        assert!(sync_controls(&core).unwrap().booru_priorities.is_empty());
        assert_eq!(pending(&core, &targets, &client.id, 1).unwrap()[0].creator_id, "ordinary");
    }

    #[tokio::test]
    async fn cleanup_waits_for_all_shared_aliases_and_verifies_mapped_destinations() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        let db = crate::db::Db::open(&tmp.path().join("t.db")).unwrap();
        let root = tmp.path().join("downloads");
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("shared.png");
        std::fs::write(&path, b"shared synthetic contents").unwrap();
        let sha = sha256_of(&path).unwrap();
        let fake1 = fake_hydrus(tmp.path().join("one"), vec![sha.clone()], vec![]).await;
        let fake2 = fake_hydrus(tmp.path().join("two"), vec![sha.clone()], vec![]).await;
        let c1 = HydrusClient { id: "h1".into(), url: fake1.url.clone(), access_key: "k".into(), ..Default::default() };
        let c2 = HydrusClient { id: "h2".into(), url: fake2.url.clone(), access_key: "k".into(), ..Default::default() };
        let mut settings = crate::settings::Settings::default();
        settings.download_root = root.to_string_lossy().into_owned();
        settings.hydrus.clients = vec![c1.clone(), c2.clone()];
        settings.hydrus.default_client = c1.id.clone();
        settings.hydrus.always_push = true;
        settings.hydrus.clean_up = true;
        let core = Arc::new(Core::new(
            app.handle().clone(), db.clone(), Arc::new(crate::http::Http::new(db.clone()).unwrap()),
            settings, crate::storage::Dirs::for_test(tmp.path()),
        ));
        core.hydrus.set_online_for_test(&c1);
        core.hydrus.set_online_for_test(&c2);
        set_creator_pick(&core, SiteId::parse("kemono").unwrap(), "patreon", "second", Some(vec!["h2".into()])).unwrap();
        let conn = db.conn().unwrap();
        let mut ids = vec![];
        for (creator,post) in [("first","mirror"),("second","booru-danbooru-42")] {
            conn.execute(
                "INSERT INTO library_files(site,service,creator_id,post_id,url,dest,name,sha256,completed_at)
                 VALUES('kemono','patreon',?1,?2,?2,?3,'shared.png',?4,0)",
                params![creator,post,path.to_string_lossy(),sha],
            ).unwrap();
            ids.push(conn.last_insert_rowid());
        }
        let mut dests = vec![];
        for id in ["h1","h2"] {
            let shard = tmp.path().join(id).join(format!("f{}", &sha[..2]));
            std::fs::create_dir_all(&shard).unwrap();
            let dest = shard.join(format!("{sha}.png"));
            std::fs::write(&dest,b"shared synthetic contents").unwrap();
            conn.execute("INSERT INTO hydrus_folders(client_id,prefix,dir) VALUES(?1,?2,?3)",
                params![id,&sha[..2],shard.to_string_lossy()]).unwrap();
            dests.push(dest);
        }
        drop(conn);
        for id in ["h1","h2"] {
            record_states(&core,id,&[FileState { hash: sha.clone(), state: "present", ext: Some(".png".into()), inbox: None }]).unwrap();
        }
        mark(&core,"h1",ids[0],"done",None).unwrap();
        assert_eq!(crate::hydrus_cleanup::preview(&core).unwrap().files,0);
        assert_eq!(crate::hydrus_cleanup::after_import(&core, &path.to_string_lossy(), &sha).await.unwrap().files,0);
        assert!(path.is_file());

        mark(&core,"h2",ids[1],"done",None).unwrap();
        assert_eq!(crate::hydrus_cleanup::preview(&core).unwrap().files,1);
        std::fs::write(&dests[1],b"corrupt mapped destination").unwrap();
        let result = crate::hydrus_cleanup::after_import(&core, &path.to_string_lossy(), &sha).await.unwrap();
        assert_eq!((result.files,result.kept),(0,1));
        assert!(path.is_file());

        std::fs::write(&dests[1],b"shared synthetic contents").unwrap();
        // This client has other local shards but not this hash's shard:
        // it may not fall back to remote-only membership for deletion.
        let conn = db.conn().unwrap();
        conn.execute("UPDATE hydrus_folders SET prefix='00' WHERE client_id='h2'", []).unwrap();
        drop(conn);
        let result = crate::hydrus_cleanup::after_import(&core, &path.to_string_lossy(), &sha).await.unwrap();
        assert_eq!((result.files,result.kept),(0,1));
        assert!(path.is_file());
        let conn = db.conn().unwrap();
        conn.execute("UPDATE hydrus_folders SET prefix=?1 WHERE client_id='h2'", [&sha[..2]]).unwrap();
        drop(conn);
        set_import_paused(&core, true).unwrap();
        assert_eq!(crate::hydrus_cleanup::run_automatic(&core, None).await.unwrap().files,0);
        assert!(path.is_file());
        assert_eq!(crate::hydrus_cleanup::after_import(&core, &path.to_string_lossy(), &sha).await.unwrap().files,0);
        set_import_paused(&core, false).unwrap();
        let result = crate::hydrus_cleanup::after_import(&core, &path.to_string_lossy(), &sha).await.unwrap();
        assert_eq!((result.files,result.destination_verified,result.destination_api_only),(1,2,0));
        assert!(!path.exists());
        let conn = db.conn().unwrap();
        assert_eq!(conn.query_row("SELECT COUNT(*) FROM library_files WHERE missing_at IS NOT NULL",[],|r|r.get::<_,i64>(0)).unwrap(),2);
        for id in ids {
            assert!(crate::hydrus_store::library_file_in_hydrus(&core,id).is_some());
        }
    }

    #[test]
    fn send_progress_tracks_archives_and_retries_without_double_counting() {
        let job = crate::activity::start("test", "Hydrus progress test");
        let mut progress = SendProgress::default();
        assert!(progress.needs_plan(25));
        progress.plan(30);
        for id in 0..25 {
            progress.settle(id, Some("done"), &job);
        }
        assert!(!progress.needs_plan(5));
        // One archive member starts showing progress before the source item
        // finishes. Repeated sources and metadata retries don't inflate it.
        let new = "aa".repeat(32);
        let had = "bb".repeat(32);
        progress.confirm(&new, true);
        progress.confirm(&new, false);
        progress.confirm(&had, false);
        assert_eq!(progress.confirmed.len(), 2);
        assert_eq!(progress.imported, 1);
        progress.settle(25, None, &job);
        progress.settle(25, None, &job);
        for id in 26..30 {
            progress.settle(id, Some("skipped"), &job);
        }
        assert_eq!((progress.done, progress.total), (29, 30));
        assert_eq!((progress.skipped, progress.deferred.len()), (4, 1));
        progress.settle(25, Some("done"), &job);
        assert_eq!((progress.done, progress.total, progress.deferred.len()), (30, 30, 0));
        assert!(progress.needs_plan(1));
        assert!(progress.summary().contains("2 confirmed (1 new, 1 already present)"));
        // Representative queue: distinct exact SHA keys, overlapping sources
        // and many retries, without storing a second per-file DB record.
        for n in 0..62_848u64 {
            let hash = format!("{n:064x}");
            progress.confirm(&hash, true);
            progress.confirm(&hash, false);
        }
        assert_eq!(progress.confirmed.len(), 62_850);
        assert_eq!(progress.imported, 62_849);
    }

    #[test]
    fn review_settings_preserve_legacy_and_merge_names() {
        let old: HydrusClient = serde_json::from_value(serde_json::json!({
            "page": true, "pageName": "Legacy"
        })).unwrap();
        assert!(old.page && !old.inbox_page && !old.archived_page);
        let c = HydrusClient {
            page: true, page_name: " Shared ".into(),
            inbox_page: true, inbox_page_name: "Shared".into(),
            archived_page: true, archived_page_name: "Archive".into(),
            ..Default::default()
        };
        let mut review = ReviewPages::default();
        let sha = "ab".repeat(32);
        review.sync_config(&c);
        review.enqueue(&[c.clone(), c.clone()], &sha, true);
        assert_eq!(review.pages["Shared"].pending[&sha], PAGE_NEW | PAGE_INBOX);
        assert_eq!(review.pages["Archive"].pending[&sha], PAGE_ARCHIVED);
        review.enqueue(&[c.clone()], &("cd".repeat(32)), false);
        assert_eq!(review.pages["Shared"].pending[&"cd".repeat(32)], PAGE_INBOX);
        let mut present = FileState { hash: sha, state: "present", ext: None, inbox: Some(true) };
        assert!(review_matches(Some(&present), PAGE_INBOX));
        assert!(!review_matches(Some(&present), PAGE_ARCHIVED));
        present.inbox = Some(false);
        assert!(review_matches(Some(&present), PAGE_ARCHIVED));
        assert!(!review_matches(Some(&present), PAGE_INBOX));
        present.inbox = None;
        assert!(review_matches(Some(&present), PAGE_NEW));
        assert!(!review_matches(Some(&present), PAGE_INBOX | PAGE_ARCHIVED));
        for state in ["deleted", "trashed", "absent"] {
            present.state = state;
            assert!(!review_matches(Some(&present), PAGE_NEW | PAGE_INBOX | PAGE_ARCHIVED));
        }
        assert!(!review_matches(None, PAGE_NEW));
        // Disable old routes before the next send pass; no stale pending tab.
        let changed = HydrusClient { page: false, inbox_page: false, archived_page: false, ..c };
        review.sync_config(&changed);
        assert_eq!(review.pending(), 0);
        review.enqueue(&[changed], &"ee".repeat(32), true);
        assert_eq!(review.pending(), 0);
    }

    #[test]
    fn configs_follow_site_service_and_creator() {
        use crate::hydrus::HydrusPreset;
        let mut c = HydrusClient {
            id: "h".into(),
            file_domains: vec!["main".into()],
            tag_service: "t-main".into(),
            ..Default::default()
        };
        c.presets = vec![
            HydrusPreset {
                id: "of".into(),
                services: vec!["onlyfans".into()],
                file_domains: vec!["of-files".into()],
                ..Default::default()
            },
            HydrusPreset {
                id: "cum".into(),
                sites: vec!["cumst".into()],
                tag_service: "t-cum".into(),
                ..Default::default()
            },
            HydrusPreset { id: "manual".into(), file_domains: vec!["m".into()], ..Default::default() },
        ];
        let own = CreatorTags::default();
        // Nothing matches: the default config.
        let x = configs_for(&c, &own, "kemono", "patreon");
        assert_eq!(x.len(), 1);
        assert_eq!(domains_of(&x), vec!["main"]);
        // One matches by service.
        let x = configs_for(&c, &own, "coomer", "onlyfans");
        assert_eq!(domains_of(&x), vec!["of-files"]);
        assert_eq!(x[0].tag_service, "t-main");
        // Both match: both domains (the second inherits the default's).
        let x = configs_for(&c, &own, "cumst", "onlyfans");
        assert_eq!(x.len(), 2);
        assert_eq!(domains_of(&x), vec!["of-files", "main"]);
        assert_eq!(x[1].tag_service, "t-cum");
        // A config with no sites or services is only used when picked.
        let mut own = CreatorTags::default();
        own.presets.insert("h".into(), "manual".into());
        assert_eq!(domains_of(&configs_for(&c, &own, "cumst", "onlyfans")), vec!["m"]);
        own.presets.insert("h".into(), "default".into());
        assert_eq!(domains_of(&configs_for(&c, &own, "cumst", "onlyfans")), vec!["main"]);
        // No domains anywhere: Hydrus's default; one config without: "my files" too.
        let plain = HydrusClient { presets: vec![HydrusPreset { id: "a".into(), sites: vec!["kemono".into()], file_domains: vec!["d".into()], ..Default::default() }], ..Default::default() };
        assert!(domains_of(&configs_for(&plain, &CreatorTags::default(), "coomer", "x")).is_empty());
        let both = HydrusClient { presets: vec![plain.presets[0].clone(), HydrusPreset { id: "b".into(), services: vec!["x".into()], ..Default::default() }], ..Default::default() };
        assert_eq!(domains_of(&configs_for(&both, &CreatorTags::default(), "kemono", "x")), vec!["d", MY_FILES]);
    }

    #[test]
    fn pages_only_from_names() {
        assert_eq!(page_from_name("033.jpg"), Some(33));
        assert_eq!(page_from_name("page 33.png"), Some(33));
        assert_eq!(page_from_name("Comic_Pg_05.jpg"), Some(5));
        assert_eq!(page_from_name("ch2 - page12 final.png"), Some(12));
        assert_eq!(page_from_name("IMG_20240501.jpg"), None);
        assert_eq!(page_from_name("homepage.png"), None);
        assert_eq!(page_from_name("0.jpg"), None);
        assert_eq!(page_from_name("12345.jpg"), None);
        assert_eq!(page_from_name("artwork.png"), None);
    }

    #[test]
    fn renamed_rule_tags_are_taken_back_on_local_services_only() {
        let m = |v: &[(&str, &[&str])]| -> std::collections::BTreeMap<String, Vec<String>> {
            v.iter().map(|(k, t)| (k.to_string(), t.iter().map(|x| x.to_string()).collect())).collect()
        };
        let before = m(&[("local", &["character:nami", "cms"]), ("ptr", &["cms"])]);
        let now = m(&[("local", &["character:nami robin"]), ("ptr", &[])]);
        let gone = taken_back(&before, &now, |k| k == "local");
        assert_eq!(gone, m(&[("local", &["character:nami", "cms"])]));
    }

    #[test]
    fn tags_follow_the_rules() {
        use crate::hydrus::{HydrusService, TagRule};
        let svc = |key: &str, repo: bool| HydrusService {
            key: key.into(),
            name: key.into(),
            kind: if repo { 0 } else { 5 },
            kind_name: String::new(),
            tag_service: true,
            tag_repository: repo,
            file_domain: false,
        };
        let known = vec![svc(MY_TAGS, false), svc("ptr", true), svc("mine2", false)];
        let mut c = HydrusClient::default();
        c.tag_rules.insert(
            "title".into(),
            TagRule {
                services: Some(vec![MY_TAGS.into(), "ptr".into()]),
                namespace: Some("name".into()),
                public_services: vec![],
            },
        );
        c.tag_rules.insert(
            "filename".into(),
            TagRule {
                // A legacy private rule with a repository key has not opted in.
                services: Some(vec!["ptr".into(), "mine2".into()]),
                namespace: None,
                public_services: vec![],
            },
        );
        c.tag_rules.insert(
            "page".into(),
            TagRule {
                services: Some(vec![]),
                namespace: None,
                public_services: vec![],
            },
        );
        c.tag_rules.insert(
            "archive".into(),
            TagRule {
                services: None,
                namespace: Some("zip".into()),
                public_services: vec![],
            },
        );
        let tags = vec![
            ("creator id", "patreon id:1".to_string()),
            ("title", "title:hello".to_string()),
            ("filename", "filename:page 05".to_string()),
            ("page", "page:5".to_string()),
            ("archive", "archive:a.zip".to_string()),
            ("archive", "archive path:sub/b.png".to_string()),
            ("extra", "my tag".to_string()),
        ];
        let (r, unavailable) = route_tags(&c, &known, MY_TAGS, &tags);
        assert!(!unavailable);
        assert_eq!(
            r[MY_TAGS],
            vec![
                "patreon id:1",
                "name:hello",
                "zip:a.zip",
                "zip path:sub/b.png",
                "my tag"
            ]
        );
        assert_eq!(r["ptr"], vec!["name:hello"]);
        assert_eq!(r["mine2"], vec!["filename:page 05"]);
        let mismatch = [("booru mismatch", crate::boorus::HASH_MISMATCH_TAG.to_string())];
        assert_eq!(route_tags(&c, &known, MY_TAGS, &mismatch).0[MY_TAGS], vec!["argonaut:booru md5 mismatch"]);
        c.tag_rules.insert(
            "booru mismatch".into(),
            TagRule { services: Some(vec!["ptr".into(), "mine2".into()]), namespace: None, public_services: vec!["ptr".into()] },
        );
        let (routed, unavailable) = route_tags(&c, &known, MY_TAGS, &mismatch);
        assert!(!unavailable);
        assert!(!routed.contains_key("ptr"));
        assert_eq!(routed["mine2"], vec![crate::boorus::HASH_MISMATCH_TAG]);
        for namespace in ["stashddl", "custom"] {
            c.tag_rules.get_mut("booru mismatch").unwrap().namespace = Some(namespace.into());
            let (routed, unavailable) = route_tags(&c, &known, MY_TAGS, &mismatch);
            assert!(!unavailable && !routed.contains_key("ptr"));
            assert_eq!(routed["mine2"], vec![format!("{namespace}:booru md5 mismatch")]);
        }
        // Unknown, file and rating services cannot receive any kind.
        let (r, unavailable) = route_tags(&HydrusClient::default(), &[], "unknown", &tags);
        assert!(r.is_empty() && unavailable);
    }

    #[test]
    fn public_tag_routing_requires_new_consent_and_known_writable_services() {
        use crate::hydrus::HydrusService;
        let service = |key: &str, kind: i64| HydrusService {
            key: key.into(), name: key.into(), kind, kind_name: String::new(),
            tag_service: matches!(kind, 0 | 5), tag_repository: kind == 0, file_domain: kind == 2,
        };
        let known = vec![service(MY_TAGS, 5), service("mine2", 5), service("ptr", 0), service("ptr2", 0), service("files", 2), service("rating", 7)];
        // Existing settings may contain a previously blocked repository key.
        // Deserializing them must not opt the creator / filename into PTR.
        let mut c: HydrusClient = serde_json::from_value(serde_json::json!({
            "tagRules": {
                "creator": { "services": [MY_TAGS,"ptr","ptr2"] },
                "title": { "services": [MY_TAGS,"ptr"] },
                "post tags": { "services": ["mine2","ptr"] },
                "filename": { "services": ["ptr"] },
                "password": { "services": [MY_TAGS,"ptr"], "publicServices": ["ptr"] },
                "extra": { "services": [MY_TAGS,"ptr"], "publicServices": ["ptr"] }
            }
        })).unwrap();
        let tags = vec![
            ("creator", "creator:fixture".into()),
            ("title", "title:fixture".into()),
            ("post tags", "comic".into()),
            ("booru tags", "character:sample".into()),
            ("filename", "filename:fixture.png".into()),
            ("password", "password hex:73796e746865746963".into()),
            ("extra", "password:fixture secret".into()),
            ("extra", "character:public sample".into()),
        ];
        let (r, unavailable) = route_tags(&c, &known, MY_TAGS, &tags);
        assert!(!unavailable);
        assert_eq!(r["ptr"], vec!["title:fixture", "character:public sample"]);
        assert!(!r.contains_key("ptr2"));
        assert!(r[MY_TAGS].contains(&"password hex:73796e746865746963".into()));
        assert!(r[MY_TAGS].contains(&"password:fixture secret".into()));
        assert_eq!(r["mine2"], vec!["comic"]);
        let stored = serde_json::to_value(&c).unwrap();
        assert!(stored["tagRules"]["creator"].get("publicServices").is_none());
        // Consent is per repository and per kind, not inherited from a
        // configured default service or from another approved repository.
        for id in ["creator", "post tags", "filename"] {
            c.tag_rules.get_mut(id).unwrap().public_services = vec!["ptr".into()];
        }
        let (r, unavailable) = route_tags(&c, &known, MY_TAGS, &tags);
        assert!(!unavailable);
        assert_eq!(r["ptr"], vec!["creator:fixture", "title:fixture", "comic", "filename:fixture.png", "character:public sample"]);
        assert!(!r.contains_key("ptr2"));
        let (r, unavailable) = route_tags(&HydrusClient::default(), &known, "ptr", &tags);
        assert!(!unavailable);
        assert_eq!(r["ptr"], vec!["title:fixture"]);
        let rule = c.tag_rules.get_mut("post tags").unwrap();
        rule.services = Some(vec!["mine2".into(), "files".into(), "rating".into(), "removed".into(), "ptr".into()]);
        let (r, unavailable) = route_tags(&c, &known, MY_TAGS, &tags);
        assert!(unavailable);
        assert_eq!(r["mine2"], vec!["comic"]);
        assert!(r["ptr"].contains(&"comic".into()));
        assert!(!r.contains_key("files") && !r.contains_key("rating") && !r.contains_key("removed"));
    }

    #[test]
    fn verified_public_mirror_password_requires_its_own_repository_consent() {
        use crate::hydrus::{HydrusService, TagRule};
        let service = |key: &str, kind: i64| HydrusService {
            key: key.into(), name: key.into(), kind, kind_name: String::new(),
            tag_service: true, tag_repository: kind == 0, file_domain: false,
        };
        let known = vec![service(MY_TAGS, 5), service("ptr", 0), service("other", 0)];
        let mut c = HydrusClient::default();
        let password = "synthetic";
        let extra = Extra::default().with_password(Some(password)).with_public_mirror_password(Some(password));
        let tag = format!("password hex:{}", hex::encode(password));
        let (routes, unavailable) = route_tags(&c, &known, MY_TAGS, &extra.tags);
        assert!(!unavailable);
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[MY_TAGS], vec![tag.clone()]);
        c.tag_rules.insert("password".into(), TagRule {
            services: Some(vec![MY_TAGS.into(), "ptr".into()]), public_services: vec!["ptr".into()], namespace: None,
        });
        c.tag_rules.insert("public mirror password".into(), TagRule {
            services: Some(vec![MY_TAGS.into(), "ptr".into(), "other".into()]), public_services: vec![], namespace: None,
        });
        assert!(!route_tags(&c, &known, MY_TAGS, &extra.tags).0.contains_key("ptr"));
        c.tag_rules.get_mut("public mirror password").unwrap().public_services = vec!["ptr".into()];
        // Extracted members use only with_password, like any unverified
        // archive. Even when the repository rule is on, they stay private.
        let member = Extra::default().with_password(Some(password));
        assert!(!route_tags(&c, &known, MY_TAGS, &member.tags).0.contains_key("ptr"));
        assert_eq!(route_tags(&c, &known, MY_TAGS, &member.tags).0[MY_TAGS], vec![tag.clone()]);
        let (routes, unavailable) = route_tags(&c, &known, MY_TAGS, &extra.tags);
        assert!(!unavailable);
        assert_eq!(routes[MY_TAGS], vec![tag.clone()]);
        assert_eq!(routes["ptr"], vec![tag]);
        assert!(!routes.contains_key("other"));
        let forged = [("public mirror password", "password:fixture".into()), ("public mirror password", "password hex:not hex".into())];
        assert!(route_tags(&c, &known, MY_TAGS, &forged).0.is_empty());
    }

    #[test]
    fn creators_get_siblings() {
        let tmp = std::env::temp_dir().join(format!("argonaut-sibs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let app = tauri::test::mock_app();
        let db = crate::db::Db::open(&tmp.join("t.db")).unwrap();
        let http = Arc::new(crate::http::Http::new(db.clone()).unwrap());
        let core = Core::new(
            app.handle().clone(),
            db,
            http,
            crate::settings::Settings::default(),
            crate::storage::Dirs::for_test(&tmp),
        );
        let conn = core.db.conn().unwrap();
        conn.execute_batch(
            "INSERT INTO subscriptions (site, service, creator_id, name, created_at) VALUES ('kemono', 'patreon', '42', 'Artist', 0);
             INSERT INTO creators (site, service, id, name, display_name) VALUES ('kemono', 'patreon', '42', 'artist_handle', 'Artist');
             INSERT INTO creators (site, service, id, name) VALUES ('pawchive', 'patreon', '42', 'ArtistArt');
             INSERT INTO creator_links (site, service, creator_id, other_site, other_id, checked_at) VALUES ('kemono', 'patreon', '42', 'pawchive', '42', 0);",
        )
        .unwrap();
        drop(conn);
        let pairs = creator_siblings(&core).unwrap();
        let good = "creator:artist".to_string();
        assert!(
            pairs.contains(&("patreon id:42".into(), good.clone())),
            "{pairs:?}"
        );
        assert!(pairs.contains(&("creator:artist_handle".into(), good.clone())));
        assert!(pairs.contains(&("creator:artistart".into(), good.clone())));
        assert!(!pairs.iter().any(|(b, g)| b == g));
        // Renamed for Hydrus: everything, the site's name too, leads there.
        set_creator_tags(
            &core,
            SiteId::parse("kemono").unwrap(),
            "patreon",
            "42",
            CreatorTags {
                hydrus_name: Some(" The  Artist ".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let pairs = creator_siblings(&core).unwrap();
        assert!(
            pairs.contains(&("creator:artist".into(), "creator:the artist".into())),
            "{pairs:?}"
        );
        assert!(pairs.contains(&("patreon id:42".into(), "creator:the artist".into())));
        assert_eq!(
            siblings_txt(&pairs[..1]),
            format!("{}\n{}\n", pairs[0].0, pairs[0].1)
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn embeds_get_a_note() {
        let post: Post = serde_json::from_value(serde_json::json!({
            "site": "kemono", "service": "patreon", "creatorId": "1", "creatorName": null,
            "id": "1", "title": "t", "text": "Hi", "html": null, "published": 0, "added": 0,
            "files": [], "tags": [], "isDetail": true, "prevId": null, "nextId": null,
            "embed": {"url": "https://youtu.be/x", "subject": "My video", "description": "Watch it", "provider": null}
        }))
        .unwrap();
        let notes = notes_for("patreon", Some(&post));
        assert_eq!(notes["patreon post"], "Hi");
        assert_eq!(
            notes["embed description"],
            "My video\n\nWatch it\n\nhttps://youtu.be/x"
        );
    }

    #[test]
    fn tags_follow_the_hydrus_norms() {
        let post: Post = serde_json::from_value(serde_json::json!({
            "site": "kemono", "service": "patreon", "creatorId": "43543630", "creatorName": null,
            "id": "1", "title": "  My Comic  Part 2 ", "text": "", "html": null, "published": 0, "added": 0,
            "files": [], "tags": ["Comic", "-weird", "art:sketch"], "isDetail": true,
            "prevId": null, "nextId": null
        }))
        .unwrap();
        let tags = tags_for(
            "patreon",
            "43543630",
            Some("Some Artist"),
            Some(&post),
            "Page 05.PNG",
        );
        assert_eq!(
            tags,
            vec![
                "patreon id:43543630",
                "creator:some artist",
                "title:my comic part 2",
                "comic",
                "weird",
                "art sketch",
                "filename:page 05",
                "page:5",
            ]
        );
        // No name, or the name is only the id: no creator tag.
        let tags = tags_for("fanbox", "123", Some("123"), None, "a.jpg");
        assert_eq!(tags, vec!["fanbox id:123", "filename:a"]);
    }

    #[test]
    fn filename_tags_skip_only_known_opaque_storage_names() {
        // Synthetic strings in the same formats as provider-generated IDs.
        for file in [
            "0x2abc3de45fghij678kl_source.mp4",
            "1242x2208_0123456789abcdef0123456789abcdef.jpg",
            "0123456789ABCDEF0123456789ABCDEF.png",
            "12345678-abcd-1234-5678-123456789abc.webp",
        ] {
            let tags = tags_for("patreon", "123", None, None, file);
            assert_eq!(tags, vec!["patreon id:123"], "{file}");
        }
        for file in [
            "comic-page-14-july-2024.png",
            "nurse-peach-sketch-nov-2024.jpg",
            "artwork_source.psd",
            "1242x2208_wallpaper.png",
            "2026_11_06_124000.png",
            "Illustration of a Truly Very Long Title.png",
            "日本語のイラスト 01.png",
            "0005.png",
        ] {
            let tags = tags_for("patreon", "123", None, None, file);
            assert!(tags.iter().any(|t| t.starts_with("filename:")), "{file}: {tags:?}");
        }
        assert_eq!(tags_for("patreon", "123", None, None, "0005.png"),
            vec!["patreon id:123", "filename:0005", "page:5"]);
    }

    #[test]
    fn sorts_what_archives_hold() {
        let m = |rel: &str| Member {
            rel: rel.into(),
            sha: rel.into(),
        };
        let c = sort_members(vec![
            m("01.png"),
            m("sub/02.JPG"),
            m("clip.mp4"),
            m("__MACOSX/._01.png"),
            m(".DS_Store"),
            m("readme.txt"),
            m("Thumbs.db"),
            m("art.psd"),
            m("more.7z"),
        ]);
        assert_eq!(c.media, vec![m("01.png"), m("sub/02.JPG"), m("clip.mp4")]);
        assert_eq!(c.other, vec!["art.psd"]);
        assert_eq!(c.nested, vec!["more.7z"]);
        assert_eq!(
            Extra::default().with_password(Some("hunter2")).tags,
            vec![("password", "password hex:68756e74657232".to_string())]
        );
    }

    fn write_zip(path: &Path, files: &[(&str, &str)]) {
        use std::io::Write;
        let mut z = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
        for (name, body) in files {
            z.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            z.write_all(body.as_bytes()).unwrap();
        }
        z.finish().unwrap();
    }

    #[tokio::test]
    async fn sends_what_archives_hold() {
        let tmp = std::env::temp_dir().join(format!("argonaut-hydrus-arch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("dl")).unwrap();
        let app = tauri::test::mock_app();
        let db = crate::db::Db::open(&tmp.join("t.db")).unwrap();
        let http = Arc::new(crate::http::Http::new(db.clone()).unwrap());
        let mut settings = crate::settings::Settings::default();
        settings.download_root = tmp.join("dl").to_string_lossy().into_owned();
        let core = Arc::new(Core::new(
            app.handle().clone(),
            db,
            http,
            settings,
            crate::storage::Dirs::for_test(&tmp),
        ));
        let dl = tmp.join("dl");
        write_zip(
            &dl.join("media.zip"),
            &[
                ("a.png", "A"),
                ("sub/b.jpg", "B"),
                ("__MACOSX/._a.png", "x"),
                ("readme.txt", "hi"),
            ],
        );
        write_zip(&dl.join("mixed.zip"), &[("c.png", "C"), ("art.psd", "PSD")]);
        write_zip(
            &dl.join("nested.zip"),
            &[("d.png", "D"), ("inner.zip", "Z")],
        );
        std::fs::write(dl.join("broken.zip"), "not a zip").unwrap();
        let mut ids = HashMap::new();
        let conn = core.db.conn().unwrap();
        for name in ["media.zip", "mixed.zip", "nested.zip", "broken.zip"] {
            let dest = dl.join(name);
            conn.execute(
                "INSERT INTO library_files (site, service, creator_id, post_id, url, dest, name, size, sha256, completed_at)
                 VALUES ('kemono', 'patreon', '42', '7', ?1, ?2, ?3, ?4, ?5, 0)",
                params![
                    format!("https://kemono.su/data/{name}"),
                    dest.to_string_lossy(),
                    name,
                    std::fs::metadata(&dest).unwrap().len() as i64,
                    sha256_of(&dest).unwrap()
                ],
            )
            .unwrap();
            ids.insert(name, conn.last_insert_rowid());
        }
        // The password that opened it once (kept whatever its source).
        conn.execute(
            "INSERT INTO archive_passwords (archive_id, password, found_at) VALUES (?1, 'hunter2', 0)",
            [ids["media.zip"]],
        )
        .unwrap();
        drop(conn);
        let fake = fake_hydrus(tmp.join("storage"), vec![], vec![]).await;
        let c = HydrusClient {
            id: "h1".into(),
            name: "Home".into(),
            url: fake.url.clone(),
            access_key: "k".into(),
            ..Default::default()
        };
        let mut s = core.settings();
        s.hydrus.clients = vec![c.clone()];
        s.hydrus.default_client = c.id.clone();
        s.hydrus.always_push = true;
        s.hydrus.drop_media_archives = false;
        core.update_settings(s).unwrap();
        core.hydrus.set_online_for_test(&c);
        let mut session = Session::default();
        while round(&core, &c, &mut session).await.unwrap() {}

        let log = fake.log.lock().clone();
        let calls = |p: &str| {
            log.iter()
                .filter(|(x, _)| x == p)
                .map(|(_, b)| b.clone())
                .collect::<Vec<_>>()
        };
        // The images inside go in; no archive does.
        let adds = calls("/add_files/add_file");
        assert_eq!(adds.len(), 4, "{adds:?}");
        assert!(!adds.iter().any(|a| a.contains(".zip\"")));
        let tags = calls("/add_tags/add_tags");
        let b = tags.iter().find(|t| t.contains("filename:b")).unwrap();
        assert!(b.contains("archive:media.zip") && b.contains("archive path:sub/b.jpg"));
        assert!(b.contains("patreon id:42") && b.contains("password hex:68756e74657232"));
        let notes = calls("/add_notes/set_notes");
        assert!(notes
            .iter()
            .any(|n| n.contains("\"password\"") && n.contains("hunter2")));

        let row = |name: &str| -> (String, Option<String>) {
            core.db
                .conn()
                .unwrap()
                .query_row(
                    "SELECT state, error FROM hydrus_sync WHERE client_id = 'h1' AND library_id = ?1",
                    [ids[name]],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap()
        };
        let (st, note) = row("media.zip");
        assert_eq!(st, "done");
        assert!(note.unwrap().contains("2 images and videos"));
        let (st, note) = row("mixed.zip");
        assert_eq!(st, "done");
        assert!(note
            .unwrap()
            .contains("kept for its 1 other files (art.psd)"));
        let (st, note) = row("nested.zip");
        assert_eq!(st, "done");
        assert!(note.unwrap().contains("archives inside"));
        let (st, note) = row("broken.zip");
        assert_eq!(st, "skipped");
        let note = note.unwrap();
        assert!(note.contains("couldn't extract"), "{note}");
        assert_eq!(
            note_for_on(&core.db.conn().unwrap(), ids["broken.zip"])
                .as_deref()
                .map(|n| n.starts_with("couldn't")),
            Some(true)
        );

        // Destructive proof must be live: a stale present cache, a corrupt
        // destination shard, or an unverified archive source cannot authorize deletion.
        let archive = dl.join("media.zip");
        let source_hash = sha256_of(&archive).unwrap();
        let row_for_drop = Row { id: ids["media.zip"], site: "kemono".into(), service: "patreon".into(),
            creator_id: "42".into(), post_id: "7".into(), url: String::new(),
            dest: archive.to_string_lossy().into_owned(), name: "media.zip".into(), sha256: Some(source_hash) };
        let mut s = core.settings();
        s.hydrus.drop_media_archives = true;
        core.update_settings(s).unwrap();
        let hash_a = sha256_of(&dl.join("media/a.png")).unwrap();
        fake.have.lock().remove(&hash_a);
        drop_media_archive(&core, &row_for_drop).await;
        assert!(archive.is_file());
        fake.have.lock().insert(hash_a.clone());
        let shard = tmp.join("storage").join(format!("f{}", &hash_a[..2]));
        std::fs::create_dir_all(&shard).unwrap();
        let target = shard.join(format!("{hash_a}.png"));
        std::fs::write(&target, b"corrupt mapped destination").unwrap();
        core.db.conn().unwrap().execute(
            "INSERT OR REPLACE INTO hydrus_folders(client_id,prefix,dir) VALUES('h1',?1,?2)",
            params![&hash_a[..2], shard.to_string_lossy()],
        ).unwrap();
        drop_media_archive(&core, &row_for_drop).await;
        assert!(archive.is_file());
        std::fs::write(&target, b"A").unwrap();
        drop_media_archive(&core, &row_for_drop).await;

        // The archive of only images is gone; its files and the others stay.
        assert!(!archive.exists());
        assert!(dl.join("media/sub/b.jpg").exists());
        assert!(dl.join("mixed.zip").exists() && dl.join("nested.zip").exists());
        let dest: String = core
            .db
            .conn()
            .unwrap()
            .query_row(
                "SELECT dest FROM library_files WHERE id = ?1",
                [ids["media.zip"]],
                |r| r.get(0),
            )
            .unwrap();
        assert!(Path::new(&dest).is_dir());

        // The same archive in another post counts as had.
        core.db
            .conn()
            .unwrap()
            .execute(
                "UPDATE library_files SET sha256 = ?2 WHERE id = ?1",
                params![ids["media.zip"], "ab".repeat(32)],
            )
            .unwrap();
        assert!(archive_in_any_client_on(&core.db.conn().unwrap(), &core.settings().hydrus.clients, &"ab".repeat(32)));
        assert!(matches!(
            precheck(
                &core,
                "kemono",
                "patreon",
                "42",
                "8",
                Some(&"ab".repeat(32)),
                None,
                None
            )
            .await,
            Some(Error::InHydrus(_))
        ));
        // Mixed archives imported as they are, when asked.
        let mut s = core.settings();
        s.hydrus.archive_other = "import".into();
        core.update_settings(s).unwrap();
        archive_changed(&core, ids["mixed.zip"]);
        while round(&core, &c, &mut session).await.unwrap() {}
        let adds: Vec<String> = fake
            .log
            .lock()
            .iter()
            .filter(|(p, b)| p == "/add_files/add_file" && b.contains("mixed.zip"))
            .map(|(_, b)| b.clone())
            .collect();
        assert_eq!(adds.len(), 1);
        assert!(row("mixed.zip").1.unwrap().contains("imported as it is"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn finds_files_hydrus_has() {
        let tmp = std::env::temp_dir().join(format!("argonaut-hydrus-find-{}", std::process::id()));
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
        let had = "aa".repeat(32);
        let missing = "bb".repeat(32);
        let file = |url: &str, name: &str, sha: Option<&str>| {
            serde_json::json!({"url": url, "name": name, "kind": "image", "thumbUrl": null, "thumbhash": null,
                "sha256": sha, "size": 3, "width": null, "height": null, "durationMs": null})
        };
        let post: Post = serde_json::from_value(serde_json::json!({
            "site": "kemono", "service": "patreon", "creatorId": "42", "creatorName": "Artist",
            "id": "7", "title": "Hello", "text": "", "html": null, "published": 1_600_000_000, "added": 0,
            "files": [
                file("https://kemono.su/data/a.png", "a.png", Some(&had)),
                file("https://kemono.su/data/b.png", "b.png", Some(&missing)),
                file("https://example.org/had", "c.png", None),
            ],
            "tags": [], "isDetail": true, "prevId": null, "nextId": null
        }))
        .unwrap();
        let conn = core.db.conn().unwrap();
        conn.execute(
            "INSERT INTO posts (site, service, creator_id, id, title, published, has_detail, data, fetched_at)
             VALUES ('kemono', 'patreon', '42', '7', 'Hello', 0, 1, ?1, 0)",
            [serde_json::to_string(&post).unwrap()],
        )
        .unwrap();
        // a.png waits in the queue.
        conn.execute(
            "INSERT INTO downloads (site, service, creator_id, creator_name, post_id, url, dest, name, status, created_at, updated_at)
             VALUES ('kemono', 'patreon', '42', 'Artist', '7', 'https://kemono.su/data/a.png', '/x/a.png', 'a.png', 'queued', 0, 0)",
            [],
        )
        .unwrap();
        drop(conn);
        let fake = fake_hydrus(tmp.join("storage"), vec![had.clone()], vec![]).await;
        let c = HydrusClient {
            id: "h1".into(),
            name: "Home".into(),
            url: fake.url.clone(),
            access_key: "k".into(),
            ..Default::default()
        };
        let mut s = core.settings();
        s.hydrus.clients = vec![c.clone()];
        s.hydrus.default_client = c.id.clone();
        s.hydrus.always_push = true;
        core.update_settings(s).unwrap();

        let r = find_in_hydrus(&core, "h1").await.unwrap();
        assert_eq!((r.checked, r.found, r.by_url), (3, 2, 1), "{r:?}");
        let conn = core.db.conn().unwrap();
        let names: Vec<String> = conn
            .prepare("SELECT name FROM library_files ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(names, vec!["a.png", "c.png"]);
        let st: String = conn
            .query_row("SELECT status FROM downloads", [], |r| r.get(0))
            .unwrap();
        assert_eq!(st, "done");
        drop(conn);
        // Nothing left to look up but the file Hydrus doesn't have.
        let r = find_in_hydrus(&core, "h1").await.unwrap();
        assert_eq!((r.checked, r.found), (1, 0));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A pretend Hydrus that keeps files in a storage folder and logs
    /// every call.
    struct Fake {
        log: Arc<parking_lot::Mutex<Vec<(String, String)>>>,
        url: String,
        /// Files it has (remove one to "delete" it in Hydrus).
        have: Arc<parking_lot::Mutex<HashSet<String>>>,
        urls: Arc<parking_lot::Mutex<HashMap<String, HashSet<String>>>>,
        accept_app: Arc<std::sync::atomic::AtomicBool>,
        pages: Arc<parking_lot::Mutex<HashMap<String, HashSet<String>>>>,
        inbox: Arc<parking_lot::Mutex<HashSet<String>>>,
        failed_pages: Arc<parking_lot::Mutex<HashMap<String, u16>>>,
        failed_imports: Arc<parking_lot::Mutex<HashSet<String>>>,
        pause_after_import: Arc<parking_lot::Mutex<Option<crate::db::Db>>>,
    }

    async fn fake_hydrus(
        storage: std::path::PathBuf,
        had: Vec<String>,
        deleted: Vec<String>,
    ) -> Fake {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let log: Arc<parking_lot::Mutex<Vec<(String, String)>>> = Default::default();
        let have: Arc<parking_lot::Mutex<HashSet<String>>> =
            Arc::new(parking_lot::Mutex::new(had.into_iter().collect()));
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://127.0.0.1:{}", l.local_addr().unwrap().port());
        let urls: Arc<parking_lot::Mutex<HashMap<String, HashSet<String>>>> = Default::default();
        let accept_app = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pages: Arc<parking_lot::Mutex<HashMap<String, HashSet<String>>>> = Default::default();
        let inbox: Arc<parking_lot::Mutex<HashSet<String>>> = Default::default();
        let failed_pages: Arc<parking_lot::Mutex<HashMap<String, u16>>> = Default::default();
        let (pages2, inbox2, failed_pages2) = (pages.clone(), inbox.clone(), failed_pages.clone());
        let failed_imports: Arc<parking_lot::Mutex<HashSet<String>>> = Default::default();
        let failed_imports2 = failed_imports.clone();
        let payloads: Arc<parking_lot::Mutex<HashMap<String, Vec<u8>>>> = Default::default();
        let pause_after_import: Arc<parking_lot::Mutex<Option<crate::db::Db>>> = Default::default();
        let pause_after_import2 = pause_after_import.clone();
        let (log2, deleted, have2, urls2, accept_app2) =
            (log.clone(), Arc::new(deleted), have.clone(), urls.clone(), accept_app.clone());
        tokio::spawn(async move {
            let have = have2;
            loop {
                let Ok((sock, _)) = l.accept().await else {
                    return;
                };
                let (log, have, deleted, storage, urls, accept_app) =
                    (log2.clone(), have.clone(), deleted.clone(), storage.clone(), urls2.clone(), accept_app2.clone());
                let (pages, inbox, failed_pages) = (pages2.clone(), inbox2.clone(), failed_pages2.clone());
                let failed_imports = failed_imports2.clone();
                let payloads = payloads.clone();
                let pause_after_import = pause_after_import2.clone();
                tokio::spawn(async move {
                    let (rd, mut w) = sock.into_split();
                    let mut rd = BufReader::new(rd);
                    loop {
                        let mut line = String::new();
                        if rd.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let target = line.split_whitespace().nth(1).unwrap_or("").to_string();
                        let mut len = 0usize;
                        loop {
                            let mut h = String::new();
                            rd.read_line(&mut h).await.unwrap();
                            if h.trim().is_empty() {
                                break;
                            }
                            if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:")
                            {
                                len = v.trim().parse().unwrap_or(0);
                            }
                        }
                        let mut body = vec![0u8; len];
                        rd.read_exact(&mut body).await.unwrap();
                        let body = String::from_utf8_lossy(&body).to_string();
                        let path = target.split('?').next().unwrap().to_string();
                        let query =
                            urlencoding::decode(target.split_once('?').map(|x| x.1).unwrap_or(""))
                                .unwrap()
                                .to_string();
                        log.lock().push((path.clone(), body.clone()));
                        let (code, out) = match path.as_str() {
                            "/get_files/file_metadata" => {
                                let json = query
                                    .split("hashes=")
                                    .nth(1)
                                    .unwrap()
                                    .split('&')
                                    .next()
                                    .unwrap()
                                    .to_string();
                                let hashes: Vec<String> = serde_json::from_str(&json).unwrap();
                                let meta: Vec<Value> = hashes
                                    .iter()
                                    .map(|h| {
                                        if have.lock().contains(h) {
                                            let mut known = vec![format!("https://danbooru.donmai.us/posts/{}", u32::from_str_radix(&h[..6], 16).unwrap())];
                                            known.extend(urls.lock().get(h).into_iter().flatten().cloned());
                                            serde_json::json!({"hash": h, "file_id": 1, "ext": ".png", "is_local": true, "is_trashed": false, "is_deleted": false, "is_inbox": inbox.lock().contains(h),
                                                "time_modified_details": {"patreon.com": 1_500_000_000, "local": 1_800_000_000},
                                                "known_urls": known})
                                        } else if deleted.contains(h) {
                                            serde_json::json!({"hash": h, "file_id": 2, "ext": ".png", "is_local": false, "is_trashed": false, "is_deleted": true})
                                        } else {
                                            serde_json::json!({"hash": h, "file_id": null})
                                        }
                                    })
                                    .collect();
                                (200, serde_json::json!({ "metadata": meta }).to_string())
                            }
                            "/add_files/add_file" if serde_json::from_str::<Value>(&body).ok()
                                .and_then(|v| v["path"].as_str().map(str::to_owned))
                                .is_some_and(|path| failed_imports.lock().contains(&path)) =>
                                (400, r#"{"error":"fixture decoder failure"}"#.into()),
                            "/add_files/add_file" => {
                                let v: Value = serde_json::from_str(&body).unwrap();
                                let path = Path::new(v["path"].as_str().unwrap());
                                let h = sha256_of(path).unwrap();
                                payloads.lock().insert(h.clone(), std::fs::read(path).unwrap());
                                have.lock().insert(h.clone());
                                inbox.lock().insert(h.clone());
                                if let Some(db) = pause_after_import.lock().take() {
                                    db.set_setting(IMPORT_PAUSE_KEY, "1").unwrap();
                                }
                                (
                                    200,
                                    serde_json::json!({"status": 1, "hash": h, "note": ""})
                                        .to_string(),
                                )
                            }
                            "/manage_pages/get_pages" => {
                                let list: Vec<_> = pages.lock().keys().map(|name| serde_json::json!({
                                    "name": name, "page_key": name, "is_media_page": true, "page_type": 6
                                })).collect();
                                (200, serde_json::json!({"pages":{"pages": list}}).to_string())
                            }
                            "/manage_pages/new_page" => {
                                let v: Value = serde_json::from_str(&body).unwrap();
                                let name = v["page_name"].as_str().unwrap().to_owned();
                                assert_eq!(v["focus_page"], false);
                                if let Some(code) = failed_pages.lock().get(&name).copied() {
                                    (code, r#"{"error":"test page failure"}"#.into())
                                } else {
                                    let hs: Vec<String> = serde_json::from_value(v["hashes"].clone()).unwrap();
                                    pages.lock().entry(name.clone()).or_default().extend(hs);
                                    (200, serde_json::json!({"page_key": name}).to_string())
                                }
                            }
                            "/manage_pages/add_files" => {
                                let v: Value = serde_json::from_str(&body).unwrap();
                                let key = v["page_key"].as_str().unwrap();
                                let hs: Vec<String> = serde_json::from_value(v["hashes"].clone()).unwrap();
                                if let Some(code) = failed_pages.lock().get(key).copied() {
                                    (code, r#"{"error":"test page failure"}"#.into())
                                } else if let Some(files) = pages.lock().get_mut(key) {
                                    files.extend(hs);
                                    (200, "{}".into())
                                } else {
                                    (404, r#"{"error":"page gone"}"#.into())
                                }
                            }
                            "/add_files/migrate_files" if body.contains("invalid-domain") => {
                                (400, r#"{"error":"unknown file service"}"#.to_string())
                            }
                            // Test rejection of a custom scheme for the old
                            // compatibility fixture, and independent URL class
                            // failures for the regression fixture.
                            "/add_urls/associate_url" if body.contains("bad-url.example.invalid") =>
                                (400, r#"{"error":"URL class rejected the input"}"#.into()),
                            "/add_urls/associate_url" if body.contains("argonaut://") && !accept_app.load(std::sync::atomic::Ordering::Relaxed) =>
                                (400, r#"{"error": "unrecognised url"}"#.to_string()),
                            "/add_urls/associate_url" => {
                                let body: Value = serde_json::from_str(&body).unwrap();
                                for hash in body["hashes"].as_array().unwrap() {
                                    let hash = hash.as_str().unwrap();
                                    assert!(have.lock().contains(hash), "associated URLs to a file not held by Hydrus");
                                    for url in body["urls_to_add"].as_array().unwrap() {
                                        urls.lock().entry(hash.to_owned()).or_default().insert(url.as_str().unwrap().to_owned());
                                    }
                                }
                                (200, "{}".into())
                            }
                            "/add_tags/add_tags" if body.contains("invalid-tag") =>
                                (400, r#"{"error":"unknown tag service"}"#.into()),
                            "/add_urls/get_url_files" => {
                                let st = if query.contains("example.org/had") {
                                    let h = have.lock().iter().next().cloned().unwrap();
                                    serde_json::json!([{"status": 2, "hash": h, "note": ""}])
                                } else if query.contains("example.org/gone") {
                                    serde_json::json!([{"status": 3, "hash": deleted[0], "note": ""}])
                                } else {
                                    serde_json::json!([])
                                };
                                (
                                    200,
                                    serde_json::json!({"url_file_statuses": st}).to_string(),
                                )
                            }
                            "/add_tags/add_tags"
                            | "/add_files/migrate_files"
                            | "/add_notes/set_notes"
                            | "/edit_times/set_time" => (200, "{}".to_string()),
                            "/get_files/file_path" => {
                                let h = query.split("hash=").nth(1).unwrap().to_string();
                                let dir = storage.join(format!("f{}", &h[..2]));
                                std::fs::create_dir_all(&dir).unwrap();
                                let p = dir.join(format!("{h}.png"));
                                let bytes = payloads.lock().get(&h).cloned().unwrap_or_else(|| b"in hydrus".to_vec());
                                std::fs::write(&p, bytes).unwrap();
                                (
                                    200,
                                    serde_json::json!({"path": p.to_string_lossy()}).to_string(),
                                )
                            }
                            _ => (404, "{}".to_string()),
                        };
                        let resp = format!(
                            "HTTP/1.1 {code} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{out}",
                            out.len()
                        );
                        if w.write_all(resp.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        Fake { log, url, have, urls, accept_app, pages, inbox, failed_pages, failed_imports, pause_after_import }
    }

    #[tokio::test]
    async fn import_integrity_failures_do_not_starve_other_files_and_retry_is_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("downloads");
        std::fs::create_dir(&root).unwrap();
        let app = tauri::test::mock_app();
        let db = crate::db::Db::open(&tmp.path().join("fixture.db")).unwrap();
        let http = Arc::new(crate::http::Http::new(db.clone()).unwrap());
        let settings = crate::settings::Settings { download_root: root.to_string_lossy().into_owned(), ..Default::default() };
        let core = Arc::new(Core::new(app.handle().clone(), db, http, settings, crate::storage::Dirs::for_test(tmp.path())));
        let storage = tmp.path().join("storage");
        let fake = fake_hydrus(storage.clone(), vec![], vec![]).await;
        let c = HydrusClient { id: "h1".into(), url: fake.url.clone(), access_key: "fixture".into(), ..Default::default() };
        let mut settings = core.settings();
        settings.hydrus.clients = vec![c.clone()];
        settings.hydrus.default_client = c.id.clone();
        settings.hydrus.always_push = true;
        core.update_settings(settings).unwrap();
        let mut ids = HashMap::new();
        let mut paths = HashMap::new();
        let mut dests = HashMap::new();
        {
            let conn = core.db.conn().unwrap();
            for (name, saved, actual, mapped) in [
                ("stuck.png", "decoder fixture", "decoder fixture", None),
                ("good.png", "good fixture", "good fixture", Some("good fixture")),
                ("source-bad.png", "original fixture", "corrupt fixture", None),
                ("dest-bad.png", "destination fixture", "destination fixture", Some("corrupt destination")),
                ("dest-later.png", "missing destination fixture", "missing destination fixture", Some("")),
                ("unmapped.png", "remote fixture", "remote fixture", None),
            ] {
                let path = root.join(name);
                std::fs::write(&path, actual).unwrap();
                let baseline = {
                    let saved_fixture = tmp.path().join("saved.bin");
                    std::fs::write(&saved_fixture, saved).unwrap();
                    sha256_of(&saved_fixture).unwrap()
                };
                conn.execute(
                    "INSERT INTO library_files(site,service,creator_id,post_id,url,dest,name,sha256,completed_at)
                     VALUES('kemono','patreon','fixture','7',?1,?2,?1,?3,0)",
                    params![name, path.to_string_lossy(), baseline],
                ).unwrap();
                ids.insert(name, conn.last_insert_rowid());
                paths.insert(name, path.clone());
                if let Some(bytes) = mapped {
                    let shard = storage.join(format!("f{}", &baseline[..2]));
                    std::fs::create_dir_all(&shard).unwrap();
                    conn.execute("INSERT OR IGNORE INTO hydrus_folders(client_id,prefix,dir) VALUES('h1',?1,?2)",
                        params![&baseline[..2], shard.to_string_lossy()]).unwrap();
                    let dest = shard.join(format!("{baseline}.png"));
                    if !bytes.is_empty() { std::fs::write(&dest, bytes).unwrap(); }
                    dests.insert(name, dest);
                }
            }
        }
        fake.failed_imports.lock().insert(paths["stuck.png"].to_string_lossy().into_owned());
        let mut session = Session::default();
        assert!(round(&core, &c, &mut session).await.unwrap());
        let state = |name: &str| -> (String, Option<String>, i64) {
            core.db.conn().unwrap().query_row(
                "SELECT state,error,attempts FROM hydrus_sync WHERE client_id='h1' AND library_id=?1",
                [ids[name]], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
            ).unwrap()
        };
        let (st, reason, attempts) = state("stuck.png");
        assert_eq!((st.as_str(), attempts), ("retry", 1));
        assert!(reason.unwrap().contains("local source SHA-256 matches"));
        let (st, note, _) = state("good.png");
        assert_eq!(st, "done");
        assert_eq!(note.as_deref(), Some(VERIFIED_IMPORT));
        let (st, note, _) = state("unmapped.png");
        assert_eq!(st, "done");
        assert_eq!(note.as_deref(), Some(UNMAPPED_IMPORT));
        for (name, reason) in [("source-bad.png","local source SHA-256 differs"), ("dest-bad.png","destination SHA-256 differs")] {
            let (st, note, _) = state(name);
            assert_eq!(st, "skipped");
            assert!(note.unwrap().contains(reason));
            assert!(paths[name].is_file());
        }
        assert_eq!(state("dest-later.png").0, "retry");
        let adds = |name: &str| fake.log.lock().iter().filter(|(p, b)| p == "/add_files/add_file" && b.contains(name)).count();
        assert_eq!(adds("dest-later.png"), 1);
        // Repair the destination externally, then allow retries. The API
        // already knows that hash: verify its mapped bytes, never re-upload it.
        std::fs::write(&dests["dest-later.png"], "missing destination fixture").unwrap();
        for _ in 0..2 {
            core.db.conn().unwrap().execute("UPDATE hydrus_sync SET next_attempt_at=0 WHERE state='retry'", []).unwrap();
            assert!(round(&core, &c, &mut session).await.unwrap());
        }
        let (st, note, _) = state("dest-later.png");
        assert_eq!(st, "done");
        assert_eq!(note.as_deref(), Some(VERIFIED_IMPORT));
        assert_eq!(adds("dest-later.png"), 1);
        let (st, note, _) = state("stuck.png");
        assert_eq!(st, "skipped");
        assert!(note.unwrap().contains("held after 3 attempts"));
        assert_eq!(adds("stuck.png"), 3);
        assert!(!round(&core, &c, &mut session).await.unwrap());
        assert!(paths.values().all(|p| p.is_file()));

        // Held failures survive in the DB, and a list read uses only the
        // stored metadata. A successful row and unrelated clients are absent.
        let failures = import_failures(&core, &c.id, 0).unwrap();
        assert!(!failures.has_more);
        assert_eq!(failures.rows.len(), 3);
        let stuck = failures.rows.iter().find(|r| r.library_id == ids["stuck.png"]).unwrap();
        assert_eq!(stuck.attempts, 3);
        assert_eq!(stuck.state, "skipped");
        assert_eq!(stuck.source_path, paths["stuck.png"].to_string_lossy());
        let dest = failures.rows.iter().find(|r| r.library_id == ids["dest-bad.png"]).unwrap();
        assert_eq!(dest.mapped_folder.as_deref(), dests["dest-bad.png"].parent().unwrap().to_str());
        assert!(import_failures(&core, "other-client", 0).unwrap().rows.is_empty());
        assert!(!retry_import(&core, "other-client", ids["stuck.png"]).unwrap());
        assert!(!retry_import(&core, &c.id, ids["good.png"]).unwrap());

        // After the user fixes one failure, retry it alone. The other held
        // rows and all local originals remain untouched.
        fake.failed_imports.lock().remove(&paths["stuck.png"].to_string_lossy().into_owned());
        assert!(retry_import(&core, &c.id, ids["stuck.png"]).unwrap());
        assert_eq!((state("stuck.png").0.as_str(), state("stuck.png").2), ("retry", 0));
        assert!(round(&core, &c, &mut session).await.unwrap());
        assert_eq!(state("stuck.png").0, "done");
        assert_eq!(state("source-bad.png").0, "skipped");
        assert_eq!(state("dest-bad.png").0, "skipped");
        assert_eq!(adds("stuck.png"), 4);
        assert_eq!(import_failures(&core, &c.id, 0).unwrap().rows.len(), 2);
        let over = creator_overview(&core).unwrap();
        let counts = &over.iter().find(|r| r.creator_id == "fixture").unwrap().counts[0];
        assert_eq!((counts.sent, counts.waiting, counts.retrying, counts.held, counts.deleted), (4,0,0,2,0));
        resend_other_files(&core, &c.id).unwrap();
        assert_eq!(import_failures(&core, &c.id, 0).unwrap().rows.len(), 2);
        assert_eq!(state("dest-bad.png").0, "skipped");
        assert!(paths.values().all(|p| p.is_file()));
    }

    #[tokio::test]
    async fn review_pages_retries_only_failed_destinations_without_focus_or_duplicates() {
        let inbox_hash = "11".repeat(32);
        let archive_hash = "22".repeat(32);
        let gone = "33".repeat(32);
        let fake = fake_hydrus(PathBuf::new(), vec![inbox_hash.clone(), archive_hash.clone()], vec![gone.clone()]).await;
        fake.inbox.lock().insert(inbox_hash.clone());
        let c = HydrusClient {
            url: fake.url.clone(), access_key: "test".into(),
            page: true, page_name: "Shared".into(),
            inbox_page: true, inbox_page_name: "Shared".into(),
            archived_page: true, archived_page_name: "Archived".into(),
            ..Default::default()
        };
        let api = Api::new(&c).unwrap();
        let mut review = ReviewPages::default();
        review.sync_config(&c);
        review.enqueue(&[c.clone(), c.clone()], &inbox_hash, true);
        review.enqueue(&[c.clone()], &archive_hash, false);
        review.enqueue(&[c.clone()], &gone, true);
        fake.failed_pages.lock().insert("Shared".into(), 503);
        api.network.set_paused(true);
        review.flush(&api, &c, true).await;
        assert!(fake.log.lock().is_empty());
        api.network.set_paused(false);
        review.flush(&api, &c, true).await;
        assert_eq!(fake.pages.lock()["Archived"], HashSet::from([archive_hash.clone()]));
        assert!(!fake.pages.lock().contains_key("Shared"));
        assert_eq!(review.pages["Shared"].pending.len(), 1);
        assert!(review.status().contains("busy"));
        let calls = fake.log.lock().len();
        review.flush(&api, &c, true).await; // backed off, even on forced batch end
        assert_eq!(fake.log.lock().len(), calls);

        fake.failed_pages.lock().insert("Shared".into(), 403);
        review.pages.get_mut("Shared").unwrap().retry_after = None;
        review.flush(&api, &c, true).await;
        assert_eq!(review.pages["Shared"].pending.len(), 1);
        assert!(review.status().contains("manage pages permission"));
        fake.failed_pages.lock().clear();
        review.pages.get_mut("Shared").unwrap().retry_after = None;
        review.flush(&api, &c, true).await;
        assert_eq!(fake.pages.lock()["Shared"], HashSet::from([inbox_hash.clone()]));
        assert_eq!(review.pending(), 0);

        // Cached page key becomes stale after the user closes the tab.
        // Find/create a new one without focusing it and append idempotently.
        fake.pages.lock().remove("Shared");
        review.enqueue(&[c.clone()], &inbox_hash, false);
        review.flush(&api, &c, true).await;
        assert_eq!(fake.pages.lock()["Shared"], HashSet::from([inbox_hash.clone()]));
        assert_eq!(review.pending(), 0);
        review.enqueue(&[c.clone()], &inbox_hash, false);
        review.flush(&api, &c, true).await;
        assert_eq!(fake.pages.lock()["Shared"].len(), 1);
        assert!(!fake.log.lock().iter().any(|(p, _)| p == "/manage_pages/focus_page" || p == "/add_files/add_file"));
        // Separate client queue cannot inherit the first client's keys.
        let second = Session::default();
        assert!(second.review.pages.is_empty());
        assert!(second.send_progress.confirmed.is_empty());
        assert_eq!(second.send_progress.done, 0);
    }

    /// A tiny BMP of one colour: Hydrus imports it as a real image.
    fn bmp(rgb: [u8; 3]) -> Vec<u8> {
        let (w, h) = (4u32, 4u32);
        let row = (w * 3).div_ceil(4) * 4;
        let size = 54 + row * h;
        let mut b = Vec::new();
        b.extend(b"BM");
        b.extend(size.to_le_bytes());
        b.extend([0u8; 4]);
        b.extend(54u32.to_le_bytes());
        b.extend(40u32.to_le_bytes());
        b.extend(w.to_le_bytes());
        b.extend(h.to_le_bytes());
        b.extend(1u16.to_le_bytes());
        b.extend(24u16.to_le_bytes());
        b.extend([0u8; 4]);
        b.extend((row * h).to_le_bytes());
        b.extend([0u8; 16]);
        for _ in 0..h {
            for _ in 0..w {
                b.extend([rgb[2], rgb[1], rgb[0]]);
            }
            b.extend(vec![0u8; (row - w * 3) as usize]);
        }
        b
    }

    /// Against a real Hydrus: `HYDRUS_URL=http://127.0.0.1:45869 cargo test
    /// real_hydrus -- --ignored --nocapture`. Hydrus must accept the access
    /// request (its "add from api request" window open). Leaves the test
    /// files in that Hydrus.
    #[tokio::test]
    #[ignore]
    async fn real_hydrus() {
        let Ok(url) = std::env::var("HYDRUS_URL") else {
            return;
        };
        let tmp = std::env::temp_dir().join(format!("argonaut-real-hydrus-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("dl")).unwrap();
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

        // Access, as Settings → Request access does it.
        let mut c = HydrusClient {
            id: "real".into(),
            name: "Real".into(),
            url,
            enabled: true,
            ..Default::default()
        };
        c.access_key = Api::new(&c).unwrap().request_access("The Argonaut test").await.unwrap();
        let mut s = core.settings();
        s.hydrus.clients = vec![c.clone()];
        s.hydrus.default_client = c.id.clone();
        s.hydrus.always_push = true;
        core.update_settings(s).unwrap();
        let status = crate::hydrus::test(&core, c.clone()).await.unwrap();
        println!(
            "status: {} {} api {:?} hydrus {:?} missing {:?}",
            status.state, status.message, status.api_version, status.hydrus_version, status.missing_permissions
        );
        for sv in &status.services {
            println!("  service {} {} type {}", sv.key, sv.name, sv.kind);
        }
        assert_eq!(status.state, "online", "{}", status.message);
        assert!(status.missing_permissions.is_empty());
        let api = Api::new(&c).unwrap();

        // Files: one new, one Hydrus has already. Colours differ per run so
        // they're new to that Hydrus.
        let seed = (now() % 200) as u8;
        let mut ids = HashMap::new();
        let conn = core.db.conn().unwrap();
        for (i, name) in ["new.bmp", "had.bmp"].iter().enumerate() {
            let dest = tmp.join("dl").join(name);
            std::fs::write(&dest, bmp([seed, i as u8 * 50, 7])).unwrap();
            conn.execute(
                "INSERT INTO library_files (site, service, creator_id, post_id, url, dest, name, size, completed_at, uploaded)
                 VALUES ('kemono', 'patreon', '42', '7', ?1, ?2, ?3, 1, 0, ?4)",
                params![
                    format!("https://kemono.su/data/{name}"),
                    dest.to_string_lossy(),
                    name,
                    (i == 0).then_some(1_550_000_000i64)
                ],
            )
            .unwrap();
            ids.insert(*name, conn.last_insert_rowid());
        }
        let post: Post = serde_json::from_value(serde_json::json!({
            "site": "kemono", "service": "patreon", "creatorId": "42", "creatorName": "Artist",
            "id": "7", "title": "Hello", "text": "", "html": "<p>Post <b>text</b></p>",
            "published": 1_600_000_000, "added": 1_700_000_000,
            "files": [], "tags": ["Comic"], "isDetail": true, "prevId": null, "nextId": null
        }))
        .unwrap();
        conn.execute(
            "INSERT INTO posts (site, service, creator_id, id, title, published, has_detail, data, fetched_at)
             VALUES ('kemono', 'patreon', '42', '7', 'Hello', 1600000000, 1, ?1, 0)",
            [serde_json::to_string(&post).unwrap()],
        )
        .unwrap();
        drop(conn);
        let had_path = tmp.join("dl/had.bmp").to_string_lossy().into_owned();
        let had = sha256_of(Path::new(&had_path)).unwrap();
        let new = sha256_of(&tmp.join("dl/new.bmp")).unwrap();
        let imported = api.add_file_path(&had_path, &[]).await.unwrap();
        println!("pre-import of had.bmp: {imported:?}");

        // Before a download: Hydrus knows one, not the other.
        let states = api.file_states(&[had.clone(), new.clone()]).await.unwrap();
        println!("states: {states:?}");

        let mut session = Session::default();
        while round(&core, &c, &mut session).await.unwrap() {}
        println!(
            "session: no_app_links {} no_times {}",
            session.no_app_links, session.no_times
        );
        let sync: Vec<(i64, String, Option<String>)> = {
            let conn = core.db.conn().unwrap();
            let mut st = conn
                .prepare("SELECT library_id, state, error FROM hydrus_sync WHERE client_id = 'real'")
                .unwrap();
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        println!("sync: {sync:?}");
        assert!(sync.iter().all(|(_, st, _)| st == "done"), "{sync:?}");

        // Read it back from Hydrus.
        let meta: Value = reqwest::Client::new()
            .get(format!("{}/get_files/file_metadata", c.url.trim_end_matches('/')))
            .header("Hydrus-Client-API-Access-Key", &c.access_key)
            .query(&[
                ("hashes", serde_json::to_string(&[&new, &had]).unwrap()),
                ("include_notes", "true".into()),
            ])
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        for m in meta["metadata"].as_array().unwrap() {
            let which = if m["hash"] == new.as_str() { "new" } else { "had" };
            let tags: Vec<&str> = m["tags"][MY_TAGS]["storage_tags"]["0"]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            println!("{which}: tags {tags:?}");
            println!("{which}: urls {}", m["known_urls"]);
            println!("{which}: notes {}", m["notes"]);
            let times: Vec<String> = m["time_modified_details"]
                .as_object()
                .map(|o| o.iter().map(|(d, t)| format!("{d}={t}")).collect())
                .unwrap_or_default();
            println!("{which}: domain times {times:?}");
            for want in ["patreon id:42", "creator:artist", "title:hello", "comic"] {
                assert!(tags.contains(&want), "{which}: {want} missing from {tags:?}");
            }
            let urls = m["known_urls"].to_string();
            assert!(urls.contains("patreon.com/posts/7"), "{which}: {urls}");
            assert!(
                urls.contains("argonaut://") || urls.contains("/open/post/"),
                "{which}: no app link in {urls}"
            );
            assert!(m["notes"].to_string().contains("Post"), "{which}");
            assert!(times.iter().any(|t| t.contains("patreon.com") && t.contains("1600000000")), "{which}: {times:?}");
            if which == "new" {
                assert!(times.iter().any(|t| t.contains("kemono.su") && t.contains("1550000000")), "{which}: {times:?}");
            }
        }

        // The other calls The Argonaut makes.
        let path = api.file_path(&new).await.unwrap();
        println!("file_path: {path:?}");
        assert!(path.is_some_and(|p| std::path::Path::new(&p).exists()));
        let roots = api.storage_locations().await.unwrap();
        println!("storage_locations: {roots:?}");
        assert!(roots.is_some_and(|r| !r.is_empty()));
        let by_url = api.url_files("https://www.patreon.com/posts/7").await.unwrap();
        println!("url_files: {by_url:?}");
        assert!(by_url.iter().any(|(_, h)| h == &new) && by_url.iter().any(|(_, h)| h == &had));
        let md5 = {
            use md5::Digest;
            hex::encode(md5::Md5::digest(std::fs::read(tmp.join("dl/new.bmp")).unwrap()))
        };
        let by_md5 = api.file_states_md5(&[md5]).await.unwrap();
        println!("file_states_md5: {by_md5:?}");
        assert!(by_md5.iter().any(|f| f.hash == new && f.state == "present"));
        let thumb = api.thumbnail_request(&new).send().await.unwrap();
        println!("thumbnail: {} {:?}", thumb.status(), thumb.headers().get("content-type"));
        assert!(thumb.status().is_success());
        let my_files = "6c6f63616c2066696c6573".to_string();
        api.migrate_files(std::slice::from_ref(&new), std::slice::from_ref(&my_files)).await.unwrap();
        // An upload (Hydrus elsewhere), into a chosen file domain.
        let up = bmp([seed, 200, 9]);
        let streamed = api
            .add_file_stream(reqwest::Body::from(up), std::slice::from_ref(&my_files))
            .await
            .unwrap();
        println!("add_file_stream: {streamed:?}");
        assert!(matches!(streamed.status, 1 | 2));
        let up_hash = streamed.hash.clone().unwrap();
        // Deleted in Hydrus: The Argonaut must not see it as present.
        let r = reqwest::Client::new()
            .post(format!("{}/add_files/delete_files", c.url.trim_end_matches('/')))
            .header("Hydrus-Client-API-Access-Key", &c.access_key)
            .json(&serde_json::json!({ "hashes": [&up_hash] }))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success());
        let after = api.file_states(std::slice::from_ref(&up_hash)).await.unwrap();
        println!("after delete: {after:?}");
        assert!(matches!(after[0].state, "trashed" | "deleted"), "{after:?}");
        drop(core);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn host_upload_dates_count() {
        let tmp = std::env::temp_dir().join(format!("argonaut-hydrus-up-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let app = tauri::test::mock_app();
        let db = crate::db::Db::open(&tmp.join("t.db")).unwrap();
        let http = Arc::new(crate::http::Http::new(db.clone()).unwrap());
        let core = Core::new(
            app.handle().clone(),
            db,
            http,
            crate::settings::Settings::default(),
            crate::storage::Dirs::for_test(&tmp),
        );
        let conn = core.db.conn().unwrap();
        for (post, url, up) in [
            ("7", "https://gofile.io/d/AbC#f1", Some(1_650_000_000i64)),
            ("8", "https://www.mediafire.com/file/k", Some(1_640_000_000)),
            ("9", "https://kemono.su/data/x.png", None),
        ] {
            conn.execute(
                "INSERT INTO library_files (site, service, creator_id, post_id, url, dest, name, sha256, size, completed_at, uploaded)
                 VALUES ('kemono', 'patreon', '42', ?1, ?2, ?1, 'x.png', 'abc', 1, 0, ?3)",
                params![post, url, up],
            )
            .unwrap();
        }
        drop(conn);
        let row = Row {
            id: 1,
            site: "kemono".into(),
            service: "patreon".into(),
            creator_id: "42".into(),
            post_id: "7".into(),
            url: "https://gofile.io/d/AbC#f1".into(),
            dest: String::new(),
            name: "x.png".into(),
            sha256: Some("abc".into()),
        };
        let dates = dates_for(&core, &row, "abc", None);
        assert_eq!(dates.get("gofile.io"), Some(&1_650_000_000));
        assert_eq!(dates.get("mediafire.com"), Some(&1_640_000_000));
        assert_eq!(dates.get("kemono.su"), None);
        drop(core);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn domain_rejection_does_not_change_following_requests() {
        let fake = fake_hydrus(std::path::PathBuf::new(), Vec::new(), Vec::new()).await;
        let api = Api::new(&HydrusClient { url: fake.url, access_key: "k".into(), ..Default::default() }).unwrap();
        let sha = "a".repeat(64);
        assert!(matches!(
            confirm_domains(&api, &sha, &["invalid-domain".into()]).await,
            Err(Error::Api { status: 400, .. })
        ));
        confirm_domains(&api, &sha, &["valid-domain".into()]).await.unwrap();
        assert!(fake.log.lock().iter().any(|(path, body)| {
            path == "/add_files/migrate_files" && body.contains("valid-domain") && !body.contains("invalid-domain")
        }));
    }

    #[test]
    fn association_urls_exclude_private_and_expiring_download_links() {
        for url in [
            "https://www.patreon.com/posts/7",
            "https://gelbooru.com/index.php?page=post&s=view&id=123",
            "https://example.invalid/file.png",
        ] {
            assert!(association_web_url(url), "{url}");
        }
        for url in [
            "https://name:pass@example.invalid/file.png",
            "https://example.invalid/file.png?download_token=fixture",
            "https://example.invalid/file.png?X-Amz-Signature=fixture",
            "https://example.invalid/file.png#private-key",
            "https://filen.io/f/fixture",
            "https://cdn.patreonusercontent.com/file.png",
            "file:///tmp/user-file",
        ] {
            assert!(!association_web_url(url), "{url}");
        }
    }

    #[tokio::test]
    async fn url_sync_survives_tag_and_url_class_failures_and_repair_never_imports() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        let db = crate::db::Db::open(&tmp.path().join("fixture.db")).unwrap();
        let http = Arc::new(crate::http::Http::new(db.clone()).unwrap());
        let core = Arc::new(Core::new(
            app.handle().clone(), db, http, crate::settings::Settings::default(),
            crate::storage::Dirs::for_test(tmp.path()),
        ));
        let new_file = tmp.path().join("new.png");
        let had_file = tmp.path().join("had.png");
        std::fs::write(&new_file, b"new fixture").unwrap();
        std::fs::write(&had_file, b"existing fixture").unwrap();
        let new = sha256_of(&new_file).unwrap();
        let had = sha256_of(&had_file).unwrap();
        {
            let conn = core.db.conn().unwrap();
            for (path, hash, url) in [
                (&new_file, &new, "https://bad-url.example.invalid/test.png"),
                (&had_file, &had, "https://example.invalid/had.png"),
            ] {
                conn.execute(
                    "INSERT INTO library_files (site, service, creator_id, post_id, url, dest, name, sha256, completed_at)
                     VALUES ('kemono','patreon','42','8',?1,?2,?3,?4,0)",
                    params![url, path.to_string_lossy(), path.file_name().unwrap().to_string_lossy(), hash],
                ).unwrap();
            }
        }
        let fake = fake_hydrus(tmp.path().join("storage"), vec![had.clone()], vec![]).await;
        fake.accept_app.store(true, std::sync::atomic::Ordering::Relaxed);
        let c = HydrusClient {
            id: "h1".into(), url: fake.url.clone(), access_key: "fixture".into(),
            tag_service: "invalid-tag".into(), ..Default::default()
        };
        let mut settings = core.settings();
        settings.hydrus.clients = vec![c.clone()];
        settings.hydrus.default_client = c.id.clone();
        settings.hydrus.always_push = true;
        core.update_settings(settings).unwrap();
        core.hydrus.set_services_for_test(&c, vec![crate::hydrus::HydrusService {
            key: "invalid-tag".into(), name: "Fixture local service".into(), kind: 5, kind_name: String::new(),
            tag_service: true, tag_repository: false, file_domain: false,
        }]);
        let mut session = Session::default();
        while round(&core, &c, &mut session).await.unwrap() {}
        assert!(!session.no_app_links, "a bad web URL cannot trigger the stand-in");
        for hash in [&new, &had] {
            let known = fake.urls.lock().get(hash).cloned().unwrap();
            assert!(known.contains("argonaut://post/kemono/patreon/42/8"));
            assert!(known.contains("https://www.patreon.com/posts/8"));
            assert!(!known.contains("https://bad-url.example.invalid/test.png"));
        }
        let conn = core.db.conn().unwrap();
        let retries: i64 = conn.query_row("SELECT COUNT(*) FROM hydrus_sync WHERE state = 'retry'", [], |r| r.get(0)).unwrap();
        assert_eq!(retries, 2, "tag/URL failures stay retryable");
        drop(conn);
        let imports = fake.log.lock().iter().filter(|(p, _)| p == "/add_files/add_file").count();
        assert_eq!(imports, 1);
        // Correcting the tag config lets the good file finish. A bad URL
        // alone still leaves the other row retryable, with its other
        // associations intact and no duplicate upload.
        let c = HydrusClient { tag_service: String::new(), ..c };
        let mut settings = core.settings();
        settings.hydrus.clients = vec![c.clone()];
        core.update_settings(settings).unwrap();
        core.hydrus.set_online_for_test(&c);
        core.db.conn().unwrap().execute("UPDATE hydrus_sync SET next_attempt_at = 0 WHERE state = 'retry'", []).unwrap();
        while round(&core, &c, &mut session).await.unwrap() {}
        let retries: i64 = core.db.conn().unwrap().query_row("SELECT COUNT(*) FROM hydrus_sync WHERE state = 'retry'", [], |r| r.get(0)).unwrap();
        assert_eq!(retries, 1);
        assert_eq!(fake.log.lock().iter().filter(|(p, _)| p == "/add_files/add_file").count(), 1);
        // The older file was cleaned up locally. A repair still consults
        // fresh Hydrus membership and never uploads or retags a file.
        std::fs::remove_file(&had_file).unwrap();
        fake.urls.lock().clear();
        fake.log.lock().clear();
        let result = repair_urls(&core, "h1").await.unwrap();
        assert_eq!((result.checked, result.refreshed, result.failed), (2, 1, 1));
        assert!(fake.urls.lock().get(&had).unwrap().contains("argonaut://post/kemono/patreon/42/8"));
        assert!(fake.log.lock().iter().all(|(path, _)| matches!(path.as_str(), "/get_files/file_metadata" | "/add_urls/associate_url")));
        // Membership disappeared: repair skips, even though the local row
        // still has the hash and was once in Hydrus.
        fake.have.lock().remove(&had);
        fake.urls.lock().clear();
        let result = repair_urls(&core, "h1").await.unwrap();
        assert_eq!((result.checked, result.refreshed, result.failed), (2, 0, 1));
        assert!(!fake.urls.lock().contains_key(&had));
    }

    #[tokio::test]
    async fn sends_files_and_metadata() {
        let tmp = std::env::temp_dir().join(format!("argonaut-hydrus-push-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("dl")).unwrap();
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
        // new.png: not in Hydrus; had.png: Hydrus has it; gone.png: deleted
        // in Hydrus; pack.zip: an archive.
        let mut ids = HashMap::new();
        let conn = core.db.conn().unwrap();
        for (name, body) in [
            ("new.png", "new"),
            ("had.png", "had"),
            ("gone.png", "gone"),
            ("pack.zip", "zip"),
        ] {
            let dest = tmp.join("dl").join(name);
            std::fs::write(&dest, body).unwrap();
            conn.execute(
                "INSERT INTO library_files (site, service, creator_id, post_id, url, dest, name, size, completed_at)
                 VALUES ('kemono', 'patreon', '42', '7', ?1, ?2, ?3, ?4, 0)",
                params![format!("https://kemono.su/data/{name}"), dest.to_string_lossy(), name, body.len() as i64],
            )
            .unwrap();
            ids.insert(name, conn.last_insert_rowid());
        }
        let post: Post = serde_json::from_value(serde_json::json!({
            "site": "kemono", "service": "patreon", "creatorId": "42", "creatorName": "Artist",
            "id": "7", "title": "Hello", "text": "", "html": "<p>Post <b>text</b></p>", "published": 1_600_000_000, "added": 1_700_000_000,
            "files": [], "tags": ["Comic"], "isDetail": true, "prevId": null, "nextId": null
        }))
        .unwrap();
        conn.execute(
            "INSERT INTO posts (site, service, creator_id, id, title, published, has_detail, data, fetched_at)
             VALUES ('kemono', 'patreon', '42', '7', 'Hello', 0, 1, ?1, 0)",
            [serde_json::to_string(&post).unwrap()],
        )
        .unwrap();
        drop(conn);
        let had = sha256_of(&tmp.join("dl/had.png")).unwrap();
        let gone = sha256_of(&tmp.join("dl/gone.png")).unwrap();
        let fake = fake_hydrus(tmp.join("storage"), vec![had.clone()], vec![gone.clone()]).await;

        let c = HydrusClient {
            id: "h1".into(),
            name: "Home".into(),
            url: fake.url.clone(),
            access_key: "k".into(),
            file_domains: vec!["d1".into()],
            page: true, page_name: "New".into(),
            inbox_page: true, inbox_page_name: "Inbox".into(),
            archived_page: true, archived_page_name: "Archived".into(),
            ..Default::default()
        };
        let mut s = core.settings();
        s.hydrus.clients = vec![c.clone()];
        s.hydrus.default_client = c.id.clone();
        s.hydrus.always_push = true;
        core.update_settings(s).unwrap();
        let mut session = Session::default();
        assert!(round(&core, &c, &mut session).await.unwrap());
        let new = sha256_of(&tmp.join("dl/new.png")).unwrap();
        assert_eq!((session.send_progress.done, session.send_progress.confirmed.len(), session.send_progress.imported), (4, 2, 1));
        assert_eq!(fake.pages.lock()["New"], HashSet::from([new.clone()]));
        assert_eq!(fake.pages.lock()["Inbox"], HashSet::from([new]));
        assert_eq!(fake.pages.lock()["Archived"], HashSet::from([had.clone()]));
        while round(&core, &c, &mut session).await.unwrap() {}

        let log = fake.log.lock().clone();
        let calls = |p: &str| {
            log.iter()
                .filter(|(x, _)| x == p)
                .map(|(_, b)| b.clone())
                .collect::<Vec<_>>()
        };
        // Only the new file is imported, straight from disk.
        let adds = calls("/add_files/add_file");
        assert_eq!(adds.len(), 1, "{adds:?}");
        assert!(adds[0].contains("new.png"));
        // Into the chosen file domain; the file Hydrus had is added to it.
        assert!(
            adds[0].contains(r#""file_service_keys":["d1"]"#),
            "{adds:?}"
        );
        let moved = calls("/add_files/migrate_files");
        assert!(
            moved.iter().any(|m| m.contains(&had) && m.contains("d1")),
            "{moved:?}"
        );
        // Tags, URLs and notes for the new file and the one Hydrus had.
        let tags = calls("/add_tags/add_tags");
        assert_eq!(tags.len(), 2);
        assert!(
            tags[0].contains("patreon id:42")
                && tags[0].contains("creator:artist")
                && tags[0].contains("title:hello")
        );
        assert!(tags[0].contains(MY_TAGS));
        let urls = calls("/add_urls/associate_url");
        assert!(
            urls.iter().any(|u| u.contains("argonaut://")),
            "app link tried once"
        );
        assert!(urls
            .iter()
            .any(|u| u.contains("https://www.patreon.com/posts/7") && !u.contains("argonaut://")));
        // Its http stand-in instead, from then on.
        let stand_in = format!("127.0.0.1:{}/open/post/", crate::deeplink::HTTP_PORT);
        assert!(urls.iter().any(|u| u.contains(&stand_in)));
        for hash in [sha256_of(&tmp.join("dl/new.png")).unwrap(), had.clone()] {
            let known = fake.urls.lock().get(&hash).cloned().unwrap();
            assert!(known.iter().any(|u| u.contains(&stand_in)));
            assert!(known.contains("https://www.patreon.com/posts/7"));
        }
        let notes = calls("/add_notes/set_notes");
        assert!(notes[0].contains("patreon post") && notes[0].contains("Post text"));
        // Dates: only ones older than Hydrus has. had.png's patreon.com time
        // is older already; the new file gets it; both get the mirror's.
        let times = calls("/edit_times/set_time");
        let patreon: Vec<_> = times.iter().filter(|b| b.contains("patreon.com")).collect();
        assert_eq!(patreon.len(), 1, "{times:?}");
        assert!(patreon[0].contains("1600000000"));
        let mirror =
            domain_of(&core.post_url(SiteId::parse("kemono").unwrap(), "patreon", "42", "7"))
                .unwrap();
        assert_eq!(
            times
                .iter()
                .filter(|b| b.contains(&mirror) && b.contains("1700000000"))
                .count(),
            2,
            "{times:?}"
        );

        let state = |name: &str| -> String {
            core.db
                .conn()
                .unwrap()
                .query_row(
                    "SELECT state FROM hydrus_sync WHERE client_id = 'h1' AND library_id = ?1",
                    [ids[name]],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert_eq!(state("new.png"), "done");
        assert_eq!(state("had.png"), "done");
        assert_eq!(state("gone.png"), "deleted");
        assert_eq!(state("pack.zip"), "skipped");
        assert_eq!(counts(&core, "h1").unwrap(), (0, 2));
        // Re-checking: had.png was deleted in Hydrus since; it's left alone
        // from then on.
        fake.have.lock().remove(&had);
        core.db
            .conn()
            .unwrap()
            .execute("UPDATE hydrus_files SET checked_at = 0", [])
            .unwrap();
        assert!(recheck_states(&core, &c).await.unwrap() >= 2);
        assert_eq!(state("had.png"), "deleted");
        assert_eq!(counts(&core, "h1").unwrap(), (0, 1));
        // …and imported again: its metadata goes again.
        fake.have.lock().insert(had.clone());
        core.db
            .conn()
            .unwrap()
            .execute("UPDATE hydrus_files SET checked_at = 0", [])
            .unwrap();
        recheck_states(&core, &c).await.unwrap();
        while round(&core, &c, &mut session).await.unwrap() {}
        assert_eq!(state("had.png"), "done");
        assert_eq!(counts(&core, "h1").unwrap(), (0, 2));
        // The post changes: its sent files go again (tags, notes, dates).
        post_changed(&core, &post);
        assert_eq!(counts(&core, "h1").unwrap().0, 2);
        while round(&core, &c, &mut session).await.unwrap() {}
        assert_eq!(counts(&core, "h1").unwrap(), (0, 2));

        // Before downloading: Hydrus's answer decides.
        let mut s = core.settings();
        s.hydrus.clients = vec![c.clone()];
        s.hydrus.default_client = c.id.clone();
        s.hydrus.always_push = true;
        core.update_settings(s).unwrap();
        core.hydrus.set_online_for_test(&c);
        let check = |sha: &str| {
            let core = core.clone();
            let sha = sha.to_string();
            async move {
                precheck(
                    &core,
                    "kemono",
                    "patreon",
                    "42",
                    "7",
                    Some(&sha),
                    None,
                    None,
                )
                .await
            }
        };
        assert!(matches!(check(&had).await, Some(Error::InHydrus(h)) if h == had));
        assert!(matches!(
            check(&gone).await,
            Some(Error::DeletedInHydrus(..))
        ));
        assert!(
            check(&"ab".repeat(32)).await.is_none(),
            "unknown file: download it"
        );
        // No hash known (another host): asked by URL.
        let by_url = |u: &str| {
            let core = core.clone();
            let u = u.to_string();
            async move { precheck(&core, "kemono", "patreon", "42", "7", None, None, Some(&u)).await }
        };
        assert!(matches!(
            by_url("https://example.org/had.png").await,
            Some(Error::InHydrus(_))
        ));
        assert!(matches!(
            by_url("https://example.org/gone.png").await,
            Some(Error::DeletedInHydrus(..))
        ));
        assert!(by_url("https://example.org/new.png").await.is_none());
        let mut s = core.settings();
        s.hydrus.skip_deleted = false;
        core.update_settings(s).unwrap();
        assert!(
            check(&gone).await.is_none(),
            "deleted files download again when asked"
        );
        // The booru links Hydrus has are kept (the boorus aren't asked).
        let (asked, found) = core.booru_hydrus_pass(200).await.unwrap().unwrap();
        assert!(asked >= 1 && found >= 1);
        let posts = core.file_booru_posts(None, None, Some(had.clone())).unwrap();
        let id = u32::from_str_radix(&had[..6], 16).unwrap().to_string();
        assert!(posts.iter().any(|p| p.id == id && p.via_hydrus));
        assert_eq!(core.booru_hydrus_pass(200).await.unwrap(), Some((0, 0)), "asked once a week");
        // Nothing goes to Hydrus: only "check every client" asks it.
        let mut s = core.settings();
        s.hydrus.always_push = false;
        s.hydrus.default_client = String::new();
        core.update_settings(s).unwrap();
        assert!(check(&had).await.is_none(), "no client receives it");
        let mut s = core.settings();
        s.hydrus.check_all_clients = true;
        core.update_settings(s).unwrap();
        assert!(matches!(check(&had).await, Some(Error::InHydrus(h)) if h == had));
        assert!(check(&"ab".repeat(32)).await.is_none());
        assert!(matches!(by_url("https://example.org/had.png").await, Some(Error::InHydrus(_))));
        let mut s = core.settings();
        s.hydrus.check_all_clients = false;
        s.hydrus.always_push = true;
        s.hydrus.default_client = c.id.clone();
        core.update_settings(s).unwrap();

        // Direct reading: with The Argonaut's copy gone, the file is read from
        // Hydrus's storage folder (learnt from Hydrus).
        std::fs::remove_file(tmp.join("dl/had.png")).unwrap();
        let p = crate::hydrus_store::library_file_in_hydrus(&core, ids["had.png"])
            .expect("found in Hydrus storage");
        assert!(p.ends_with(&format!("{had}.png")));
        // The storage folder moves to another drive: found again under a
        // root the user gives.
        let moved = tmp.join("moved");
        std::fs::create_dir_all(&moved).unwrap();
        let fdir = format!("f{}", &had[..2]);
        std::fs::rename(tmp.join("storage").join(&fdir), moved.join(&fdir)).unwrap();
        assert!(crate::hydrus_store::library_file_in_hydrus(&core, ids["had.png"]).is_none());
        let c2 = HydrusClient {
            storage_roots: vec![moved.to_string_lossy().into()],
            ..c.clone()
        };
        let (folders, unreachable) = crate::hydrus_store::refresh(&core, &c2).unwrap();
        assert_eq!(unreachable, 0, "{folders} folders");
        assert!(crate::hydrus_store::library_file_in_hydrus(&core, ids["had.png"]).is_some());
        // Unplugged: still in the map, counted as unreachable.
        std::fs::remove_dir_all(&moved).unwrap();
        assert_eq!(
            crate::hydrus_store::refresh(&core, &c2).unwrap(),
            (folders, 1)
        );

        // Clean-up: only new.png is left on disk that Hydrus has (gone.png
        // was deleted there, pack.zip isn't sent).
        let mut s = core.settings();
        s.download_root = tmp.join("dl").to_string_lossy().into();
        core.update_settings(s).unwrap();
        let plan = crate::hydrus_cleanup::preview(&core).unwrap();
        assert_eq!((plan.files, plan.bytes), (1, 3), "{plan:?}");
        assert!(plan.sample[0].ends_with("new.png"));
        // A file that changed since it was sent stays.
        std::fs::write(tmp.join("dl/new.png"), "changed").unwrap();
        let r = crate::hydrus_cleanup::run(&core).await.unwrap();
        assert_eq!((r.files, r.kept), (0, 1));
        std::fs::write(tmp.join("dl/new.png"), "new").unwrap();
        let r = crate::hydrus_cleanup::run(&core).await.unwrap();
        assert_eq!((r.files, r.bytes, r.kept), (1, 3, 0));
        assert!(!tmp.join("dl/new.png").exists());
        assert!(tmp.join("dl/gone.png").exists() && tmp.join("dl/pack.zip").exists());
        // The library still has it.
        let n: i64 = core
            .db
            .conn()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM library_files", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 4);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn original_urls() {
        assert_eq!(
            original_post_url("patreon", "1", "99").as_deref(),
            Some("https://www.patreon.com/posts/99")
        );
        assert_eq!(original_post_url("discord", "1", "2"), None);
        assert_eq!(original_post_url("patreon", "1", "dm-abc"), None);
        assert!(is_local("http://127.0.0.1:45869"));
        assert!(is_local("https://localhost:45869"));
        assert!(!is_local("http://192.168.1.5:45869"));
    }

    #[tokio::test]
    async fn picks_decide_where_files_go() {
        let tmp =
            std::env::temp_dir().join(format!("argonaut-hydrus-picks-{}", std::process::id()));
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
        let client = |id: &str| HydrusClient {
            id: id.into(),
            name: id.into(),
            url: "http://127.0.0.1:1".into(),
            enabled: true,
            ..Default::default()
        };
        let mut s = core.settings();
        s.hydrus.clients = vec![client("a"), client("b")];
        s.hydrus.default_client = "a".into();
        core.update_settings(s).unwrap();
        let ids = |site: &str, creator: &str, post: &str| {
            let t = Targets::load(&core);
            let (v, src) = t.resolve(site, "patreon", creator, post);
            (v.to_vec(), src)
        };
        // Sending off and nothing picked: nowhere.
        assert_eq!(ids("kemono", "1", "p1"), (vec![], TargetSource::None));
        let mut s = core.settings();
        s.hydrus.always_push = true;
        s.hydrus
            .site_clients
            .insert("pawchive".into(), vec!["b".into(), "gone".into()]);
        core.update_settings(s).unwrap();
        assert_eq!(
            ids("kemono", "1", "p1"),
            (vec!["a".to_string()], TargetSource::Default)
        );
        assert_eq!(
            ids("pawchive", "1", "p1"),
            (vec!["b".to_string()], TargetSource::Site),
            "unknown ids dropped"
        );
        // A creator's pick wins over the site's; a post's over the creator's.
        set_creator_pick(
            &core,
            SiteId::parse("pawchive").unwrap(),
            "patreon",
            "1",
            Some(vec![]),
        )
        .unwrap();
        assert_eq!(ids("pawchive", "1", "p1"), (vec![], TargetSource::Creator));
        set_post_pick(
            &core,
            SiteId::parse("kemono").unwrap(),
            "patreon",
            "1",
            "p1",
            Some(vec!["a".into(), "b".into()]),
        )
        .unwrap();
        // The post's pick holds on any site.
        assert_eq!(
            ids("pawchive", "1", "p1").0,
            vec!["a".to_string(), "b".to_string()]
        );
        assert_eq!(ids("pawchive", "1", "p2"), (vec![], TargetSource::Creator));
        set_creator_pick(
            &core,
            SiteId::parse("pawchive").unwrap(),
            "patreon",
            "1",
            None,
        )
        .unwrap();
        assert_eq!(ids("pawchive", "1", "p2").1, TargetSource::Site);

        // The queue: client b only gets pawchive files and the picked post.
        let conn = core.db.conn().unwrap();
        for (site, post) in [
            ("kemono", "p1"),
            ("kemono", "p2"),
            ("pawchive", "p3"),
            ("kemono", "p4"),
        ] {
            conn.execute(
                "INSERT INTO library_files (site, service, creator_id, post_id, url, dest, name, size, completed_at)
                 VALUES (?1, 'patreon', '1', ?2, ?3, '/x', 'f.png', 1, 0)",
                params![site, post, format!("https://x/{site}/{post}")],
            )
            .unwrap();
        }
        drop(conn);
        let t = Targets::load(&core);
        let got: Vec<String> = pending(&core, &t, "b", 10)
            .unwrap()
            .into_iter()
            .map(|r| r.post_id)
            .collect();
        assert_eq!(got, vec!["p1", "p3"]);
        assert_eq!(
            counts(&core, "b").unwrap().0,
            2,
            "the others are passed over"
        );
        let got: Vec<String> = pending(&core, &t, "a", 10)
            .unwrap()
            .into_iter()
            .map(|r| r.post_id)
            .collect();
        assert_eq!(got, vec!["p1", "p2", "p4"]);
        // The overview reflects the actual post override routes, not a
        // creator-wide multiplication of every file over every target.
        let over = creator_overview(&core).unwrap();
        let kemono = over.iter().find(|c| c.site == "kemono").unwrap();
        assert_eq!(kemono.counts.iter().find(|c| c.client_id=="a").unwrap().waiting, 3);
        assert_eq!(kemono.counts.iter().find(|c| c.client_id=="b").unwrap().waiting, 1);
        let pawchive = over.iter().find(|c| c.site == "pawchive").unwrap();
        assert_eq!(pawchive.counts.iter().find(|c| c.client_id=="b").unwrap().waiting, 1);
        // A new pick: passed-over files are looked at again.
        set_creator_pick(
            &core,
            SiteId::parse("kemono").unwrap(),
            "patreon",
            "1",
            Some(vec!["b".into()]),
        )
        .unwrap();
        let t = Targets::load(&core);
        let got: Vec<String> = pending(&core, &t, "b", 10)
            .unwrap()
            .into_iter()
            .map(|r| r.post_id)
            .collect();
        assert_eq!(got, vec!["p1", "p2", "p3", "p4"]);
        let over = creator_overview(&core).unwrap();
        let kemono = over.iter().find(|c| c.site == "kemono").unwrap();
        assert_eq!(
            (kemono.source, kemono.post_picks),
            (TargetSource::Creator, 1)
        );
        assert_eq!(kemono.counts.iter().find(|c| c.client_id=="b").unwrap().waiting, 3);
        assert_eq!(kemono.counts.iter().find(|c| c.client_id=="a").unwrap().waiting, 1, "the explicit post still goes to a");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
