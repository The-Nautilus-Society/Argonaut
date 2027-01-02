#!/usr/bin/env python3
"""Generate display-only Hydrus v700 URLClass v15 presets (no parsers or credentials).

Usage: python scripts/generate-hydrus-url-classes.py [--check]
Optional independent verification with upstream Hydrus installed:
  PYTHONPATH=/path/to/hydrus python scripts/generate-hydrus-url-classes.py --verify-hydrus
"""
import argparse
import hashlib
import io
import itertools
import json
import re
import struct
import zipfile
import zlib
from pathlib import Path
from urllib.parse import parse_qsl, urlsplit

ROOT = Path(__file__).resolve().parent.parent / "src-tauri/resources"
STEM = "argonaut-hydrus-url-classes"
POST, FILE, GALLERY, UNKNOWN = 0, 2, 3, 5
ID = r"[A-Za-z0-9_-]+"
SEG = r"[^/?#]+"
HEX = r"[0-9a-fA-F]+"
UUID = r"[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}"
SITE = r"(?:kemono|coomer|cumst|pawchive)"
DOMAINS = {
    "Kemono": ("kemono.cr", ("kemono.su", "kemono.party"),
               "patreon|fanbox|fantia|afdian|boosty|dlsite|gumroad|subscribestar|discord", "patreon"),
    "Coomer": ("coomer.st", ("coomer.su", "coomer.party"),
               "onlyfans|fansly|candfans", "onlyfans"),
    "Pawchive": ("pawchive.pw", ("pawchive.st",),
                 "patreon|fanbox|subscribestar", "patreon"),
    "Cum.st": ("cum.st", (), "onlyfans|fansly|patreon", "patreon"),
}

# Cross-check actual registered variants. A new supported provider must
# define an exact, safe display route (or document why none can be exported).
SITE_VARIANTS = {"Kemono":"Kemono", "Coomer":"Coomer", "Cumst":"Cum.st", "Pawchive":"Pawchive"}
EXTERNAL_VARIANTS = {
    "Mega":"MEGA", "GoogleDrive":"Google Drive", "Catbox":"Catbox", "Pixeldrain":"Pixeldrain",
    "Dropbox":"Dropbox", "Redgifs":"RedGifs", "Gofile":"Gofile", "Filen":"Filen",
    "Mediafire":"MediaFire", "Bunkr":"Bunkr", "Krakenfiles":"KrakenFiles", "Workupload":"Workupload",
    "FilesFm":"Files.fm", "OneDrive":"OneDrive", "CatboxCloud":"Catbox Cloud",
    "Webmshare":"Webmshare", "Pixhost":"Pixhost", "Pornhub":"Pornhub",
    "Patreon":None,  # Signed file CDN URLs are explicitly excluded from associations.
}

def check_source_coverage(classes):
    names = [o[1] for _,o in classes]
    def variants(file, enum):
        text = (ROOT.parent / "src" / file).read_text()
        match = re.search(r"pub const ALL:\s*\["+enum+r";\s*\d+\]\s*=\s*\[(.*?)\];",text,re.S)
        if not match:
            raise ValueError("Could not find "+enum+"::ALL")
        return set(re.findall(enum+r"::(\w+)", match[1]))
    assert variants("sites/mod.rs","SiteId")==set(SITE_VARIANTS), "Update mirror URL-class definitions"
    assert variants("external.rs","Host")==set(EXTERNAL_VARIANTS), "Update external URL-class definitions"
    for name in SITE_VARIANTS.values():
        assert name in DOMAINS and f"{name} creator" in names and f"{name} post" in names
    for name in EXTERNAL_VARIANTS.values():
        if name is not None:
            assert any(n.startswith(name+" ") for n in names), f"Missing {name}"

def serial_list(objects):
    return [26, 3, [[2, obj] for obj in objects]]

def match(example, pattern=None):
    return [51, 1, [0 if pattern is None else 2, example if pattern is None else "^(?:" + pattern + ")$", None, None, example]]

def query_param(key, value, pattern=r"[^&#]+"):
    # No defaults or ephemeral parameters: don't invent or strip values.
    return [127, 3, [key, match(value, pattern), False, None, [84, 1, serial_list([])]]]

