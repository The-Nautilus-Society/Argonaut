#!/usr/bin/env python3
"""Generate reproducible legal notices and exact corresponding-source directions."""
import argparse
import hashlib
import gzip
import io
import json
from pathlib import Path
import subprocess
import re
import tarfile
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
LEGAL = ("license", "licence", "copying", "notice", "patents", "copyright", "unlicense", "authors")
SUPPLEMENT = ROOT / "compliance/UPSTREAM-NOTICES.txt"
SUPPLEMENT_IDS = ROOT / "compliance/UPSTREAM-NOTICES.json"
NPM_SOURCE = ROOT / "compliance/NPM-SOURCE-MAP.json"
NOTICE = ROOT / "THIRD_PARTY_NOTICES.txt"


def json_file(path):
    return json.loads(path.read_text(encoding="utf-8"))


def legal_files(path):
    for f in sorted(path.rglob("*")):
        if not f.is_file() or f.is_symlink():
            continue
        rel = f.relative_to(path)
        if "node_modules" in rel.parts or ".git" in rel.parts:
            continue
        name = f.name.lower()
        if name.startswith(LEGAL) and f.suffix.lower() not in {
            ".rs", ".c", ".h", ".cpp", ".toml", ".json", ".lock", ".svg", ".html"
        }:
            yield rel, f.read_bytes()


def cargo_data():
    metadata = json.loads(subprocess.check_output([
        "cargo", "metadata", "--locked", "--format-version", "1",
        "--manifest-path", str(ROOT / "src-tauri/Cargo.toml")
    ]))
    lock = tomllib.loads((ROOT / "src-tauri/Cargo.lock").read_text())
    checksums = {(p["name"], p["version"], p.get("source")): p.get("checksum")
                 for p in lock["package"]}
    rows = []
    notices = []
    for p in sorted(metadata["packages"], key=lambda x: (x["name"], x["version"])):
        source = p.get("source")
        name, version = p["name"], p["version"]
        key = f"cargo:{name}@{version}"
        directory = Path(p["manifest_path"]).parent
        if directory == ROOT / "src-tauri":
            continue
        license = p.get("license")
        if not license and not p.get("license_file"):
            raise ValueError(f"No license declared for {key}")
        vcs_file = directory / ".cargo_vcs_info.json"
        vcs = json_file(vcs_file) if vcs_file.exists() else {}
        row = {"id": key, "license": license, "repository": p.get("repository"),
               "upstream_revision": vcs.get("git", {}).get("sha1"),
               "upstream_path": vcs.get("path_in_vcs")}
        if source:
            if source != "registry+https://github.com/rust-lang/crates.io-index":
                raise ValueError(f"Source for {key} needs explicit review: {source}")
            checksum = checksums.get((name, version, source))
            if not checksum:
                raise ValueError(f"Missing locked checksum for {key}")
            row.update({"source": f"https://static.crates.io/crates/{name}/{name}-{version}.crate",
                        "sha256": checksum})
        else:
            row.update({"source": directory.relative_to(ROOT).as_posix()})
        rows.append(row)
        notices.append((key, license, list(legal_files(directory))))
    return rows, notices


def npm_data():
    source_map = json_file(NPM_SOURCE)
    lock = json_file(ROOT / "package-lock.json")["packages"]
    rows, notices = [], []
    for package_path, p in sorted(lock.items()):
        if not package_path:
            continue
        name = package_path.rsplit("node_modules/", 1)[-1]
        version = p["version"]
        key = f"npm:{name}@{version}"
        if not p.get("resolved") or not p.get("integrity"):
            raise ValueError(f"Missing locked source/integrity for {key}")
        upstream = source_map.get(f"{name}@{version}")
        # The browser bundle does not contain Node canvas native binaries or
        # general-purpose build tools; optional package source links stay in
        # the manifest nevertheless.
        runtime = not p.get("dev") and not p.get("optional")
        if runtime and not name.startswith("@types/") and upstream is None:
            raise ValueError(f"Review preferred source for new runtime package {key}")
        rows.append({"id": key, "lock_path": package_path,
                     "license": p.get("license"), "source": p["resolved"],
                     "integrity": p["integrity"], "build_only": bool(p.get("dev")),
                     "optional": bool(p.get("optional")), "preferred_source": upstream})
        if not runtime:
            continue
        directory = ROOT / package_path
        if not (directory / "package.json").exists():
            raise ValueError(f"Run npm ci before generating notices: missing {key}")
        installed = json_file(directory / "package.json")
        if installed.get("version") != version:
            raise ValueError(f"Installed dependency differs from lock: {key}")
        notices.append((key, installed.get("license"), list(legal_files(directory))))
    return rows, notices


