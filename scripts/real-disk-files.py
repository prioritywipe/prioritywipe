"""Write a realistic, marked file set into a mounted directory for the real-disk verification.

Usage: python3 real-disk-files.py ROOT COUNT DELETE_PERCENT BASES MANIFEST DELETE_LIST

Every file carries a unique marker in its content and its name: WCM-nnnnnn for files to keep, WCD-nnnnnn
for files to delete once all are written (DELETE_PERCENT of them, listed in DELETE_LIST; the caller deletes
them, so that it can first record where the volume put them). Kinds and sizes follow a photo-heavy home
disk: JPEG photos (unique COM segment in a base JPEG from BASES), camera-RAW-like TIFF files, PNG images
(unique tEXt chunk), ZIP archives, text files and tiny notes that NTFS keeps inside the MFT, spread over 600
folders. MANIFEST gets `sha256  name` for every file to keep.
"""
import hashlib
import os
import random
import struct
import sys
import time
import zipfile
import zlib

root, count, delete_pct, bases_dir = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), sys.argv[4]
manifest, delete_list = sys.argv[5], sys.argv[6]
rnd = random.Random(20261101)
jpegs = sorted(os.path.join(bases_dir, n) for n in os.listdir(bases_dir) if n.endswith(".jpg"))
pngs = sorted(os.path.join(bases_dir, n) for n in os.listdir(bases_dir) if n.endswith(".png"))
jpeg_data = [open(p, "rb").read() for p in jpegs]
png_data = [open(p, "rb").read() for p in pngs]
folders = [f"photos/{a:02d}/album{b:02d}" for a in range(20) for b in range(30)]
for f in folders:
    os.makedirs(os.path.join(root, f), exist_ok=True)


def kind_of(i):
    r = rnd.random()
    for kind, share in (("jpg", 0.33), ("txt", 0.33), ("tiny", 0.15), ("png", 0.12), ("zip", 0.06), ("raw", 0.01)):
        if r < share:
            return kind
        r -= share
    return "txt"


def content(kind, marker):
    m = marker.encode()
    if kind == "jpg":
        base = jpeg_data[rnd.randrange(len(jpeg_data))]
        com = b"\xff\xfe" + struct.pack(">H", len(m) + 2) + m
        return base[:2] + com + base[2:]
    if kind == "png":
        base = png_data[rnd.randrange(len(png_data))]
        text = b"Comment\x00" + m
        chunk = struct.pack(">I", len(text)) + b"tEXt" + text + struct.pack(">I", zlib.crc32(b"tEXt" + text))
        return base[:33] + chunk + base[33:]
    if kind == "raw":
        size = rnd.randrange(18 << 20, 32 << 20)
        return b"II*\x00\x08\x00\x00\x00" + m + os.urandom(size)
    if kind == "zip":
        size = rnd.randrange(64 << 10, 4 << 20)
        path = os.path.join("/tmp", marker + ".zip")
        with zipfile.ZipFile(path, "w", zipfile.ZIP_STORED) as z:
            z.writestr(marker + ".bin", m + os.urandom(size))
        data = open(path, "rb").read()
        os.remove(path)
        return data
    if kind == "txt":
        lines = rnd.randrange(16, 4000)
        return b"".join(b"%s line %06d the quick brown fox jumps over the lazy dog 0123456789\n" % (m, n)
                        for n in range(lines))
    return b"".join(b"%s small note %d\n" % (m, n) for n in range(rnd.randrange(2, 20)))


kept, deleted, total = [], [], 0
start = time.time()
with open(manifest, "w") as man:
    for i in range(count):
        kind = kind_of(i)
        gone = rnd.randrange(100) < delete_pct
        marker = f"{'WCD' if gone else 'WCM'}-{i:06d}"
        ext = {"tiny": "txt", "raw": "tif"}.get(kind, kind)
        name = f"{folders[i % len(folders)]}/{marker}.{ext}"
        data = content(kind, marker)
        with open(os.path.join(root, name), "wb") as f:
            f.write(data)
        total += len(data)
        if gone:
            deleted.append(name)
        else:
            kept.append(name)
            man.write(f"{hashlib.sha256(data).hexdigest()}  {name}\n")
        if (i + 1) % 5000 == 0:
            print(f"  {i + 1} files, {total / 1e9:.1f} GB, {time.time() - start:.0f} s", flush=True)
with open(delete_list, "w") as f:
    f.writelines(name + "\n" for name in deleted)
print(f"written {count} files ({total / 1e9:.2f} GB) in {time.time() - start:.0f} s; "
      f"{len(kept)} to keep, {len(deleted)} to delete")
