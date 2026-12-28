import { useEffect, useEffectEvent, useId, useRef, useState, type CSSProperties } from "react";
import { createPortal } from "react-dom";
import { Ring, type RingTone } from "./Ring";
import { useQueries, useQuery, useQueryClient, type QueryClient } from "@tanstack/react-query";
import { api, type BooruSite, type HostAccountInfo, type Settings, type SiteInfo } from "../lib/api";
import { useSites } from "../lib/site";
import { PASSWORD_LOGIN, useBoorus } from "./Boorus";
import { useNetworkPause } from "./NetworkPause";
import { browserCheckError, openBooruBrowserCheck, usePendingBooruChecks, type PendingBooruCheck } from "../lib/booruBrowserCheck";
import { notify } from "./Toasts";

const CHECK_MS = 30 * 60_000;
type LoginStatus = { key: string; label: string; tone: RingTone; text: string; check?: PendingBooruCheck };
export type LoginStatuses = ReturnType<typeof useLoginStatuses>;
const byLabel = (a: { label: string }, b: { label: string }) => a.label.localeCompare(b.label);

export function loginSites(sites: SiteInfo[], s: Settings) {
  return sites.filter((site) => site.supportsLogin && !s.disabledSites.includes(site.id)).sort(byLabel);
}

export function loginBoorus(boorus: BooruSite[], s: Settings) {
  return boorus.filter((b) => !b.noAccount && s.boorus.sites[b.key]?.enabled).sort(byLabel);
}

export function loginHosts(hosts: HostAccountInfo[], s: Settings) {
  return hosts.filter((h) => s.downloadExternalLinks && !s.disabledSources.includes(h.host)).sort(byLabel);
}

export function useHostAccounts(s?: Settings) {
  return useQuery({
    queryKey: ["hostAccounts"],
    queryFn: () => api.hostAccounts(),
    enabled: !!s?.downloadExternalLinks,
    staleTime: CHECK_MS,
  });
}

export async function refreshHostAccount(qc: QueryClient, host: string) {
  const [updated] = await api.hostAccounts(host);
  if (updated?.host === host) {
    qc.setQueryData<HostAccountInfo[]>(["hostAccounts"], (rows) =>
      rows?.map((r) => r.host === host ? updated : r));
  }
}

function booruCheckMessage(error: unknown) {
  const message = String(error);
  const coolingDown = / is resting for \d+ more minute|: resting \d+ minutes/.test(message);
  const origin = /HTTP (52[0-6])\b/.exec(message)?.[1];
  if (origin) return `${origin === "522" ? "Origin server timed out" : "Origin server unavailable"} · HTTP ${origin}${coolingDown ? " · Cooling down" : ""}`;
  if (browserCheckError(error)) {
    return coolingDown ? "Browser check needed · Cooling down" : "Browser check needed";
  }
  return coolingDown ? "Cooling down before retry" : "Couldn’t check sign-in";
}

