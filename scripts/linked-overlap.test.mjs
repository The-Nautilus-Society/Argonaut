import assert from "node:assert/strict";
import { test } from "node:test";
import { linkedOverlap } from "../src/lib/linkedOverlap.ts";

test("directional sample counts do not inflate mirrors or repeated pages", () => {
  const a = { service: "patreon", postId: "1" }, b = { service: "subscribestar", postId: "2" };
  const rows = [[a, { ...a }, b], [{ ...a }, { ...b }], [{ service: "patreon", postId: "3" }]];
  assert.deepEqual(linkedOverlap(rows), [{
    a: { service: "patreon", matched: 1, sampled: 2 },
    b: { service: "subscribestar", matched: 1, sampled: 1 },
  }]);
});

test("equal IDs across unrelated groups are not a match", () => {
  const a = { service: "patreon", postId: "1" }, b = { service: "subscribestar", postId: "1" };
  assert.deepEqual(linkedOverlap([[a], [b]]), [{
    a: { service: "patreon", matched: 0, sampled: 1 },
    b: { service: "subscribestar", matched: 0, sampled: 1 },
  }]);
  assert.deepEqual(linkedOverlap([[a]]), []);
});
