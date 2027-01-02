import { useQuery } from "@tanstack/react-query";
import { api, type HydrusClient, type HydrusService, type TagRule } from "../lib/api";
import { ask } from "../lib/ask";

/**
 * Per tag kind: its namespace, and the tag services it goes to (the
 * client's tag service, others, or none). Public repositories are opt-in;
 * credentials are always private and old blocked selections stay blocked.
 */
export function HydrusTagRules({
  client: c,
  services,
  onChange,
}: {
  client: HydrusClient;
  /** The client's tag services, from Hydrus (empty until it was reached). */
  services: HydrusService[];
  onChange: (rules: Record<string, TagRule>) => void;
}) {
  const kinds = useQuery({ queryKey: ["hydrusTagKinds"], queryFn: api.hydrusTagKinds, staleTime: Infinity });
  if (!kinds.data) return null;
  const tagServices = services.filter((s) => s.tagService && (s.tagRepository ? s.kind === 0 : s.kind === 5));
  const defaultLocal = c.tagService
    ? tagServices.find((s) => !s.tagRepository && s.key === c.tagService)
    : tagServices.find((s) => !s.tagRepository && s.key === "6c6f63616c2074616773") ?? tagServices.find((s) => !s.tagRepository);
  const set = (id: string, rule: TagRule | null) => {
    const next = { ...c.tagRules };
    if (!rule || (rule.services == null && !rule.namespace)) delete next[id];
    else next[id] = rule;
    onChange(next);
  };
  return (
    <div className="hydrus-tag-rules">
      {!tagServices.length && <p className="muted small">Test the connection to choose tag services per kind.</p>}
      {kinds.data.map((k) => {
        const rule = c.tagRules[k.id] ?? { services: null, namespace: null };
        const own = rule.services;
        const approved = rule.publicServices ?? [];
        const example = k.namespace && rule.namespace ? k.example.replace(k.namespace, rule.namespace) : k.example;
        const publicPassword = k.id === "public mirror password";
        const sensitive = ["filename", "archive", "tag rules", "extra", "version"].includes(k.id);
        const needsConsent = own?.some((key) => k.requiresPublicOptIn && tagServices.some((service) => service.key === key && service.tagRepository) && !approved.includes(key));
        const missing = tagServices.length ? (own ?? []).filter((key) => !tagServices.some((service) => service.key === key)) : [];
        const selected = (s: HydrusService) => !!own?.includes(s.key) && (!s.tagRepository || !k.requiresPublicOptIn || approved.includes(s.key));
        const toggle = async (s: HydrusService, on: boolean) => {
          if (on && s.tagRepository) {
            const ok = await ask(publicPassword ?
              `Pend archive passwords verified from an anonymously accessible mirror for the exact archive hash to ${s.name}? Hex is reversible, not encryption. These will be pending in Hydrus, visible to repository users if later submitted. Manually entered, cached, unverified or private passwords stay local.` :
              `Pend "${k.label}" tags to ${s.name}?\n\nExample: ${example}\n\nThese tags will be pending for review in Hydrus, not submitted automatically. Anyone using this public repository may see them if you later submit the pending tags. Only objective, appropriate tags belong there.${sensitive ? "\n\nThis kind may contain private filenames, archive paths or your own custom labels. Check for personal information before submitting." : ""}\n\nCredentials and unverified or private archive passwords always stay private.`,
            );
            if (!ok) return;
          }
          // Adding the first repository should not silently drop the usual
          // local destination. The user can explicitly deselect it afterward.
          const cur = own ?? (on && s.tagRepository && defaultLocal && !publicPassword ? [defaultLocal.key] : []);
          const next = on ? [...cur.filter((x) => x !== s.key), s.key] : cur.filter((x) => x !== s.key);
          const publicServices = on && s.tagRepository
            ? [...approved.filter((x) => x !== s.key), s.key]
            : approved.filter((x) => x !== s.key);
          set(k.id, { ...rule, services: next, publicServices });
        };
        return (
          <div key={k.id} className="hydrus-tag-rule">
            <div>
              <b>{k.label}</b>
              <div className="muted small">
                <code>{example}</code>
              </div>
            </div>
            {k.namespace ? (
              <input
                className="small"
                placeholder={k.namespace}
                title="Namespace (empty: the usual one)"
                value={rule.namespace ?? ""}
                onChange={(e) => set(k.id, { ...rule, namespace: e.target.value || null })}
              />
            ) : (
              <span className="muted small">no namespace to change</span>
            )}
            <div className="row gap wrap">
              {!publicPassword && <label className="check">
                <input type="radio" checked={own == null} onChange={() => set(k.id, { ...rule, services: null, publicServices: [] })} />
                The client's tag service{defaultLocal && <span className="muted small"> ({defaultLocal.name})</span>}
              </label>}
              {tagServices
                .filter((s) => publicPassword ? s.tagRepository : k.public || !s.tagRepository)
                .map((s) => (
                  <label key={s.key} className="check" title={s.tagRepository ? "A public tag repository" : undefined}>
                    <input type="checkbox" checked={selected(s)} onChange={(e) => void toggle(s, e.target.checked)} />
                    {s.name}
                    {s.tagRepository && <span className="warn-text small"> (public)</span>}
                  </label>
                ))}
              <label className="check">
                <input type="radio" checked={(publicPassword && own == null) || (!!own && own.length === 0)} onChange={() => set(k.id, { ...rule, services: [], publicServices: [] })} />
                Don't send
              </label>
              {needsConsent && <span className="warn-text small">Previously blocked public choice; select the repository to approve it.</span>}
              {missing.length > 0 && <>
                <span className="warn-text small">{missing.length} saved service{missing.length === 1 ? "" : "s"} unavailable.</span>
                <button type="button" className="btn small" onClick={() => set(k.id, { ...rule, services: (own ?? []).filter((key) => !missing.includes(key)), publicServices: approved.filter((key) => !missing.includes(key)) })}>Remove unavailable</button>
              </>}
            </div>
          </div>
        );
      })}
    </div>
  );
}
