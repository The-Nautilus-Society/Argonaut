#!/usr/bin/env python3
"""Nonpublishing packaged QA: isolated synthetic Hydrus API and client library."""
from collections import Counter
import csv
import hashlib
import http.server
import io
import json
import os
from pathlib import Path
import re
import shutil
import signal
import pysqlite3 as sqlite3
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
import zipfile

assert sqlite3.sqlite_version_info >= (3,45,0), sqlite3.sqlite_version
appimage = Path(sys.argv[1]).resolve()
evidence = Path(sys.argv[2]).resolve()
evidence.mkdir(parents=True, exist_ok=True)
root = Path(tempfile.mkdtemp(prefix="argonaut-227-232-qa-"))
app = root / "TheArgonaut.AppImage"
shutil.copyfile(appimage, app)
app.chmod(0o700)
(root / "portable").touch()
# Linux retains the historical portable storage name.
for folder in ("StashDDL-data", "home", "cache", "config", "data", "tmp", "Downloads", "runtime"):
    (root / folder).mkdir()
(root / "runtime").chmod(0o700)
db_path = root / "StashDDL-data" / "stashddl.db"
env = dict(os.environ)
env.pop("APPIMAGE", None)
env.pop("APPDIR", None)
for proxy in ("http_proxy", "https_proxy", "all_proxy"):
    env[proxy] = env[proxy.upper()] = "http://127.0.0.1:1"
env.update(HOME=str(root / "home"), XDG_CACHE_HOME=str(root / "cache"),
           XDG_CONFIG_HOME=str(root / "config"), XDG_DATA_HOME=str(root / "data"),
           XDG_RUNTIME_DIR=str(root / "runtime"), TMPDIR=str(root / "tmp"),
           NO_PROXY="localhost,127.0.0.1,::1", no_proxy="localhost,127.0.0.1,::1",
           APPIMAGE_EXTRACT_AND_RUN="1")
# A synthetic key in a disposable system-vault instance; no real credentials.
# Use the same isolated HOME/XDG dirs for D-Bus activation and the app.
subprocess.run(["dbus-update-activation-environment", "HOME", "XDG_CACHE_HOME",
                "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_RUNTIME_DIR"],
               env=env, check=True, timeout=15)
keyring = subprocess.run(["gnome-keyring-daemon", "--start", "--components=secrets"],
                         env=env, text=True, check=True, capture_output=True, timeout=20)
for line in keyring.stdout.splitlines():
    if line.startswith("GNOME_KEYRING_CONTROL="):
        env["GNOME_KEYRING_CONTROL"] = line.split("=",1)[1].strip()
subprocess.run(["gnome-keyring-daemon", "--unlock", "--components=secrets"],
               input=b"qa-vault-only\n", env=env, check=True, capture_output=True, timeout=20)
subprocess.run(["secret-tool", "store", "--label=Disposable QA", "argonaut", "qa-fixture"],
               input=b"qa-only", env=env, check=True, capture_output=True, timeout=25)
key = "ab" * 32
lock = threading.RLock()
files = {}  # hash -> inbox status (None means deleted)
pages = {}
imports = set()
events = []
routes = Counter()

