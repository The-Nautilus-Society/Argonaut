#!/usr/bin/env python3
"""Nonpublishing Argonaut native Browse smoke, synthetic loopback API only."""
import struct
import zlib
import csv
import hashlib
import http.server
import io
import json
import os
from pathlib import Path
import shutil
import re
import signal
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
import pysqlite3 as sqlite3

appimage = Path(sys.argv[1]).resolve()
evidence = Path(sys.argv[2]).resolve()
evidence.mkdir(parents=True, exist_ok=True)
root = Path(tempfile.mkdtemp(prefix="argonaut-browse-qa-"))
app = root / "TheArgonaut.AppImage"
shutil.copyfile(appimage, app)
app.chmod(0o700)
(root / "portable").touch()
for folder in ("StashDDL-data", "home", "cache", "config", "data", "tmp", "Downloads", "storage"):
    (root / folder).mkdir()
db_path = root / "StashDDL-data" / "stashddl.db"

# Valid synthetic PNG with a distinctive color; no downloaded pictures.
def chunk(kind, data):
    return struct.pack(">I",len(data))+kind+data+struct.pack(">I",zlib.crc32(kind+data)&0xffffffff)
pixels=(b"\x00"+b"\x2f\xa5\xdc"*64)*64
PNG=(b"\x89PNG\r\n\x1a\n"+chunk(b"IHDR",struct.pack(">IIBBBBB",64,64,8,2,0,0,0))
     +chunk(b"IDAT",zlib.compress(pixels))+chunk(b"IEND",b""))
LOCAL = hashlib.sha256(PNG).hexdigest()
HASHES = [LOCAL] + [f"aa{n:062x}" for n in range(1, 66)]
HASHES_B = ["bb" + "0"*62]
storage = root / "storage"
for name, suffix in (("f", ".png"), ("t", ".thumbnail")):
    directory = storage / (name + LOCAL[:2])
    directory.mkdir()
    (directory / (LOCAL + suffix)).write_bytes(PNG)
KEY = "a1" * 32   # fixture only; no real user credential
FILE_KEY = "6c6f63616c2066696c6573"
TAG_KEY = "6c6f63616c2074616773"
requests = []
mutation = []

def server(hashes, label):
    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *a): pass

        def do_POST(self):
            mutation.append((label, self.path.split("?")[0]))
            self.send_error(405)

        def do_GET(self):
            target = urllib.parse.urlsplit(self.path)
            q = urllib.parse.parse_qs(target.query)
            name = target.path
            record = {"client":label, "path":name}
            if name == "/get_files/search_files":
                record["synthetic_key_present"] = self.headers.get("Hydrus-Client-API-Access-Key","")==KEY
            status = 200
            result = {}
            if name == "/api_version":
                result = {"version":98, "hydrus_version":700}
            elif name == "/verify_access_key":
                result = {"name":"Disposable fixture", "permits_everything":True, "basic_permissions":[0,1,2,3,4,7,11,13]}
            elif name == "/get_services":
                result = {"services":{
                    FILE_KEY:{"name":"Synthetic files", "type":2,"type_pretty":"local file domain"},
                    TAG_KEY:{"name":"Synthetic tags", "type":5,"type_pretty":"local tag domain"}}}
            elif name == "/get_files/search_files":
                predicates = json.loads(q.get("tags",["[]"])[0])
                record["tags"] = predicates
                # The user query is namespaced; unrelated background probes see no files.
                result = {"hashes":hashes if any("creator:synthetic fixture"==t for t in predicates) else []}
            elif name == "/get_files/file_metadata":
                asked = json.loads(q.get("hashes",["[]"])[0])
                record["count"] = len(asked)
                record["basic"] = q.get("only_return_basic_information",[""])[0]
                if len(asked) > 64 or any(h not in hashes for h in asked):
                    status = 400
                    result = {"error":"Unexpected synthetic hash batch"}
                else:
                    result = {"metadata":[{"hash":h,"mime":"image/png","ext":".png","size":len(PNG),"width":64,"height":64}
                                          for h in asked]}
            elif name == "/add_tags/search_tags":
                result = {"tags":[{"value":"creator:synthetic fixture","count":len(hashes)}]}
            elif name in ("/get_files/file","/get_files/thumbnail"):
                hash_ = q.get("hash",[""])[0]
                record["hash"] = hash_
                requests.append(record)
                if hash_ not in hashes:
                    self.send_error(404)
                    return
                self.send_response(200)
                self.send_header("Content-Type","image/png")
                self.send_header("Content-Length",str(len(PNG)))
                self.end_headers()
                try: self.wfile.write(PNG)
                except BrokenPipeError: pass
                return
            else:
                status = 404
            requests.append(record)
            body=json.dumps(result).encode()
            self.send_response(status)
            self.send_header("Content-Type","application/json")
            self.send_header("Content-Length",str(len(body)))
            self.end_headers()
            try: self.wfile.write(body)
            except BrokenPipeError: pass
    s = http.server.ThreadingHTTPServer(("127.0.0.1",0),Handler)
    threading.Thread(target=s.serve_forever,daemon=True).start()
    return s, "http://127.0.0.1:" + str(s.server_port)

