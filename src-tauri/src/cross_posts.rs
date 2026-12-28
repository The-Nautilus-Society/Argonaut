//! Conservative post identity across *already linked* creator accounts. The
//! callers supply only the enabled copies of one verified creator profile.
//! Numeric post IDs are scoped to a service; a social link is not evidence.
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::sites::{MediaFile, Post, SiteId};

pub(crate) const WINDOW: i64 = 3 * 86400;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PostRef {
    pub site: SiteId,
    pub service: String,
    pub creator_id: String,
    pub post_id: String,
}

impl From<&Post> for PostRef {
    fn from(p: &Post) -> Self {
        Self { site: p.site, service: p.service.clone(), creator_id: p.creator_id.clone(), post_id: p.id.clone() }
    }
}

impl PostRef {
    pub fn key(&self) -> String {
        // JSON encoding avoids collisions in IDs that contain delimiters.
        serde_json::to_string(self).expect("post identity is serializable")
    }
}

fn normalize(s: &str) -> Vec<String> {
    let s = s.to_lowercase();
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty()).map(str::to_owned).collect()
}

fn description(p: &Post) -> Vec<String> {
    static ANCHOR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?is)<a\b[^>]*>.*?</a\s*>").unwrap());
    static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(?:https?://|www\.)[^\s<>]+").unwrap());
    let text = match p.html.as_deref() {
        Some(html) if !html.is_empty() => crate::passwords::html_to_text(&ANCHOR.replace_all(html, " ")),
        _ => p.text.clone(),
    };
    normalize(&URL.replace_all(&text, " "))
}

fn similarity(a: &[String], b: &[String]) -> f64 {
    // Compare unique ordered word pairs, not just words: generic boilerplate
    // and reversed sentences are much less likely to be treated as evidence.
    let set = |s: &[String]| -> HashSet<(String, String)> {
        s.windows(2).map(|w| (w[0].clone(), w[1].clone())).collect()
    };
    let a = set(a);
    let b = set(b);
    let union = a.union(&b).count();
    if union == 0 { 0.0 } else { a.intersection(&b).count() as f64 / union as f64 }
}

fn hash(s: Option<&str>, len: usize) -> Option<&str> {
    s.filter(|s| s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit()) && s.bytes().any(|b| b != b'0'))
}

pub(crate) fn exact_file(a: &MediaFile, b: &MediaFile) -> bool {
    // Stronger hash wins. Never let a matching URL or MD5 hide contradictory
    // known SHA-256 hashes (a source may have edited a file in place).
    if let (Some(a), Some(b)) = (hash(a.sha256.as_deref(), 64), hash(b.sha256.as_deref(), 64)) {
        return a.eq_ignore_ascii_case(b);
    }
    if let (Some(a), Some(b)) = (hash(a.md5.as_deref(), 32), hash(b.md5.as_deref(), 32)) {
        return a.eq_ignore_ascii_case(b);
    }
    !a.url.is_empty() && a.url == b.url
}

fn attachment_evidence(a: &Post, b: &Post) -> bool {
    a.files.iter().any(|a| b.files.iter().any(|b| {
        a.size.is_some_and(|n| n > 0 && b.size == Some(n))
            && a.name.eq_ignore_ascii_case(&b.name)
    }))
}

// Returns a score only with multiple corroborating facts. No date or
// title alone, and no cross-service ID equality. Never merge two distinct
// posts from the same account/source, including repeated announcements.
pub(crate) fn score(a: &Post, b: &Post) -> Option<u8> {
    if a.site == b.site && a.service == b.service && a.creator_id == b.creator_id {
        return (a.id == b.id).then_some(100);
    }
    if a.service == b.service && a.id == b.id && a.site != b.site {
        // Only supplied after the caller established the mirror identity;
        // independent accounts on the same service must not enter this path.
        return Some(100);
    }
    if a.published <= 0 || b.published <= 0 || a.published.abs_diff(b.published) > WINDOW as u64 {
        return None;
    }
    let at = normalize(&a.title);
    let bt = normalize(&b.title);
    let same_title = !at.is_empty() && at == bt;
    let a_body = description(a);
    let b_body = description(b);
    let similar_body = a_body.len() >= 8 && b_body.len() >= 8 && similarity(&a_body, &b_body) >= 0.8;
    let shared_file = a.files.iter().filter(|f| !a.is_preview_attachment(f)).any(|f| {
        b.files.iter().filter(|g| !b.is_preview_attachment(g)).any(|g| exact_file(f, g))
    });
    // Storefront bundles often contain different releases. Require an
    // actual matching digest, not just similar text or a common link.
    if (a.service == "gumroad" || b.service == "gumroad") && a.service != b.service {
        let digest = a.files.iter().any(|f| b.files.iter().any(|g| {
            let sha = hash(f.sha256.as_deref(),64).zip(hash(g.sha256.as_deref(),64));
            if let Some((a,b)) = sha { return a.eq_ignore_ascii_case(b); }
            hash(f.md5.as_deref(),32).zip(hash(g.md5.as_deref(),32)).is_some_and(|(a,b)|a.eq_ignore_ascii_case(b))
        }));
        return (digest && (same_title || similar_body)).then_some(90);
    }
    if shared_file && (same_title || similar_body) {
        Some(90)
    } else if same_title && similar_body && attachment_evidence(a, b) {
        Some(80)
    } else if same_title && similar_body && a.published.abs_diff(b.published) <= 86400 {
        Some(70)
    } else if same_title && attachment_evidence(a, b) && a.published.abs_diff(b.published) <= 86400 {
        Some(60)
    } else {
        None
    }
}

