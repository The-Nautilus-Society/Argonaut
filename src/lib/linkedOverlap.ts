/** Overlap of the loaded unified-gallery sample, not entire libraries.
 * Count unique post IDs within a platform (the same post may be present on
 * several mirrors or later pages). Only explicit groups establish a match.
 */
type Copy = { service: string; postId: string };
type Side = { service: string; matched: number; sampled: number };
export type LinkedOverlap = { a: Side; b: Side };

export function linkedOverlap(groups: readonly (readonly Copy[])[]): LinkedOverlap[] {
  const totals = new Map<string, Set<string>>();
  const matches = new Map<string, Map<string, Set<string>>>();
  for (const group of groups) {
    const byService = new Map<string, Set<string>>();
    for (const { service, postId } of group) {
      const ids = byService.get(service) ?? new Set<string>();
      ids.add(postId);
      byService.set(service, ids);
      const all = totals.get(service) ?? new Set<string>();
      all.add(postId);
      totals.set(service, all);
    }
    for (const [service, ids] of byService) {
      const partners = matches.get(service) ?? new Map<string, Set<string>>();
      for (const other of byService.keys()) {
        if (other === service) continue;
        const shared = partners.get(other) ?? new Set<string>();
        for (const id of ids) shared.add(id);
        partners.set(other, shared);
      }
      matches.set(service, partners);
    }
  }
  const services = [...totals.keys()].sort();
  const side = (service: string, other: string): Side => ({
    service, sampled: totals.get(service)!.size,
    matched: matches.get(service)?.get(other)?.size ?? 0,
  });
  return services.flatMap((a, i) => services.slice(i + 1).map((b) => ({
    a: side(a, b), b: side(b, a),
  })));
}
