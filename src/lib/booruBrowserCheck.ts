import { invoke } from "@tauri-apps/api/core";
import { useQuery } from "@tanstack/react-query";

export type PendingBooruCheck = { key: string; legacy: boolean; needsCheck?: boolean; originStatus?: number | null };

export function browserCheckError(error: unknown) {
  const text = String(error ?? "");
  return /browser check/i.test(text) ? { legacy: /legacy(?: JSON)? listing/i.test(text) } : null;
}

export function usePendingBooruChecks() {
  return useQuery({
    queryKey: ["pendingBooruChecks"],
    queryFn: () => invoke<PendingBooruCheck[]>("pending_booru_checks"),
    staleTime: 30_000,
    retry: false,
  });
}

// Opens the site's own manual check; the user completes it.
export const openBooruBrowserCheck = (key: string, legacy = false) =>
  invoke<void>("open_booru_check", { host: key, legacyListing: legacy });
