import { useMemo, useRef, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useVirtualizer } from "@tanstack/react-virtual";
import { Link } from "react-router-dom";
import { api, type BooruKey, type ClientCounts, type CreatorHydrus, type ManagedCreator, type SiteId } from "../lib/api";
import { hydrusStatusQuery } from "../lib/status";
import { appCreatorPath } from "../lib/nav";
import { isSiteId } from "../lib/site";
import { HydrusDot, STATE_LABEL } from "../components/HydrusLights";
import { HydrusImportFailures } from "../components/HydrusImportFailures";
import { notify } from "../components/Toasts";
import { useTauriEvent } from "../lib/events";

type Identity = { site: SiteId; service: string; creatorId: string };
type CreatorRow = {
  identity: Identity; name: string; followed: boolean; refs: Set<string>; counts: Map<string, ClientCounts>;
};
const keyOf = (c: {site: string; service: string; creatorId: string}) => JSON.stringify([c.site, c.service, c.creatorId]);
const empty = (clientId: string): ClientCounts => ({ clientId, sent: 0, waiting: 0, retrying: 0, held: 0, deleted: 0, notSent: 0 });
const add = (a: ClientCounts, b: ClientCounts): ClientCounts => ({
  clientId: a.clientId, sent: a.sent + b.sent, waiting: a.waiting + b.waiting,
  retrying: a.retrying + b.retrying, held: a.held + b.held,
  deleted: a.deleted + b.deleted, notSent: a.notSent + b.notSent,
});
const total = (c: ClientCounts) => c.sent + c.waiting + c.notSent;
const ratio = (c: ClientCounts) => total(c) ? c.sent / total(c) : 0;

function creatorRows(managed: ManagedCreator[], overview: CreatorHydrus[]): CreatorRow[] {
  const groups = new Map<string, CreatorRow>();
  const byRef = new Map<string, CreatorRow>();
  for (const c of managed) {
    const id = keyOf(c);
    const groupId = c.accountGroup || id;
    let row = groups.get(groupId) ?? byRef.get(id);
    if (!row) {
      row = { identity: c, name: c.name, followed: false, refs: new Set(), counts: new Map() };
    }
    groups.set(groupId, row);
    if (!row.followed && c.subscriptions.length) {
      row.identity = c;
      row.name = c.name;
    }
    row.followed ||= c.subscriptions.length > 0 || c.booruFollowed;
    for (const m of [c, ...c.sites.map((site) => ({ ...site, service: site.service ?? c.service }))]) {
      const key = keyOf(m);
      row.refs.add(key);
      byRef.set(key, row);
    }
  }
  for (const o of overview) {
    const id = keyOf(o);
    let row = byRef.get(id);
    if (!row) {
      row = { identity: o, name: o.creatorId, followed: false, refs: new Set([id]), counts: new Map() };
      groups.set(id, row);
      byRef.set(id, row);
    }
    for (const x of o.counts) {
      row.counts.set(x.clientId, add(row.counts.get(x.clientId) ?? empty(x.clientId), x));
    }
  }
  return [...new Set(groups.values())];
}

function Progress({ counts, label = "synced" }: { counts: ClientCounts; label?: string }) {
  const n = total(counts);
  const done = n ? Math.floor(ratio(counts) * 100) : 0;
  return <div className="hydrus-sync-progress">
    <div className="row between small">
      <span>{counts.sent.toLocaleString()} / {n.toLocaleString()} {label}</span>
      <strong>{n ? `${done}%` : "—"}</strong>
    </div>
    <div className="hydrus-sync-bar" role="progressbar" aria-label="Hydrus sync progress" aria-valuenow={done} aria-valuemax={100}>
      <span style={{ width: `${ratio(counts) * 100}%` }} />
      {!!n && <span className="held" style={{ width: `${counts.held / n * 100}%` }} />}
      {!!n && <span className="deleted" style={{ width: `${counts.deleted / n * 100}%` }} />}
    </div>
    <div className="muted small">
      {counts.waiting.toLocaleString()} waiting
      {!!counts.retrying && ` · ${counts.retrying.toLocaleString()} retrying`}
      {!!counts.held && <span className="warn-text"> · {counts.held.toLocaleString()} held</span>}
      {!!counts.deleted && ` · ${counts.deleted.toLocaleString()} deleted in Hydrus`}
    </div>
  </div>;
}

