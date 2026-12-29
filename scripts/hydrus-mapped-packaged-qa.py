#!/usr/bin/env python3
"""Exact packaged offline Hydrus file matching; disposable data and loopback fake API only."""
import hashlib
import http.server
import threading
import csv
import io
import json
import os
from pathlib import Path
import shutil
import signal
import pysqlite3 as sqlite3
import subprocess
import sys
import tempfile
import time

print("Fixture SQLite", sqlite3.sqlite_version, flush=True)
assert sqlite3.sqlite_version_info >= (3, 45, 0), "Fixture SQLite must support production JSONB/ordered aggregate schema"
appimage = Path(sys.argv[1]).resolve()
evidence = Path(sys.argv[2]).resolve()
evidence.mkdir(parents=True, exist_ok=True)
root = Path(tempfile.mkdtemp(prefix="argonaut-hydrus-qa-"))
app = root / "TheArgonaut.AppImage"
shutil.copyfile(appimage, app)
app.chmod(0o700)
(root / "portable").touch()
for folder in ("StashDDL-data", "home", "cache", "config", "data", "tmp", "Downloads", "client_files"):
    (root / folder).mkdir()
# A disabled Hydrus profile must remain entirely local while this scan runs.
api_requests = []
class CountAPI(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        api_requests.append(self.path)
        self.send_response(403)
        self.end_headers()
    do_POST = do_GET
    def log_message(self, *args):
        pass
server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), CountAPI)
threading.Thread(target=server.serve_forever, daemon=True).start()
api_url = f"http://127.0.0.1:{server.server_address[1]}"
mapped_root = root / "client_files"
db_path = root / "StashDDL-data" / "stashddl.db"
with sqlite3.connect(db_path) as db:
    db.execute("CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
    db.execute("INSERT INTO settings VALUES ('app', ?)", (json.dumps({
        "downloadRoot": "Downloads", "writeMetadata": False,
        "autoCheckUpdates": False, "mapLinkedAccounts": False,
        "syncSharedCreatorLinks": False, "scanCreatorLinks": False,
        "shareDownloadLoad": False, "checkAllOnStartup": False,
        "rememberLastPage": False, "paused": True,
        "disabledSites": ["kemono", "coomer", "cumst"],
        "baseUrls": {"pawchive": "http://127.0.0.1:9"},
        "hydrus": {"clients": [{"id": "qa-offline", "name": "QAHYDRUS", "url": api_url, "enabled": False, "storageRoots": [str(mapped_root)]}], "defaultClient": "qa-offline", "alwaysPush": False, "cleanUp": False, "checkAllClients": False},
        "boorus": {"lookup": False, "cacheFill": False,
                   "sites": {"rule34xyz": {"enabled": True}}}
    }),))
db.close()
env = dict(os.environ)
# Do not let the artifact-input variable affect portable path detection.
env.pop("APPIMAGE", None)
env.pop("APPDIR", None)
for proxy in ("http_proxy", "https_proxy", "all_proxy"):
    env[proxy] = env[proxy.upper()] = "http://127.0.0.1:1"
env.update(HOME=str(root / "home"), XDG_CACHE_HOME=str(root / "cache"),
           XDG_CONFIG_HOME=str(root / "config"), XDG_DATA_HOME=str(root / "data"),
           TMPDIR=str(root / "tmp"), NO_PROXY="localhost,127.0.0.1,::1",
           no_proxy="localhost,127.0.0.1,::1", APPIMAGE_EXTRACT_AND_RUN="1")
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
                db.execute("SELECT 1 FROM sqlite_master WHERE name='hydrus_disk_matches'").fetchone())
    except sqlite3.Error as err:
        if "locked" in str(err).casefold() or "busy" in str(err).casefold():
            return False
        raise RuntimeError(f"Fixture SQLite {sqlite3.sqlite_version} could not read migrated DB: {err}") from err


def wait_migration():
    deadline = time.monotonic() + 90
    while time.monotonic() < deadline:
        if migrated():
            return
        time.sleep(0.5)
    with sqlite3.connect(db_path, timeout=2) as db:
        print("Migration diagnostic: SQLite", sqlite3.sqlite_version,
              "user_version", db.execute("PRAGMA user_version").fetchone(),
              "Hydrus match table", db.execute("SELECT name FROM sqlite_master WHERE name='hydrus_disk_matches'").fetchall(),
              "Hydrus tables", db.execute("SELECT name FROM sqlite_master WHERE name LIKE 'hydrus_%'").fetchall(), flush=True)
    raise RuntimeError("Packaged app did not finish its database migration.")