/** Home never renders user names, account details or provider error messages. */
export function useLoginStatuses(settings?: Settings) {
  const qc = useQueryClient();
  const { state, pausing } = useNetworkPause();
  const paused = !!state?.paused || pausing;
  const inFlight = useRef(false);
  const attempted = useRef(false);
  const [retrying, setRetrying] = useState(false);
  const sites = useSites();
  const accounts = useQuery({ queryKey: ["accounts"], queryFn: api.accounts, staleTime: 60_000 });
  const hosts = useHostAccounts(settings);
  const { sites: boorus } = useBoorus();
  const pending = usePendingBooruChecks();
  const mirror = settings ? loginSites(sites.data ?? [], settings) : [];
  const enabledBoorus = settings ? loginBoorus(boorus, settings) : [];
  const signedInUser = (id: string) => accounts.data?.find((a) => a.site === id)?.username;
  const favorites = useQueries({
    queries: mirror.map((s) => ({
      queryKey: ["favorites", s.id, signedInUser(s.id)],
      queryFn: () => api.favorites(s.id),
      enabled: !!signedInUser(s.id) && s.supportsFavorites,
      staleTime: CHECK_MS,
      retry: false,
    })),
  });
  const booruChecks = useQueries({
    queries: enabledBoorus.map((b) => {
      const a = settings!.boorus.sites[b.key]!;
      return {
        queryKey: ["booruAccount", b.key, a.user, !!a.apiKey],
        queryFn: () => api.booruAccountInfo(b.key, true),
        enabled: !!a.user && !!a.apiKey && (b.family === "danbooru" || PASSWORD_LOGIN.has(b.family)),
        staleTime: CHECK_MS,
        retry: false,
      };
    }),
  });

  const rows: LoginStatus[] = [];
  const retryChecks: (() => Promise<unknown>)[] = [];
  if (accounts.isError && !accounts.isFetching) retryChecks.push(() => accounts.refetch());
  const add = (key: string, label: string, tone: RingTone, text: string, check?: PendingBooruCheck) => rows.push({ key, label, tone, text, check });
  mirror.forEach((s, i) => {
    const key = `site:${s.id}`;
    if (accounts.isError) add(key, s.label, "err", "Couldn’t check sign-in");
    else if (accounts.isPending) add(key, s.label, "warn", "Checking…");
    else if (!signedInUser(s.id)) add(key, s.label, "warn", "Not signed in");
    else if (s.supportsFavorites && favorites[i].isError) {
      add(key, s.label, "err", "Couldn’t check sign-in");
      if (!favorites[i].isFetching) retryChecks.push(() => favorites[i].refetch());
    }
    else if (s.supportsFavorites && favorites[i].isLoading) add(key, s.label, "warn", "Checking…");
    else add(key, s.label, "ok", "");
  });
  enabledBoorus.forEach((b, i) => {
    const a = settings!.boorus.sites[b.key]!;
    const key = `booru:${b.key}`;
    const need = pending.data?.find((c) => c.key === b.key);
    const errorCheck = browserCheckError(booruChecks[i].error);
    if (need?.originStatus) {
      add(key,b.label,"err",booruCheckMessage(`Origin server unavailable (HTTP ${need.originStatus})`) + " · Traffic paused");
      if (!booruChecks[i].isFetching) retryChecks.push(() => booruChecks[i].refetch());
    } else if (/HTTP 52[0-6]\b/.test(String(booruChecks[i].error ?? ""))) {
      add(key, b.label, "err", booruCheckMessage(booruChecks[i].error));
      if (!booruChecks[i].isFetching) retryChecks.push(() => booruChecks[i].refetch());
    } else if (need?.needsCheck || errorCheck) {
      add(key, b.label, "err", errorCheck ? booruCheckMessage(booruChecks[i].error) : "Browser check needed", need ?? { key: b.key, legacy: !!errorCheck?.legacy });
    } else if (!a.user || !a.apiKey) {
      if (b.needsAccount) add(key, b.label, "err", "Sign-in required");
      else add(key, b.label, "warn", "Not signed in");
    } else if (booruChecks[i].isError) {
      add(key, b.label, "err", booruCheckMessage(booruChecks[i].error));
      if (!booruChecks[i].isFetching) retryChecks.push(() => booruChecks[i].refetch());
    }
    else if (booruChecks[i].isLoading) add(key, b.label, "warn", "Checking…");
    else add(key, b.label, "ok", "");
  });
  if (settings) {
    // No-account boorus may still need browser verification.
    for (const b of boorus) {
      const need = pending.data?.find((c) => c.key === b.key);
      if (need && b.noAccount && settings.boorus.sites[b.key]?.enabled) {
        if (need.originStatus) add(`booru:${b.key}`,b.label,"err",booruCheckMessage(`Origin server unavailable (HTTP ${need.originStatus})`) + " · Traffic paused");
        else if (need.needsCheck) add(`booru:${b.key}`,b.label,"err","Browser check needed",need);
      }
    }
    for (const h of loginHosts(hosts.data ?? [], settings)) {
      if (!h.username) add(`host:${h.host}`, h.label, "warn", h.apiKey ? "No API key" : "Not signed in");
      else if (h.quotaError) {
        add(`host:${h.host}`, h.label, "err", "Couldn’t check account");
        if (!hosts.isFetching) retryChecks.push(() => refreshHostAccount(qc, h.host));
      }
      else add(`host:${h.host}`, h.label, "ok", "");
    }
  }
  const retry = async () => {
    if (paused || inFlight.current || !retryChecks.length) return;
    inFlight.current = true;
    attempted.current = true;
    setRetrying(true);
    try {
      await Promise.allSettled(retryChecks.map((check) => check()));
    } finally {
      inFlight.current = false;
      setRetrying(false);
    }
  };
  const retryAfterStartup = useEffectEvent(() => {
    if (!attempted.current) void retry();
  });
  useEffect(() => {
    // One retry after startup, not a polling loop or a duplicate manual retry.
    const timer = window.setTimeout(() => retryAfterStartup(), 60_000);
    return () => window.clearTimeout(timer);
  }, []);
  const checks = rows.flatMap((row) => row.check ? [row.check] : []);
  const openCheck = (check: PendingBooruCheck) => {
    if (!paused) void openBooruBrowserCheck(check.key, check.legacy).catch((e) => notify(String(e), "err"));
  };
  // Only a deliberate click opens a remote browser view; never the startup retry.
  const manualRetry = () => checks.length ? openCheck(checks[0]) : void retry();
  return { rows: rows.sort(byLabel), manualRetry, openCheck, hasChecks: checks.length > 0, retrying, paused, canRetry: retryChecks.length > 0 };
}

