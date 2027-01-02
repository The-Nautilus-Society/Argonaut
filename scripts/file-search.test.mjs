import test from "node:test";
import assert from "node:assert/strict";
import { hashQuery, isFilePath, filePasteRoute } from "../src/lib/fileSearch.ts";

test("standalone raw and namespaced hashes normalize without touching tag queries", () => {
  const md5 = "AB".repeat(16);
  const sha = "CD".repeat(32);
  for (const value of [md5, ` MD5:${md5} `, `md5=${md5}`]) {
    assert.deepEqual(hashQuery(value), { kind: "md5", value: md5.toLowerCase() });
  }
  for (const value of [sha, `SHA256:${sha}`]) {
    assert.deepEqual(hashQuery(value), { kind: "sha256", value: sha.toLowerCase() });
  }
  for (const value of [`md5:${sha}`, `sha256:${md5}`, `${md5} cat`, "a".repeat(40), "md5:invalid"]) {
    assert.equal(hashQuery(value), null);
  }
});

test("Ctrl+V routes absolute paths and hashes to the intended internal gallery", () => {
  const md5 = "ab".repeat(16);
  for (const path of ["W:", "W:/Media/a b.mp4", String.raw`"W:\Media\a_b% file.mp4"`, String.raw`\\server\share\file`, "/mnt/library/clip.mp4"]) {
    assert.equal(isFilePath(path), true);
    const result = new URL(filePasteRoute(path, "/boorus"), "https://example.invalid");
    assert.equal(result.pathname, "/library");
    assert.equal(result.searchParams.get("tab"), "files");
    assert.equal(result.searchParams.get("fileQ"), path);
  }
  for (const path of ["folder/name", "C:relative", "https://example.invalid/media", "ordinary text"]) {
    assert.equal(filePasteRoute(path, "/library"), null);
  }
  assert.equal(filePasteRoute(md5, "/library"), "/library?tab=files&fileQ=" + md5);
  assert.equal(filePasteRoute(md5, "/boorus", "?booru=fixture&q=old"), "/boorus?booru=fixture&q=" + md5);
  assert.equal(filePasteRoute(md5, "/files/all", "?tag=old"), "/files/all?q=" + md5);
  assert.equal(filePasteRoute(md5, "/browse/all", "?q=creator"), "/files/all?q=" + md5);
});