def url_class(name, example, patterns=(), *, aliases=(), domain_regexes=(), subdomains=False, kind=UNKNOWN, multi=True, query_patterns=None, display=None):
    u = urlsplit(example)
    # Hydrus represents the root path as one empty path component.
    components = u.path.removeprefix("/").split("/")
    if len(components) != len(patterns):
        raise ValueError((name, components, patterns))
    key = hashlib.sha256(("argonaut-display-url-class-v1:" + name).encode()).hexdigest()
    domains = [] if domain_regexes else [u.netloc, *aliases]
    # Keep the matched netloc, exact path length, query keys and fragment.
    # Strict query matching leaves unknown/signed URLs alone rather than stripping parameters.
    display_name = display or ("Argonaut " + name.removeprefix("Local ") if name.startswith("Local ") else name.removeprefix("Booru "))
    return [50, display_name, 15, [
        key, kind, u.scheme, [139, 1, [sorted(set(domains)), list(domain_regexes), subdomains, True]],
        [False, True, True, False, multi, False, True],
        [[match(part, pattern), None] for part, pattern in zip(components, patterns)],
        serial_list([query_param(k, v, (query_patterns or {}).get(k,r"[^&#]+")) for k, v in parse_qsl(u.query, keep_blank_values=True)]),
        False, [51, 1, [3, "", None, None, "example string"]],
        [], [55, 2, [[], example]], 0, [55, 2, [[], example]], None, None, 1, example,
    ]]

