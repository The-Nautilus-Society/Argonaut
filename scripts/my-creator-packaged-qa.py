#!/usr/bin/env python3
"""Nonpublishing packaged smoke test of My Creator using a disposable database."""
import base64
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

appimage = Path(sys.argv[1]).resolve()
evidence = Path(sys.argv[2]).resolve()
evidence.mkdir(parents=True, exist_ok=True)
root = Path(tempfile.mkdtemp(prefix="argonaut-230-qa-"))
app = root / "TheArgonaut.AppImage"
shutil.copyfile(appimage, app)
app.chmod(0o700)
(root / "portable").touch()
for folder in ("StashDDL-data", "home", "cache", "config", "data", "tmp", "Downloads"):
    (root / folder).mkdir()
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
        "boorus": {"lookup": False, "cacheFill": False,
                   "sites": {"rule34xyz": {"enabled": True}}}
    }),))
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
last_sqlite_error = None
print("Fixture SQLite version:", sqlite3.sqlite_version, flush=True)
assert sqlite3.sqlite_version_info >= (3, 45, 0), "Fixture requires JSONB and aggregate ORDER BY."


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
    global last_sqlite_error
    try:
        with sqlite3.connect(db_path, timeout=1) as db:
            return db.execute("PRAGMA user_version").fetchone()[0] > 0 and bool(
                db.execute("SELECT 1 FROM sqlite_master WHERE name='library_files_active_md5_nocase'").fetchone())
    except sqlite3.Error as error:
        last_sqlite_error = str(error)
        return False


def wait_migration():
    deadline = time.monotonic() + 90
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise RuntimeError(f"Packaged app exited early: {proc.returncode}")
        if migrated():
            return
        time.sleep(0.5)
    raise RuntimeError(f"Packaged app did not finish its database migration; fixture SQLite error: {last_sqlite_error!r}")


