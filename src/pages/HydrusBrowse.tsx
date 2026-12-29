import { useEffect, useState } from "react";
import { useLocation, useSearchParams } from "react-router-dom";
import { useQuery } from "@tanstack/react-query";
import { api, type HydrusBrowsePage, type HydrusBrowseItem, type HydrusSuggestion } from "../lib/api";
import { hydrusStatusQuery } from "../lib/status";
import { hydrusBrowseSrc, formatBytes, kindFromName, viewKind } from "../lib/media";
import { RevealHeader } from "../components/RevealHeader";
import { Thumb } from "../components/Thumb";
import { FileIcon } from "../components/FileIcon";
import { MediaViewer, type ViewerItem } from "../components/MediaViewer";
import "../components/BrowseFilesGrid.css";

function itemName(file: HydrusBrowseItem) { return file.hash + file.ext; }
function viewerItem(file: HydrusBrowseItem, session: number): ViewerItem | null {
  const name = itemName(file);
  const kind = viewKind(kindFromName(name), name);
  if (!["image", "video", "audio", "pdf"].includes(kind)) return null;
  return { src: hydrusBrowseSrc(session, file.hash, false), name, kind, inHydrus: true, hydrusOnly: true, readOnly: true };
}

/** The file identifiers belong to the active backend query, not the library.
 * Keep the grid to a single page; full media is requested only in the viewer.
 */