def definitions():
    classes = []
    # The internal name is a stable identifier. Use display= for a naming
    # change, never rename the identifier or exported filename.
    def add(name, *args, **kwargs):
        slug = re.sub(r"[^a-z0-9]+", "-", name.lower()).strip("-")
        classes.append((slug, url_class(name, *args, **kwargs)))
    # Mirror routes from sites/mod.rs, core.rs::post_url and lib/site.tsx.
    for name, (host, aliases, services, service) in DOMAINS.items():
        service_re = "(?:" + services + ")"
        if name == "Cum.st":
            base = f"https://{host}/creators/{service}/0"
            path = (None, service_re, ID)
        else:
            base = f"https://{host}/{service}/user/0"
            path = (service_re, None, ID)
        add(f"{name} creator", base, path, aliases=aliases, kind=GALLERY)
        add(f"{name} post", base + "/post/0", (*path, None, ID), aliases=aliases, kind=POST)
        if name == "Cum.st":
            add("Cum.st DM (local display)", base + "/dm/00000000-0000-0000-0000-000000000000", (*path, None, UUID), kind=POST)
    for route, path, extra, kind in [
        ("creator", (SITE, ID, ID), "", GALLERY),
        ("post", (SITE, ID, ID, ID), "/0", POST),
    ]:
        suffix = f"{route}/kemono/patreon/0{extra}"
        add(f"Local {route} URI", f"argonaut://{suffix}", path, kind=kind)
        add(f"Local {route} HTTP shortcut", f"http://127.0.0.1:47264/open/{suffix}", (None, None, *path), kind=kind)
    # Native media routes are FILE type, so Hydrus leaves them hidden by
    # default (only newly added POST classes are displayed).
    sha = "0"*64
    for name, (host, aliases, _, _) in DOMAINS.items():
        if name == "Cum.st":
            add(f"{name} file", f"https://cdn.{host}/media/{sha}/original.png", (None,r"[0-9a-fA-F]{64}",SEG), kind=FILE, multi=False)
        else:
            digits = r"[0-9]+" if name == "Pawchive" else r"[0-9a-fA-F]{2}"
            a,b = ("0","0") if name == "Pawchive" else ("00","00")
            for query in ("", "?f=fixture.png"):
                add(f"{name} file" + (" with filename" if query else ""), f"https://{host}/data/{a}/{b}/{sha}.png{query}",
                    (None,digits,digits,r"[0-9a-fA-F]{64}\.[A-Za-z0-9]+"), aliases=aliases, subdomains=True, kind=FILE, multi=False)
    # Booru post classes use the source catalog, not guessed per-site
    # patterns. Boorus have tag searches, not a universal creator profile.
    catalog = json.loads((ROOT.parent / "data/boorus.json").read_text())
    for board in catalog["boorus"]:
        template = catalog["families"][board["family"]]["postUrl"]
        example = template.replace("{host}",board["host"]).replace("{base}",board.get("api","https://"+board["host"])).replace("{id}","0")
        parsed = urlsplit(example)
        template_path = urlsplit(template.replace("{base}","https://example.invalid").replace("{host}","example.invalid")).path
        spec = tuple(r"\d+" if part == "{id}" else None for part in template_path.removeprefix("/").split("/"))
        # ID is the only varying query value in the catalog's post routes.
        fixed = {k: r"\d+" if v == "0" and k == "id" else re.escape(v) for k,v in parse_qsl(parsed.query)}
        add("Booru "+board["label"]+" post",example,spec,aliases=tuple(board.get("otherHosts",[])),kind=POST,multi=False,query_patterns=fixed)
    add("Booru.org board post", "https://booru.org/fixture/index.php?page=post&s=view&id=0", (ID,None),
        kind=POST,multi=False,query_patterns={"page":"post","s":"view","id":r"\d+"})
    # Direct/share page routes from external.rs, filehosts.rs and filen.rs.
    # Do not create a catch-all class for an entire domain or pass real tokens.
    for route in ("file", "folder"):
        add(f"MEGA {route}", f"https://mega.nz/{route}/EXAMPLE0#synthetic-placeholder", (None, r"[A-Za-z0-9_-]{8}"), aliases=("mega.co.nz", "mega.io"), multi=route=="folder")
    for label, path, spec in [
        ("file", "file/d/ExampleFixtureId", (None,None,ID)),
        ("file view", "file/d/ExampleFixtureId/view", (None,None,ID,None)),
        ("folder", "drive/folders/ExampleFixtureId", (None,None,ID)),
    ]:
        base = "https://drive.google.com/" + path
        add(f"Google Drive {label}", base, spec)
        add(f"Google Drive {label} with resource key", base + "?resourcekey=synthetic-placeholder", spec)
    for route in ("open", "uc"):
        add(f"Google Drive {route} by ID", f"https://drive.google.com/{route}?id=ExampleFixtureId", (None,), aliases=("docs.google.com", "drive.usercontent.google.com"))
    add("Catbox file", "https://files.catbox.moe/fixture.png", (r"[^/]+\.[A-Za-z0-9]{1,10}",), aliases=("litter.catbox.moe",), kind=FILE, multi=False)
    for route in ("u", "l", "api/file", "api/list"):
        spec = (None,)*len(route.split("/")) + (ID,)
        add(f"Pixeldrain {route.replace('/', ' ')}", f"https://pixeldrain.com/{route}/ExampleID", spec, aliases=("pixeldrain.net",), kind=FILE if route=="api/file" else UNKNOWN, multi=route in ("l","api/list"))
    # Common Dropbox share forms, with exact parameter sets. Preserve keys.
    for label, path, spec in [
        ("legacy file", "s/ExampleID/fixture.png", (None,ID,SEG)),
        ("file", "scl/fi/ExampleID/fixture.png", (None,None,ID,SEG)),
        ("folder", "scl/fo/ExampleID/fixture-folder", (None,None,ID,SEG)),
        ("legacy folder", "sh/ExampleID/ExampleFolder", (None,ID,SEG)),
    ]:
        base = "https://www.dropbox.com/" + path
        for params in ("", "dl=0", "raw=1", "rlkey=synthetic-placeholder", "rlkey=synthetic-placeholder&dl=0", "rlkey=synthetic-placeholder&st=fixture&dl=0"):
            label_params = " (" + ", ".join(k for k,_ in parse_qsl(params)) + ")" if params else ""
            add("Dropbox " + label + label_params, base + ("?" + params if params else ""), spec, aliases=("dropbox.com","dl.dropboxusercontent.com"))
    add("RedGifs watch", "https://www.redgifs.com/watch/ExampleFixture", (None,ID), aliases=("redgifs.com",), multi=False)
    add("Gofile share", "https://gofile.io/d/ExampleID", (None,ID))
    # Filen's classic path shares can be matched safely; the fragment-only
    # canonical route also matches the site's bare root, so don't add a broad class.
    for route in ("f", "d"):
        add(f"Filen path share {route}", f"https://app.filen.io/{route}/00000000-0000-0000-0000-000000000000#synthetic-placeholder", (None,UUID), aliases=("filen.io","drive.filen.io"))
    for route in ("file", "folder"):
        add(f"MediaFire {route}", f"https://www.mediafire.com/{route}/exampleid", (None,ID), aliases=("mediafire.com",))
    for route in ("a", "f"):
        add(f"Bunkr {route}", f"https://bunkr.cr/{route}/ExampleID", (None,ID), domain_regexes=(r"(?:bunkr|bunkrr)\.[a-zA-Z]{2,12}",))
    add("KrakenFiles file", "https://krakenfiles.com/view/exampleid/file.html", (None,ID,None), multi=False)
    for route in ("file", "archive"):
        add(f"Workupload {route}", f"https://workupload.com/{route}/ExampleID", (None,ID), aliases=("en.workupload.com",))
    for route in ("u", "f"):
        add(f"Files.fm {route}", f"https://files.fm/{route}/exampleid", (None,ID))
    for params in ("", "e=fixture"):
        add("OneDrive short share" + (" (e)" if params else ""), "https://1drv.ms/f/s!ExampleFixture"+("?" + params if params else ""), (r"[fuiwbpst]",SEG))
    for route, params in [("", "redeem=ExampleFixture&id=ExampleID"), ("", "id=ExampleID"), ("redir", "resid=ExampleID&authkey=synthetic-placeholder")]:
        add("OneDrive " + (route or "share") + " (" + ", ".join(k for k,_ in parse_qsl(params)) + ")", f"https://onedrive.live.com/{route}?{params}", (None,))
    add("Catbox Cloud pack", "https://fixture.catbox.cloud/view?aid=exampleid", (None,), domain_regexes=(r"(?:[a-zA-Z0-9-]+\.)+catbox\.cloud",))
    add("Webmshare page", "https://webmshare.com/EX4mp", (r"[A-Za-z0-9]{4,12}",), multi=False)
    add("Webmshare direct", "https://s1.webmshare.com/EX4mp.webm", (r"[A-Za-z0-9]{4,12}\.webm",), kind=FILE, multi=False)
    add("Pixhost gallery", "https://pixhost.to/gallery/ExampleID", (None,ID), subdomains=True)
    add("Pixhost image page", "https://pixhost.to/show/123/fixture.png", (None,r"\d+",SEG), subdomains=True, multi=False)
    for route in ("images","thumbs"):
        add("Pixhost " + route, f"https://img1.pixhost.to/{route}/123/fixture.png", (None,r"\d+",SEG), domain_regexes=(r"(?:[a-zA-Z0-9-]+\.)*pixhost\.to",), kind=FILE, multi=False)
    add("Pornhub video page", "https://www.pornhub.com/view_video.php?viewkey=synthetic-fixture", (None,), aliases=("pornhub.com",), multi=False)
    # Patreon file-CDN URLs are signed, expiring and intentionally not associated by Argonaut.
    names = [o[1] for _,o in classes]
    if len(names) != len(set(names)) or len(classes)!=len({slug for slug,_ in classes}):
        raise ValueError("Duplicate class name or stable filename")
    return classes

