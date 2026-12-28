import { useQuery } from "@tanstack/react-query";
import { useMemo, useState } from "react";
import { api, type FileRate, type RateSource, type Settings } from "../lib/api";
import { formatBytes, formatRelative } from "../lib/media";

type Set = <K extends keyof Settings>(k: K, v: Settings[K]) => void;
const sankaku = (key: string) => key === "booru-sankaku" || key === "booru-idolcomplex";

export function RateLimitsCard({s,set}:{s:Settings;set:Set}) {
  const q=useQuery({queryKey:["networkUsageOverview"],queryFn:api.networkUsageOverview,refetchInterval:3000});
  const [filter,setFilter]=useState("");
  const [onlyRecent,setOnlyRecent]=useState(false);
  const term=filter.trim().toLowerCase();
  const overview=q.data;
  const visible=useMemo(() => (overview?.traffic ?? [])
    .filter(r=>(!onlyRecent || r.requestsPerMinute>0 || r.bodyBytesPerSecond>0 || r.awaitingHeaders>0)
      && (r.host+" "+r.task).toLowerCase().includes(term))
    .sort((a,b)=>b.requestsPerMinute-a.requestsPerMinute || b.bodyBytesPerSecond-a.bodyBytesPerSecond || a.host.localeCompare(b.host)),[overview,onlyRecent,term]);
  const sourceLimits=s.sourceLimits ?? {};
  const draft=(r:RateSource):FileRate => r.group==="Mirror sites" ? s.siteLimits[r.key] ?? r.defaultRate : sourceLimits[r.key] ?? r.defaultRate;
  const setRate=(r:RateSource,k:keyof FileRate,value:number)=>{
    const cur=draft(r);
    const v=k==="maxFiles" ? Math.max(1,Math.min(16,Math.floor(value||1))) : Math.max(0,Math.min(600_000,Math.round(value||0)));
    if(r.group==="Mirror sites") {
      const site=s.siteLimits[r.key] ?? {...r.defaultRate,apiGapMs:r.apiGapMs??350};
      set("siteLimits",{...s.siteLimits,[r.key]:{...site,[k]:v}});
    } else if(sankaku(r.key)) {
      const rate={...cur,[k]:k==="maxFiles"?1:Math.max(5000,v)};
      set("sourceLimits",{...sourceLimits,"booru-sankaku":rate,"booru-idolcomplex":rate});
    } else {
      set("sourceLimits",{...sourceLimits,[r.key]:{...cur,[k]: k==="fileGapMs" && r.group==="Boorus"?Math.max(500,v):v}});
    }
  };
  const reset=(r:RateSource)=>{
    if(r.group==="Mirror sites") {
      const next={...s.siteLimits};delete next[r.key];set("siteLimits",next);
    } else {
      const next={...sourceLimits};delete next[r.key];
      if(sankaku(r.key)){delete next["booru-sankaku"];delete next["booru-idolcomplex"];}
      set("sourceLimits",next);
    }
  };
  if(!overview) return <section className="card"><h2>Rate limits &amp; network usage</h2><p>{q.isError?String(q.error):"Loading network overview…"}</p></section>;
  return <>
    <section className="card">
      <div className="row between gap wrap"><h2>Network usage</h2><span className="muted small">Session only · refreshes every 3 s</span></div>
      <p className="muted small">Actual app HTTP requests by domain and originating task. The rate is a rolling minute; body traffic is an observed five-second average. Native browser traffic and redirects within one request are not counted separately; body bytes are counted where observed. No URLs, credentials or traffic history are written to the database.</p>
      <div className="row gap wrap">
        <input type="search" placeholder="Filter domain or task…" value={filter} onChange={e=>setFilter(e.target.value)}/>
        <label className="check"><input type="checkbox" checked={onlyRecent} onChange={e=>setOnlyRecent(e.target.checked)}/> Active in last minute</label>
      </div>
      <div style={{overflowX:"auto"}}>
        <table className="network-table">
          <thead><tr><th>Domain / task</th><th>Requests/min</th><th>Session requests</th><th>Body rate</th><th>Session bytes</th><th>Awaiting headers</th><th>Last request</th></tr></thead>
          <tbody>{visible.map(r=><tr key={r.host+":"+r.task}>
            <td><b>{r.host}</b><div className="muted small">{r.task}</div></td><td>{r.requestsPerMinute}</td><td>{r.requestsSession.toLocaleString()}</td>
            <td>{formatBytes(r.bodyBytesPerSecond)}/s</td><td>{formatBytes(r.bodyBytesSession)}</td><td>{r.awaitingHeaders}</td>
            <td>{r.lastRequestAt?formatRelative(r.lastRequestAt):"—"}{r.lastStatus!=null?<div className={"small "+(r.lastStatus>=400?"err-text":"muted")}>HTTP {r.lastStatus}</div>:null}</td>
          </tr>)}</tbody>
        </table>
        {!visible.length&&<p className="muted small">No matching requests recorded yet.</p>}
      </div>
    </section>
    <section className="card">
      <h2>Per-domain rate limits</h2>
      <p className="muted small">Change local file concurrency and spacing, then save. Provider account policies, server cooldowns, and the overall download limit always apply. The API gaps are shown for reference. Sankaku and Idol Complex share a one-file slot and setting (minimum 5 seconds). Use polite defaults unless you know a source permits a change.</p>
      {["Mirror sites","Boorus","File hosts"].map(group=><div key={group} className="stack">
        <h3>{group}</h3>{overview.sources.filter(r=>r.group===group).map(r=>{
          const l=draft(r),custom=r.group==="Mirror sites"?!!s.siteLimits[r.key]:!!sourceLimits[r.key];
          const hold=overview.downloadHolds.find(h=>h.source===r.key),apiHold=overview.apiCooldowns.find(h=>h[0]===r.key)?.[1];
          return <div key={r.key} className="site-row">
            <div className="row between gap wrap"><div><b>{r.label}</b> <span className="muted small">{r.domain}</span></div>
            <span className="muted small">{r.activeFiles} active / {r.effectiveFiles} applied limit {r.nextFileSeconds>0? " · spacing "+r.nextFileSeconds+" s":""}</span></div>
            <div className="limits row gap wrap small" style={{marginLeft:0}}>
              <label title="Maximum concurrent files, capped by the global limit"><input type="number" min={1} max={sankaku(r.key)?1:16} disabled={sankaku(r.key)} value={l.maxFiles} onChange={e=>setRate(r,"maxFiles",+e.target.value)}/> files at once</label>
              <label title="Delay after start or completion of a file"><input type="number" min={sankaku(r.key)?5:r.group==="Boorus"?0.5:0} step={0.5} value={l.fileGapMs/1000} onChange={e=>setRate(r,"fileGapMs",+e.target.value*1000)}/> s between files</label>
              <span className="muted" title="Current minimum local API gap; actual account/server limits may be stricter">API: {r.apiGapMs==null?"Provider policy":r.apiGapMs/1000+" s"}</span>
              <button type="button" className="btn small" disabled={!custom} onClick={()=>reset(r)} title={`Default: ${r.defaultRate.maxFiles} files, ${r.defaultRate.fileGapMs/1000} s`}>Reset to default</button>
            </div>
            {(hold||apiHold)&&<p className="warn-text small">{hold?`Download cooldown: ${Math.max(1,Math.ceil((hold.until-Date.now()/1000)/60))} min remaining · ${hold.reason}`:""}{apiHold?` · API resting: ${Math.ceil(apiHold/60)} min remaining`:""}</p>}
          </div>;
        })}
      </div>)}
    </section>
  </>;
}