// Group only mutual unique strongest candidates; require every member to
// match every other independently (no accidental A→B→C transitive joins).
// Input ordering is retained for representative selection.
pub(crate) fn groups(posts: &[Post]) -> Vec<Vec<usize>> {
    groups_with_separations(posts,&HashSet::new())
}

fn groups_with_separations(posts: &[Post], separated: &HashSet<(String,String)>) -> Vec<Vec<usize>> {
    let mut best: HashMap<(usize, SiteId, &str, &str), (u8, Option<usize>)> = HashMap::new();
    let mut adjacent = vec![Vec::<usize>::new();posts.len()];
    let keys: Vec<_> = posts.iter().map(|p|PostRef::from(p).key()).collect();
    let mut record = |i:usize,j:usize| {
        if !separated.is_empty() && (separated.contains(&(keys[i].clone(),keys[j].clone())) || separated.contains(&(keys[j].clone(),keys[i].clone()))) {return;}
        let Some(value) = score(&posts[i],&posts[j]) else {return};
        adjacent[i].push(j);
        adjacent[j].push(i);
        for (a,b) in [(i,j),(j,i)] {
            let p = &posts[b];
            let entry = best.entry((a,p.site,p.service.as_str(),p.creator_id.as_str())).or_insert((0,None));
            if value > entry.0 { *entry = (value,Some(b)); }
            else if value == entry.0 { entry.1 = None; }
        }
    };
    let mut exact: HashMap<(&str,&str),Vec<usize>> = HashMap::new();
    for (i,p) in posts.iter().enumerate() {
        let ids = exact.entry((&p.service,&p.id)).or_default();
        for &j in ids.iter() {record(i,j);}
        ids.push(i);
    }
    let mut dated:Vec<_> = posts.iter().enumerate().filter(|(_,p)|p.published>0).map(|(i,p)|(p.published,i)).collect();
    dated.sort_unstable();
    let mut start = 0;
    for (n,&(date,i)) in dated.iter().enumerate() {
        while dated[start].0 < date.saturating_sub(WINDOW) {start+=1;}
        for &(_,j) in &dated[start..n] {
            if posts[i].service==posts[j].service && posts[i].id==posts[j].id {continue;}
            record(i,j);
        }
    }
    drop(record);
    let agrees = |a:usize,b:usize| {
        let p = &posts[b];
        best.get(&(a,p.site,p.service.as_str(),p.creator_id.as_str())).is_some_and(|(_,i)|*i==Some(b))
    };
    let mut clusters:Vec<Vec<usize>> = Vec::new();
    let mut group_of:Vec<usize> = Vec::new();
    for i in 0..posts.len() {
        let possible:HashSet<_> = adjacent[i].iter().filter(|&&j|j<i && agrees(i,j) && agrees(j,i))
            .map(|&j|group_of[j]).filter(|&k|clusters[k].iter().all(|&j|agrees(i,j)&&agrees(j,i))).collect();
        if possible.len()==1 {
            let k=*possible.iter().next().unwrap();
            clusters[k].push(i); group_of.push(k);
        } else {
            group_of.push(clusters.len());clusters.push(vec![i]);
        }
    }
    clusters
}

use crate::core::Core;
use crate::error::{Error, Result};
use crate::sites::{Page, PostQuery};
use r2d2_sqlite::rusqlite::{params, OptionalExtension};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatorSource {
    pub site: SiteId,
    pub service: String,
    pub creator_id: String,
}

impl CreatorSource {
    fn key(&self) -> String {
        serde_json::to_string(self).expect("creator identity is serializable")
    }
    fn owns(&self, p: &PostRef) -> bool {
        self.site == p.site && self.service == p.service && self.creator_id == p.creator_id
    }
}

