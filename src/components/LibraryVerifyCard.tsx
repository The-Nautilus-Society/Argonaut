import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { api } from "../lib/api";
import { formatBytes } from "../lib/media";
import { ask } from "../lib/ask";
import { notify } from "./Toasts";

const key = ["libraryVerification"] as const;

export function LibraryVerifyCard() {
  const qc = useQueryClient();
  const status = useQuery({
    queryKey: key,
    queryFn: api.libraryVerifyStatus,
    refetchInterval: (query) => query.state.data?.running || query.state.data?.repairing ? 750 : false,
  });
  const v = status.data;
  const start = useMutation({
    mutationFn: api.startLibraryVerify,
    onSuccess: (value) => qc.setQueryData(key, value),
    onError: (error) => notify(String(error), "err"),
  });
  const stop = useMutation({ mutationFn: api.cancelLibraryVerify, onError: (error) => notify(String(error), "err") });
  const repair = useMutation({
    mutationFn: api.repairLibraryMismatches,
    onSuccess: ({ queued, skipped, failed }) => notify(
      String(queued) + " replacement downloads queued, " + String(skipped) + " skipped, " + String(failed) + " could not be queued."
    ),
    onError: (error) => notify(String(error), "err"),
    onSettled: () => qc.invalidateQueries({ queryKey: key }),
  });
  const recorded = useMutation({
    mutationFn: api.previewRecordedLibraryDuplicates,
    onError: (error) => notify(String(error), "err"),
  });
  const cancelRecorded = useMutation({
    mutationFn: api.cancelRecordedLibraryDuplicates,
    onError: (error) => notify(String(error), "err"),
  });
  const saved = recorded.data;
  const duplicates = useMutation({
    mutationFn: api.previewLibraryDuplicates,
    onError: (error) => notify(String(error), "err"),
  });
  const d = duplicates.data;
  const enqueue = async () => {
    if (v && await ask("Check " + v.repairable + " mismatched file records again and queue eligible replacements? The existing files are preserved.")) {
      repair.mutate(v.runId);
    }
  };
  return (
    <section className="card">
      <h2>Verify library</h2>
      <p className="muted small">Re-read saved files and indexed extracted files and compare their SHA-256 with the saved hash. The scan does not change any files. It can take a while on a NAS.</p>
      <div className="row gap wrap">
        {v?.running ? (
          <button className="btn" disabled={stop.isPending} onClick={() => stop.mutate()}>Stop verification</button>
        ) : (
          <button className="btn" disabled={start.isPending || repair.isPending || duplicates.isPending || recorded.isPending || v?.repairing} onClick={() => start.mutate()}>
            Verify file hashes
          </button>
        )}
        {v && v.repairable > 0 && !v.running && (
          <button className="btn" disabled={repair.isPending || v.repairing || start.isPending || duplicates.isPending || recorded.isPending} onClick={enqueue}>
            {repair.isPending || v.repairing ? "Checking before queueing…" : "Queue replacement downloads…"}
          </button>
        )}
      </div>
      <div className="col gap-s">
        <h3>Exact duplicate preview</h3>
        <p className="muted small">Check downloaded files and extracted archive members using their saved SHA-256. The quick check reads only the database, even when the download drive is offline. Verify the actual bytes separately before relying on the matches. Neither check removes or moves anything.</p>
        <div className="row gap wrap">
          <button className="btn" disabled={recorded.isPending || duplicates.isPending || start.isPending || repair.isPending || v?.running || v?.repairing}
            onClick={() => recorded.mutate()}>
            {recorded.isPending ? "Checking saved hashes…" : "Check saved hashes"}
          </button>
          {recorded.isPending && <button className="btn" disabled={cancelRecorded.isPending} onClick={() => cancelRecorded.mutate()}>Stop saved hash check</button>}
          <button className="btn" disabled={recorded.isPending || duplicates.isPending || start.isPending || repair.isPending || v?.running || v?.repairing}
            onClick={() => duplicates.mutate()}>
            {duplicates.isPending ? "Verifying duplicate paths…" : "Verify duplicate files on disk"}
          </button>
        </div>
        {saved && (saved.cancelled ? <p className="muted small">Saved hash check stopped.</p> : <div className="muted small">
          <p>{saved.recordedGroups.toLocaleString()} recorded matching groups, {saved.recordedPaths.toLocaleString()} distinct recorded paths, {saved.additionalPaths.toLocaleString()} potential extra paths. {saved.extraLogicalReferences.toLocaleString()} extra references point to the same recorded paths (not additional copies). {saved.conflictingPaths.toLocaleString()} path(s) with conflicting saved hashes and {saved.conflictingSizeGroups.toLocaleString()} group(s) with inconsistent saved sizes excluded.</p>
          <p>Up to {formatBytes(saved.potentialBytes)} of recorded extra bytes{saved.unknownSizeGroups > 0 ? `; ${saved.unknownSizeGroups.toLocaleString()} groups have unknown sizes` : ""}. This is a database estimate, not verified current contents or disk space: some paths may be missing, changed, aliases or hard links. Files with no saved SHA-256 are not included.</p>
          {saved.examples.length > 0 && <details>
            <summary>Recorded examples (up to 20 groups)</summary>
            <ul>{saved.examples.map((paths,i) => <li key={i}><ul>
              {paths.map(path => <li key={path}><code style={{ overflowWrap: "anywhere" }}>{path}</code></li>)}
            </ul></li>)}</ul>
          </details>}
        </div>)}
        {d && <div className="muted small">
          <p>{d.verifiedGroups.toLocaleString()} matching groups, {d.verifiedPaths.toLocaleString()} verified paths, {d.additionalPaths.toLocaleString()} additional paths across {d.candidateGroups.toLocaleString()} candidate groups. {d.unavailableOrChanged.toLocaleString()} missing, unreadable or changed path(s) excluded.</p>
          <p>At most {formatBytes(d.potentialBytes)} of repeated file bytes. Some may already share storage through hard links; physical space saved could be lower. Files without known hashes are not included. Editing a hard-linked file in place changes its other linked names too.</p>
          {d.examples.length > 0 && <details>
            <summary>Verified examples (up to 20 groups)</summary>
            <ul>{d.examples.map((paths,i) => <li key={i}><ul>
              {paths.map(path => <li key={path}><code style={{ overflowWrap: "anywhere" }}>{path}</code></li>)}
            </ul></li>)}</ul>
          </details>}
        </div>}
      </div>
      {status.isError && <p className="error">Could not read verification status: {String(status.error)}</p>}
      {v && v.runId > 0 && (
        <div className="col gap-s">
          {v.running && (
            <progress
              className="library-verify-progress"
              aria-label="Verify library progress"
              aria-valuetext={v.total > 0 ? `${v.checked.toLocaleString()} of ${v.total.toLocaleString()} files checked` : undefined}
              max={v.total || 1}
              value={v.total > 0 ? Math.min(v.checked, v.total) : undefined}
            />
          )}
          <div className="muted small" aria-live="polite">
            {v.running ? "Verifying…" : v.cancelled ? "Stopped." : v.error ? "Stopped early." : "Scan finished."}{" "}
            {v.checked.toLocaleString()} checked / {v.total.toLocaleString()} counted. {v.matched.toLocaleString()} match, {v.mismatched.toLocaleString()} differ, {v.missing.toLocaleString()} not found locally, {v.unreadable.toLocaleString()} unreadable or outside the library, {v.unverified.toLocaleString()} with no saved hash, {v.changed.toLocaleString()} changed during the scan.
          </div>
          {v.error && <p className="error">{v.error}</p>}
          {v.archiveMismatched > 0 && <p className="muted small">{v.archiveMismatched} mismatched extracted files need the original archive; this action does not re-extract them.</p>}
          {v.unreadableExamples.length > 0 && (
            <details>
              <summary>Unreadable or outside-library paths{v.unreadable > v.unreadableExamples.length ? " (first " + v.unreadableExamples.length + ")" : ""}</summary>
              <ul>{v.unreadableExamples.map((path, index) => <li key={index + ":" + path}><code style={{ overflowWrap: "anywhere" }}>{path}</code></li>)}</ul>
            </details>
          )}
          {v.examples.length > 0 && (
            <details>
              <summary>Mismatched paths{v.mismatched > v.examples.length ? " (first " + v.examples.length + ")" : ""}</summary>
              <ul>{v.examples.map((path, index) => <li key={index + ":" + path}><code style={{ overflowWrap: "anywhere" }}>{path}</code></li>)}</ul>
            </details>
          )}
        </div>
      )}
    </section>
  );
}