def screenshot(name):
    path = evidence / f"{name}.png"
    subprocess.run(["import", "-window", "root", str(path)], check=True, timeout=10)
    # OCR the actual rendered client; preserve raw screenshot/text alongside results.
    ocr_path = evidence / f"{name}-ocr.png"
    subprocess.run(["convert", str(path), "-colorspace", "gray", "-contrast-stretch", "1%x1%",
                    "-negate", "-resize", "200%", str(ocr_path)], check=True, timeout=10)
    result = subprocess.run(["tesseract", str(ocr_path), "stdout", "--psm", "11", "tsv"],
                            check=True, text=True, capture_output=True, timeout=20)
    words = [r for r in csv.DictReader(io.StringIO(result.stdout), delimiter="\t") if r["text"].strip()]
    for w in words:
        for key in ("left", "top", "width", "height"):
            w[key] = str(int(w[key]) // 2)
    (evidence / f"{name}.txt").write_text(" ".join(r["text"] for r in words))
    return words


def has(words, needle):
    return any(needle.casefold() in w["text"].casefold() for w in words)


def click_word(w):
    x = int(w["left"]) + int(w["width"]) // 2
    y = int(w["top"]) + int(w["height"]) // 2
    subprocess.run(["xdotool", "mousemove", str(x), str(y), "click", "1"], check=True)


def wait_ui(name, pred):
    deadline = time.monotonic() + 70
    while time.monotonic() < deadline:
        words = screenshot(name)
        result = pred(words)
        if result:
            return result
        time.sleep(1)
    raise RuntimeError(f"Expected native UI state not found: {name}")



def word(words, text, x_min=0, x_max=9999, y_max=9999):
    return next((w for w in words if text.casefold() in w["text"].casefold()
                 and x_min <= int(w["left"]) < x_max and int(w["top"]) < y_max), None)


def phrase(words, tokens, x_min=0, x_max=9999):
    for i, w in enumerate(words):
        group = words[i:i + len(tokens)]
        if len(group) != len(tokens):
            continue
        if (x_min <= int(w["left"]) < x_max and
            all(a.casefold() in b["text"].casefold() for a, b in zip(tokens, group)) and
            max(int(g["top"]) for g in group) - min(int(g["top"]) for g in group) < 20):
            return w
    return None


def library_posts_tab(words):
    # The Downloaded header's Creators/Posts/Files tabs are on the same
    # horizontal row. Avoid the sidebar's separate vertically stacked Posts.
    for i in range(1, len(words) - 1):
        a, b, c = words[i-1:i+2]
        if (a["text"].casefold() == "creators" and b["text"].casefold() == "posts"
                and c["text"].casefold() == "files"
                and max(int(w["top"]) for w in (a,b,c)) - min(int(w["top"]) for w in (a,b,c)) < 16
                and int(a["left"]) < int(b["left"]) < int(c["left"])):
            return b
    return None


def scroll_down():
    subprocess.run(["xdotool", "mousemove", "1030", "650", "click", "--repeat", "4", "5"], check=True)


def find_match_button():
    deadline = time.monotonic() + 70
    for i in range(24):
        words = screenshot("hydrus-settings")
        target = phrase(words, ["Match", "mapped", "files"], 350)
        if target:
            return target
        if time.monotonic() > deadline:
            break
        scroll_down()
        time.sleep(0.7)
    raise RuntimeError("Match mapped files control was not rendered in Hydrus settings")


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def img(path, colour, label):
    subprocess.run(["convert", "-size", "720x420", "xc:" + colour,
                    "-font", "DejaVu-Sans", "-gravity", "center",
                    "-pointsize", "54", "-fill", "#111111", "-annotate",
                    "+0+0", label, str(path)], check=True)


def wait_evidence(sha):
    deadline = time.monotonic() + 40
    while time.monotonic() < deadline:
        with sqlite3.connect(db_path, timeout=2) as db:
            row = db.execute("SELECT suffix FROM hydrus_disk_matches WHERE client_id='qa-offline' AND sha256=?", (sha,)).fetchone()
            if row:
                assert row[0] == ".PNG", row
                return
        time.sleep(0.2)
    raise RuntimeError("Clicking Match mapped files did not record the expected offline filename evidence")


def fixture_post(sha, control_sha, mapped_path, control_path):
    # Use real bytes with real SHA-256 names, not invented hash assertions.
    files = [
        {"url": "http://127.0.0.1:9/control.png", "name": "control.png",
         "kind": "image", "sha256": control_sha, "size": control_path.stat().st_size,
         "width": 720, "height": 420},
        {"url": "http://127.0.0.1:9/mapped-only.png", "name": "mapped-only.png",
         "kind": "image", "sha256": sha, "size": mapped_path.stat().st_size,
         "width": 720, "height": 420},
    ]
    post = {"site": "pawchive", "service": "patreon", "creatorId": "qa1",
            "creatorName": "Offline Test Creator", "id": "qa-post", "title": "OFFLINEFIXTURE",
            "text": "Synthetic local-only fixture", "published": 1, "added": 1,
            "files": files, "tags": [], "isDetail": True}
    missing = root / "Downloads" / "mapped-only.png"
    with sqlite3.connect(db_path) as db:
        db.execute("INSERT INTO creators(site,service,id,name) VALUES('pawchive','patreon','qa1','Offline Test Creator')")
        db.execute("INSERT INTO posts(site,service,creator_id,id,title,published,has_detail,data,fetched_at) VALUES('pawchive','patreon','qa1','qa-post','OFFLINEFIXTURE',1,1,?,strftime('%s','now'))", (json.dumps(post),))
        for f, dest, gone in [(files[0], control_path, None), (files[1], missing, 1)]:
            db.execute("INSERT INTO library_files(site,service,creator_id,post_id,url,dest,name,sha256,size,completed_at,missing_at) VALUES('pawchive','patreon','qa1','qa-post',?,?,?,?,?,1,?)", (f["url"], str(dest), f["name"], f["sha256"], f["size"], gone))
        # Same mapped shard, no matching file. Not an API-confirmed absence.
        absent = sha[:3] + ("0" if sha[3] != "0" else "1") + "0" * 60
        assert len(absent) == 64 and absent != sha
        db.execute("INSERT INTO library_files(site,service,creator_id,post_id,url,dest,name,sha256,completed_at,missing_at) VALUES('pawchive','patreon','qa1','absent','http://127.0.0.1:9/absent.png',?,'absent.png',?,1,1)", (str(root / "Downloads" / "absent.png"), absent))
        db.execute("INSERT INTO library_posts(site,service,creator_id,post_id,file_count,updated_at) VALUES('pawchive','patreon','qa1','qa-post',2,1)")
        assert db.execute("SELECT COUNT(*) FROM hydrus_disk_matches").fetchone()[0] == 0
    return missing


def viewer_bar_text():
    path = evidence / "viewer.png"
    crop = evidence / "viewer-bar-ocr.png"
    subprocess.run(["convert", str(path), "-crop", "1440x300+0+600", "+repage",
                    "-colorspace", "gray", "-contrast-stretch", "1%x1%",
                    "-negate", "-resize", "300%", str(crop)], check=True, timeout=10)
    result = subprocess.run(["tesseract", str(crop), "stdout", "--psm", "11"],
                            check=True, text=True, capture_output=True, timeout=20)
    text = " ".join(result.stdout.split())
    (evidence / "viewer-bar.txt").write_text(text)
    return text


def assert_viewer_pixels(words):
    bar = viewer_bar_text().casefold()
    if not (word(words, "Open", 150) or "open" in bar):
        return False
    if not (word(words, "Prev") or word(words, "Next") or "prev" in bar or "next" in bar):
        return False
    path = evidence / "viewer.png"
    result = subprocess.run(["convert", str(path), "-format", "%c", "histogram:info:-"],
                            check=True, text=True, capture_output=True, timeout=20)
    # A large area of the exact fixture's green pixels must actually be visible;
    # UI labels alone cannot pass this playback assertion.
    count = 0
    import re
    for line in result.stdout.splitlines():
        match = re.search(r"#([0-9a-fA-F]{6})", line)
        if match:
            rgb = tuple(int(match.group(1)[i:i+2], 16) for i in (0,2,4))
            if all(abs(a-b) <= 8 for a,b in zip(rgb,(50,232,117))):
                count += int(line.strip().split(":", 1)[0])
    return count if count >= 20000 else False


try:
    launch("initial")
    wait_migration()
    stop()
    image = root / "mapped-temp.png"
    img(image, "#32e875", "MAPPEDMEDIA")
    sha = digest(image)
    shard = mapped_root / ("f" + sha[:2]) / sha[2]
    shard.mkdir(parents=True)
    mapped_path = shard / (sha + ".PNG")
    image.rename(mapped_path)
    control_path = root / "Downloads" / "control.png"
    img(control_path, "#d32171", "CONTROL")
    control_sha = digest(control_path)
    missing = fixture_post(sha, control_sha, mapped_path, control_path)
    launch("fixture")
    wait_migration()
    # The sidebar's saved client light opens Hydrus settings directly.
    click_word(wait_ui("home", lambda words: word(words, "QAHYDRUS", 0, 345)))
    wait_ui("hydrus-heading", lambda words: word(words, "Hydrus", 350))
    # Hydrus controls may sit below the fold; scroll the actual native view.
    click_word(find_match_button())
    wait_evidence(sha)
    matched_words = screenshot("matched")
    print("Rendered scan status:", " ".join(w["text"] for w in matched_words), flush=True)
    # The scan's toast can cover the button and OCR may miss its return.
    # The actual positive DB row plus captured toast and safety checks below
    # are the scan assertion; do not wait for an ephemeral UI locator.
    time.sleep(0.5)
    with sqlite3.connect(db_path) as db:
        hits = db.execute("SELECT sha256,suffix FROM hydrus_disk_matches WHERE client_id='qa-offline'").fetchall()
        assert hits == [(sha, ".PNG")], hits
        assert db.execute("SELECT COUNT(*) FROM hydrus_files").fetchone()[0] == 0
        assert db.execute("SELECT COUNT(*) FROM hydrus_sync").fetchone()[0] == 0
    assert api_requests == [], api_requests
    assert digest(mapped_path) == sha and digest(control_path) == control_sha and not missing.exists()
    result_scan = {"settings_match_action": "rendered and clicked, then completed",
                   "disk_matches": hits, "api_requests": 0,
                   "authoritative_membership_rows": 0, "sync_rows": 0, "media_unchanged": True}
    (evidence / "scan-result.json").write_text(json.dumps(result_scan, indent=2))
    print("PACKAGED SCAN PASSED", json.dumps(result_scan), flush=True)
    # Open the actual saved library post through the native sidebar and Posts
    # tab. The control file keeps the post discoverable in the library.
    click_word(wait_ui("downloaded-nav", lambda words: word(words, "Downloaded", 0, 345)))
    click_word(wait_ui("library-tabs", library_posts_tab))
    click_word(wait_ui("library-post", lambda words: word(words, "OFFLINEFIXTURE", 250)))
    # The earlier exact run rendered the fixture's unique image in this
    # real post. OCR of a tiny overlay badge is unreliable; click the actual
    # image text, then inspect the viewer's controls, pixels and badge.
    mapped_image = wait_ui("post", lambda words: word(words, "MAPPEDMEDIA", 200))
    print("PACKAGED MAPPED POST IMAGE RENDERED", flush=True)
    click_word(mapped_image)
    green_pixels = wait_ui("viewer", assert_viewer_pixels)
    print("PACKAGED MAPPED VIEWER PIXELS", green_pixels, flush=True)
    bar_text = viewer_bar_text()
    viewer_words = screenshot("viewer-label")
    label_visible = ("mapped" in bar_text.casefold() and "storage" in bar_text.casefold()) or bool(phrase(viewer_words, ["Mapped","storage"], 150))
    print("PACKAGED VIEWER BAR", bar_text, flush=True)
    assert label_visible, "Actual media viewer rendered fixture pixels but mapped-storage label was not OCR-confirmed"
    # The disabled profile's fake API receives no request, and no file was
    # restored, uploaded, removed or overwritten merely because of the scan.
    assert api_requests == [], api_requests
    assert digest(mapped_path) == sha and digest(control_path) == control_sha
    assert not missing.exists()
    with sqlite3.connect(db_path) as db:
        assert db.execute("SELECT COUNT(*) FROM hydrus_files").fetchone()[0] == 0
        assert db.execute("SELECT COUNT(*) FROM hydrus_sync").fetchone()[0] == 0
    result = {"match_action": "rendered and clicked", "mapped_storage_label": "rendered in viewer",
              "actual_playback_green_pixels": green_pixels, "sha256": sha, "api_requests": 0,
              "authoritative_membership_rows": 0, "sync_rows": 0, "media_unchanged": True}
    (evidence / "result.json").write_text(json.dumps(result, indent=2))
    print(json.dumps(result))
except Exception:
    for ui_text in sorted(evidence.glob('*.txt')):
        print(f'--- synthetic UI OCR: {ui_text.name} ---', ui_text.read_text(errors='replace')[:4000], flush=True)
    for log_path in sorted(evidence.glob('*.log')):
        print(f'--- disposable client log: {log_path.name} ---', flush=True)
        print(log_path.read_text(errors='replace')[-12000:], flush=True)
    raise
finally:
    stop()
    server.shutdown()
