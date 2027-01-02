import { useRef, useState } from "react";
import { save } from "@tauri-apps/plugin-dialog";
import { api } from "../lib/api";
import { copyText } from "../lib/clipboard";
import { notify } from "./Toasts";
import pack from "../../src-tauri/resources/argonaut-hydrus-url-classes.json";
import pngUrl from "../../src-tauri/resources/argonaut-hydrus-url-classes.png?url";

type UrlClassEntry = [number, [number, string, number, unknown[]]];
const entries = (pack as unknown as [number, number, UrlClassEntry[]])[2];
const label = (entry: UrlClassEntry) => entry[1][1];

/** Static Hydrus presets only: no access to the user's URLs or API. */
export function HydrusUrlClasses() {
  const [query, setQuery] = useState("");
  const [selected, setSelected] = useState<string[]>([]);
  const dragStart = useRef<{ x: number; y: number } | null>(null);
  const matching = entries.filter((e) => label(e).toLowerCase().includes(query.trim().toLowerCase()));
  const copy = async (all: boolean) => {
    const chosen = all ? entries : entries.filter((e) => selected.includes(e[1][1]));
    if (!chosen.length) return;
    try {
      await copyText(JSON.stringify([26, 3, chosen]));
      notify(`${chosen.length} URL class${chosen.length === 1 ? "" : "es"} copied`);
    } catch (e) {
      notify(String(e), "err");
    }
  };
  const copyPng = async () => {
    try {
      if (!navigator.clipboard?.write || typeof ClipboardItem === "undefined") throw new Error("Image clipboard unavailable");
      const image = fetch(pngUrl).then(async (r) => {
        if (!r.ok) throw new Error("Could not read bundled PNG");
        return new Blob([await r.arrayBuffer()], { type: "image/png" });
      });
      // Start the clipboard operation within the user's click gesture; no
      // canvas resampling or lossy re-encoding of the Hydrus carrier.
      await navigator.clipboard.write([new ClipboardItem({ "image/png": image })]);
      notify("Hydrus PNG copied");
    } catch (e) {
      notify(`Could not copy PNG: ${String(e)}. Use Copy all JSON or Save as PNG instead.`, "err");
    }
  };
  const exportPack = async (format: "png" | "json" | "zip") => {
    try {
      const path = await save({ defaultPath: `argonaut-hydrus-url-classes.${format}`, filters: [{ name: format.toUpperCase(), extensions: [format] }] });
      if (!path) return;
      await api.hydrusExportUrlClasses(path, format);
      notify("Saved Hydrus URL classes");
    } catch (e) {
      notify(String(e), "err");
    }
  };
  return <div className="card stack">
    <strong>Hydrus URL classes ({entries.length})</strong>
    <p className="muted small">Display URL classes only; no downloaders, parsers or credentials. Import in Hydrus via Network → Downloader components → Manage URL classes → Import. Enable creator URLs and keep file URLs hidden under Network → Downloaders → Manage downloader and URL display → Media viewer URLs. Existing downloader presets may overlap; select only the classes you need.</p>
    <div className="row gap wrap">
      <button className="btn small" onClick={() => void copy(true)}>Copy all JSON</button>
      <button className="btn small" onClick={() => void copyPng()}>Copy all PNG</button>
      {/Windows/i.test(navigator.userAgent) && <button type="button" className="btn small share-drag-file" title="Drag the original encoded PNG into Hydrus"
        onPointerDown={(e) => {
          if (e.button !== 0 || e.pointerType !== "mouse") return;
          dragStart.current = { x: e.clientX, y: e.clientY };
          e.currentTarget.setPointerCapture(e.pointerId);
        }}
        onPointerMove={(e) => {
          const at = dragStart.current;
          if (!at || !(e.buttons & 1) || Math.hypot(e.clientX - at.x, e.clientY - at.y) < 6) return;
          dragStart.current = null;
          e.currentTarget.releasePointerCapture(e.pointerId);
          void api.hydrusDragUrlClasses().catch((err) => notify(String(err), "err"));
        }}
        onPointerUp={() => { dragStart.current = null; }}
        onPointerCancel={() => { dragStart.current = null; }}
        onLostPointerCapture={() => { dragStart.current = null; }}
      >Drag PNG</button>}
      <button className="btn small" onClick={() => void exportPack("png")}>Save all as PNG…</button>
      <button className="btn small" onClick={() => void exportPack("json")}>Save all as JSON…</button>
      <button className="btn small" onClick={() => void exportPack("zip")}>Save individual JSONs (ZIP)…</button>
    </div>
    <div className="row gap wrap">
      <input className="search" placeholder="Find URL class…" value={query} onChange={(e) => setQuery(e.target.value)} />
      <button className="btn small" onClick={() => setSelected([...new Set([...selected, ...matching.map((e) => e[1][1])])])}>Select matching</button>
      <button className="btn small" onClick={() => setSelected([])} disabled={!selected.length}>Clear</button>
      <button className="btn small" disabled={!selected.length} onClick={() => void copy(false)}>Copy selected JSON ({selected.length})</button>
    </div>
    <div className="stack" style={{maxHeight: 210, overflowY: "auto"}}>
      {matching.map((entry) => {
        const name = entry[1][1];
        const kind = entry[1][3][1] === 2 ? " (file; hidden by default)" : "";
        return <label key={name} className="check small">
          <input type="checkbox" checked={selected.includes(name)} onChange={(e) => setSelected((s) => e.target.checked ? [...s, name] : s.filter((n) => n !== name))} />
          {label(entry)}{kind}
        </label>;
      })}
    </div>
  </div>;
}
