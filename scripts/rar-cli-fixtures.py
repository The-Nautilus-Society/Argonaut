"""Download external libarchive RAR test fixtures for CI, not for distribution."""
import binascii
import hashlib
from pathlib import Path
import sys
from urllib.request import urlopen

REV = "2d3a853910193791ca11e71784542603e17f4924"
FILES = {
    "test_rar_multivolume_single_file.part1.rar": "54769cdaa6aeac494b9ba580804598369ba240f61550620434e08350e4428ec2",
    "test_rar_multivolume_single_file.part2.rar": "9dd6b28d2fdf0d012390259548cc86be9535ee6eb5ec630c99fbb5dc8d037ed1",
    "test_rar_multivolume_single_file.part3.rar": "7d72ef6e876e98e6a317b7e534c0285615a2953543e68135a8a0dcc94b41cf21",
    "test_read_format_rar5_hardlink.rar": "2a0494afad63dcf7a5522afd593bde0cb42f53744888397febf112c00853f3d0",
    "test_read_format_rar5_symlink.rar": "a7336968564786ea5ff106fff2f6ef8dfd8ad5ecca86fbd1db3d63ba42bcd29a",
    "test_read_format_rar_symlink_huge.rar": "ce88dbf2ed0c33c81d32265214c9b1038766bf1b33bd51a9eaebc1b7a8e187d4",
}
dest = Path(sys.argv[1])
dest.mkdir(parents=True, exist_ok=True)
for name, digest in FILES.items():
    url = f"https://raw.githubusercontent.com/libarchive/libarchive/{REV}/libarchive/test/{name}.uu"
    with urlopen(url, timeout=30) as stream:
        lines = stream.read().splitlines()
    data = b"".join(binascii.a2b_uu(line) for line in lines[1:] if line and line not in (b"`", b"end"))
    if hashlib.sha256(data).hexdigest() != digest:
        raise ValueError(f"RAR fixture digest mismatch: {name}")
    (dest / name).write_bytes(data)