/** One segment per enabled sign-in, the same status on Home and in the sidebar. */
export function LoginStatusRing({ status, compact }: { status: LoginStatuses; compact?: boolean }) {
  const { rows, manualRetry, openCheck, hasChecks, retrying, paused, canRetry } = status;
  const id = useId();
  const [anchor, setAnchor] = useState<CSSProperties | null>(null);
  const hideTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const stopHiding = () => { if (hideTimer.current) clearTimeout(hideTimer.current); };
  const hideSoon = () => { stopHiding(); hideTimer.current = setTimeout(() => setAnchor(null), 180); };
  useEffect(() => () => { if (hideTimer.current) clearTimeout(hideTimer.current); }, []);
  if (!rows.length) return null;
  const exceptions = rows.filter((r) => r.tone !== "ok");
  const good = rows.length - exceptions.length;
  const summary = `${good} of ${rows.length} sign-ins green`;
  const segments = (["ok", "warn", "err"] as const).flatMap((tone) => rows.filter((r) => r.tone === tone).map(() => tone));
  const show = (el: HTMLButtonElement) => {
    stopHiding();
    const rect = el.getBoundingClientRect();
    const width = Math.min(310, window.innerWidth - 16);
    const below = window.innerHeight - rect.bottom - 12;
    const above = (compact ? rect.bottom : rect.top - 4) - 8;
    const openBelow = !compact && below >= above;
    setAnchor({
      left: Math.max(8, Math.min(compact ? rect.right + 6 : rect.right - width, window.innerWidth - width - 8)),
      top: openBelow ? rect.bottom + 4 : undefined,
      bottom: openBelow ? undefined : window.innerHeight - above - 8,
      maxHeight: Math.min(420, openBelow ? below : above),
    });
  };
  return (
    <>
      <button
        className={`login-ring${compact ? " compact" : ""}`}
        type="button"
        aria-label={`Sign-ins: ${summary}${!paused && hasChecks ? ". Open pending browser check" : canRetry && !paused ? ". Retry failed sign-in checks" : ""}`}
        aria-expanded={!!anchor}
        aria-controls={anchor ? id : undefined}
        onMouseEnter={(e) => show(e.currentTarget)}
        onMouseLeave={(e) => { if (!e.currentTarget.matches(":focus-visible")) hideSoon(); }}
        onFocus={(e) => { if (e.currentTarget.matches(":focus-visible")) show(e.currentTarget); }}
        onBlur={(e) => { if (!document.getElementById(id)?.contains(e.relatedTarget as Node | null)) setAnchor(null); }}
        onClick={(e) => { show(e.currentTarget); manualRetry(); }}
        onKeyDown={(e) => { if (e.key === "Escape" && anchor) { e.stopPropagation(); setAnchor(null); } }}
      >
        <Ring segments={segments} size={compact ? 16 : 28} />
        <span>Sign-ins</span>
      </button>
      {anchor && createPortal(
        <section id={id} aria-label="Sign-in details" className="login-ring-pop" style={anchor} onMouseEnter={stopHiding} onFocus={stopHiding} onMouseLeave={hideSoon}>
          <strong>Sign-in status</strong>
          <div className="muted small" aria-live="polite">{summary}
            {retrying ? " · Retrying failed checks…" : paused && exceptions.length ? " · Network paused"
              : hasChecks ? " · Click Sign-ins to open browser check" : canRetry ? " · Click Sign-ins to retry" : ""}
          </div>
          {!!exceptions.length && (
            <ul>
              {exceptions.map((r) => (
                <li key={r.key}>
                  <span className={`login-dot ${r.tone}`} aria-hidden="true" />
                  <b>{r.label}</b>
                  <span className="muted small">{r.text}</span>
                  {r.check && <button type="button" className="btn small" disabled={paused} onClick={() => { openCheck(r.check!); setAnchor(null); }}>Open browser check</button>}
                </li>
              ))}
            </ul>
          )}
        </section>, document.body,
      )}
    </>
  );
}
