import { invoke } from "@tauri-apps/api/core";
import { notify } from "./Toasts";
import { useTauriEvent } from "../lib/events";
import { useQueryClient } from "@tanstack/react-query";
import type { BooruSite } from "../lib/api";

/**
 * A booru's error. When it answered with a browser check (bot protection),
 * a button opens its page in a window to pass the check by hand; once the
 * window is closed the booru is asked again with that window's cookies.
 */
export function BooruError({ error, onRetry }: { error: unknown; onRetry?: () => void }) {
  const text = String(error).replace(/^Error:\s*/, "");
  const check = /browser check/i.test(text);
  const legacyListing = /legacy(?: JSON)? listing/i.test(text);
  // The message starts with the booru's host.
  const host = /^([a-z0-9.-]+\.[a-z]{2,})\b/i.exec(text)?.[1];
  // Only the booru whose verification actually succeeded is retried.
  const qc = useQueryClient();
  useTauriEvent<string>("booru-check-done", (key) => {
    const site = qc.getQueryData<BooruSite[]>(["booruSites"])?.find(b => b.key === key);
    if (check && host && site && (site.host === host || site.otherHosts.includes(host))) onRetry?.();
  });
  return (
    <div className="error row gap wrap">
      <span>{text}</span>
      {check && host && (
        <button
          className="btn small"
          title="Opens the site in a window: pass its check (and log in if you like). The window closes after verification."
          onClick={() =>
            invoke("open_booru_check", { host, legacyListing })
              .then(() => notify(legacyListing ? "Sign in if needed, then choose Check listing." : `Pass the check on ${host}: it closes by itself when done`))
              .catch((e) => notify(String(e), "err"))
          }
        >
          Open browser check
        </button>
      )}
      {onRetry && (
        <button className="btn small ghost" onClick={onRetry}>
          Try again
        </button>
      )}
    </div>
  );
}