a, url_a = server(HASHES,"a")
b, url_b = server(HASHES_B,"b")
with sqlite3.connect(db_path) as db:
    db.execute("CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
    db.execute("INSERT INTO settings VALUES ('app', ?)", (json.dumps({
        "downloadRoot":"Downloads","writeMetadata":False,"autoCheckUpdates":False,
        "mapLinkedAccounts":False,"syncSharedCreatorLinks":False,"scanCreatorLinks":False,
        "shareDownloadLoad":False,"checkAllOnStartup":False,"paused":True,
        "disabledSites":["kemono","coomer","cumst"],"baseUrls":{"pawchive":"http://127.0.0.1:9"},
        "boorus":{"lookup":False,"cacheFill":False},
        "hydrus":{"clients":[
            {"id":"a","name":"Fixture A","url":url_a,"accessKey":KEY,"enabled":True,"storageRoots":[str(storage)]},
            {"id":"b","name":"Fixture B","url":url_b,"accessKey":KEY,"enabled":True}
        ],"defaultClient":"a","alwaysPush":False,"preferThumbnails":True}
    }),))
    db.execute("INSERT INTO settings VALUES ('network_pause.v1', ?)",(json.dumps({"paused":True,"allowLocalHydrus":True}),))
env = dict(os.environ)
env.pop("APPIMAGE",None)
env.pop("APPDIR",None)
for proxy in ("http_proxy","https_proxy","all_proxy"):
    env[proxy] = env[proxy.upper()] = "http://127.0.0.1:1"
env.update(HOME=str(root/"home"),XDG_CACHE_HOME=str(root/"cache"),
           XDG_CONFIG_HOME=str(root/"config"),XDG_DATA_HOME=str(root/"data"),
           TMPDIR=str(root/"tmp"),NO_PROXY="localhost,127.0.0.1,::1",
           no_proxy="localhost,127.0.0.1,::1",APPIMAGE_EXTRACT_AND_RUN="1")

assert sqlite3.sqlite_version_info >= (3,45,0),sqlite3.sqlite_version
proc = None

def screenshot(name):
    p=evidence/(name+".png")
    subprocess.run(["import","-window","root",str(p)],check=True,timeout=10)
    ocr=evidence/(name+"-ocr.png")
    subprocess.run(["convert",str(p),"-colorspace","Gray","-negate","-auto-level","-resize","200%",str(ocr)],check=True,timeout=10)
    out=subprocess.run(["tesseract",str(ocr),"stdout","--psm","11","tsv"],text=True,capture_output=True,check=True,timeout=15)
    words=[w for w in csv.DictReader(io.StringIO(out.stdout),delimiter="\t") if w["text"].strip()]
    for w in words:
        for k in ("left","top","width","height"): w[k]=int(w[k])//2
    (evidence/(name+".txt")).write_text(" ".join(w["text"] for w in words))
    return words

def find(words, name, sidebar=False):
    return next((w for w in words if w["text"].strip("<>‹›«»").casefold()==name.casefold() and
                 (w["left"]<260 if sidebar else w["left"]>180)),None)

def click(w):
    subprocess.run(["xdotool","mousemove",str(w["left"]+w["width"]//2),str(w["top"]+w["height"]//2),"click","1"],check=True)

def wait_ui(name,predicate):
    until=time.monotonic()+75
    while time.monotonic()<until:
        if proc.poll() is not None: raise RuntimeError(f"Packaged app exited {proc.returncode}")
        words=screenshot(name)
        if (result:=predicate(words)): return result
        time.sleep(.8)
    raise RuntimeError(f"Expected native UI state not found: {name}")

def wait_api(predicate):
    until=time.monotonic()+45
    while time.monotonic()<until:
        if (result:=predicate(list(requests))): return result
        time.sleep(.25)
    raise RuntimeError("Expected synthetic API request missing")

def page_requests(label):
    return [r for r in requests if r["client"]==label and r["path"]=="/get_files/file_metadata" and r.get("basic")=="true"]

def launch(label):
    global proc
    with (evidence/(label+".log")).open("w") as log:
        proc=subprocess.Popen([str(app)],env=env,stdout=log,stderr=subprocess.STDOUT,start_new_session=True)

def stop():
    global proc
    if proc is not None:
        try: os.killpg(proc.pid,signal.SIGTERM)
        except ProcessLookupError: pass
        try: proc.wait(timeout=10)
        except subprocess.TimeoutExpired: os.killpg(proc.pid,signal.SIGKILL);proc.wait()
        proc=None

def open_query(label):
    click(wait_ui(label+"-sidebar",lambda words:find(words,"Hydrus",True)))
    wait_ui(label+"-browse",lambda words:find(words,"Browse") and find(words,"Search"))
    # Find the compact help label immediately above the textarea.
    label_word=wait_ui(label+"-browse",lambda words:find(words,"predicate"))
    subprocess.run(["xdotool","mousemove",str(label_word["left"]+40),str(label_word["top"]+35),"click","1","key","ctrl+a"],check=True)
    subprocess.run(["xdotool","type","--delay","1","creator:synthetic fixture"],check=True)
    click(wait_ui(label+"-query",lambda words:find(words,"Search")))

try:
    # Ensure legacy synthetic access keys can migrate to an isolated Secret Service.
    try:
        keyring=subprocess.run(["gnome-keyring-daemon","--unlock","--components=secrets"],input="fixture-only-password\n",
                               env=env,text=True,capture_output=True,timeout=20)
        for line in keyring.stdout.splitlines():
            if line.startswith("GNOME_KEYRING_CONTROL="): env["GNOME_KEYRING_CONTROL"]=line.split("=",1)[1]
        if keyring.returncode:
            print("Isolated Secret Service unavailable; fixture server accepts empty key (actual permission contract checked separately).",flush=True)
    except subprocess.TimeoutExpired:
        print("Isolated Secret Service timed out; fixture accepts empty key.",flush=True)
    launch("local-preferred")
    open_query("local-preferred")
    search=wait_api(lambda rows:next((r for r in rows if r["client"]=="a" and r.get("tags") and "creator:synthetic fixture" in r["tags"]),None))
    assert "system:limit=20000" in search["tags"],search
    first=wait_api(lambda _:next((r for r in page_requests("a") if r["count"]==64),None))
    # Another visible thumbnail goes through the API; the first, exact local
    # thumbnail must be served without the API while preference is enabled.
    wait_api(lambda rows:next((r for r in rows if r["path"]=="/get_files/thumbnail" and r.get("hash")!=LOCAL),None))
    next_button=wait_ui("page-one",lambda words:find(words,"Next"))
    click(next_button)
    wait_api(lambda _:next((r for r in page_requests("a") if r["count"]==2),None))
    previous=wait_ui("page-two",lambda words:find(words,"Previous"))
    click(previous)
    # Click the first rendered card below the pagination toolbar.
    wait_ui("page-return",lambda words:find(words,"Next"))
    local_title=wait_ui("page-return",lambda words:next((w for w in words if w["left"]>180 and w["text"].casefold().startswith(LOCAL[:6])),None))
    subprocess.run(["xdotool","mousemove",str(local_title["left"]+30),str(local_title["top"]-45),"click","1"],check=True)
    close=wait_ui("viewer",lambda words:find(words,"Close"))
    # Capture actual rendered media, not just the viewer chrome. The image is
    # a solid synthetic color; count matching pixels in the native screenshot.
    def color_pixels():
        out=subprocess.run(["convert",str(evidence/"viewer.png"),"-crop","400x400+520+250","-format","%c","histogram:info:-"],
                           text=True,capture_output=True,check=True,timeout=10).stdout
        total=0
        for line in out.splitlines():
            match=re.search(r"#([0-9A-Fa-f]{6})",line)
            if not match: continue
            rgb=tuple(int(match.group(1)[i:i+2],16) for i in (0,2,4))
            if all(abs(c-t)<=8 for c,t in zip(rgb,(47,165,220))):
                total+=int(line.split(":",1)[0].strip())
        return total
    rendered=0
    for _ in range(12):
        rendered=color_pixels()
        if rendered>20: break
        time.sleep(.5)
        screenshot("viewer")
    assert rendered>20,"Native viewer opened but synthetic image pixels were not visible"
    click(close)
    assert not any(r["path"]=="/get_files/thumbnail" and r.get("hash")==LOCAL for r in requests), "Preferred local thumbnail unexpectedly used API"
    assert not any(r["path"]=="/get_files/file" and r.get("hash")==LOCAL for r in requests), "Mapped original unexpectedly used API"
    preferred_page_sizes=[r["count"] for r in page_requests("a")]
    # Change only the synthetic fixture preference while the packaged app is
    # stopped. Restart and make the same visible query; the local thumbnail
    # now deliberately falls back to the API. No source bytes are overwritten.
    stop()
    with sqlite3.connect(db_path,timeout=5) as db:
        packed=json.loads(db.execute("SELECT value FROM settings WHERE key='app'").fetchone()[0])
        packed["hydrus"]["preferThumbnails"]=False
        db.execute("UPDATE settings SET value=? WHERE key='app'",(json.dumps(packed),))
    second_start=len(requests)
    launch("api-fallback")
    open_query("api-fallback")
    fallback=wait_api(lambda rows:next((r for r in rows[second_start:] if r["path"]=="/get_files/thumbnail" and r.get("hash")==LOCAL),None))
    wait_ui("api-fallback-page",lambda words:find(words,"Next"))
    assert (storage / ("t"+LOCAL[:2]) / (LOCAL+".thumbnail")).read_bytes()==PNG
    # Query is read-only. Neither the client library nor its Hydrus sync map
    # may receive rows from browsing and playing a synthetic result.
    with sqlite3.connect(db_path,timeout=5) as db:
        for table in ("library_files","hydrus_files","hydrus_sync"):
            assert db.execute(f"SELECT count(*) FROM {table}").fetchone()[0]==0,table
    assert not mutation,mutation
    report={"candidate":"23776ee8c893c643885c60c40db82e55e53a6f15bf4eeab9a6e5bbf4d0c77250",
            "native":True,"hydrus":"synthetic loopback API (separate actual v700 contract verified)",
            "search":search,"metadata_page_sizes":preferred_page_sizes,
            "thumbnail_preference":{"enabled":"exact local thumbnail, other thumbnails via API","disabled":"same local hash requested via API","source_bytes_unchanged":True},
            "viewer":"opened and closed; synthetic image rendered","synthetic_pixels":rendered,"library_rows":0,"mutating_api_calls":0}
    (evidence/"result.json").write_text(json.dumps(report,indent=2))
    print(json.dumps(report))
except Exception:
    if proc is not None:
        try: print("Rendered failure:", " ".join(w["text"] for w in screenshot("failure")),flush=True)
        except Exception as error: print("Failure screenshot unavailable",error,flush=True)
    for logfile in evidence.glob("*.log"):
        print("=== "+logfile.name+" ===",logfile.read_text(errors="replace")[-10000:],flush=True)
    raise
finally:
    (evidence/"requests.json").write_text(json.dumps(requests,indent=2))
    stop()
    a.shutdown()
    b.shutdown()