def screenshot(name):
    path = evidence / f"{name}.png"
    subprocess.run(["import", "-window", "root", str(path)], check=True, timeout=10)
    # OCR the actual rendered client; preserve raw screenshot/text alongside results.
    ocr_path = evidence / f"{name}-ocr.png"
    subprocess.run(["convert", str(path), "-colorspace", "Gray", "-negate", "-auto-level",
                    "-resize", "200%", str(ocr_path)], check=True, timeout=10)
    result = subprocess.run(["tesseract", str(ocr_path), "stdout", "--psm", "11", "tsv"],
                            check=True, text=True, capture_output=True, timeout=15)
    words = [r for r in csv.DictReader(io.StringIO(result.stdout), delimiter="\t") if r["text"].strip()]
    for word in words:
        for k in ("left", "top", "width", "height"):
            word[k] = str(int(word[k]) // 2)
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


def sidebar_creator(words):
    for i, w in enumerate(words[:-1]):
        n = words[i + 1]
        if (w["text"].casefold() == "my" and n["text"].casefold() == "creator"
                and int(w["left"]) < 320 and abs(int(w["top"]) - int(n["top"])) < 12):
            return w
    return None


def following_tab(words):
    return next((w for w in words if w["text"].casefold() == "following"
                 and int(w["left"]) > 180 and int(w["top"]) < 350), None)


try:
    launch("initial")
    wait_migration()
    stop()
    print("Initial actual client migration complete.", flush=True)
    # The app migrated the real schema. Remove only the new index, then seed
    # a preexisting-version database exactly as a Testing 588 client would.
    with sqlite3.connect(db_path) as db:
        db.executescript("""
            DROP INDEX library_files_active_md5_nocase;
            INSERT INTO creators(site,service,id,name)
            VALUES('pawchive','patreon','a','ALPHA QA FOLLOWED'),('pawchive','patreon','b','BETA QA DOWNLOADED');
            INSERT INTO subscriptions(site,service,creator_id,name,created_at,last_checked)
            VALUES('pawchive','patreon','a','ALPHA QA FOLLOWED',strftime('%s','now'),strftime('%s','now'));
            WITH RECURSIVE rows(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM rows WHERE n<100000)
            INSERT INTO library_files(site,service,creator_id,post_id,url,dest,name,md5,completed_at)
            SELECT 'pawchive','booru','unrelated','unrelated-'||n,'url-'||n,'dest-'||n,
                   'irrelevant.jpg',printf('%032x',n+1000),1 FROM rows;
            INSERT INTO library_files(site,service,creator_id,post_id,url,dest,name,md5,completed_at)
            VALUES('pawchive','patreon','b','downloaded','u-found','fixture.jpg','fixture.jpg','AbCdAbCdAbCdAbCdAbCdAbCdAbCdAbCd',1);
            INSERT INTO booru_creators(service,creator_id,booru,search,source,count,checked_at,indexed_at)
            VALUES('patreon','a','rule34xyz','fixture','user',1000,1,1);
            INSERT INTO booru_posts(booru,post_id,url,md5,fetched_at)
            VALUES('rule34xyz','1','p1','abcdabcdabcdabcdabcdabcdabcdabcd',1);
            WITH RECURSIVE rows(n) AS (SELECT 2 UNION ALL SELECT n+1 FROM rows WHERE n<1000)
            INSERT INTO booru_posts(booru,post_id,url,md5,fetched_at)
            SELECT 'rule34xyz',n,'p'||n,printf('%032x',n+1000000),1 FROM rows;
            INSERT INTO booru_creator_posts(service,creator_id,booru,post_id,seen_at)
            SELECT 'patreon','a',booru,post_id,1 FROM booru_posts;
        """)
        media = root / "Downloads" / "fixture.png"
        media.write_bytes(base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jR1sAAAAASUVORK5CYII="))
        db.execute("UPDATE library_files SET dest=?,name='fixture.png' WHERE url='u-found'", (str(media),))
    started = time.monotonic()
    launch("upgraded")
    wait_migration()
    migration_seconds = time.monotonic() - started
    print("Upgrade migration returned in", migration_seconds, "seconds", flush=True)
    click_word(wait_ui("sidebar", sidebar_creator))
    started = time.monotonic()
    wait_ui("all", lambda words: has(words, "ALPHA") and has(words, "BETA"))
    all_seconds = time.monotonic() - started
    click_word(wait_ui("all", following_tab))
    wait_ui("following", lambda words: has(words, "ALPHA") and not has(words, "BETA"))
    with sqlite3.connect(db_path) as db:
        assert db.execute("SELECT COUNT(*) FROM library_files").fetchone()[0] == 100001
        assert db.execute("SELECT md5 FROM library_files WHERE url='u-found'").fetchone()[0] == "AbCd" * 8
        plan = db.execute("EXPLAIN QUERY PLAN SELECT 1 FROM library_files WHERE md5=? COLLATE NOCASE AND missing_at IS NULL AND extracted_to IS NULL", ("abcd" * 8,)).fetchall()
        assert any("library_files_active_md5_nocase" in row[3] for row in plan)
    result = {"all": "ALPHA and BETA visible", "following": "ALPHA only",
              "migration_startup_seconds": migration_seconds, "all_ui_seconds": all_seconds,
              "library_rows": 100001, "index_plan": plan}
    (evidence / "result.json").write_text(json.dumps(result, indent=2))
    print(json.dumps(result))
except Exception:
    try:
        words = screenshot("failure")
        print("Rendered failure screen:", " ".join(w["text"] for w in words), flush=True)
    except Exception as e:
        print("Failure screenshot unavailable:", e, flush=True)
    print("Fixture DBs:", list(root.rglob("*.db")), flush=True)
    try:
        with sqlite3.connect(db_path, timeout=2) as db:
            print("DB version", db.execute("PRAGMA user_version").fetchone(), flush=True)
            print("Library indexes", db.execute("PRAGMA index_list(library_files)").fetchall(), flush=True)
    except sqlite3.Error as e:
        print("Fixture SQLite read failure:", str(e), flush=True)
    for logfile in evidence.glob("*.log"):
        print(f"=== {logfile.name} ===", logfile.read_text(errors="replace")[-12000:], flush=True)
    raise
finally:
    stop()