def js(obj):
    return json.dumps(obj, ensure_ascii=False, separators=(",", ":")) + "\n"

GLYPHS = {
    "A":("01110","10001","10001","11111","10001","10001","10001"),
    "R":("11110","10001","10001","11110","10100","10010","10001"),
    "G":("01110","10001","10000","10111","10001","10001","01110"),
    "O":("01110","10001","10001","10001","10001","10001","01110"),
    "N":("10001","11001","10101","10011","10001","10001","10001"),
    "U":("10001","10001","10001","10001","10001","10001","01110"),
    "T":("11111","00100","00100","00100","00100","00100","00100"),
    "L":("10000","10000","10000","10000","10000","10000","11111"),
    "C":("01111","10000","10000","10000","10000","10000","01111"),
    "S":("01111","10000","10000","01110","00001","00001","11110"),
    "E":("11111","10000","10000","11110","10000","10000","11111"),
    " ":("00000",)*7,
}

def png_chunk(kind, data):
    return struct.pack(">I",len(data))+kind+data+struct.pack(">I",zlib.crc32(kind+data)&0xffffffff)

def encoded_png(text):
    # Native Hydrus monochrome carrier: 2-byte header height, then 4-byte
    # compressed payload length followed by zlib JSON; no custom steganography.
    w, top = 512, 50
    header = bytearray([255])*(w*top)
    title, scale = "ARGONAUT URL CLASSES",3
    left = (w-len(title)*6*scale)//2
    for i, letter in enumerate(title):
        for y,row in enumerate(GLYPHS[letter]):
            for x,bit in enumerate(row):
                if bit == "1":
                    for dy in range(scale):
                        start=(14+y*scale+dy)*w+left+i*6*scale+x*scale
                        header[start:start+scale]=b"\0"*scale
    header[0:2]=struct.pack(">H",top)
    payload=zlib.compress(text.encode(),9)
    body=struct.pack(">I",len(payload))+payload
    body+=b"\0"*((-len(body))%w)
    pixels=bytes(header)+body
    height=len(pixels)//w
    rows=b"".join(b"\0"+pixels[i:i+w] for i in range(0,len(pixels),w))
    return b"\x89PNG\r\n\x1a\n"+png_chunk(b"IHDR",struct.pack(">IIBBBBB",w,height,8,0,0,0,0))+png_chunk(b"IDAT",zlib.compress(rows,9))+png_chunk(b"IEND",b"")

