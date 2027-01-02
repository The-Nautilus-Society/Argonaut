import { useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { api } from "../lib/api";
import { copyText } from "../lib/clipboard";
import { notify } from "./Toasts";

const PAGE_SIZE = 100;
const date = (seconds: number) => new Date(seconds * 1000).toLocaleString();

export function HydrusImportFailures({ clientId }: { clientId: string }) {
  const [open, setOpen] = useState(false);
  const [offset, setOffset] = useState(0);
  const [retrying, setRetrying] = useState<number | null>(null);
  const failures = useQuery({
    queryKey: ["hydrus-import-failures", clientId, offset],
    queryFn: () => api.hydrusImportFailures(clientId, offset),
    enabled: open,
    refetchInterval: open ? 15000 : false,
  });
  const retry = async (id: number) => {
    setRetrying(id);
    try {
      const queued = await api.hydrusRetryImport(clientId, id);
      notify(queued ? "File queued for retry when Hydrus is available" : "This file is no longer in the failure list");
      await failures.refetch();
    } catch (e) {
      notify(String(e), "err");
    } finally {
      setRetrying(null);
    }
  };
  const copy = (value: string, label: string) =>
    void copyText(value).then(() => notify(label + " copied")).catch((e) => notify(String(e), "err"));

  return (
    <details className="hydrus-tag-details" open={open} onToggle={(e) => setOpen(e.currentTarget.open)}>
      <summary>Failed and held imports</summary>
      {open && <>
        <p className="muted small">Failed files are recorded here until they succeed. Held files are not sent automatically, even when using Send everything again. Fix the source or destination problem, then retry just that file. The mapped folder is a saved location, not proof that Hydrus has the file; this list does not read or delete NAS files.</p>
        <div className="row gap wrap">
          <button className="btn" onClick={() => void failures.refetch()} disabled={failures.isFetching}>Refresh list</button>
          {offset > 0 && <button className="btn" onClick={() => setOffset(Math.max(0, offset - PAGE_SIZE))}>Previous</button>}
          {failures.data?.hasMore && <button className="btn" onClick={() => setOffset(offset + PAGE_SIZE)}>Next</button>}
          {failures.data && failures.data.rows.length > 0 &&
            <span className="muted small">Showing {offset + 1}–{offset + failures.data.rows.length}</span>}
        </div>
        {failures.isPending && <p className="muted small">Loading recorded failures…</p>}
        {failures.isError && <p className="err small">{String(failures.error)}</p>}
        {failures.data?.rows.length === 0 && <p className="muted small">No recorded failures on this page.</p>}
        {failures.data?.rows.map((f) => {
          const queued = f.state === "retry" && f.nextAttemptAt <= Math.floor(Date.now() / 1000);
          return (
            <div key={f.libraryId} className="hydrus-import-failure">
              <div className="row gap wrap">
                <strong className="grow">{f.name}</strong>
                <span className="badge">{f.state === "skipped" ? "Held / skipped" : queued ? "Queued for retry" : "Cooling down"}</span>
                <button className="btn" disabled={retrying !== null || queued} onClick={() => void retry(f.libraryId)}>Retry file</button>
              </div>
              <p className="err small">{f.error.replace("Use Send everything again after fixing the issue.", "Retry this file after fixing the issue.")}</p>
              <p className="muted small">Last failure: {date(f.updatedAt)}{f.attempts > 0 ? ` · Attempts: ${f.attempts}` : ""}{!queued && f.state === "retry" && f.nextAttemptAt > 0 ? ` · Next retry: ${date(f.nextAttemptAt)}` : ""}</p>
              <div className="muted small">Source: {f.sourcePath}</div>
              {f.sha256 && <div className="muted small">SHA-256: {f.sha256}</div>}
              {f.mappedFolder && <div className="muted small">Mapped destination folder: {f.mappedFolder}</div>}
              <div className="row gap wrap">
                <button className="btn" onClick={() => copy(f.sourcePath, "Source path")}>Copy source path</button>
                {!!f.sha256 && <button className="btn" onClick={() => copy(f.sha256!, "Hash")}>Copy hash</button>}
                {!!f.mappedFolder && <button className="btn" onClick={() => copy(f.mappedFolder!, "Mapped folder")}>Copy mapped folder</button>}
              </div>
            </div>
          );
        })}
      </>}
    </details>
  );
}
