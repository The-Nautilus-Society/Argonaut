import test from "node:test";
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, mkdirSync, readFileSync, writeFileSync, chmodSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../", import.meta.url));
const script = join(root, "scripts/publish-nightly-feeds.sh");

test("release branches, migration duplicate guard, and workflow triggers", () => {
  const run = `
set -euo pipefail
source scripts/release-channel.sh
is_nightly_ref refs/heads/nightly
is_nightly_ref refs/heads/feature/testing
! is_nightly_ref refs/heads/main
! is_nightly_ref refs/heads/feature/other
git() { printf 'head\\trefs/heads/main\\nrelease\\trefs/tags/v0.2.615\\nwrong\\trefs/tags/testing\\n'; }
already_published_sha head
already_published_sha release
! already_published_sha wrong
! already_published_sha new
git() { return 42; }
if already_published_sha release; then exit 1; else test "$?" -eq 2; fi
`;
  execFileSync("bash", ["-c", run], { cwd: root });
  for (const name of ["build.yml", "ci.yml", "showcase.yml"]) {
    const workflow = readFileSync(join(root, ".github/workflows", name), "utf8");
    assert.match(workflow, /branches: \[main, nightly,/);
    assert.match(workflow, name === "build.yml" ? /"feature\/\*\*"/ : /feature\/testing/);
  }
  const packages = readFileSync(join(root, ".github/workflows/package-platform.yml"), "utf8");
  assert.match(packages, /github.ref == 'refs\/heads\/nightly' \|\| github.ref == 'refs\/heads\/feature\/testing'\) && 'nightly'/);
});

test("Nightly and Testing feeds are identical through Mac attachment and out-of-order publication", () => {
  const dir = mkdtempSync(join(tmpdir(), "argonaut-nightly-"));
  try {
    const bin = join(dir, "bin");
    const state = join(dir, "releases");
    mkdirSync(bin);
    mkdirSync(state);
    const mock = join(bin, "gh");
    writeFileSync(mock, `#!/usr/bin/env node
const fs=require("node:fs"),path=require("node:path");
const [kind,cmd,tag,...args]=process.argv.slice(2);
if(kind!=="release")process.exit(5);
const dir=path.join(process.env.MOCK_GH_ROOT,tag), title=path.join(dir,"name"), asset=path.join(dir,"latest.json");
const arg=(key)=>args[args.indexOf(key)+1];
if(cmd==="view"){
  if(!fs.existsSync(dir))process.exit(1);
  console.log(JSON.stringify({name:fs.readFileSync(title,"utf8"),assets:fs.existsSync(asset)?[{name:"latest.json"}]:[]}));
}else if(cmd==="create"){
  fs.mkdirSync(dir);fs.writeFileSync(title,arg("--title"));
}else if(cmd==="edit"){
  fs.writeFileSync(title,arg("--title"));
}else if(cmd==="download"){
  fs.copyFileSync(asset,arg("-O"));
}else if(cmd==="upload"){
  fs.copyFileSync(args.at(-1),asset);
}else process.exit(5);
`);
    chmodSync(mock, 0o755);
    const manifest = join(dir, "manifest.json");
    const make = (version, mac = false) => ({
      version,
      platforms: {
        "windows-x86_64": { url: `https://example.test/v${version}/setup.exe`, signature: "fixture-win" },
        ...(mac ? { "darwin-universal": { url: `https://example.test/v${version}/app.tar.gz`, signature: "fixture-mac" } } : {}),
      },
    });
    const publish = (data) => {
      const bytes = JSON.stringify(data) + "\n";
      writeFileSync(manifest, bytes);
      execFileSync("bash", [script, manifest], { env: {
        ...process.env, PATH: `${bin}:${process.env.PATH}`,
        GITHUB_REPOSITORY: "fixture/repo", GITHUB_SHA: "fixture-sha", MOCK_GH_ROOT: state,
      } });
      return bytes;
    };
    const feed = (tag) => readFileSync(join(state, tag, "latest.json"), "utf8");
    const assertBoth = (bytes) => {
      assert.equal(feed("nightly"), bytes);
      assert.equal(feed("testing"), bytes);
    };
    const partial = publish(make("0.2.615"));
    assertBoth(partial);
    assert.equal(readFileSync(join(state, "nightly", "name"), "utf8"), "Nightly channel");
    assert.match(readFileSync(join(state, "testing", "name"), "utf8"), /Legacy Testing/);
    const mac = publish(make("0.2.615", true));
    assertBoth(mac);
    publish(make("0.2.615")); // incomplete rerun must not erase the Mac package
    assertBoth(mac);
    publish(make("0.2.614", true)); // late older Mac job must not downgrade either feed
    assertBoth(mac);
    const newer = publish(make("0.3.1"));
    assertBoth(newer);
    // Simulate an old workflow winning on the old feed during transition:
    // the next synchronization must not discard its newer signed data.
    const legacyNewer = JSON.stringify(make("0.3.2", true)) + "\n";
    writeFileSync(join(state, "testing", "latest.json"), legacyNewer);
    publish(make("0.3.1"));
    assertBoth(legacyNewer);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
