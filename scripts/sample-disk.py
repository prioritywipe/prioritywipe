"""Read-only random sample of a disk or image: which share holds data, where, and which file types start in it.

Usage: python3 sample-disk.py DEVICE [SAMPLES] [SEED]
"""
import math
import os
import random
import sys
import time

MIB = 1 << 20
path = sys.argv[1]
samples = int(sys.argv[2]) if len(sys.argv) > 2 else 1024
seed = int(sys.argv[3]) if len(sys.argv) > 3 else 20261101

SIGS = [
    (0, b"\xff\xd8\xff", "JPEG image start"),
    (0, b"\x89PNG\r\n\x1a\n", "PNG image start"),
    (0, b"II*\x00", "TIFF or camera RAW start (CR2, NEF, ARW, DNG)"),
    (0, b"MM\x00*", "TIFF or camera RAW start (CR2, NEF, ARW, DNG)"),
    (0, b"8BPS", "Photoshop PSD/PSB start"),
    (4, b"ftyp", "MP4/MOV/HEIC start"),
    (0, b"%PDF-", "PDF start"),
    (0, b"PK\x03\x04", "ZIP or Office document start"),
    (0, b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1", "old Office (OLE) start"),
    (0, b"RIFF", "RIFF start (AVI, WAV, WebP)"),
    (0, b"GIF8", "GIF start"),
    (0, b"\x1a\x45\xdf\xa3", "Matroska/WebM start"),
    (0, b"7z\xbc\xaf\x27\x1c", "7-Zip start"),
    (0, b"Rar!", "RAR start"),
    (0, b"SQLite format 3", "SQLite database start"),
    (0, b"FILE0\x00", "NTFS MFT record"),
    (0, b"FILE*\x00", "NTFS MFT record"),
    (0, b"INDX(\x00", "NTFS directory index block"),
    (3, b"NTFS    ", "NTFS boot sector"),
    (3, b"EXFAT   ", "exFAT boot sector"),
    (82, b"FAT32   ", "FAT32 boot sector"),
    (3, b"-FVE-FS-", "BitLocker boot sector"),
    (0, b"EFI PART", "GPT header"),
    (0, b"LABELONE", "LVM2 label"),
    (0, b"\xfc\x4e\x2b\xa9", "Linux RAID (md) superblock"),
    (0, b"\xde\x11\xde\x11", "DDF hardware-RAID metadata"),
    (0, b"\x0c\xb1\xba\x00\x00\x00\x00\x00", "ZFS uberblock"),
    (0, b"XFSB", "XFS superblock"),
    (0, b"LUKS\xba\xbe", "LUKS header"),
]
ZERO_SECTOR = bytes(512)

fd = os.open(path, os.O_RDONLY)
size = os.lseek(fd, 0, os.SEEK_END)
chunks = size // MIB
rnd = random.Random(seed)
offs = sorted(c * MIB for c in rnd.sample(range(chunks), min(samples, chunks)))

zones = 10
zone_n, zone_data = [0] * zones, [0] * zones
kinds = {"all zeros": 0, "one repeated byte": 0, "compressed or encrypted (JPEG, video, ZIP data)": 0,
         "text": 0, "other data (RAW images, databases, metadata)": 0}
sigs = {}
errors, nonzero_sectors, sectors = [], 0, 0
start = time.time()
for off in offs:
    try:
        os.lseek(fd, off, 0)
        b = os.read(fd, MIB)
    except OSError as e:
        errors.append((off, e.strerror))
        continue
    zone = off * zones // size
    zone_n[zone] += 1
    nz = 0
    for s in range(0, len(b), 512):
        sec = b[s:s + 512]
        if sec == ZERO_SECTOR:
            continue
        nz += 1
        for at, magic, name in SIGS:
            if sec[at:at + len(magic)] == magic:
                sigs.setdefault(name, []).append(off + s)
                break
    nonzero_sectors += nz
    sectors += len(b) // 512
    if nz == 0:
        kinds["all zeros"] += 1
        continue
    zone_data[zone] += 1
    if b.count(b[0]) == len(b):
        kinds["one repeated byte"] += 1
        continue
    counts = [b.count(bytes([v])) for v in range(256)]
    entropy = -sum(c / len(b) * math.log2(c / len(b)) for c in counts if c)
    printable = sum(counts[v] for v in list(range(32, 127)) + [9, 10, 13])
    if entropy > 7.9:
        kinds["compressed or encrypted (JPEG, video, ZIP data)"] += 1
    elif printable > 0.9 * len(b):
        kinds["text"] += 1
    else:
        kinds["other data (RAW images, databases, metadata)"] += 1

read = len(offs) - len(errors)
print(f"Random sample: {read} chunks of 1 MiB read in {time.time() - start:.1f} s (seed {seed}), "
      f"read errors: {len(errors)}")
for off, msg in errors[:10]:
    print(f"    read error at {off:#x}: {msg}")
for name, n in kinds.items():
    print(f"  {name:<50}{n:>6}  ({100 * n / read:.1f}%)")
share = (read - kinds["all zeros"]) / read
margin = 1.96 * math.sqrt(share * (1 - share) / read)
print(f"  => about {100 * share:.1f}% of the disk holds data (+/- {100 * margin:.1f} points), about "
      f"{share * size / 1e12:.2f} TB; {100 * nonzero_sectors / sectors:.1f}% of the sampled sectors are not zero")
print("  By position (tenths of the disk): chunks holding data / sampled")
for z in range(zones):
    print(f"    {z * 10:>3}-{(z + 1) * 10:>3}%: {zone_data[z]} / {zone_n[z]}")
print("  File starts and structures at sector starts in the sample:")
if not sigs:
    print("    none")
for name in sorted(sigs):
    at = sigs[name]
    print(f"    {name}: {len(at)} (first at {', '.join(hex(x) for x in at[:3])})")