export function HydrusBrowse() {
  const settings = useQuery({ queryKey: ["settings"], queryFn: api.settings, staleTime: 60_000 });
  const status = useQuery(hydrusStatusQuery);
  const clients = settings.data?.hydrus.clients.filter(c => c.enabled) ?? [];
  const [params, setParams] = useSearchParams();
  const location = useLocation();
  const clientId = params.get("client") ?? clients[0]?.id ?? "";
  const client = clients.find(c => c.id === clientId);
  const live = status.data?.find(s => s.id === clientId);
  const fileService = params.get("file") ?? "";
  const tagService = params.get("tag") ?? "";
  const query = params.get("q") ?? "";
  const submitted = params.get("run") === "1";
  const [text, setText] = useState(query);
  const [offset, setOffset] = useState(0);
  const [selected, setSelected] = useState<string>();
  const [cancelling, setCancelling] = useState(false);
  useEffect(() => { setText(query); setOffset(0); setSelected(undefined); }, [location.key, query, clientId]);

  function setScope(id: string, file: string, tag: string, run: boolean) {
    const next = new URLSearchParams({ client: id, q: text });
    if (file) next.set("file", file);
    if (tag) next.set("tag", tag);
    if (run) next.set("run", "1");
    setParams(next, { replace: !run });
  }

  // Location key forces a fresh explicit search even when text is unchanged.
  // Never automatically refetch a multi-thousand ID query on focus/reconnect.
  const search = useQuery({
    queryKey: ["hydrus-browse-search", location.key, clientId, fileService, tagService, query],
    queryFn: () => api.hydrusBrowseSearch(clientId, query, fileService, tagService),
    enabled: !!client && submitted,
    staleTime: Infinity, gcTime: 0, retry: false, refetchOnWindowFocus: false, refetchOnReconnect: false,
  });
  const later = useQuery({
    queryKey: ["hydrus-browse-page", search.data?.session, offset],
    queryFn: () => api.hydrusBrowsePage(search.data!.session, offset),
    enabled: !!client && submitted && !!search.data && offset > 0,
    staleTime: Infinity, gcTime: 0, retry: false, refetchOnWindowFocus: false, refetchOnReconnect: false,
  });
  const result: HydrusBrowsePage | undefined = client && submitted ?
    offset === 0 ? search.data : later.data : undefined;
  const busy = submitted && (search.isFetching || later.isFetching);
  const error = submitted && (search.error ?? later.error);
  const items = result?.items ?? [];
  const playable = result ? items.flatMap(f => {
    const item = viewerItem(f, result.session);
    return item ? [{ hash: f.hash, item }] : [];
  }) : [];
  const index = playable.findIndex(item => item.hash === selected);

  // An explicit suggestion request avoids doing repeated API work on every
  // keystroke. Suggestions apply only to the exact selected domains and input.
  const line = text.split("\n").at(-1)?.trim() ?? "";
  const suggestionKey = JSON.stringify([clientId, fileService, tagService, line]);
  const [suggesting, setSuggesting] = useState(false);
  const [suggestions, setSuggestions] = useState<{ key: string; values: HydrusSuggestion[]; error?: string }>();
  async function suggest() {
    setSuggesting(true);
    try {
      const values = await api.hydrusBrowseSuggest(clientId, line, fileService, tagService);
      setSuggestions({ key: suggestionKey, values });
    } catch (e) {
      setSuggestions({ key: suggestionKey, values: [], error: String(e) });
    } finally { setSuggesting(false); }
  }
  const matchedSuggestions = suggestions?.key === suggestionKey ? suggestions : undefined;
  const services = live?.services ?? [];
  return <div className="page">
    <RevealHeader>
      <div className="page-head"><h1>Hydrus Browse</h1></div>
      <p className="muted small">Browse a configured Hydrus client without copying or modifying its files. Searches require its Client API.</p>
      {clients.length === 0 && !settings.isPending && <p className="muted">Enable a Hydrus client in Settings → Hydrus.</p>}
      {settings.isError && <p className="muted">Could not load settings. <button className="btn small" onClick={() => void settings.refetch()}>Retry</button></p>}
      <form onSubmit={e => { e.preventDefault(); setScope(clientId, fileService, tagService, true); }}>
        <div className="toolbar row gap">
          <label>Client{" "}
            <select value={clientId} onChange={e => setScope(e.target.value, "", "", false)}>
              {!client && <option value={clientId}>Select an enabled client</option>}
              {clients.map(c => <option key={c.id} value={c.id}>{c.name}</option>)}
            </select>
          </label>
          <label>Files{" "}
            <select value={fileService} onChange={e => setScope(clientId, e.target.value, tagService, false)}>
              <option value="">Combined local files</option>
              {fileService && !services.some(s => s.key === fileService && s.fileDomain) && <option value={fileService}>Saved domain (unavailable)</option>}
              {services.filter(s => s.fileDomain).map(s => <option key={s.key} value={s.key}>{s.name}</option>)}
            </select>
          </label>
          <label>Tags{" "}
            <select value={tagService} onChange={e => setScope(clientId, fileService, e.target.value, false)}>
              <option value="">All known tags</option>
              {tagService && !services.some(s => s.key === tagService && s.tagService) && <option value={tagService}>Saved service (unavailable)</option>}
              {services.filter(s => s.tagService).map(s => <option key={s.key} value={s.key}>{s.name}</option>)}
            </select>
          </label>
          {live && <span className="small muted" title={live.message}>{live.state} · {live.message}</span>}
        </div>
        <label className="muted small" htmlFor="hydrus-search">One tag or system predicate per line. Spaces are part of tags.</label>
        <textarea id="hydrus-search" rows={3} style={{ width: "100%", resize: "vertical" }} value={text} onChange={e => setText(e.target.value)} maxLength={8000}
          placeholder={"creator:example\nsystem:inbox\n-character:example"} />
        <div className="toolbar row gap">
          <button className="btn small" type="submit" disabled={!client || cancelling}>Search</button>
          {busy && <button className="btn small" type="button" disabled={cancelling} onClick={async () => {
            setCancelling(true);
            try { await api.hydrusBrowseCancel(); setScope(clientId, fileService, tagService, false); }
            finally { setCancelling(false); }
          }}>Cancel</button>}
          <button className="btn small" type="button" disabled={!client || suggesting || line.length < 2 || line.startsWith("system:")} onClick={() => void suggest()}>
            {suggesting ? "Looking up tags…" : "Suggest tags for last line"}
          </button>
          <span className="muted small">Empty search: all local files, up to 20,000. Narrow the query for more.</span>
        </div>
        {matchedSuggestions && <div className="toolbar row gap" style={{ flexWrap: "wrap" }}>
          {matchedSuggestions.error ? <span className="small muted">{matchedSuggestions.error} (manual searches still work).</span>
            : matchedSuggestions.values.length === 0 ? <span className="small muted">No tag suggestions.</span>
            : matchedSuggestions.values.map(s => <button className="btn small" type="button" key={s.value}
              onClick={() => setText([...text.split("\n").slice(0, -1), s.value].join("\n"))}>{s.value} ({s.count.toLocaleString()})</button>)}
        </div>}
      </form>
    </RevealHeader>
    {busy && <p className="muted pad"><span className="spinner" /> {offset ? "Loading file metadata…" : "Searching Hydrus…"}</p>}
    {error && <p className="muted pad" role="alert">{String(error)}{" "}
      <button className="btn small" onClick={() => { setOffset(0); setSelected(undefined); void search.refetch(); }}>Run search again</button>
    </p>}
    {!submitted && client && <p className="muted pad">Choose your query and select Search.</p>}
    {result && !busy && <div className="toolbar row gap">
      <button className="btn small" disabled={result.previous == null} onClick={() => { setOffset(result.previous ?? 0); setSelected(undefined); }}>‹ Previous</button>
      <span>{result.total ? `${(result.offset + 1).toLocaleString()}–${Math.min(result.offset + 64, result.total).toLocaleString()} / ${result.total.toLocaleString()}` : "No matching files"}</span>
      <button className="btn small" disabled={result.next == null} onClick={() => { setOffset(result.next ?? 0); setSelected(undefined); }}>Next ›</button>
      {result.limited && <span className="small muted">Result limit {result.limit.toLocaleString()} reached; more may match. Narrow the query.</span>}
      {result.items.length < Math.min(64, result.total - result.offset) && <span className="small muted">Some files no longer have metadata.</span>}
    </div>}
    {result && <div className="grid posts">
      {items.map(file => {
        const name = itemName(file);
        const kind = kindFromName(name);
        const available = !!viewerItem(file, result.session);
        const cover = <Thumb key={`${result.session}:${file.hash}`} url={hydrusBrowseSrc(result.session, file.hash, true)} direct retry={false}
          fallback={<FileIcon name={name} kind={kind} />} />;
        return <article className="post-card browse-file-card" key={file.hash}>
          {available ? <button type="button" className="post-cover" aria-label={`Open ${name}`} onClick={() => setSelected(file.hash)}>{cover}</button>
            : <div className="post-cover" title="Preview only: unsupported viewer format">{cover}</div>}
          <div className="post-meta"><b className="post-title" title={name}>{file.hash.slice(0, 16)}…{file.ext}</b>
            <span className="muted small">{formatBytes(file.size)}{file.width && file.height ? ` · ${file.width}×${file.height}` : ""}</span>
          </div>
        </article>;
      })}
    </div>}
    {index >= 0 && <MediaViewer items={playable.map(f => f.item)} index={index}
      onIndex={i => setSelected(playable[i]?.hash)} onClose={() => setSelected(undefined)} />}
  </div>;
}