pub type LinkedCursor = HashMap<String, i64>;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkedPost {
    #[serde(flatten)]
    pub post: Post,
    pub copies: Vec<PostRef>,
    pub also_on: Vec<SiteId>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkedPage {
    pub items: Vec<LinkedPost>,
    pub cursor: Option<LinkedCursor>,
    pub errors: Vec<String>,
}

// Strict file union for cross-platform matches. Preserve unique original
// files even when the creator reused a filename; prefer full copies.
pub(crate) fn file_union(posts: &[&Post]) -> Vec<MediaFile> {
    let mut files = Vec::<MediaFile>::new();
    for preview in [false, true] {
        for post in posts {
            for file in post.files.iter().filter(|f| post.is_preview_attachment(f) == preview) {
                if files.iter().any(|other| exact_file(other, file)) { continue; }
                let mut file = file.clone();
                file.preview_only = preview;
                files.push(file);
            }
        }
    }
    files
}

impl Core {
    /// Only expand explicit, currently valid account groups. Never guess a
    /// service account from the name on another platform.
    pub(crate) fn linked_creator_sources(&self, site: SiteId, service: &str, creator_id: &str) -> Vec<CreatorSource> {
        let canonical = self.account_id(Some(site), service, creator_id);
        let settings = self.settings();
        let mut accounts = self.account_group(service, &canonical).unwrap_or_default();
        accounts.retain(|(s,id)| (s.as_str(),id.as_str()) != (service,canonical.as_str()));
        accounts.insert(0, (service.to_owned(),canonical.clone()));
        let mut out = Vec::new();
        for (svc,id) in accounts {
            let anchor = if svc == service && id == canonical {
                Some((site,creator_id.to_owned()))
            } else {
                self.where_is(&svc,&id).ok().and_then(|(s,known,_)| s.filter(|_| known).map(|s|(s,id.clone())))
            };
            let Some((anchor,cid)) = anchor else { continue };
            for (s,cid) in self.creator_copies(anchor,&svc,&cid) {
                let source = CreatorSource { site:s, service:svc.clone(), creator_id:cid };
                if s.services().contains(&svc.as_str()) && settings.service_enabled(s,&svc) && !self.is_blacklisted(s,&svc,&source.creator_id) && !out.contains(&source) {
                    out.push(source);
                }
            }
        }
        out
    }

    fn cached_match_candidates(&self, sources: &[CreatorSource], start: i64, end: i64) -> Result<Vec<Post>> {
        // Indexed per-account publication window; release before fuzzy
        // comparison. If a prolific account exceeds the bound, do not risk
        // selecting a false unique candidate from a partial window.
        let conn = self.db.conn()?;
        let mut st = conn.prepare_cached(
            "SELECT data FROM posts WHERE site=?1 AND service=?2 AND creator_id=?3
             AND published BETWEEN ?4 AND ?5 ORDER BY published DESC LIMIT 513"
        )?;
        let mut all = Vec::new();
        for source in sources {
            let rows = st.query_map(params![source.site.as_str(),source.service,source.creator_id,start,end],
                |r| crate::db::json_col::<Post>(r.get(0)?))?
                .collect::<std::result::Result<Vec<_>,_>>()?;
            if rows.len() <= 512 { all.extend(rows); }
        }
        Ok(all)
    }

    /// Merge fresh pages and nearby cached posts, never fetching other
    /// platforms' post details on gallery open. All returned references
    /// still identify their real post, not a synthetic service/post ID.
    pub(crate) async fn linked_creator_posts(
        &self, site: SiteId, service: &str, creator_id: &str,
        query: &PostQuery, cursor: Option<LinkedCursor>,
    ) -> Result<LinkedPage> {
        let sources = self.linked_creator_sources(site, service, creator_id);
        let cursor = cursor.unwrap_or_else(|| sources.iter().map(|s|(s.key(),0)).collect());
        let selected = if let Some(tag) = query.tag.as_deref().filter(|t| !t.is_empty()) {
            let tags = self.creator_tags(site,service,creator_id).await?;
            tags.iter().find(|t| t.tag.eq_ignore_ascii_case(tag) || t.label.eq_ignore_ascii_case(tag)).cloned()
        } else { None };
        let results = futures_util::future::join_all(sources.iter().filter_map(|source| {
            let offset = *cursor.get(&source.key())?;
            let mut q = query.clone();
            let skip = offset.rem_euclid(50);
            q.offset = offset - skip;
            q.dms = false;
            if source.site != SiteId::Cumst { q.media_type = None; }
            let selected = selected.as_ref();
            Some(async move {
                let page: Result<Option<Page<Post>>> = async {
                    if query.tag.is_some() {
                        let Some(selected) = selected else { return Ok(None) };
                        let tags = self.creator_tags(source.site,&source.service,&source.creator_id).await?;
                        let Some(local) = tags.into_iter().find(|t| t.label.eq_ignore_ascii_case(&selected.label)) else { return Ok(None) };
                        q.tag = Some(local.tag.clone());
                        let mut page = self.creator_posts(source.site,&source.service,&source.creator_id,&q,Some(std::time::Duration::from_secs(120))).await?;
                        page.items.drain(..(skip as usize).min(page.items.len()));
                        for post in &mut page.items {
                            if post.tags.iter().any(|t| t.eq_ignore_ascii_case(&local.tag) || t.eq_ignore_ascii_case(&local.label)) {
                                if !post.tags.iter().any(|t| t.eq_ignore_ascii_case(&selected.label)) {
                                    post.tags.push(selected.label.clone());
                                }
                            }
                        }
                        return Ok(Some(page))
                    }
                    let mut page = self.creator_posts(source.site,&source.service,&source.creator_id,&q,Some(std::time::Duration::from_secs(120))).await?;
                    page.items.drain(..(skip as usize).min(page.items.len()));
                    Ok(Some(page))
                }.await;
                (source,offset,page)
            })
        })).await;
        let floor = results.iter().filter_map(|(_,_,r)| match r {
            Ok(Some(p)) if p.has_more => p.items.iter().map(|p| p.published).min(),
            _ => None,
        }).max().unwrap_or(i64::MIN);
        let mut next = LinkedCursor::new();
        let mut errors = Vec::new();
        let mut taken = Vec::new();
        for (source,offset,result) in results {
            match result {
                Ok(Some(mut p)) => {
                    let used = p.items.iter().take_while(|p| p.published >= floor).count();
                    if used < p.items.len() {
                        next.insert(source.key(),offset+used as i64);
                    } else if p.has_more {
                        next.insert(source.key(), p.next_offset.max(offset+used as i64).max(offset+1));
                    }
                    taken.extend(p.items.drain(..used));
                }
                Ok(None) => {},
                Err(e) => {
                    errors.push(format!("{} / {}: {e}",source.site.label(),source.service));
                    next.insert(source.key(),offset);
                }
            }
        }
        if taken.is_empty() && errors.len()==sources.len() && !errors.is_empty() {
            return Ok(LinkedPage {items:vec![],cursor:None,errors});
        }
        let order = |p: &Post| sources.iter().position(|s|s.owns(&PostRef::from(p))).unwrap_or(usize::MAX);
        taken.sort_by(|a,b| b.published.cmp(&a.published).then(order(a).cmp(&order(b))));
        let initial = taken.len();
        if let (Some(min),Some(max)) = (taken.iter().map(|p|p.published).min(),taken.iter().map(|p|p.published).max()) {
            let mut known: HashSet<_> = taken.iter().map(PostRef::from).collect();
            // Candidate window limited to nearby dates and explicitly linked
            // accounts; don't fail browsing when the recoverable cache is busy.
            if let Ok(cached) = self.cached_match_candidates(&sources,min.saturating_sub(WINDOW),max.saturating_add(WINDOW)) {
                taken.extend(cached.into_iter().filter(|p|known.insert(PostRef::from(p))));
            }
        }
        let mut items = Vec::new();
        let mut matching_groups = Vec::new();
        // Do not guess away a manual split if the override lookup failed.
        let groups = match self.post_separations(&taken) {
            Ok(separated) => groups_with_separations(&taken,&separated),
            Err(_) => (0..taken.len()).map(|i|vec![i]).collect(),
        };
        for members in groups {
            if !members.iter().any(|&i| i < initial) { continue; }
            let mut members: Vec<&Post> = members.iter().map(|&i|&taken[i]).collect();
            members.sort_by_key(|p| order(p));
            let anchor = members.iter().find(|p| !p.files.is_empty() || p.cover_url.is_some()).unwrap_or(&members[0]);
            let mut post = (**anchor).clone();
            post.files = file_union(&members);
            for p in &members {
                for tag in &p.tags {
                    if !post.tags.iter().any(|t|t.eq_ignore_ascii_case(tag)) {post.tags.push(tag.clone());}
                }
            }
            let copies: Vec<_> = members.iter().map(|p|PostRef::from(*p)).collect();
            // Record successful groups for navigation from any real source;
            // cache associations only, not copies of the post content.
            if copies.len()>1 {
                matching_groups.push(copies.clone());
            }
            let also_on = members.iter().map(|p|p.site).filter(|s|*s!=post.site).collect();
            items.push(LinkedPost {post,copies,also_on});
        }
        let _ = self.cache_cross_groups(&matching_groups);
        items.sort_by_key(|p|std::cmp::Reverse(p.post.published));
        Ok(LinkedPage { items, cursor: (!next.is_empty()).then_some(next), errors })
    }

    fn cache_cross_groups(&self, groups: &[Vec<PostRef>]) -> Result<()> {
        if groups.is_empty() {return Ok(());}
        self.db.try_browse_write(|conn| {
            let tx = conn.write_transaction()?;
            for refs in groups {
                let mut refs = refs.clone();
                refs.sort_by_key(PostRef::key);
                let data = serde_json::to_string(&refs)?;
                for source in refs {
                    tx.execute("INSERT INTO cross_post_matches (source, members) VALUES (?1,?2)
                        ON CONFLICT(source) DO UPDATE SET members=excluded.members WHERE members<>excluded.members",
                        params![source.key(),data])?;
                }
            }
            tx.commit()?;
            Ok(())
        })?;
        Ok(())
    }

    fn post_separations(&self, posts: &[Post]) -> Result<HashSet<(String,String)>> {
        let conn = self.db.conn()?;
        let mut st = conn.prepare_cached("SELECT other FROM cross_post_separations WHERE source=?1")?;
        let mut out = HashSet::new();
        for p in posts {
            let key = PostRef::from(p).key();
            for row in st.query_map([&key], |r|r.get::<_,String>(0))? {
                out.insert((key.clone(),row?));
            }
        }
        Ok(out)
    }

    /// Detach the selected source from this combined group without
    /// changing actual posts, files, creator mappings or legacy mirror views.
    pub(crate) fn separate_linked_post(&self, source: &PostRef) -> Result<()> {
        let refs = self.linked_post_refs(source)?;
        let mut conn = self.db.conn()?;
        let tx = conn.write_transaction()?;
        for r in &refs {
            if r != source {
                let (a,b)=(source.key(),r.key());
                tx.execute("INSERT OR IGNORE INTO cross_post_separations (source,other) VALUES (?1,?2),(?2,?1)",params![a,b])?;
            }
            tx.execute("DELETE FROM cross_post_matches WHERE source=?1",[r.key()])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Return real source identities from a cached association. Re-check
    /// account membership and evidence against currently stored posts, so
    /// removing a creator link or changing metadata cannot retain a stale merge.
    pub(crate) fn linked_post_refs(&self, source: &PostRef) -> Result<Vec<PostRef>> {
        self.linked_post_refs_mode(source,true)
    }

    fn linked_post_refs_mode(&self, source: &PostRef, search:bool) -> Result<Vec<PostRef>> {
        let sources = self.linked_creator_sources(source.site,&source.service,&source.creator_id);
        let Some(post) = self.cached_post(source.site,&source.service,&source.creator_id,&source.post_id)? else {
            return Ok(vec![source.clone()]);
        };
        let known: Option<String> = self.db.conn()?.query_row("SELECT members FROM cross_post_matches WHERE source=?1",[source.key()],|r|r.get(0)).optional()?;
        let mut candidates = vec![post];
        let mut seen = HashSet::from([source.clone()]);
        if let Some(refs) = known.and_then(|value|serde_json::from_str::<Vec<PostRef>>(&value).ok()) {
            for p in refs {
                if sources.iter().any(|s|s.owns(&p)) && seen.insert(p.clone()) {
                    if let Some(p) = self.cached_post(p.site,&p.service,&p.creator_id,&p.post_id)? {candidates.push(p);}
                }
            }
        }
        // Direct links to a post may be opened before its gallery has been
        // loaded: search only the narrow, indexed window of cached metadata.
        if search && candidates.len()==1 && candidates[0].published>0 {
            let date = candidates[0].published;
            candidates.extend(self.cached_match_candidates(&sources,date.saturating_sub(WINDOW),date.saturating_add(WINDOW))?
                .into_iter().filter(|p|seen.insert(PostRef::from(p))));
        }
        let separated = self.post_separations(&candidates)?;
        let matches = groups_with_separations(&candidates,&separated).into_iter().find(|g|g.contains(&0)).unwrap_or_else(||vec![0]);
        let mut refs: Vec<_> = matches.into_iter().map(|i|PostRef::from(&candidates[i])).collect();
        // For each matched post preserve its regular same-platform mirroring;
        // only account-group references with a real match may cross services.
        let known = refs.clone();
        for p in known {
            for (site,id) in self.creator_copies(p.site,&p.service,&p.creator_id) {
                let r = PostRef { site, service:p.service.clone(), creator_id:id, post_id:p.post_id.clone() };
                if sources.iter().any(|s|s.owns(&r)) && !refs.contains(&r) {
                    // A manual split takes precedence even over matching IDs.
                    let conn=self.db.conn()?;
                    let mut denied=false;
                    for other in &refs {
                        if conn.query_row("SELECT EXISTS(SELECT 1 FROM cross_post_separations WHERE source=?1 AND other=?2)",params![r.key(),other.key()],|r|r.get::<_,bool>(0))? {denied=true;break;}
                    }
                    if !denied {refs.push(r);}
                }
            }
        }
        refs.sort_by_key(|p|sources.iter().position(|s|s.owns(p)).unwrap_or(usize::MAX));
        Ok(refs)
    }
}

impl Core {
    async fn read_linked_copies(self: &std::sync::Arc<Self>, anchor: &PostRef, force: bool) -> Result<Vec<Post>> {
        let mut refs = self.linked_post_refs(anchor)?;
        let first = self.post_cached_first(anchor.site,&anchor.service,&anchor.creator_id,&anchor.post_id,false,force).await?;
        if refs.len()<=1 {refs=self.linked_post_refs(anchor)?;}
        let mut found = vec![first];
        let results = futures_util::future::join_all(refs.iter().filter(|r|*r!=anchor).map(|r|async move {
            self.post_cached_first(r.site,&r.service,&r.creator_id,&r.post_id,true,force).await
        })).await;
        for p in results.into_iter().flatten() {found.push(p);}
        for p in &mut found {self.classify_preview_copy(p)?;}
        Ok(found)
    }

    pub(crate) async fn linked_post(self: &std::sync::Arc<Self>, anchor: PostRef, force: bool) -> Result<crate::allsites::MergedPostDetail> {
        let found = self.read_linked_copies(&anchor, force).await?;
        let refs = self.linked_post_refs(&anchor)?;
        let mut sorted: Vec<_> = found.iter().collect();
        sorted.sort_by_key(|p| refs.iter().position(|r|*r==PostRef::from(*p)).unwrap_or(usize::MAX));
        let files = file_union(&sorted);
        let file_sources = files.iter().filter_map(|f|sorted.iter().find(|p|p.files.iter().any(|g|g.url==f.url))
            .map(|p|(f.url.clone(),PostRef::from(*p)))).collect();
        let mut merged = crate::allsites::merge_post_copies(anchor.site,
            self.preferred_site(anchor.site,&anchor.service,&anchor.creator_id),
            found.into_iter().map(|p|(p.site,p.creator_id.clone(),p)).collect()).ok_or(Error::NotFound)?;
        merged.post.files = files;
        merged.file_sources = file_sources;
        if merged.post.files.iter().any(|f| !f.preview_only) { merged.post.preview = None; }
        merged.post.skipped = self.skip_list(&merged.post);
        merged.post.versions = self.file_rules_of(&merged.post).pairs;
        Ok(merged)
    }

    /// Download from the real post owning each selected URL. For Download
    /// all, a known exact hash/URL needs only one queue entry; per-source
    /// filters and existing hash verification still run in the normal queue.
    pub(crate) async fn download_linked_post(self: &std::sync::Arc<Self>, anchor: PostRef,
        selected: Option<Vec<String>>, extract: bool) -> Result<usize> {
        if extract && selected.as_ref().is_some_and(|urls|urls.len()!=1) {
            return Err(Error::other("Select one standalone archive to download and extract"));
        }
        let mut found = self.read_linked_copies(&anchor,false).await?;
        let refs = self.linked_post_refs(&anchor)?;
        found.sort_by_key(|p|refs.iter().position(|r|*r==PostRef::from(p)).unwrap_or(usize::MAX));
        let desired = file_union(&found.iter().collect::<Vec<_>>());
        let mut remaining: HashSet<_> = match selected {
            Some(urls) => urls.into_iter().collect(),
            None => desired.into_iter().map(|f|f.url).collect(),
        };
        let mut total = 0;
        for post in found {
            let urls: Vec<_> = post.files.iter().filter(|f|remaining.contains(&f.url)).map(|f|f.url.clone()).collect();
            if urls.is_empty() {continue;}
            let name = match &post.creator_name {
                Some(n)=>n.clone(), None=>self.creator_name(post.site,&post.service,&post.creator_id).await,
            };
            total += self.enqueue_post_mode(&post,&name,10,Some(&urls),false,extract)?;
            for url in urls {remaining.remove(&url);}
        }
        Ok(total)
    }

    pub(crate) fn linked_local_files(&self, anchor: &PostRef) -> Result<Vec<crate::core::LocalFile>> {
        let mut out: Vec<crate::core::LocalFile> = Vec::new();
        let refs = self.linked_post_refs(anchor)?;
        let conn = self.db.conn()?;
        for r in refs {
            for mut f in self.library_for_post(&conn,r.site,&r.service,&r.creator_id,&r.post_id)? {
                if out.iter().any(|o|o.id==f.id) {continue;}
                if r.site!=anchor.site {f.via=Some(r.site);}
                out.push(f);
            }
        }
        Ok(out)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkedPostState {
    pub source: PostRef,
    pub state: crate::core::PostDownloadState,
}

impl Core {
    pub(crate) fn linked_post_states(&self, anchors: &[PostRef]) -> Result<Vec<LinkedPostState>> {
        let mut result = Vec::new();
        for anchor in anchors {
            let refs = self.linked_post_refs_mode(anchor,false)?;
            let mut posts = Vec::new();
            let mut local = Vec::new();
            let mut queued = 0;
            let mut failed = 0;
            let conn = self.db.conn()?;
            for r in &refs {
                if let Some(p) = Self::cached_post_on(&conn,r.site,&r.service,&r.creator_id,&r.post_id)? {posts.push(p);}
                local.extend(self.library_for_post(&conn,r.site,&r.service,&r.creator_id,&r.post_id)?);
                if let Some(s) = self.own_post_states(&conn,r.site,&r.service,&r.creator_id,std::slice::from_ref(&r.post_id))?.first() {
                    queued += s.queued;
                    failed += s.failed;
                }
            }
            drop(conn);
            let files = file_union(&posts.iter().collect::<Vec<_>>());
            let mut full = 0;
            let mut lowq = 0;
            for f in &files {
                let same = |l: &crate::core::LocalFile| {
                    if let (Some(a),Some(b)) = (hash(f.sha256.as_deref(),64),hash(l.sha256.as_deref(),64)) {
                        return a.eq_ignore_ascii_case(b);
                    }
                    f.url == l.url || l.quality.is_some() && l.original_url.as_ref()==Some(&f.url)
                };
                if local.iter().any(|l| l.revision.is_none() && l.quality.is_none() && same(l)) {full+=1;}
                else if local.iter().any(|l| l.revision.is_none() && l.quality.is_some() && same(l)) {lowq+=1;}
            }
            let total = files.len() as i64 + posts.iter().map(|p|p.unlisted_files).max().unwrap_or(0);
            let done = full+lowq;
            let state = if total>0 && full>=total {"complete"}
                else if total>0 && done>=total && lowq>0 {"lowq"}
                else if done>0 {"partial"} else if queued>0 {"queued"} else {"none"};
            result.push(LinkedPostState {source:anchor.clone(),state:crate::core::PostDownloadState {
                post_id:anchor.post_id.clone(),total,done,queued,failed,lowq,state,via:None,
                cover_video:local.iter().find(|f|crate::sites::MediaKind::from_name(&f.name)==crate::sites::MediaKind::Video).map(|f|f.id),
            }});
        }
        Ok(result)
    }
}

impl Core {
    pub(crate) fn linked_library_posts(&self, site:SiteId,service:&str,creator_id:&str,offset:i64,limit:i64)
        -> Result<Page<crate::core::LibraryPost>> {
        let mut all = Vec::new();
        let mut seen = HashSet::new();
        for s in self.linked_creator_sources(site,service,creator_id) {
            for p in self.library_posts_filtered(Some(s.site),Some((&s.service,&s.creator_id)),"","published",0,i64::MAX)?.items {
                if seen.insert(PostRef::from(&p.post)) {all.push(p);}
            }
        }
        all.sort_by_key(|p|std::cmp::Reverse(p.post.published));
        let posts:Vec<_> = all.iter().map(|p|p.post.clone()).collect();
        let separated = self.post_separations(&posts)?;
        let mut merged = Vec::new();
        let mut associations = Vec::new();
        for cluster in groups_with_separations(&posts,&separated) {
            let mut p = all[cluster[0]].clone();
            if cluster.len()>1 {
                let members:Vec<_> = cluster.iter().map(|&i|&posts[i]).collect();
                p.post.files = file_union(&members);
                p.last_download = cluster.iter().map(|&i|all[i].last_download).max().unwrap_or(p.last_download);
                associations.push(members.iter().map(|p|PostRef::from(*p)).collect());
            }
            merged.push(p);
        }
        let _=self.cache_cross_groups(&associations);
        let total=merged.len() as i64;
        let start=offset.clamp(0,total) as usize;
        let end=(start+limit.max(0) as usize).min(merged.len());
        let mut items:Vec<_> = merged.drain(start..end).collect();
        for p in &mut items {
            if p.booru.is_none() {
                p.state=self.linked_post_states(&[PostRef::from(&p.post)])?.into_iter().next().map(|s|s.state);
            }
        }
        Ok(Page { items,offset,next_offset:end as i64,total:Some(total),has_more:(end as i64)<total })
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkedFileTypes {
    pub source: PostRef,
    pub files: crate::creator_post_files::CreatorPostFiles,
}

impl Core {
    pub(crate) fn linked_post_file_types(&self, anchors: &[PostRef]) -> Result<Vec<LinkedFileTypes>> {
        let mut groups = Vec::new();
        let mut by_source:HashMap<CreatorSource,HashSet<String>>=HashMap::new();
        for anchor in anchors {
            let refs=self.linked_post_refs_mode(anchor,false)?;
            for r in &refs {
                by_source.entry(CreatorSource {site:r.site,service:r.service.clone(),creator_id:r.creator_id.clone()})
                    .or_default().insert(r.post_id.clone());
            }
            groups.push((anchor,refs));
        }
        let mut results=HashMap::new();
        for (s,ids) in by_source {
            let ids:Vec<_>=ids.into_iter().collect();
            let meta=self.creator_post_files(s.site,&s.service,&s.creator_id,&ids,false)?;
            for (id,m) in meta {
                results.insert(PostRef{site:s.site,service:s.service.clone(),creator_id:s.creator_id.clone(),post_id:id},m);
            }
        }
        Ok(groups.into_iter().map(|(source,refs)|{
            let mut files=crate::creator_post_files::CreatorPostFiles::default();
            for r in refs {
                if let Some(m)=results.get(&r) {
                    for kind in &m.kinds {files.add(*kind);}
                    files.incomplete |= m.incomplete;
                } else {files.incomplete=true;}
            }
            if files.kinds.len()>1 {files.kinds.retain(|k|*k!="text");}
            LinkedFileTypes{source:source.clone(),files}
        }).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sites::MediaKind;

    fn fixture(site:SiteId,service:&str,id:&str,h:char) -> Post {
        let file = MediaFile {url:format!("https://example.invalid/{service}/{id}"),preview_only:false,alternates:vec![],
            name:"release.png".into(),kind:MediaKind::Image,thumb_url:None,thumbhash:None,
            sha256:Some(h.to_string().repeat(64)),md5:None,uploaded:None,size:Some(123),width:None,height:None,duration_ms:None};
        Post {site,service:service.into(),creator_id:format!("{service}-creator"),creator_name:None,id:id.into(),
            title:"Example Chapter 42".into(),text:String::new(),html:None,published:1_700_000_000,added:1_700_000_000,
            edited:None,files:vec![file],tags:vec![],is_detail:true,prev_id:None,next_id:None,cover_url:None,
            unlisted_files:0,links:vec![],passwords:vec![],skipped:vec![],versions:vec![],auto_tags:None,
            embed:None,revisions:vec![],preview:None}
    }

    #[test]
    fn differently_numbered_cross_posts_share_hashes_but_keep_distinct_files() {
        let a=fixture(SiteId::Pawchive,"patreon","123",'a');
        let mut b=fixture(SiteId::Pawchive,"subscribestar","different",'a');
        b.published+=3600;
        let extra=fixture(SiteId::Pawchive,"subscribestar","extra",'b').files.remove(0);
        b.files.push(extra);
        assert_eq!(groups(&[a.clone(),b.clone()]),vec![vec![0,1]]);
        assert_eq!(file_union(&[&a,&b]).len(),2);
        assert_eq!(file_union(&[&a,&b])[1].sha256.as_deref(),Some("b".repeat(64).as_str()));
        let blocked=HashSet::from([(PostRef::from(&a).key(),PostRef::from(&b).key())]);
        assert_eq!(groups_with_separations(&[a,b],&blocked),vec![vec![0],vec![1]]);
    }

    #[test]
    fn title_dates_links_and_numeric_ids_do_not_force_ambiguous_matches() {
        let mut a=fixture(SiteId::Pawchive,"patreon","123",'a');
        let mut b=fixture(SiteId::Pawchive,"subscribestar","123",'b');
        a.files.clear();b.files.clear();
        a.html=Some("<a href='https://example.invalid/a'>Open another post</a>".into());
        b.html=Some("<a href='https://example.invalid/b'>Open another post</a>".into());
        assert_eq!(score(&a,&b),None);
        a.html=Some("<p>A long original description for this specific illustrative fixture today.</p><a href='https://example.invalid/a'>One</a>".into());
        b.html=Some("<p>A long original description for this specific illustrative fixture today.</p><a href='https://example.invalid/b'>Two</a>".into());
        assert!(score(&a,&b).is_some());
        let mut c=b.clone();c.id="another".into();
        assert_eq!(groups(&[a,b,c]),vec![vec![0],vec![1],vec![2]]);
    }

    #[test]
    fn cached_post_group_uses_real_account_mappings_and_persists_split() {
        use crate::{db::Db,core::Core,http::Http,settings::Settings,sites::Creator};
        use std::sync::Arc;
        let tmp=tempfile::tempdir().unwrap();
        let app=tauri::test::mock_app();
        let db=Db::open(&tmp.path().join("test.db")).unwrap();
        let mut settings=Settings::default();
        settings.disabled_sites.retain(|s|s!="pawchive");
        let core=Core::new(app.handle().clone(),db.clone(),Arc::new(Http::new(db.clone()).unwrap()),
            settings,crate::storage::Dirs::for_test(tmp.path()));
        let a=fixture(SiteId::Pawchive,"patreon","123",'a');
        let b=fixture(SiteId::Pawchive,"subscribestar","different",'a');
        for p in [&a,&b] {
            core.upsert_creators(&[Creator {site:p.site,service:p.service.clone(),id:p.creator_id.clone(),
                name:"Fixture".into(),display_name:None,avatar_url:None,banner_url:None,avatar_thumbhash:None,
                indexed:0,updated:0,favorited:0,post_count:None}]).unwrap();
            core.store_post_data(p).unwrap();
        }
        let conn=db.conn().unwrap();
        for p in [&a,&b] {
            conn.execute("INSERT INTO account_groups (service,creator_id,grp) VALUES (?1,?2,'fixture')",params![p.service,p.creator_id]).unwrap();
        }
        drop(conn);
        let ar=PostRef::from(&a);let br=PostRef::from(&b);
        assert!(core.linked_creator_sources(a.site,&a.service,&a.creator_id).iter().any(|s|s.owns(&br)));
        let refs=core.linked_post_refs(&ar).unwrap();
        assert!(refs.contains(&br));
        core.cache_cross_groups(&[refs]).unwrap();
        core.separate_linked_post(&br).unwrap();
        assert!(!core.linked_post_refs(&ar).unwrap().contains(&br));
        assert!(!core.linked_post_refs(&br).unwrap().contains(&ar));
        assert!(core.cached_post(b.site,&b.service,&b.creator_id,&b.id).unwrap().is_some());
    }

    #[test]
    fn gumroad_requires_a_real_digest_and_hash_conflicts_keep_distinct_bytes() {
        let a=fixture(SiteId::Pawchive,"patreon","1",'a');
        let mut g=fixture(SiteId::Kemono,"gumroad","1",'b');
        g.files[0].url=a.files[0].url.clone();
        assert!(!exact_file(&a.files[0],&g.files[0]));
        assert_eq!(score(&a,&g),None);
        g.files[0].sha256=Some("a".repeat(64));
        assert!(score(&a,&g).is_some());
        g.published+=WINDOW+1;
        assert_eq!(score(&a,&g),None);
    }
}