export function HydrusSyncPage() {
  const qc = useQueryClient();
  const [tab, setTab] = useState<"creators" | "boorus">("creators");
  const settings = useQuery({ queryKey: ["settings"], queryFn: api.settings });
  const overall = useQuery({ queryKey: ["hydrusOverallOverview"], queryFn: api.hydrusOverallOverview, refetchInterval: 30_000 });
  const overview = useQuery({ queryKey: ["hydrusOverview"], queryFn: api.hydrusCreatorOverview, enabled: tab === "creators", refetchInterval: 30_000 });
  const booruOverview = useQuery({ queryKey: ["hydrusBooruOverview"], queryFn: api.hydrusBooruOverview, enabled: tab === "boorus", refetchInterval: 60_000 });
  const managed = useQuery({ queryKey: ["managedCreators"], queryFn: api.managedCreators, enabled: tab === "creators", staleTime: 60_000 });
  const controls = useQuery({ queryKey: ["hydrusSyncControls"], queryFn: api.hydrusSyncControls });
  const statuses = useQuery(hydrusStatusQuery);
  const [query, setQuery] = useState("");
  const [clientFilter, setClientFilter] = useState("");
  const [followedOnly, setFollowedOnly] = useState(true);
  const [unfinishedOnly, setUnfinishedOnly] = useState(false);
  const [sort, setSort] = useState("priority");
  const scroll = useRef<HTMLDivElement>(null);
  const clients = settings.data?.hydrus.clients ?? [];
  useTauriEvent("subscriptions-changed", () => void qc.invalidateQueries({ queryKey: ["managedCreators"] }));
  useTauriEvent("creator-links-changed", () => void qc.invalidateQueries({ queryKey: ["hydrusSyncControls"] }));
  const priority = useMemo(() => new Set(controls.data?.priorities.map(keyOf)), [controls.data]);
  const booruPriority = useMemo(() => new Set(controls.data?.booruPriorities), [controls.data]);
  const sortedBoorus = useMemo(() => [...(booruOverview.data ?? [])].sort((a, b) =>
    Number(booruPriority.has(b.booru)) - Number(booruPriority.has(a.booru)) || a.label.localeCompare(b.label)
  ), [booruOverview.data, booruPriority]);
  const prioritizeBooru = useMutation({
    mutationFn: ({ booru, high }: { booru: BooruKey; high: boolean }) => api.hydrusSetBooruPriority(booru, high),
    onSettled: () => qc.invalidateQueries({ queryKey: ["hydrusSyncControls"] }),
    onError: (e) => notify(String(e), "err"),
  });
  const pause = useMutation({
    mutationFn: api.hydrusSetImportPaused,
    onSuccess: () => qc.invalidateQueries({ queryKey: ["hydrusSyncControls"] }),
    onError: (e) => notify(String(e), "err"),
  });
  const prioritize = useMutation({
    mutationFn: async ({ refs, high }: { refs: Set<string>; high: boolean }) => {
      for (const key of refs) {
        const [site, service, creatorId] = JSON.parse(key) as [SiteId, string, string];
        if (isSiteId(site)) await api.hydrusSetCreatorPriority(site, service, creatorId, high);
      }
    },
    onSettled: () => qc.invalidateQueries({ queryKey: ["hydrusSyncControls"] }),
    onError: (e) => notify(String(e), "err"),
  });
  const all = useMemo(() => creatorRows(managed.data ?? [], overview.data ?? []), [managed.data, overview.data]);
  const rows = useMemo(() => {
    const q = query.trim().toLowerCase();
    return all.map((r) => {
      const counts = [...r.counts.values()].filter((c) => !clientFilter || c.clientId === clientFilter);
      const sum = counts.reduce(add, empty(""));
      return { ...r, visibleCounts: counts, sum, high: [...r.refs].some((k) => priority.has(k)) };
    }).filter((r) =>
      (!followedOnly || r.followed) &&
      (!clientFilter || r.visibleCounts.length > 0) &&
      (!unfinishedOnly || r.sum.waiting > 0 || r.sum.held > 0) &&
      (!q || r.name.toLowerCase().includes(q) || r.identity.creatorId.toLowerCase().includes(q))
    ).sort((a, b) => {
      const order = sort === "waiting" ? b.sum.waiting - a.sum.waiting
        : sort === "held" ? b.sum.held - a.sum.held
        : sort === "progress" ? ratio(b.sum) - ratio(a.sum)
        : sort === "priority" ? Number(b.high) - Number(a.high) || b.sum.waiting - a.sum.waiting
        : 0;
      return order || a.name.localeCompare(b.name);
    });
  }, [all, query, clientFilter, followedOnly, unfinishedOnly, priority, sort]);
  const virtual = useVirtualizer({ count: tab === "creators" ? rows.length : 0, getScrollElement: () => scroll.current,
    estimateSize: () => 96, overscan: 8, getItemKey: (i) => keyOf(rows[i].identity) });
  const refresh = () => {
    void overall.refetch();
    if (tab === "creators") { void overview.refetch(); void managed.refetch(); }
    else void booruOverview.refetch();
    void controls.refetch();
    void statuses.refetch();
  };
  return <div className="page">
    <div className="page-head row gap wrap"><h1 className="grow">Hydrus Sync</h1>
      <button className="btn" onClick={refresh}>Refresh</button>
      <Link className="btn" to="/settings#hydrus">Hydrus settings</Link>
      <button className={`btn ${controls.data?.paused ? "primary" : ""}`} disabled={!controls.data || pause.isPending}
        onClick={() => pause.mutate(!controls.data?.paused)}>
        {controls.data?.paused ? "Resume imports" : "Pause imports"}
      </button>
    </div>
    <p className="muted small">{controls.data?.paused ? "Imports and automatic cleanup paused. The current file may finish; no new imports will start until resumed." : "Imports run in the background. High priority creators, then prioritized Booru sites, go first when eligible."} Browsing, downloads and other Hydrus operations remain independent.</p>
    {controls.isError && <p className="err">{String(controls.error)}</p>}
    {!clients.length && settings.isSuccess && <div className="empty">No Hydrus clients configured.</div>}
    <div className="hydrus-sync-clients">
      {clients.map((c) => {
        const status = statuses.data?.find((s) => s.id === c.id);
        return <section className="card stack" key={c.id}>
          <div className="row gap"><b className="grow">{c.name}</b>{status && <><HydrusDot state={status.state} />{STATE_LABEL[status.state]}</>}</div>
          {status?.activity && <div className="small">{status.activity}</div>}
          {!!status?.foldersUnreachable && <div className="warn-text small">{status.foldersUnreachable} storage folders unavailable</div>}
          {overall.isSuccess && clients.length > 1 && <Progress counts={overall.data.clients.find((x) => x.clientId === c.id) ?? empty(c.id)} label="unique hashes synced" />}
          <HydrusImportFailures clientId={c.id} />
        </section>;
      })}
    </div>
    {clients.length > 0 && <section className="card stack">
      <h2>Overall sync progress</h2>
      {overall.isPending && <span className="muted small">Counting unique hashes…</span>}
      {overall.isError && <span className="err">{String(overall.error)}</span>}
      {overall.data && <>
        <Progress counts={overall.data.overall} label="unique hashes synced" />
        <span className="muted small">Each known SHA-256 counts once; synced when all required destinations are complete.
          {!!overall.data.unhashed && ` · ${overall.data.unhashed.toLocaleString()} library records without a valid SHA-256 (not counted)`}
        </span>
      </>}
    </section>}
    <div className="row gap wrap">
      <div className="tabs grow">
        <button className={tab === "creators" ? "active" : ""} aria-pressed={tab === "creators"} onClick={() => setTab("creators")}>Creators</button>
        <button className={tab === "boorus" ? "active" : ""} aria-pressed={tab === "boorus"} onClick={() => setTab("boorus")}>Boorus</button>
      </div>
      <select aria-label="Client filter" value={clientFilter} onChange={(e) => setClientFilter(e.target.value)}>
        <option value="">All destinations</option>
        {clients.map((c) => <option key={c.id} value={c.id}>{c.name}</option>)}
      </select>
    </div>
    {tab === "boorus" && <section className="card stack">
      <h2>Booru sync progress</h2>
      <p className="muted small">Known library files and known Hydrus copies only. Each hash counts once per site and destination; sites overlap and are not added to the overall totals.</p>
      {booruOverview.isPending && <p className="muted small"><span className="spinner" /> Counting matched hashes…</p>}
      {booruOverview.isError && <p className="err">{String(booruOverview.error)}</p>}
      {sortedBoorus.map((r) => {
        const counts = r.counts.filter((c) => !clientFilter || c.clientId === clientFilter);
        if (clientFilter && !counts.length) return null;
        return <div className="hydrus-sync-row" key={r.booru}>
          <div className="stack">
            <strong>{r.label}</strong>
            <button className={`btn small ${booruPriority.has(r.booru) ? "primary" : ""}`}
              disabled={!controls.data || prioritizeBooru.isPending} aria-pressed={booruPriority.has(r.booru)}
              onClick={() => prioritizeBooru.mutate({ booru: r.booru, high: !booruPriority.has(r.booru) })}>
              {booruPriority.has(r.booru) ? "★ High priority" : "☆ Prioritize"}
            </button>
          </div>
          <div className="stack">
            {!counts.length && <span className="muted small">No known files</span>}
            {counts.map((c) => <div key={c.clientId}>
              <b className="small">{clients.find((x) => x.id === c.clientId)?.name ?? c.clientId}</b>
              <Progress counts={c} label="present" />
            </div>)}
          </div>
        </div>;
      })}
      {booruOverview.isSuccess && !booruOverview.data?.length && <span className="muted small">No Booru sites or matching files.</span>}
    </section>}
    {tab === "creators" && <>
    <div className="row gap wrap">
      <h2 className="grow">Creator sync progress</h2>
      <input placeholder="Find creator…" aria-label="Find creator" value={query} onChange={(e) => { setQuery(e.target.value); scroll.current?.scrollTo(0, 0); }} />
      <select aria-label="Sort creators" value={sort} onChange={(e) => setSort(e.target.value)}>
        <option value="priority">Priority first</option><option value="name">Alphabetical</option>
        <option value="waiting">Most waiting</option><option value="held">Most held</option><option value="progress">Most synced</option>
      </select>
    </div>
    <div className="row gap wrap small">
      <label className="check"><input type="checkbox" checked={followedOnly} onChange={(e) => setFollowedOnly(e.target.checked)} /> Followed creators only</label>
      <label className="check"><input type="checkbox" checked={unfinishedOnly} onChange={(e) => setUnfinishedOnly(e.target.checked)} /> Waiting or held only</label>
      <span className="muted">{rows.length.toLocaleString()} creators · Counts are per destination, for known library files only.</span>
    </div>
    {(overview.isPending || managed.isPending) && <p className="muted"><span className="spinner" /> Counting library records…</p>}
    {(overview.isError || managed.isError) && <p className="err">{String(overview.error ?? managed.error)}</p>}
    <div ref={scroll} className="hydrus-sync-list" aria-label="Creator sync progress list">
      <div style={{ height: virtual.getTotalSize(), position: "relative" }}>
        {virtual.getVirtualItems().map((item) => {
          const r = rows[item.index];
          return <div key={item.key} data-index={item.index} ref={virtual.measureElement} className="hydrus-sync-row"
            style={{ position: "absolute", top: 0, left: 0, width: "100%", transform: `translateY(${item.start}px)` }}>
            <div className="stack">
              {isSiteId(r.identity.site) ? <Link to={appCreatorPath(r.identity.site, r.identity.service, r.identity.creatorId)}><strong>{r.name}</strong></Link> : <strong>{r.name}</strong>}
              <span className="muted small">{r.identity.service}{r.refs.size > 1 ? ` · ${r.refs.size} linked site identities` : ""}</span>
              <button className={`btn small ${r.high ? "primary" : ""}`} disabled={!controls.data || prioritize.isPending || !isSiteId(r.identity.site)}
                aria-pressed={r.high} onClick={() => prioritize.mutate({ refs: r.refs, high: !r.high })}>
                {r.high ? "★ High priority" : "☆ Prioritize"}
              </button>
            </div>
            <div className="stack">
              {!r.visibleCounts.length && <span className="muted small">No routed library files</span>}
              {r.visibleCounts.map((c) => <div key={c.clientId}>
                <b className="small">{clients.find((x) => x.id === c.clientId)?.name ?? c.clientId}</b>
                <Progress counts={c} />
              </div>)}
            </div>
          </div>;
        })}
      </div>
      {!rows.length && overview.isSuccess && managed.isSuccess && <div className="empty">No creators match.</div>}
    </div>
    </>}
  </div>;
}
