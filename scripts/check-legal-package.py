#!/usr/bin/env python3
"""Check the exact legal payload in native packages without running the app."""
from pathlib import Path
import subprocess
import sys
import tempfile
import zipfile

ROOT = Path(__file__).resolve().parents[1]
EXPECTED = {
    "LICENSE": ROOT / "LICENSE",
    "LICENSE-MIT-legacy": ROOT / "LICENSE-MIT-legacy",
    "THIRD_PARTY_NOTICES.txt": ROOT / "THIRD_PARTY_NOTICES.txt",
    "SOURCE.md": ROOT / "docs/SOURCE.md",
}


def check_directory(directory):
    for name, source in EXPECTED.items():
        candidates = [p for p in directory.rglob(name)
                      if p.is_file() and p.parent.name == "licenses"]
        if not any(p.read_bytes() == source.read_bytes() for p in candidates):
            raise ValueError(f"Missing or modified legal resource: {name}")


def main():
    platform, version = sys.argv[1:]
    target = ROOT / "src-tauri/target"
    bundle = target / "release/bundle"
    if platform == "windows":
        portable = bundle / "portable" / f"Argonaut_{version}_x64-portable.zip"
        with zipfile.ZipFile(portable) as archive:
            for name, source in EXPECTED.items():
                if archive.read(name) != source.read_bytes():
                    raise ValueError(f"Portable legal file differs: {name}")
        installer = next((bundle / "nsis").glob("*.exe"))
        with tempfile.TemporaryDirectory() as directory:
            subprocess.run(["7z", "x", "-y", f"-o{directory}", str(installer)],
                           check=True, stdout=subprocess.DEVNULL)
            check_directory(Path(directory))
    elif platform == "linux":
        package = next((bundle / "deb").glob("*.deb"))
        with tempfile.TemporaryDirectory() as directory:
            subprocess.run(["dpkg-deb", "-x", str(package), directory], check=True)
            check_directory(Path(directory))
    elif platform == "macos":
        app = next((target / "universal-apple-darwin/release/bundle/macos").glob("*.app"))
        check_directory(app / "Contents/Resources")
    else:
        raise ValueError(f"Unknown platform: {platform}")
    print(f"Verified native {platform} legal resource bytes")


if __name__ == "__main__":
    main()