class Hydrus(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def answer(self, data=None, code=200):
        body = json.dumps(data if data is not None else {}).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        try:
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def do_GET(self):
        u = urllib.parse.urlparse(self.path)
        q = urllib.parse.parse_qs(u.query)
        with lock: routes[u.path] += 1
        if u.path == "/api_version":
            return self.answer({"version": 98, "hydrus_version": 700})
        if self.headers.get("Hydrus-Client-API-Access-Key") != key:
            return self.answer({"error": "fixture key not supplied"}, 403)
        if u.path == "/verify_access_key":
            return self.answer({"permits_everything": True, "name": "QA only"})
        if u.path == "/get_services":
            return self.answer({"services": {
                "6c6f63616c2074616773": {"name": "my tags", "type": 5},
                "6c6f63616c2066696c6573": {"name": "my files", "type": 2},
            }})
        if u.path == "/get_files/file_metadata":
            hashes = json.loads(q.get("hashes", ["[]"])[0])
            with lock:
                meta = []
                for h in hashes:
                    if h in files:
                        inbox = files[h]
                        meta.append({"hash": h, "file_id": 1, "is_local": inbox is not None,
                            "is_trashed": False, "is_deleted": inbox is None, "is_inbox": bool(inbox),
                            "ext": ".bmp", "known_urls": [], "time_modified_details": {}})
                    else:
                        meta.append({"hash": h, "file_id": None})
            return self.answer({"metadata": meta})
        if u.path == "/manage_pages/get_pages":
            with lock:
                result = [{"name": name, "page_key": name, "is_media_page": True, "page_type": 6}
                          for name in pages]
            return self.answer({"pages": {"pages": result}})
        if u.path == "/get_files/local_file_storage_locations":
            return self.answer({"locations": []})
        return self.answer({"error": "not used by fixture"}, 404)

    def do_POST(self):
        if self.headers.get("Hydrus-Client-API-Access-Key") != key:
            return self.answer({"error": "fixture key required"}, 403)
        data = json.loads(self.rfile.read(int(self.headers.get("Content-Length", "0"))) or b"{}")
        route = self.path.split("?")[0]
        with lock: routes[route] += 1
        if route == "/add_files/add_file":
            p = Path(data["path"]).resolve()
            assert p.is_relative_to(root), "fixture may only read its temporary media"
            h = hashlib.sha256(p.read_bytes()).hexdigest()
            with lock:
                status = 2 if h in files else 1
                if status == 1:
                    files[h] = True
                    imports.add(h)
                    events.append(["imported", h])
            return self.answer({"status": status, "hash": h, "note": ""})
        if route == "/manage_pages/new_page":
            assert data["focus_page"] is False
            name = data["page_name"]
            with lock:
                hs = data["hashes"]
                assert all(h in files and files[h] is not None for h in hs)
                pages.setdefault(name,set()).update(hs)
                events.append(["new_page", name, len(hs)])
            return self.answer({"page_key": name})
        if route == "/manage_pages/add_files":
            name = data["page_key"]
            with lock:
                hs = data["hashes"]
                assert all(h in files and files[h] is not None for h in hs)
                if name not in pages:
                    return self.answer({},404)
                pages[name].update(hs)
                events.append(["append", name, len(hs)])
            return self.answer()
        if route == "/add_tags/add_tags":
            # Let the user-facing Activity view show the file confirmations
            # before the metadata round completes, exactly like a busy API.
            time.sleep(3.0)
        if route == "/add_urls/associate_url":
            time.sleep(2.5)
        if route in ("/add_files/migrate_files", "/add_tags/add_tags", "/add_urls/associate_url",
                     "/add_notes/set_notes", "/edit_times/set_time"):
            return self.answer()
        return self.answer({"error": "not used by fixture"}, 404)

server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Hydrus)
threading.Thread(target=server.serve_forever, daemon=True).start()
uri = f"http://127.0.0.1:{server.server_port}"
settings = {
    "downloadRoot": "Downloads", "writeMetadata": False,
    "autoCheckUpdates": False, "mapLinkedAccounts": False,
    "syncSharedCreatorLinks": False, "scanCreatorLinks": False,
    "shareDownloadLoad": False, "checkAllOnStartup": False,
    "rememberLastPage": False, "paused": True,
    "disabledSites": ["kemono", "coomer", "cumst", "pawchive"],
    "boorus": {"lookup": False, "cacheFill": False, "sendToHydrus": False},
    "hydrus": {"clients": [{"id":"qa","name":"Review QA","url":uri,"accessKey":key,
                             "enabled":True,"page":True,"pageName":"Review New",
                             "inboxPage":True,"inboxPageName":"Review Inbox",
                             "archivedPage":True,"archivedPageName":"Review Archived"}],
               "defaultClient":"qa","alwaysPush":True,"cleanUp":False,"dropMediaArchives":False,
               "deleteWithHydrus":False,"deleteInHydrus":False}
}
with sqlite3.connect(db_path) as db:
    db.execute("CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
    db.execute("INSERT INTO settings VALUES ('app', ?)", (json.dumps(settings),))
    db.execute("INSERT INTO settings VALUES ('network_pause.v1', ?)",
               (json.dumps({"paused":True,"allowLocalHydrus":True}),))

proc = None
def launch(label):
    global proc
    with (evidence / f"{label}.log").open("w") as out:
        proc = subprocess.Popen([str(app)], env=env, stdout=out,
                                stderr=subprocess.STDOUT, start_new_session=True)


def stop():
    global proc
    if proc is not None:
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        try:
            proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            os.killpg(proc.pid, signal.SIGKILL)
            proc.wait()
        proc = None


def migrated():
    try:
        with sqlite3.connect(db_path, timeout=1) as db:
            return db.execute("PRAGMA user_version").fetchone()[0] > 0 and bool(
                db.execute("SELECT 1 FROM sqlite_master WHERE name='hydrus_sync'").fetchone())
    except sqlite3.Error as exc:
        print("Migration probe:", exc, flush=True)
        return False


def wait_migration():
    deadline = time.monotonic() + 90
    while time.monotonic() < deadline:
        if migrated():
            return
        time.sleep(0.5)
    print("App return:", proc.poll() if proc else None, flush=True)
    for file in evidence.glob("*.log"):
        print(file.read_text(errors="replace")[-5000:], flush=True)
    raise RuntimeError("Packaged app did not finish its database migration.")


def screenshot(name):
    path = evidence / f"{name}.png"
    subprocess.run(["import", "-window", "root", str(path)], check=True, timeout=10)
    # OCR the actual rendered client; preserve raw screenshot/text alongside results.
    processed = path.with_suffix(".ocr.png")
    subprocess.run(["convert", str(path), "-colorspace", "gray", "-negate", "-resize", "200%", str(processed)], check=True, timeout=10)
    result = subprocess.run(["tesseract", str(processed), "stdout", "--psm", "11", "tsv"],
                            check=True, text=True, capture_output=True, timeout=15)
    words = [r for r in csv.DictReader(io.StringIO(result.stdout), delimiter="\t") if r["text"].strip()]
    for word in words:
        for field in ("left", "top", "width", "height"):
            word[field] = str(int(word[field]) // 2)
    (evidence / f"{name}.txt").write_text(" ".join(r["text"] for r in words))
    return words


def has(words, needle):
    return any(needle.casefold() in w["text"].casefold() for w in words)


def click_word(w):
    x = int(w["left"]) + int(w["width"]) // 2
    y = int(w["top"]) + int(w["height"]) // 2
    subprocess.run(["xdotool", "mousemove", str(x), str(y), "click", "1"], check=True)


def wait_ui(name, pred):
    deadline = time.monotonic() + 180
    while time.monotonic() < deadline:
        words = screenshot(name)
        result = pred(words)
        if result:
            return result
        time.sleep(1)
    raise RuntimeError(f"Expected native UI state not found: {name}")




def bmp(seed):
    pixels = bytes((seed,0,255-seed)) * 16
    return struct.pack("<2sIHHI", b"BM", 54+len(pixels),0,0,54) + struct.pack("<IiiHHIIiiII",40,4,4,1,24,0,len(pixels),0,0,0,0) + pixels

def text_of(words):
    return " ".join(w["text"] for w in words)

activity_captures = 0
def activity_ready(words):
    global activity_captures
    t = text_of(words).lower()
    with lock:
        imported = len(imports)
    if ("confirmed" in t or ("sending" in t and "hydrus" in t)) and activity_captures < 8:
        activity_captures += 1
        name = f"activity-intermediate-{activity_captures}"
        for ext in (".png",".txt"):
            shutil.copyfile(evidence / ("activity-confirmed" + ext), evidence / (name + ext))
        print(f"{name}: imported={imported}, OCR={t[:2000]}",flush=True)
    return (imported > 0 and "confirmed" in t and "queue" in t and "processed" in t
            and re.search(r"[1-9][0-9,]*\s+confirmed",t) and "new" in t)

def find_word(words, text, limit=10000):
    return next((w for w in words if w["text"].casefold()==text.casefold()
                 and int(w["left"]) < limit), None)

try:
    launch("initial")
    wait_migration()
    wait_ui("initial-home", lambda words: "welcome" in text_of(words).lower())
    stop()
    # Archive first: source queue progress remains 0 while its actual members
    # become confirmed, exactly the original bug. Remaining files exercise
    # existing archived, previous deletion, and new loose import.
    dl = root / "Downloads"
    members = [bmp(i) for i in range(1,19)]
    with zipfile.ZipFile(dl / "qa-album.zip", "w") as z:
        for i, data in enumerate(members):
            z.writestr(f"{i:02}.bmp", data)
    fixture_paths = [dl / "qa-album.zip", dl / "existing.bmp", dl / "deleted.bmp", dl / "new.bmp"]
    for p, i in zip(fixture_paths[1:],[101,102,103]):
        p.write_bytes(bmp(i))
    existing = hashlib.sha256(fixture_paths[1].read_bytes()).hexdigest()
    deleted = hashlib.sha256(fixture_paths[2].read_bytes()).hexdigest()
    new = hashlib.sha256(fixture_paths[3].read_bytes()).hexdigest()
    with lock:
        files[existing] = False
        files[deleted] = None
    expected_new = {hashlib.sha256(data).hexdigest() for data in members} | {new}
    with sqlite3.connect(db_path) as db:
        for p in fixture_paths:
            db.execute("""INSERT INTO library_files(site,service,creator_id,post_id,url,dest,name,size,completed_at)
                          VALUES('kemono','patreon','qa','1',?,?,?,?,1)""",
                       (f"https://example.invalid/{p.name}",str(p),p.name,p.stat().st_size))
    launch("sending")
    activity_error = None
    try:
        wait_ui("activity-confirmed", activity_ready)
    except RuntimeError as exc:
        activity_error = str(exc)
        print("Activity OCR assertion:", activity_error, flush=True)
    # Wait for source queue to finish; compare actual page outcomes to hashes.
    deadline = time.monotonic() + 180
    while time.monotonic() < deadline:
        with lock:
            if (pages.get("Review New") == expected_new and pages.get("Review Inbox") == expected_new
                    and pages.get("Review Archived") == {existing}):
                break
        time.sleep(.5)
    else:
        raise RuntimeError(f"Review destinations did not receive expected synthetic hashes; events: {events}")
    with lock:
        assert imports==expected_new
        assert all(deleted not in hashes for hashes in pages.values())
        counts = {name: len(hs) for name,hs in pages.items()}
    print("Exact review hash sets verified:",counts,flush=True)
    deadline=time.monotonic()+60
    while time.monotonic()<deadline:
        with sqlite3.connect(db_path,timeout=2) as db:
            sync_states=dict(db.execute("SELECT state, COUNT(*) FROM hydrus_sync GROUP BY state").fetchall())
        if sync_states.get("done",0)>=3 and sync_states.get("deleted",0)>=1:
            break
        time.sleep(.5)
    else:
        raise RuntimeError(f"Expected source queue terminal states, got {sync_states}")
    # Open Settings / Hydrus and capture the three new configuration controls.
    # The real sidebar Settings button is icon-only. The visible Hydrus
    # status light has a supported deep-link directly into Hydrus Settings.
    def hydrus_light(words):
        for i, word in enumerate(words[:-1]):
            if (word["text"].casefold() == "review" and words[i+1]["text"].casefold() == "qa"
                    and int(word["left"]) < 220 and int(word["top"]) > 600):
                return word
        return None
    click_word(wait_ui("sidebar", hydrus_light))
    wait_ui("settings-hydrus", lambda words: "hydrus network" in text_of(words).lower())
    def controls(words):
        # PSM11 sometimes joins adjacent UI words, e.g. "Newimports".
        t=re.sub(r"\s+","",text_of(words).lower())
        return all(x in t for x in ("newimports","reviewnew","reviewinbox","reviewarchived"))
    for n in range(14):
        words = screenshot("review-controls")
        if controls(words):
            break
        subprocess.run(["xdotool","mousemove","930","650","click","5","click","5"],check=True)
        time.sleep(.5)
    else:
        raise RuntimeError("Packaged Hydrus Settings did not show all review category controls.")
    with sqlite3.connect(db_path) as db:
        saved = json.loads(db.execute("SELECT value FROM settings WHERE key='app'").fetchone()[0])["hydrus"]["clients"][0]
        assert (saved["page"],saved["pageName"],saved["inboxPage"],saved["inboxPageName"],saved["archivedPage"],saved["archivedPageName"]) == (True,"Review New",True,"Review Inbox",True,"Review Archived")
    assert routes.get("/manage_pages/focus_page",0)==0
    result = {"page_counts": counts, "new_imports": len(imports), "exact_hash_sets_verified":True,"sync_states":sync_states,
              "activity": activity_error or "actual packaged confirmed count and queue item label visible",
              "settings": "New imports, Inbox and Archived saved names visible and persisted", "no_focus_page_requests":True,"events": events}
    (evidence/"result.json").write_text(json.dumps(result,indent=2))
    print(json.dumps(result),flush=True)
    if activity_error:
        raise RuntimeError(activity_error)
finally:
    stop()
    server.shutdown()
    with lock:
        details = {"routes":dict(routes),"imports":len(imports),"pages":{name:len(hs) for name,hs in pages.items()},"events":events}
    try:
        with sqlite3.connect(db_path,timeout=2) as db:
            details["sync"] = db.execute("SELECT state, error, COUNT(*) FROM hydrus_sync GROUP BY state,error").fetchall()
    except sqlite3.Error as exc:
        details["sync_error"] = str(exc)
    print("Fixture diagnostics:",json.dumps(details),flush=True)
    (evidence/"diagnostics.json").write_text(json.dumps(details,indent=2))
    for file in evidence.glob("*.log"):
        print(file.name, file.read_text(errors="replace")[-1800:],flush=True)