def outputs(classes):
    combined=js(serial_list([obj for _,obj in classes]))
    mirror=js(serial_list([obj for _,obj in classes[:13]]))
    png=encoded_png(combined)
    archive=io.BytesIO()
    with zipfile.ZipFile(archive,"w",compression=zipfile.ZIP_DEFLATED,compresslevel=9) as z:
        def put(name,content):
            item=zipfile.ZipInfo(name,date_time=(1980,1,1,0,0,0))
            item.create_system=3
            item.external_attr=0o100644<<16
            item.compress_type=zipfile.ZIP_DEFLATED
            z.writestr(item,content)
        put(STEM+".json",combined)
        put(STEM+".png",png)
        put(STEM+"-mirrors-only.json",mirror)
        for slug,c in classes:
            put("individual/"+slug+".json",json.dumps(c,ensure_ascii=False,indent=2)+"\n")
        put("README.txt", "Hydrus v700 display URL classes only.\nImport JSON or PNG: Network > Downloader components > Manage URL classes > Import.\nThen enable the desired classes in Network > Downloaders > Manage downloader and URL display > Media viewer URLs.\nUse mirrors-only if you already have downloaders for external hosts; unmatched URL display handles unrecognised variants. No parsers, no credentials.\n")
    return {STEM+".json":combined.encode(),STEM+".png":png,STEM+".zip":archive.getvalue()}

def verify_hydrus(classes, data):
    from types import SimpleNamespace
    from hydrus.client import ClientGlobals as CG
    from hydrus.client.networking import ClientNetworkingURLClass
    from hydrus.core import HydrusSerialisable as H
    CG.client_controller=SimpleNamespace(new_options=SimpleNamespace(GetBoolean=lambda _:False))
    context=H.DeserialisationContext(False,{H.SERIALISABLE_TYPE_LIST,H.SERIALISABLE_TYPE_URL_CLASS})
    parsed=H.CreateFromString(data[STEM+".json"].decode(), context)
    assert len(parsed)==len(classes)
    for (_,c),obj in zip(classes,parsed):
        example=c[3][-1]
        assert obj.Matches(example), c[1]
        assert obj.Normalise(example)==example, (c[1],example,obj.Normalise(example))
        assert not obj.Matches(example.split("#")[0]+("&" if "?" in example else "?")+"unexpected=fixture"), c[1]
        u=urlsplit(example)
        spoof=example.replace(u.netloc,u.netloc+".example.invalid",1)
        assert not obj.Matches(spoof), c[1]
    # Ensure individually exported class JSON is valid too.
    with zipfile.ZipFile(io.BytesIO(data[STEM+".zip"])) as z:
        files=[n for n in z.namelist() if n.startswith("individual/")]
        assert len(files)==len(classes)
        for f in files:
            obj=H.CreateFromString(z.read(f).decode(),context)
            assert obj.Matches(obj.GetExampleURL())
    from hydrus.client import ClientSerialisable
    from hydrus.core import HydrusCompression
    import cv2
    import numpy
    carrier = cv2.imdecode(numpy.frombuffer(data[STEM+".png"],dtype=numpy.uint8),cv2.IMREAD_UNCHANGED)
    payload = ClientSerialisable.LoadFromNumPyImage(carrier)
    assert HydrusCompression.DecompressBytesToString(payload)==data[STEM+".json"].decode()
    print(f"Hydrus native v700: {len(parsed)} classes deserialized, matched and normalized; strict query/host checks passed.")

def main():
    p=argparse.ArgumentParser()
    p.add_argument("--check",action="store_true",help="Fail if checked-in package differs from output")
    p.add_argument("--verify-hydrus",action="store_true")
    args=p.parse_args()
    classes=definitions();check_source_coverage(classes);data=outputs(classes)
    if args.verify_hydrus:
        verify_hydrus(classes,data)
    ROOT.mkdir(parents=True,exist_ok=True)
    for name,content in data.items():
        path=ROOT/name
        if args.check:
            assert path.read_bytes()==content, f"Regenerate {name}"
        elif not path.exists() or path.read_bytes()!=content:
            path.write_bytes(content)
    print(f"{len(classes)} URL classes; {len(data)} import files")

if __name__=="__main__":
    main()
