//! Session-only HTTP accounting. Never retain URLs, credentials or response bodies.
use std::{collections::{BTreeMap, VecDeque}, future::Future, sync::LazyLock};
use parking_lot::Mutex;
use serde::Serialize;

tokio::task_local! { static TASK: &'static str; }

pub(crate) async fn scope<T>(kind: &'static str, work: impl Future<Output=T>) -> T {
    TASK.scope(kind,work).await
}

fn kind(fallback: &'static str) -> &'static str {
    TASK.try_with(|kind| *kind).unwrap_or(fallback)
}
fn caller_kind(file: &str) -> &'static str {
    match file.rsplit(['/', '\\']).next().unwrap_or(file) {
        "download.rs" | "filen.rs" => "Downloads",
        "external.rs" | "filehosts.rs" => "File host requests",
        "thumbs.rs" => "Thumbnails",
        "media.rs" => "Media playback",
        "booru_verify.rs" => "Verification",
        "updates.rs" => "Updates",
        "hydrus.rs" | "hydrus_push.rs" => "Hydrus",
        "contribution_upload.rs" => "Shared cache",
        "proxy.rs" => "Network check",
        _ => "API / other metadata",
    }
}

#[derive(Default)]
struct Bucket { second: i64, requests: u64, bytes: u64 }
#[derive(Default)]
struct Counter {
    total: u64,
    bytes: u64,
    active: u64,
    last_at: i64,
    last_status: Option<u16>,
    buckets: VecDeque<Bucket>,
}
impl Counter {
    fn trim(&mut self, now:i64) {
        while self.buckets.front().is_some_and(|b| b.second <= now-60 || b.second>now) {
            self.buckets.pop_front();
        }
    }
    fn bucket(&mut self, now:i64) -> &mut Bucket {
        self.trim(now);
        if self.buckets.back().is_none_or(|b|b.second!=now) {
            self.buckets.push_back(Bucket{second:now,..Default::default()});
            if self.buckets.len()>60 { self.buckets.pop_front(); }
        }
        self.buckets.back_mut().unwrap()
    }
}
type Key=(String,&'static str);
static COUNTERS: LazyLock<Mutex<BTreeMap<Key,Counter>>> = LazyLock::new(Default::default);
const MAX_KEYS:usize=1024;
fn key(map:&BTreeMap<Key,Counter>,host:&str,kind:&'static str)->Key {
    let candidate=(host.to_ascii_lowercase(),kind);
    if map.len()<MAX_KEYS || map.contains_key(&candidate) { candidate }
    else { ("Other domains".into(),kind) }
}
struct RequestGuard(Key);
impl RequestGuard {
    fn start(host:&str,kind:&'static str)->Self {
        let mut map=COUNTERS.lock();
        let k=key(&map,host,kind);
        let c=map.entry(k.clone()).or_default();
        let now=crate::db::now();
        c.total+=1;c.active+=1;c.last_at=now;c.last_status=None;
        c.bucket(now).requests+=1;
        Self(k)
    }
    fn status(&self,status:Option<u16>) {
        if let Some(c)=COUNTERS.lock().get_mut(&self.0) { c.last_status=status; }
    }
}
impl Drop for RequestGuard {
    fn drop(&mut self) {
        if let Some(c)=COUNTERS.lock().get_mut(&self.0) { c.active=c.active.saturating_sub(1); }
    }
}

/// Observe actual app HTTP sends, including retries, not queue entries or cache hits.
/// A redirect handled within reqwest counts as one dispatched request.
pub(crate) trait TrackedSend {
    #[track_caller]
    fn tracked_send(self) -> impl Future<Output=reqwest::Result<reqwest::Response>> + Send;
}
impl TrackedSend for reqwest::RequestBuilder {
    #[track_caller]
    fn tracked_send(self) -> impl Future<Output=reqwest::Result<reqwest::Response>> + Send {
        let category=kind(caller_kind(std::panic::Location::caller().file()));
        async move {
            let (client,request)=self.build_split();
            let request=request?;
            let host=request.url().host_str().unwrap_or("Unknown domain").to_owned();
            let guard=RequestGuard::start(&host,category);
            let result=client.execute(request).await;
            guard.status(result.as_ref().ok().map(|r|r.status().as_u16()));
            result
        }
    }
}

/// Observed body bytes as they are consumed (not Content-Length estimates).
pub(crate) fn received(host:&str, fallback:&'static str, n:usize) {
    let mut map=COUNTERS.lock();
    let k=key(&map,host,kind(fallback));
    let c=map.entry(k).or_default();
    c.bytes=c.bytes.saturating_add(n as u64);
    c.bucket(crate::db::now()).bytes+=n as u64;
}
#[derive(Serialize)]
#[serde(rename_all="camelCase")]
pub(crate) struct UsageRow {
    host:String,
    task:&'static str,
    requests_per_minute:u64,
    requests_session:u64,
    body_bytes_session:u64,
    body_bytes_per_second:u64,
    awaiting_headers:u64,
    last_request_at:i64,
    last_status:Option<u16>,
}
pub(crate) fn snapshot()->Vec<UsageRow> {
    let now=crate::db::now();
    COUNTERS.lock().iter_mut().map(|((host,task),c)| {
        c.trim(now);
        UsageRow{host:host.clone(),task:*task,requests_per_minute:c.buckets.iter().map(|b|b.requests).sum(),
            requests_session:c.total,body_bytes_session:c.bytes,
            body_bytes_per_second:c.buckets.iter().filter(|b|b.second>now-5).map(|b|b.bytes).sum::<u64>()/5,
            awaiting_headers:c.active,last_request_at:c.last_at,last_status:c.last_status}
    }).collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn loopback_request_is_attributed_without_retaining_url() {
        use tokio::io::{AsyncReadExt,AsyncWriteExt};
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr=listener.local_addr().unwrap();
        let server=tokio::spawn(async move {
            let (mut socket,_)=listener.accept().await.unwrap();
            let mut buf=[0u8;1024];
            let _=socket.read(&mut buf).await.unwrap();
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
        });
        let client=reqwest::Client::builder().no_proxy().build().unwrap();
        let result=scope("fixture attribution",async { client.get(format!("http://{addr}/private-path?fixture=ignored")).tracked_send().await }).await.unwrap();
        assert!(result.status().is_success());
        server.await.unwrap();
        let row=snapshot().into_iter().find(|r|r.task=="fixture attribution").unwrap();
        assert_eq!(row.host,"127.0.0.1");
        assert_eq!(row.requests_session,1);
        assert_eq!(row.awaiting_headers,0);
        assert_eq!(row.last_status,Some(200));
    }

    #[test]
    fn buckets_decay_without_losing_session_totals() {
        let mut c=Counter::default();
        c.total=3;
        c.bucket(1).requests=1;c.bucket(2).requests=2;
        c.trim(61);
        assert_eq!(c.buckets.iter().map(|b|b.requests).sum::<u64>(),2);
        c.trim(62);
        assert!(c.buckets.is_empty());assert_eq!(c.total,3);
    }
}

#[derive(Serialize)]
#[serde(rename_all="camelCase")]
pub(crate) struct RateSource {
    key:String,
    label:String,
    domain:String,
    group:&'static str,
    default_rate:crate::settings::FileRate,
    effective_rate:crate::settings::FileRate,
    effective_files:usize,
    api_gap_ms:Option<u64>,
    active_files:usize,
    next_file_seconds:u64,
}
#[derive(Serialize)]
#[serde(rename_all="camelCase")]
pub(crate) struct Overview {
    traffic:Vec<UsageRow>,
    sources:Vec<RateSource>,
    download_holds:Vec<crate::sources::Hold>,
    api_cooldowns:Vec<(String,u64)>,
}
pub(crate) fn overview(core:&crate::core::Core)->Overview {
    let s=core.settings();
    let slots=core.site_slots.lock();
    let now=std::time::Instant::now();
    let sources=crate::sources::all().into_iter().map(|source| {
        let (domain,group,api_gap_ms)=if let Ok(site)=crate::sites::SiteId::parse(&source.key) {
            (core.http.host(site),"Mirror sites",Some(s.limits(site).api_gap_ms))
        } else if let Some(b)=crate::boorus::Booru::from_source(&source.key) {
            (b.host().to_owned(),"Boorus",Some(b.pace().as_millis() as u64))
        } else {
            (crate::external::Host::ALL.iter().find(|h|h.key()==source.key).map(|h|h.domain()).unwrap_or("").to_owned(),"File hosts",None)
        };
        let d=crate::download::default_file_rate(&s,&source.key);
        let l=crate::download::file_rate(&s,&source.key);
        let (active,next)=slots.get(&source.key).copied().unwrap_or((0,now));
        RateSource {key:source.key,label:source.label,domain,group,default_rate:d,effective_rate:l,
            effective_files:l.max_files.min(s.max_concurrent_downloads.max(1)),api_gap_ms,
            active_files:active,next_file_seconds:next.saturating_duration_since(now).as_secs()}
    }).collect();
    drop(slots);
    Overview {traffic:snapshot(),sources,download_holds:core.holds.state().sources,api_cooldowns:crate::boorus::api_cooldowns()}
}
