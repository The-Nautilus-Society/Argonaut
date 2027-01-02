export type HashQuery = { kind: "md5" | "sha256"; value: string };

/** Match a whole digest, not a tag query, filename or URL. */
export function hashQuery(input: string): HashQuery | null {
  const match = /^(?:(md5|sha256)[:=])?([0-9a-f]+)$/i.exec(input.trim());
  if (!match) return null;
  const kind = match[2].length === 32 ? "md5" : match[2].length === 64 ? "sha256" : null;
  return kind && (!match[1] || match[1].toLowerCase() === kind)
    ? { kind, value: match[2].toLowerCase() } : null;
}

export function isFilePath(input: string): boolean {
  const value = input.trim().replace(/^"([^"]*)"$/, "$1");
  return /^(?:[a-z]:(?:[\\/]|$)|\\\\|\/)/i.test(value);
}

/** Internal search navigation never opens a pasted path or queues a file. */
export function filePasteRoute(input: string, pathname: string, search = ""): string | null {
  const value = input.trim();
  const hash = hashQuery(value);
  if (!hash && !isFilePath(value)) return null;
  if (hash && /^\/browse\/[^/]+$/.test(pathname)) {
    return pathname.replace("/browse/", "/files/") + "?" + new URLSearchParams({ q: value });
  }
  if (hash && (pathname === "/boorus" || /^\/(?:feed|files)\/[^/]+$/.test(pathname))) {
    const params = new URLSearchParams(search);
    params.set("q", value);
    // A hash is an exact cache lookup, not an intersection with an old tag.
    if (pathname !== "/boorus") params.delete("tag");
    return `${pathname}?${params}`;
  }
  return "/library?" + new URLSearchParams({ tab: "files", fileQ: value });
}