def render_notices(entries):
    covered = set(json_file(SUPPLEMENT_IDS))
    grouped = {}
    index = []
    missing = []
    for key, license, files in sorted(entries):
        index.append(f"{key} — {license or 'see accompanying license file'}")
        if not files and key not in covered:
            missing.append(key)
        for rel, raw in files:
            ident = hashlib.sha256(raw).hexdigest()
            item = grouped.setdefault(ident, {"data": raw, "packages": []})
            item["packages"].append(f"{key} / {rel.as_posix()}")
    if missing:
        raise ValueError("Review missing upstream license notices: " + ", ".join(missing))
    header = """THE ARGONAUT — THIRD-PARTY NOTICES

Project code is GPL-3.0-only from the prospective license transition. These
dependencies retain their original licenses. The index covers the complete
locked Rust graph across targets and browser runtime npm dependencies; some
listed packages are build-only or platform-specific and may not be linked.
Identical legal files are reproduced once with all package identities.
Independent 7-Zip, operating-system SDKs/libraries and third-party content
are not relicensed or bundled as Argonaut project code. See docs/SOURCE.md.

Dependency index
================
"""
    data = header.encode() + ("\n".join(index) + "\n").encode() + b"\n"
    for ident, item in sorted(grouped.items()):
        files = "\n".join(sorted(set(item["packages"])))
        data += (f"\n----- {ident} -----\n{files}\n\n").encode()
        data += item["data"] + b"\n"
    data += b"\n----- Supplemental upstream notices -----\n\n" + SUPPLEMENT.read_bytes()
    return data


def verify_or_write_notices(check):
    cargo, cargo_notices = cargo_data()
    npm, npm_notices = npm_data()
    content = render_notices(cargo_notices + npm_notices)
    if check:
        if not NOTICE.exists() or NOTICE.read_bytes() != content:
            raise ValueError("THIRD_PARTY_NOTICES.txt is out of date; regenerate and review it")
    else:
        NOTICE.write_bytes(content)
    return cargo, npm


def add_bytes(archive, name, data):
    info = tarfile.TarInfo(name)
    info.size = len(data)
    info.mode = 0o644
    archive.addfile(info, io.BytesIO(data))


def source_bundle(version, output):
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        raise ValueError("Release version must be numeric major.minor.patch")
    cargo, npm = verify_or_write_notices(check=True)
    commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    # CI checks out the exact release commit. Never use an uncommitted worktree
    # to describe a published release.
    if subprocess.check_output(["git", "status", "--porcelain", "--untracked-files=no"],
                               cwd=ROOT, text=True).strip():
        raise ValueError("Source bundle requires a clean committed source checkout")
    prefix = f"Argonaut-{version}-source/"
    top = subprocess.check_output(["git", "ls-tree", "--name-only", "HEAD"],
                                  cwd=ROOT, text=True).splitlines()
    # Shared cache data is not a build input or part of the project's code.
    paths = [p for p in top if p not in {"booru-cache", ".vscode"}]
    output = Path(output).resolve()
    output.parent.mkdir(parents=True, exist_ok=True)
    manifest = {"project": "The Argonaut", "version": version, "commit": commit,
                "project_license": "GPL-3.0-only",
                "cargo": cargo, "npm": npm,
                "source_delivery": "Project source is included; exact third-party source "
                                   "URLs and checksums are supplied under GPLv3 section 6(d). "
                                   "Maintain equivalent copying access for as long as required."}
    with tempfile.TemporaryDirectory() as directory:
        source_tar = Path(directory) / "project.tar"
        subprocess.run(["git", "archive", "--format=tar", f"--prefix={prefix}",
                        "-o", str(source_tar), commit, *paths], cwd=ROOT, check=True)
        with output.open("wb") as raw, gzip.GzipFile(filename="", mode="wb", fileobj=raw,
                                                       compresslevel=6, mtime=0) as compressed:
            with tarfile.open(fileobj=compressed, mode="w|") as out:
                with tarfile.open(source_tar, "r:") as original:
                    for member in original:
                        out.addfile(member, original.extractfile(member) if member.isfile() else None)
                add_bytes(out, prefix + "dependency-sources.json",
                          (json.dumps(manifest, indent=2) + "\n").encode())
                add_bytes(out, prefix + "RELEASE-SOURCE.txt",
                          (f"Version: {version}\nCommit: {commit}\n"
                           "See docs/SOURCE.md for build instructions and dependency source directions.\n").encode())
    print(f"Wrote {output}")


def main():
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="command", required=True)
    notices = sub.add_parser("notices")
    notices.add_argument("--check", action="store_true")
    source = sub.add_parser("source")
    source.add_argument("--version", required=True)
    source.add_argument("--output", required=True)
    args = parser.parse_args()
    if args.command == "notices":
        verify_or_write_notices(args.check)
    else:
        source_bundle(args.version, args.output)


if __name__ == "__main__":
    main()
