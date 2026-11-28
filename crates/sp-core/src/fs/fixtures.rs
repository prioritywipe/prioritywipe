//! Synthetic disk images for the tests: partition tables and filesystems written by hand from the
//! on-disk formats, so the position of every structure is known in advance.

use super::crc32;
use crate::block::{BlockDevice, MemDisk};

/// A byte image that becomes a RAM disk.
pub(crate) struct Image {
    pub(crate) bytes: Vec<u8>,
}

impl Image {
    pub(crate) fn new(size: usize) -> Self {
        Self { bytes: vec![0; size] }
    }

    pub(crate) fn put(&mut self, off: usize, data: &[u8]) {
        self.bytes[off..off + data.len()].copy_from_slice(data);
    }

    pub(crate) fn le16(&mut self, off: usize, v: u16) {
        self.put(off, &v.to_le_bytes());
    }

    pub(crate) fn le32(&mut self, off: usize, v: u32) {
        self.put(off, &v.to_le_bytes());
    }

    pub(crate) fn le64(&mut self, off: usize, v: u64) {
        self.put(off, &v.to_le_bytes());
    }

    pub(crate) fn be16(&mut self, off: usize, v: u16) {
        self.put(off, &v.to_be_bytes());
    }

    pub(crate) fn be32(&mut self, off: usize, v: u32) {
        self.put(off, &v.to_be_bytes());
    }

    pub(crate) fn be64(&mut self, off: usize, v: u64) {
        self.put(off, &v.to_be_bytes());
    }

    pub(crate) fn disk(self, sector: u32) -> MemDisk {
        let mut d = MemDisk::new(self.bytes.len() as u64, sector).expect("geometry");
        d.write_at(0, &self.bytes).expect("image fits");
        d
    }
}

fn utf16le(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

/// Partition type GUID text to its on-disk (mixed-endian) bytes.
pub(crate) fn guid_bytes(text: &str) -> [u8; 16] {
    let digits: Vec<u8> = text
        .bytes()
        .filter(|b| *b != b'-')
        .collect::<Vec<u8>>()
        .chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).expect("ascii"), 16).expect("hex"))
        .collect();
    let mut g = [0u8; 16];
    g[..4].copy_from_slice(&[digits[3], digits[2], digits[1], digits[0]]);
    g[4..6].copy_from_slice(&[digits[5], digits[4]]);
    g[6..8].copy_from_slice(&[digits[7], digits[6]]);
    g[8..].copy_from_slice(&digits[8..16]);
    g
}

/// MBR with the given `(type, start sector, sectors)` entries and a boot signature.
pub(crate) fn mbr(img: &mut Image, entries: &[(u8, u32, u32)]) {
    img.le32(440, 0xCAFE_1234);
    for (slot, &(kind, start, sectors)) in entries.iter().enumerate() {
        let off = 446 + slot * 16;
        img.bytes[off] = if slot == 0 { 0x80 } else { 0 };
        img.bytes[off + 4] = kind;
        img.le32(off + 8, start);
        img.le32(off + 12, sectors);
    }
    img.le16(510, 0xAA55);
}

/// Extended boot record at sector `lba` (in the image's 512-byte units): the logical partition
/// `(type, start relative to this EBR, sectors)` and the next EBR `(start relative to the extended
/// partition, sectors)`.
pub(crate) fn ebr(img: &mut Image, lba: u64, logical: (u8, u32, u32), next: Option<(u32, u32)>) {
    let base = (lba * 512) as usize;
    img.bytes[base + 446 + 4] = logical.0;
    img.le32(base + 446 + 8, logical.1);
    img.le32(base + 446 + 12, logical.2);
    if let Some((start, sectors)) = next {
        img.bytes[base + 462 + 4] = 0x05;
        img.le32(base + 462 + 8, start);
        img.le32(base + 462 + 12, sectors);
    }
    img.le16(base + 510, 0xAA55);
}

/// GPT with `sector`-byte sectors and the entries `(type GUID, first LBA, last LBA, name)`:
/// protective MBR, primary header and 128-entry array, backup array and header.
pub(crate) fn gpt(img: &mut Image, sector: usize, parts: &[(&str, u64, u64, &str)]) {
    let sectors = img.bytes.len() / sector;
    let last = (sectors - 1) as u64;
    let array_sectors = (128usize * 128).div_ceil(sector) as u64;
    img.bytes[446 + 4] = 0xEE;
    img.le32(446 + 8, 1);
    img.le32(446 + 12, (sectors as u64 - 1).min(u64::from(u32::MAX)) as u32);
    img.le16(510, 0xAA55);
    let mut array = vec![0u8; 128 * 128];
    for (i, &(type_guid, first, end, name)) in parts.iter().enumerate() {
        let e = &mut array[i * 128..(i + 1) * 128];
        e[..16].copy_from_slice(&guid_bytes(type_guid));
        e[16..32].copy_from_slice(&[i as u8 + 1; 16]);
        e[32..40].copy_from_slice(&first.to_le_bytes());
        e[40..48].copy_from_slice(&end.to_le_bytes());
        let n = utf16le(name);
        e[56..56 + n.len()].copy_from_slice(&n);
    }
    let entries_crc = crc32(&array);
    let header = |my: u64, alternate: u64, entries: u64| -> Vec<u8> {
        let mut h = vec![0u8; 92];
        h[..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&my.to_le_bytes());
        h[32..40].copy_from_slice(&alternate.to_le_bytes());
        h[40..48].copy_from_slice(&(2 + array_sectors).to_le_bytes());
        h[48..56].copy_from_slice(&(last - 1 - array_sectors).to_le_bytes());
        h[56..72].copy_from_slice(&guid_bytes("12345678-9ABC-DEF0-1234-56789ABCDEF0"));
        h[72..80].copy_from_slice(&entries.to_le_bytes());
        h[80..84].copy_from_slice(&128u32.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&entries_crc.to_le_bytes());
        let crc = crc32(&h);
        h[16..20].copy_from_slice(&crc.to_le_bytes());
        h
    };
    img.put(sector, &header(1, last, 2));
    img.put(2 * sector, &array);
    img.put((last - array_sectors) as usize * sector, &array);
    img.put(last as usize * sector, &header(last, 1, last - array_sectors));
}

/// Parameters of a synthetic NTFS volume.
pub(crate) struct Ntfs<'a> {
    pub bps: u64,
    pub cluster: u64,
    pub record: u64,
    /// `(LCN, clusters)` extents of `$MFT`; the first must hold the 25 system records and, from
    /// record 32, two records per file.
    pub mft_runs: &'a [(u64, u64)],
    pub mirror_lcn: u64,
    pub logfile_runs: &'a [(u64, u64)],
    pub bitmap_runs: &'a [(u64, u64)],
    /// Runs of `$UsnJrnl:$J`; `None` is a sparse run.
    pub usn_runs: &'a [(Option<u64>, u64)],
    pub label: &'a str,
    /// Ordinary files in the root directory, at records 32, 34, 36 and so on.
    pub files: &'a [NtfsFile<'a>],
}

/// A file of a synthetic NTFS volume.
pub(crate) struct NtfsFile<'a> {
    pub name: &'a str,
    /// Content size in bytes.
    pub size: u64,
    /// Runs of the unnamed `$DATA` stream (`None` is a sparse run); empty puts the content inside the
    /// record (resident).
    pub runs: &'a [(Option<u64>, u64)],
    /// The record is marked not in use, as after a deletion.
    pub deleted: bool,
    /// The `$DATA` stream lives in the next record, reached through an attribute list.
    pub via_list: bool,
    /// A directory: the record has the directory flag and `runs` are its `$INDEX_ALLOCATION` (`$I30`)
    /// instead of a `$DATA` stream; with `via_list` the index allocation lives in the extension record.
    pub directory: bool,
}

const ATTR_STANDARD_INFORMATION: u32 = 0x10;
const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
const ATTR_FILE_NAME: u32 = 0x30;
const ATTR_VOLUME_NAME: u32 = 0x60;
const ATTR_VOLUME_INFORMATION: u32 = 0x70;
const ATTR_DATA: u32 = 0x80;
const ATTR_INDEX_ALLOCATION: u32 = 0xA0;
const ATTR_BITMAP: u32 = 0xB0;

fn align8(n: usize) -> usize {
    n.div_ceil(8) * 8
}

fn attr_header(kind: u32, name: &str, non_resident: bool, body: &[u8], header_len: usize) -> Vec<u8> {
    let name16 = utf16le(name);
    let name_off = header_len;
    let body_off = align8(header_len + name16.len());
    let len = align8(body_off + body.len());
    let mut a = vec![0u8; len];
    a[..4].copy_from_slice(&kind.to_le_bytes());
    a[4..8].copy_from_slice(&(len as u32).to_le_bytes());
    a[8] = u8::from(non_resident);
    a[9] = (name16.len() / 2) as u8;
    a[10..12].copy_from_slice(&(name_off as u16).to_le_bytes());
    a[name_off..name_off + name16.len()].copy_from_slice(&name16);
    a[body_off..body_off + body.len()].copy_from_slice(body);
    if non_resident {
        a[32..34].copy_from_slice(&(body_off as u16).to_le_bytes());
    } else {
        a[16..20].copy_from_slice(&(body.len() as u32).to_le_bytes());
        a[20..22].copy_from_slice(&(body_off as u16).to_le_bytes());
    }
    a
}

fn attr_resident(kind: u32, name: &str, value: &[u8]) -> Vec<u8> {
    attr_header(kind, name, false, value, 24)
}

fn encode_runs(runs: &[(Option<u64>, u64)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut prev: i64 = 0;
    for &(lcn, len) in runs {
        let len_bytes = ((64 - len.leading_zeros() as usize).div_ceil(8)).max(1);
        let (off_bytes, delta) = match lcn {
            None => (0usize, 0i64),
            Some(l) => {
                let delta = l as i64 - prev;
                prev = l as i64;
                let magnitude = if delta < 0 { !delta } else { delta } as u64;
                (
                    ((64 - magnitude.leading_zeros() as usize + 1).div_ceil(8)).max(1),
                    delta,
                )
            }
        };
        out.push((off_bytes << 4 | len_bytes) as u8);
        out.extend_from_slice(&len.to_le_bytes()[..len_bytes]);
        out.extend_from_slice(&delta.to_le_bytes()[..off_bytes]);
    }
    out.push(0);
    out
}

fn attr_nonresident(kind: u32, name: &str, runs: &[(Option<u64>, u64)], cluster: u64) -> Vec<u8> {
    let clusters: u64 = runs.iter().map(|r| r.1).sum();
    let mut a = attr_header(kind, name, true, &encode_runs(runs), 64);
    a[24..32].copy_from_slice(&clusters.saturating_sub(1).to_le_bytes());
    a[40..48].copy_from_slice(&(clusters * cluster).to_le_bytes());
    a[48..56].copy_from_slice(&(clusters * cluster).to_le_bytes());
    a[56..64].copy_from_slice(&(clusters * cluster).to_le_bytes());
    a
}

fn file_name_value(parent: u64, name: &str) -> Vec<u8> {
    let n = utf16le(name);
    let mut v = vec![0u8; 66 + n.len()];
    v[..8].copy_from_slice(&(parent | 1 << 48).to_le_bytes());
    v[64] = (n.len() / 2) as u8;
    v[65] = 3;
    v[66..].copy_from_slice(&n);
    v
}

/// A file record with fixups applied; `flags` bit 0 = in use, bit 1 = directory.
fn record(number: u32, flags: u16, attrs: &[Vec<u8>], size: usize) -> Vec<u8> {
    let usa_count = size / 512 + 1;
    let attr_off = align8(48 + 2 * usa_count);
    let mut r = vec![0u8; size];
    r[..4].copy_from_slice(b"FILE");
    r[4..6].copy_from_slice(&48u16.to_le_bytes());
    r[6..8].copy_from_slice(&(usa_count as u16).to_le_bytes());
    r[16..18].copy_from_slice(&1u16.to_le_bytes());
    r[18..20].copy_from_slice(&1u16.to_le_bytes());
    r[20..22].copy_from_slice(&(attr_off as u16).to_le_bytes());
    r[22..24].copy_from_slice(&flags.to_le_bytes());
    r[28..32].copy_from_slice(&(size as u32).to_le_bytes());
    r[44..48].copy_from_slice(&number.to_le_bytes());
    let mut pos = attr_off;
    for a in attrs {
        r[pos..pos + a.len()].copy_from_slice(a);
        pos += a.len();
    }
    r[pos..pos + 4].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
    r[24..28].copy_from_slice(&((pos + 8) as u32).to_le_bytes());
    let usn = [0x37u8, 0x13];
    r[48..50].copy_from_slice(&usn);
    for i in 1..usa_count {
        let end = i * 512 - 2;
        let saved = [r[end], r[end + 1]];
        r[48 + 2 * i..50 + 2 * i].copy_from_slice(&saved);
        r[end..end + 2].copy_from_slice(&usn);
    }
    r
}

/// An extension record of `base`: a file record that carries attributes moved out of the base record.
fn extension_record(number: u32, base: u64, attrs: &[Vec<u8>], size: usize) -> Vec<u8> {
    let mut r = record(number, 1, attrs, size);
    r[32..40].copy_from_slice(&(base | 1 << 48).to_le_bytes());
    r
}

/// A 4 KiB `$I30` index block of `vcn`, fixups applied as on disk, that holds only the end entry; `old`
/// is written as UTF-16 into the space after it, where NTFS leaves an entry it removed.
pub(crate) fn ntfs_index_block(vcn: u64, old: Option<&str>) -> Vec<u8> {
    let mut d = vec![0u8; 4096];
    d[..4].copy_from_slice(b"INDX");
    d[4..6].copy_from_slice(&0x28u16.to_le_bytes());
    d[6..8].copy_from_slice(&9u16.to_le_bytes());
    d[0x10..0x18].copy_from_slice(&vcn.to_le_bytes());
    // The index header: entries from 0x40, 16 bytes of them, the rest of the block allocated.
    d[0x18..0x1C].copy_from_slice(&0x28u32.to_le_bytes());
    d[0x1C..0x20].copy_from_slice(&0x38u32.to_le_bytes());
    d[0x20..0x24].copy_from_slice(&(4096u32 - 0x18).to_le_bytes());
    d[0x48..0x4A].copy_from_slice(&16u16.to_le_bytes());
    d[0x4C] = 2;
    if let Some(name) = old {
        let n = utf16le(name);
        d[0x200..0x200 + n.len()].copy_from_slice(&n);
    }
    let usn = [0x42u8, 0x00];
    d[0x28..0x2A].copy_from_slice(&usn);
    for i in 1..9 {
        let end = i * 512 - 2;
        let saved = [d[end], d[end + 1]];
        d[0x28 + 2 * i..0x2A + 2 * i].copy_from_slice(&saved);
        d[end..end + 2].copy_from_slice(&usn);
    }
    d
}

/// The unnamed, non-resident `$DATA` stream of a file holding `size` bytes of content in `runs`.
fn attr_data(runs: &[(Option<u64>, u64)], cluster: u64, size: u64) -> Vec<u8> {
    let mut a = attr_nonresident(ATTR_DATA, "", runs, cluster);
    a[48..56].copy_from_slice(&size.to_le_bytes());
    a[56..64].copy_from_slice(&size.to_le_bytes());
    a
}

/// One entry of an `$ATTRIBUTE_LIST` value: attribute `kind` called `name`, from its first cluster, in
/// `record`.
fn list_entry(kind: u32, name: &str, record: u64) -> Vec<u8> {
    let n = utf16le(name);
    let len = align8(26 + n.len());
    let mut e = vec![0u8; len];
    e[..4].copy_from_slice(&kind.to_le_bytes());
    e[4..6].copy_from_slice(&(len as u16).to_le_bytes());
    e[6] = (n.len() / 2) as u8;
    e[7] = 26;
    e[16..24].copy_from_slice(&(record | 1 << 48).to_le_bytes());
    e[26..26 + n.len()].copy_from_slice(&n);
    e
}

/// NTFS volume of `size` bytes at `offset`.
pub(crate) fn ntfs(img: &mut Image, offset: usize, size: usize, spec: &Ntfs<'_>) {
    let b = offset;
    img.put(b, &[0xEB, 0x52, 0x90]);
    img.put(b + 3, b"NTFS    ");
    img.le16(b + 11, spec.bps as u16);
    img.bytes[b + 13] = (spec.cluster / spec.bps) as u8;
    img.bytes[b + 21] = 0xF8;
    img.le16(b + 24, 63);
    img.le16(b + 26, 255);
    img.le32(b + 28, (offset as u64 / spec.bps) as u32);
    img.le32(b + 36, 0x8000_8000);
    img.le64(b + 40, size as u64 / spec.bps - 1);
    img.le64(b + 48, spec.mft_runs[0].0);
    img.le64(b + 56, spec.mirror_lcn);
    img.bytes[b + 64] = (-(spec.record.trailing_zeros() as i8)) as u8;
    img.bytes[b + 68] = 1;
    img.le64(b + 72, 0x1234_5678_9ABC_DEF0);
    img.le16(b + 510, 0xAA55);
    let backup = img.bytes[b..b + spec.bps as usize].to_vec();
    img.put(b + size - spec.bps as usize, &backup);

    let rs = spec.record as usize;
    let cl = spec.cluster;
    let runs =
        |r: &[(u64, u64)]| -> Vec<(Option<u64>, u64)> { r.iter().map(|&(l, n)| (Some(l), n)).collect() };
    let std_info = attr_resident(ATTR_STANDARD_INFORMATION, "", &[0u8; 48]);
    let system = |number: u32, name: &str, extra: Vec<Vec<u8>>, dir: bool| -> Vec<u8> {
        let mut attrs = vec![
            std_info.clone(),
            attr_resident(ATTR_FILE_NAME, "", &file_name_value(5, name)),
        ];
        attrs.extend(extra);
        record(number, if dir { 3 } else { 1 }, &attrs, rs)
    };
    let mirror_clusters = (4 * spec.record).div_ceil(cl);
    // $MFT:$BITMAP: the system records and every live file's records.
    let mut in_use: Vec<u32> = vec![0, 1, 2, 3, 4, 5, 6, 7, 11, 24];
    for (i, f) in spec.files.iter().enumerate().filter(|(_, f)| !f.deleted) {
        let base = 32 + 2 * i as u32;
        in_use.push(base);
        if f.via_list && (f.directory || !f.runs.is_empty()) {
            in_use.push(base + 1);
        }
    }
    let records_needed = in_use.iter().max().map_or(64, |&m| m as usize + 1);
    let mut mft_bitmap = vec![0u8; records_needed.div_ceil(64) * 8];
    for &n in &in_use {
        mft_bitmap[n as usize / 8] |= 1 << (n % 8);
    }
    let mut records: Vec<(u32, Vec<u8>)> = vec![
        (
            0,
            system(
                0,
                "$MFT",
                vec![
                    attr_nonresident(ATTR_DATA, "", &runs(spec.mft_runs), cl),
                    attr_resident(ATTR_BITMAP, "", &mft_bitmap),
                ],
                false,
            ),
        ),
        (
            1,
            system(
                1,
                "$MFTMirr",
                vec![attr_nonresident(
                    ATTR_DATA,
                    "",
                    &[(Some(spec.mirror_lcn), mirror_clusters)],
                    cl,
                )],
                false,
            ),
        ),
        (
            2,
            system(
                2,
                "$LogFile",
                vec![attr_nonresident(ATTR_DATA, "", &runs(spec.logfile_runs), cl)],
                false,
            ),
        ),
        (
            3,
            system(
                3,
                "$Volume",
                vec![
                    attr_resident(ATTR_VOLUME_NAME, "", &utf16le(spec.label)),
                    attr_resident(ATTR_VOLUME_INFORMATION, "", &[0, 0, 0, 0, 0, 0, 0, 0, 3, 1, 0, 0]),
                ],
                false,
            ),
        ),
        (4, system(4, "$AttrDef", vec![], false)),
        (5, system(5, ".", vec![], true)),
        (
            6,
            system(
                6,
                "$Bitmap",
                vec![attr_nonresident(ATTR_DATA, "", &runs(spec.bitmap_runs), cl)],
                false,
            ),
        ),
        (7, system(7, "$Boot", vec![], false)),
        (11, system(11, "$Extend", vec![], true)),
        (
            24,
            record(
                24,
                1,
                &[
                    std_info.clone(),
                    attr_resident(ATTR_FILE_NAME, "", &file_name_value(11, "$UsnJrnl")),
                    attr_resident(ATTR_DATA, "$Max", &[0u8; 32]),
                    attr_nonresident(ATTR_DATA, "$J", spec.usn_runs, cl),
                ],
                rs,
            ),
        ),
    ];
    for (i, f) in spec.files.iter().enumerate() {
        let base = 32 + 2 * i as u32;
        let flags = u16::from(!f.deleted) | if f.directory { 2 } else { 0 };
        // "a/b.txt" lies in the directory of this list named "a".
        let (folder, name) = f.name.rsplit_once('/').unwrap_or(("", f.name));
        let parent = if folder.is_empty() {
            5
        } else {
            let at = spec
                .files
                .iter()
                .position(|d| d.directory && d.name == folder)
                .expect("the folder is a directory of the list");
            32 + 2 * at as u64
        };
        let mut attrs = vec![
            std_info.clone(),
            attr_resident(ATTR_FILE_NAME, "", &file_name_value(parent, name)),
        ];
        if f.directory {
            let index = attr_nonresident(ATTR_INDEX_ALLOCATION, "$I30", f.runs, cl);
            if f.via_list {
                let ext = base + 1;
                let mut list = list_entry(ATTR_STANDARD_INFORMATION, "", u64::from(base));
                list.extend(list_entry(ATTR_FILE_NAME, "", u64::from(base)));
                list.extend(list_entry(ATTR_INDEX_ALLOCATION, "$I30", u64::from(ext)));
                attrs.insert(1, attr_resident(ATTR_ATTRIBUTE_LIST, "", &list));
                records.push((base, record(base, flags, &attrs, rs)));
                records.push((ext, extension_record(ext, u64::from(base), &[index], rs)));
            } else {
                attrs.push(index);
                records.push((base, record(base, flags, &attrs, rs)));
            }
        } else if f.runs.is_empty() {
            attrs.push(attr_resident(ATTR_DATA, "", &vec![0xABu8; f.size as usize]));
            records.push((base, record(base, flags, &attrs, rs)));
        } else if f.via_list {
            let ext = base + 1;
            let mut list = list_entry(ATTR_STANDARD_INFORMATION, "", u64::from(base));
            list.extend(list_entry(ATTR_FILE_NAME, "", u64::from(base)));
            list.extend(list_entry(ATTR_DATA, "", u64::from(ext)));
            attrs.insert(1, attr_resident(ATTR_ATTRIBUTE_LIST, "", &list));
            records.push((base, record(base, flags, &attrs, rs)));
            records.push((
                ext,
                extension_record(ext, u64::from(base), &[attr_data(f.runs, cl, f.size)], rs),
            ));
        } else {
            attrs.push(attr_data(f.runs, cl, f.size));
            records.push((base, record(base, flags, &attrs, rs)));
        }
    }
    // Deleting a file frees its extension record too.
    for (n, r) in &mut records {
        if *n >= 33
            && *n % 2 == 1
            && spec
                .files
                .get(((*n - 33) / 2) as usize)
                .is_some_and(|f| f.deleted)
        {
            r[22] = 0;
        }
    }
    let mft_base = b + (spec.mft_runs[0].0 * cl) as usize;
    for (n, r) in &records {
        img.put(mft_base + *n as usize * rs, r);
    }
    let first_four = img.bytes[mft_base..mft_base + 4 * rs].to_vec();
    img.put(b + (spec.mirror_lcn * cl) as usize, &first_four);
    // $LogFile starts empty (all 0xFF), as after formatting.
    let log_at = b + (spec.logfile_runs[0].0 * cl) as usize;
    let log_len = ((spec.logfile_runs[0].1 * cl) as usize).min(8192);
    img.put(log_at, &vec![0xFF; log_len]);
    // $Bitmap: the boot area, the system files' runs and every live file's runs.
    fn mark(bits: &mut [u8], lcn: u64, clusters: u64) {
        for c in lcn..lcn + clusters {
            if let Some(byte) = bits.get_mut((c / 8) as usize) {
                *byte |= 1 << (c % 8);
            }
        }
    }
    let bitmap_bytes: u64 = spec.bitmap_runs.iter().map(|r| r.1 * cl).sum();
    let mut bits = vec![0u8; bitmap_bytes as usize];
    mark(&mut bits, 0, 8192u64.div_ceil(cl));
    mark(&mut bits, spec.mirror_lcn, mirror_clusters);
    for &(lcn, n) in spec
        .mft_runs
        .iter()
        .chain(spec.logfile_runs)
        .chain(spec.bitmap_runs)
    {
        mark(&mut bits, lcn, n);
    }
    let live_runs = spec
        .files
        .iter()
        .filter(|f| !f.deleted)
        .flat_map(|f| f.runs.iter())
        .chain(spec.usn_runs);
    for &(lcn, n) in live_runs {
        if let Some(lcn) = lcn {
            mark(&mut bits, lcn, n);
        }
    }
    let mut pos = 0usize;
    for &(lcn, n) in spec.bitmap_runs {
        let len = (n * cl) as usize;
        img.put(b + (lcn * cl) as usize, &bits[pos..pos + len]);
        pos += len;
    }
}

/// Parameters of a synthetic FAT volume.
pub(crate) struct Fat<'a> {
    pub bits: u8,
    pub bps: u64,
    pub spc: u64,
    pub reserved: u64,
    pub fats: u64,
    pub root_entries: u64,
    /// FAT32 root directory cluster chain.
    pub root_chain: &'a [u32],
    pub label: &'a str,
    /// Files and directories, written in this order into their parent directories.
    pub files: &'a [FatFile<'a>],
}

/// A file or directory of a synthetic FAT volume.
pub(crate) struct FatFile<'a> {
    /// Name as `NAME.EXT`, upper case, at most 8 and 3 characters.
    pub name: &'a str,
    /// First cluster of the parent directory, which must come earlier in the list; `None` for the root.
    pub parent: Option<u32>,
    /// Content size in bytes; 0 for a directory.
    pub size: u64,
    /// Cluster chain of the content, or of the directory's entries; empty for an empty file.
    pub chain: &'a [u32],
    pub directory: bool,
    /// The entry is marked deleted.
    pub deleted: bool,
}

/// An 8.3 directory-entry name from `NAME.EXT`.
fn short_name(name: &str) -> [u8; 11] {
    let mut out = [b' '; 11];
    let (base, ext) = name.split_once('.').unwrap_or((name, ""));
    out[..base.len()].copy_from_slice(base.as_bytes());
    out[8..8 + ext.len()].copy_from_slice(ext.as_bytes());
    out
}

/// Write FAT entry `cluster` = `value` in the 12-, 16- or 32-bit format at `base`.
fn fat_entry(img: &mut Image, base: usize, bits: u8, cluster: u32, value: u32) {
    let c = cluster as usize;
    match bits {
        32 => img.le32(base + 4 * c, value),
        16 => img.le16(base + 2 * c, value as u16),
        _ => {
            let at = base + c * 3 / 2;
            if c & 1 == 1 {
                img.bytes[at] = (img.bytes[at] & 0x0F) | ((value as u8 & 0x0F) << 4);
                img.bytes[at + 1] = (value >> 4) as u8;
            } else {
                img.bytes[at] = value as u8;
                img.bytes[at + 1] = (img.bytes[at + 1] & 0xF0) | ((value >> 8) as u8 & 0x0F);
            }
        }
    }
}

/// FAT volume of `size` bytes at `offset`. Returns the FAT size in sectors.
pub(crate) fn fat(img: &mut Image, offset: usize, size: usize, spec: &Fat<'_>) -> u64 {
    let b = offset;
    let total = size as u64 / spec.bps;
    let entry_bytes: u64 = match spec.bits {
        12 => 3,
        16 => 4,
        _ => 8,
    };
    let fat_sectors = ((total / spec.spc + 2) * entry_bytes / 2).div_ceil(spec.bps);
    img.put(b, &[0xEB, if spec.bits == 32 { 0x58 } else { 0x3C }, 0x90]);
    img.put(b + 3, b"MSWIN4.1");
    img.le16(b + 11, spec.bps as u16);
    img.bytes[b + 13] = spec.spc as u8;
    img.le16(b + 14, spec.reserved as u16);
    img.bytes[b + 16] = spec.fats as u8;
    img.le16(b + 17, spec.root_entries as u16);
    if spec.bits != 32 && total < 65536 {
        img.le16(b + 19, total as u16);
    } else {
        img.le32(b + 32, total as u32);
    }
    img.bytes[b + 21] = 0xF8;
    img.le16(b + 24, 63);
    img.le16(b + 26, 255);
    img.le32(b + 28, (offset as u64 / spec.bps) as u32);
    let mut label = [b' '; 11];
    label[..spec.label.len()].copy_from_slice(spec.label.as_bytes());
    if spec.bits == 32 {
        img.le32(b + 36, fat_sectors as u32);
        img.le32(b + 44, spec.root_chain[0]);
        img.le16(b + 48, 1);
        img.le16(b + 50, 6);
        img.bytes[b + 64] = 0x80;
        img.bytes[b + 66] = 0x29;
        img.le32(b + 67, 0x1234_ABCD);
        img.put(b + 71, &label);
        img.put(b + 82, b"FAT32   ");
    } else {
        img.le16(b + 22, fat_sectors as u16);
        img.bytes[b + 36] = 0x80;
        img.bytes[b + 38] = 0x29;
        img.le32(b + 39, 0x1234_ABCD);
        img.put(b + 43, &label);
        img.put(b + 54, if spec.bits == 12 { b"FAT12   " } else { b"FAT16   " });
    }
    img.le16(b + 510, 0xAA55);
    if spec.bits == 32 {
        let bps = spec.bps as usize;
        img.put(b + bps, b"RRaA");
        img.put(b + bps + 484, b"rrAa");
        img.le16(b + bps + 510, 0xAA55);
        let boot = img.bytes[b..b + bps].to_vec();
        img.put(b + 6 * bps, &boot);
    }
    for f in 0..spec.fats {
        let base = b + ((spec.reserved + f * fat_sectors) * spec.bps) as usize;
        match spec.bits {
            32 => {
                img.le32(base, 0x0FFF_FFF8);
                img.le32(base + 4, 0x0FFF_FFFF);
                for (i, &c) in spec.root_chain.iter().enumerate() {
                    let next = spec.root_chain.get(i + 1).copied().unwrap_or(0x0FFF_FFFF);
                    img.le32(base + c as usize * 4, next);
                }
            }
            16 => {
                img.le16(base, 0xFFF8);
                img.le16(base + 2, 0xFFFF);
            }
            _ => {
                img.put(base, &[0xF8, 0xFF, 0xFF]);
            }
        }
        let end = match spec.bits {
            32 => 0x0FFF_FFFF,
            16 => 0xFFFF,
            _ => 0xFFF,
        };
        // Deleting a file frees its chain; only live files keep theirs.
        for file in spec.files.iter().filter(|f| !f.deleted) {
            for (i, &c) in file.chain.iter().enumerate() {
                let next = file.chain.get(i + 1).copied().unwrap_or(end);
                fat_entry(img, base, spec.bits, c, next);
            }
        }
    }
    let root_sectors = (spec.root_entries * 32).div_ceil(spec.bps);
    let data_start = b + ((spec.reserved + spec.fats * fat_sectors + root_sectors) * spec.bps) as usize;
    let cluster_at = |c: u32| data_start + (c as usize - 2) * (spec.spc * spec.bps) as usize;
    let root_at = if spec.bits == 32 {
        cluster_at(spec.root_chain[0])
    } else {
        b + ((spec.reserved + spec.fats * fat_sectors) * spec.bps) as usize
    };
    let mut cursors: Vec<(Option<u32>, usize)> = vec![(None, root_at)];
    for file in spec.files {
        let slot = cursors
            .iter_mut()
            .find(|(parent, _)| *parent == file.parent)
            .expect("the parent directory comes earlier in the list");
        let at = slot.1;
        slot.1 += 32;
        let mut e = [0u8; 32];
        e[..11].copy_from_slice(&short_name(file.name));
        e[11] = if file.directory { 0x10 } else { 0x20 };
        let first = file.chain.first().copied().unwrap_or(0);
        if spec.bits == 32 {
            e[20..22].copy_from_slice(&((first >> 16) as u16).to_le_bytes());
        }
        e[26..28].copy_from_slice(&(first as u16).to_le_bytes());
        e[28..32].copy_from_slice(&(file.size as u32).to_le_bytes());
        if file.deleted {
            e[0] = 0xE5;
        }
        img.put(at, &e);
        // A deleted directory keeps its entries; only its chain is freed.
        if file.directory {
            let dir = cluster_at(first);
            let mut dot = [b' '; 32];
            dot[0] = b'.';
            dot[11] = 0x10;
            dot[26..28].copy_from_slice(&(first as u16).to_le_bytes());
            img.put(dir, &dot);
            dot[1] = b'.';
            dot[26..28].copy_from_slice(&(file.parent.unwrap_or(0) as u16).to_le_bytes());
            img.put(dir + 32, &dot);
            cursors.push((Some(first), dir + 64));
        }
    }
    fat_sectors
}

/// A file or directory of a synthetic exFAT volume.
pub(crate) struct ExFatFile<'a> {
    pub name: &'a str,
    /// First cluster of the parent directory, which must come earlier in the list; `None` for the root.
    pub parent: Option<u32>,
    /// Content size in bytes (a directory's allocated size).
    pub size: u64,
    /// First cluster; 0 for a file without content.
    pub first: u32,
    /// The cluster chain written to the FAT; empty for contiguous content without a FAT chain.
    pub chain: &'a [u32],
    pub directory: bool,
    /// The entry set is marked deleted.
    pub deleted: bool,
}

/// exFAT volume of `size` bytes at `offset` with one FAT copy per `fats`; the bitmap is at cluster 2,
/// the up-case table at 3 and the root directory spans clusters 4 and 5, with `files` after its label,
/// bitmap and up-case entries.
#[allow(clippy::too_many_arguments)]
pub(crate) fn exfat(
    img: &mut Image,
    offset: usize,
    size: usize,
    bps_shift: u8,
    spc_shift: u8,
    fats: u8,
    label: &str,
    files: &[ExFatFile<'_>],
) {
    let b = offset;
    let bps = 1u64 << bps_shift;
    let cluster = 1u64 << (bps_shift + spc_shift);
    let spc = cluster / bps;
    let volume_sectors = size as u64 / bps;
    let fat_offset = 24u64;
    let fat_length = ((volume_sectors / spc + 2) * 4).div_ceil(bps);
    let heap_offset = (fat_offset + u64::from(fats) * fat_length).div_ceil(spc) * spc;
    let cluster_count = (volume_sectors - heap_offset) / spc;
    img.put(b, &[0xEB, 0x76, 0x90]);
    img.put(b + 3, b"EXFAT   ");
    img.le64(b + 64, offset as u64 / bps);
    img.le64(b + 72, volume_sectors);
    img.le32(b + 80, fat_offset as u32);
    img.le32(b + 84, fat_length as u32);
    img.le32(b + 88, heap_offset as u32);
    img.le32(b + 92, cluster_count as u32);
    img.le32(b + 96, 4);
    img.le32(b + 100, 0xBEEF_0042);
    img.le16(b + 104, 0x0100);
    img.bytes[b + 108] = bps_shift;
    img.bytes[b + 109] = spc_shift;
    img.bytes[b + 110] = fats;
    img.bytes[b + 111] = 0x80;
    img.le16(b + 510, 0xAA55);
    let boot = img.bytes[b..b + bps as usize].to_vec();
    img.put(b + 12 * bps as usize, &boot);
    for f in 0..u64::from(fats) {
        let base = b + ((fat_offset + f * fat_length) * bps) as usize;
        for (i, v) in [
            0xFFFF_FFF8u32,
            0xFFFF_FFFF,
            0xFFFF_FFFF,
            0xFFFF_FFFF,
            5,
            0xFFFF_FFFF,
        ]
        .into_iter()
        .enumerate()
        {
            img.le32(base + 4 * i, v);
        }
        for file in files.iter().filter(|f| !f.deleted) {
            for (i, &c) in file.chain.iter().enumerate() {
                let next = file.chain.get(i + 1).copied().unwrap_or(0xFFFF_FFFF);
                img.le32(base + 4 * c as usize, next);
            }
        }
    }
    let cluster_at = |c: u32| b + (heap_offset * bps + (u64::from(c) - 2) * cluster) as usize;
    // The allocation bitmap: the bitmap, the up-case table, the root directory and every live file.
    let mut used: Vec<u64> = vec![2, 3, 4, 5];
    for file in files.iter().filter(|f| !f.deleted && f.size > 0 && f.first >= 2) {
        if file.chain.is_empty() {
            used.extend(u64::from(file.first)..u64::from(file.first) + file.size.div_ceil(cluster));
        } else {
            used.extend(file.chain.iter().map(|&c| u64::from(c)));
        }
    }
    for c in used.into_iter().filter(|&c| c - 2 < cluster_count) {
        let at = cluster_at(2) + ((c - 2) / 8) as usize;
        img.bytes[at] |= 1 << ((c - 2) % 8);
    }
    let root = cluster_at(4);
    let mut e = vec![0u8; 96];
    e[0] = 0x83;
    e[1] = label.encode_utf16().count() as u8;
    let l = utf16le(label);
    e[2..2 + l.len()].copy_from_slice(&l);
    e[32] = 0x81;
    e[52..56].copy_from_slice(&2u32.to_le_bytes());
    e[56..64].copy_from_slice(&cluster_count.div_ceil(8).to_le_bytes());
    e[64] = 0x82;
    e[84..88].copy_from_slice(&3u32.to_le_bytes());
    e[88..96].copy_from_slice(&5836u64.min(cluster).to_le_bytes());
    img.put(root, &e);
    let mut cursors: Vec<(Option<u32>, usize)> = vec![(None, root + 96)];
    for file in files {
        let slot = cursors
            .iter_mut()
            .find(|(parent, _)| *parent == file.parent)
            .expect("the parent directory comes earlier in the list");
        let at = slot.1;
        slot.1 += 96;
        let mut e = [0u8; 96];
        e[0] = if file.deleted { 0x05 } else { 0x85 };
        e[1] = 2;
        e[4..6].copy_from_slice(&(if file.directory { 0x10u16 } else { 0x20 }).to_le_bytes());
        e[32] = if file.deleted { 0x40 } else { 0xC0 };
        e[33] = 0x01 | if file.chain.is_empty() { 0x02 } else { 0 };
        e[35] = file.name.encode_utf16().count() as u8;
        e[40..48].copy_from_slice(&file.size.to_le_bytes());
        e[52..56].copy_from_slice(&file.first.to_le_bytes());
        e[56..64].copy_from_slice(&file.size.to_le_bytes());
        e[64] = if file.deleted { 0x41 } else { 0xC1 };
        let n = utf16le(file.name);
        e[66..66 + n.len()].copy_from_slice(&n);
        img.put(at, &e);
        if file.directory && !file.deleted {
            cursors.push((Some(file.first), cluster_at(file.first)));
        }
    }
}

/// How the journal of a synthetic ext volume is mapped.
pub(crate) enum ExtJournal<'a> {
    None,
    /// `(start block, blocks)` extents in the inode.
    Extents(&'a [(u64, u64)]),
    /// Block numbers through the classic map; the single-indirect block lives at `indirect`.
    BlockMap {
        blocks: &'a [u64],
        indirect: u64,
    },
}

/// How a regular file of a synthetic ext volume maps its content.
pub(crate) enum ExtMap<'a> {
    /// `(start block, blocks)` extents in the inode; a length above 32768 marks an unwritten extent.
    Extents(&'a [(u64, u64)]),
    /// Block numbers through the classic map; the single-indirect block lives at `indirect`.
    Blocks { blocks: &'a [u64], indirect: u64 },
    /// Content inside the inode.
    Inline,
}

/// A regular file of a synthetic ext volume.
pub(crate) struct ExtFile<'a> {
    /// Inode number, 12 or more, in any group.
    pub inode: u64,
    pub size: u64,
    pub map: ExtMap<'a>,
    /// Link count; 0 marks a deleted inode.
    pub links: u16,
}

/// Parameters of a synthetic ext volume.
pub(crate) struct Ext<'a> {
    pub block: u64,
    pub blocks_per_group: u64,
    pub inodes_per_group: u64,
    pub inode_size: u64,
    pub sparse_super: bool,
    pub gdt_csum: bool,
    pub uninit_groups: &'a [u64],
    pub extents_feature: bool,
    pub journal: ExtJournal<'a>,
    pub label: &'a str,
    pub files: &'a [ExtFile<'a>],
}

/// Write an extent tree of depth 0 with `extents` into the block map area of `inode`.
fn inode_extents(inode: &mut [u8], extents: &[(u64, u64)]) {
    inode[32..36].copy_from_slice(&0x0008_0000u32.to_le_bytes());
    inode[40..42].copy_from_slice(&0xF30Au16.to_le_bytes());
    inode[42..44].copy_from_slice(&(extents.len() as u16).to_le_bytes());
    inode[44..46].copy_from_slice(&4u16.to_le_bytes());
    let mut logical = 0u32;
    for (i, &(start, len)) in extents.iter().enumerate() {
        let e = 52 + 12 * i;
        inode[e..e + 4].copy_from_slice(&logical.to_le_bytes());
        inode[e + 4..e + 6].copy_from_slice(&(len as u16).to_le_bytes());
        inode[e + 6..e + 8].copy_from_slice(&((start >> 32) as u16).to_le_bytes());
        inode[e + 8..e + 12].copy_from_slice(&(start as u32).to_le_bytes());
        logical += (len % 32768) as u32;
    }
}

/// Write a classic block map with `blocks` into `inode`, the pointers past the twelfth into the
/// single-indirect block at `indirect`.
fn inode_blocks(img: &mut Image, offset: usize, block: u64, inode: &mut [u8], blocks: &[u64], indirect: u64) {
    for (i, &blk) in blocks.iter().take(12).enumerate() {
        inode[40 + 4 * i..44 + 4 * i].copy_from_slice(&(blk as u32).to_le_bytes());
    }
    if blocks.len() > 12 {
        inode[88..92].copy_from_slice(&(indirect as u32).to_le_bytes());
        let at = offset + (indirect * block) as usize;
        for (i, &blk) in blocks[12..].iter().enumerate() {
            img.le32(at + 4 * i, blk as u32);
        }
    }
}

/// Block numbers of one group's bitmaps and inode table.
pub(crate) struct ExtGroup {
    pub block_bitmap: u64,
    pub inode_bitmap: u64,
    pub inode_table: u64,
    pub has_super: bool,
}

/// ext volume of `size` bytes at `offset`; returns the per-group layout and the descriptor table size
/// in blocks.
pub(crate) fn ext(img: &mut Image, offset: usize, size: usize, spec: &Ext<'_>) -> (Vec<ExtGroup>, u64) {
    let block = spec.block;
    let fdb = u64::from(block == 1024);
    let blocks = size as u64 / block;
    let groups = (blocks - fdb).div_ceil(spec.blocks_per_group);
    let gdt_blocks = (groups * 32).div_ceil(block);
    let has_super = |g: u64| -> bool {
        if !spec.sparse_super || g <= 1 {
            return true;
        }
        [3u64, 5, 7].iter().any(|&base| {
            let mut v = base;
            while v < g {
                v *= base;
            }
            v == g
        })
    };
    let mut layout = Vec::new();
    for g in 0..groups {
        let start = fdb + g * spec.blocks_per_group;
        let k = if has_super(g) { 1 + gdt_blocks } else { 0 };
        layout.push(ExtGroup {
            block_bitmap: start + k,
            inode_bitmap: start + k + 1,
            inode_table: start + k + 2,
            has_super: has_super(g),
        });
    }
    let mut sb = vec![0u8; 1024];
    let put32 = |sb: &mut Vec<u8>, off: usize, v: u32| sb[off..off + 4].copy_from_slice(&v.to_le_bytes());
    let put16 = |sb: &mut Vec<u8>, off: usize, v: u16| sb[off..off + 2].copy_from_slice(&v.to_le_bytes());
    put32(&mut sb, 0, (spec.inodes_per_group * groups) as u32);
    put32(&mut sb, 4, blocks as u32);
    put32(&mut sb, 20, fdb as u32);
    put32(&mut sb, 24, block.trailing_zeros() - 10);
    put32(&mut sb, 28, block.trailing_zeros() - 10);
    put32(&mut sb, 32, spec.blocks_per_group as u32);
    put32(&mut sb, 36, spec.blocks_per_group as u32);
    put32(&mut sb, 40, spec.inodes_per_group as u32);
    put16(&mut sb, 56, 0xEF53);
    put16(&mut sb, 58, 1);
    put16(&mut sb, 60, 1);
    put32(&mut sb, 76, 1);
    put32(&mut sb, 84, 11);
    put16(&mut sb, 88, spec.inode_size as u16);
    let has_journal = !matches!(spec.journal, ExtJournal::None);
    put32(&mut sb, 92, if has_journal { 0x4 } else { 0 });
    put32(&mut sb, 96, 0x2 | if spec.extents_feature { 0x40 } else { 0 });
    put32(
        &mut sb,
        100,
        u32::from(spec.sparse_super) | if spec.gdt_csum { 0x10 } else { 0 },
    );
    sb[104..120].copy_from_slice(&[0xAB; 16]);
    sb[120..120 + spec.label.len()].copy_from_slice(spec.label.as_bytes());
    if has_journal {
        put32(&mut sb, 224, 8);
    }
    let mut gdt = vec![0u8; (gdt_blocks * block) as usize];
    for (g, grp) in layout.iter().enumerate() {
        let d = &mut gdt[g * 32..(g + 1) * 32];
        d[..4].copy_from_slice(&(grp.block_bitmap as u32).to_le_bytes());
        d[4..8].copy_from_slice(&(grp.inode_bitmap as u32).to_le_bytes());
        d[8..12].copy_from_slice(&(grp.inode_table as u32).to_le_bytes());
        if spec.uninit_groups.contains(&(g as u64)) {
            d[18..20].copy_from_slice(&1u16.to_le_bytes());
        }
    }
    for (g, grp) in layout.iter().enumerate() {
        if !grp.has_super {
            continue;
        }
        let start = fdb + g as u64 * spec.blocks_per_group;
        let mut copy = sb.clone();
        put16(&mut copy, 0x5A, g as u16);
        let at = if g == 0 { 1024 } else { (start * block) as usize };
        img.put(offset + at, &copy);
        img.put(offset + ((start + 1) * block) as usize, &gdt);
    }
    let inode_at = offset + (layout[0].inode_table * block) as usize + 7 * spec.inode_size as usize;
    let mut inode = vec![0u8; spec.inode_size as usize];
    inode[..2].copy_from_slice(&0x8180u16.to_le_bytes());
    inode[26..28].copy_from_slice(&1u16.to_le_bytes());
    match spec.journal {
        ExtJournal::None => {}
        ExtJournal::Extents(extents) => {
            let total: u64 = extents.iter().map(|e| e.1).sum();
            inode[4..8].copy_from_slice(&((total * block) as u32).to_le_bytes());
            inode_extents(&mut inode, extents);
        }
        ExtJournal::BlockMap { blocks, indirect } => {
            inode[4..8].copy_from_slice(&((blocks.len() as u64 * block) as u32).to_le_bytes());
            inode_blocks(img, offset, block, &mut inode, blocks, indirect);
        }
    }
    img.put(inode_at, &inode);
    for file in spec.files {
        let group = ((file.inode - 1) / spec.inodes_per_group) as usize;
        let index = (file.inode - 1) % spec.inodes_per_group;
        let at = offset + (layout[group].inode_table * block) as usize + (index * spec.inode_size) as usize;
        let mut inode = vec![0u8; spec.inode_size as usize];
        inode[..2].copy_from_slice(&0x81A4u16.to_le_bytes());
        inode[4..8].copy_from_slice(&(file.size as u32).to_le_bytes());
        inode[26..28].copy_from_slice(&file.links.to_le_bytes());
        inode[108..112].copy_from_slice(&((file.size >> 32) as u32).to_le_bytes());
        match file.map {
            ExtMap::Extents(extents) => inode_extents(&mut inode, extents),
            ExtMap::Blocks { blocks, indirect } => {
                inode_blocks(img, offset, block, &mut inode, blocks, indirect);
            }
            ExtMap::Inline => inode[32..36].copy_from_slice(&0x1000_0000u32.to_le_bytes()),
        }
        img.put(at, &inode);
    }
    (layout, gdt_blocks)
}

/// HFS+ volume: header, alternate header, one extent per special file and an in-volume journal.
/// A file of a synthetic HFS+ volume: its name, its data fork's logical size and first extent (start
/// block, block count).
pub(crate) struct HfsFile<'a> {
    pub name: &'a str,
    pub size: u64,
    pub start: u32,
    pub blocks: u32,
}

/// HFS+ volume of `size` bytes at `offset` with the allocation, extents-overflow, catalog and attributes
/// forks in `forks` (start block, block count). The catalog holds a header node (node size 4096) and,
/// when `files` is not empty, one leaf node with a folder thread, a folder and one file record per file.
pub(crate) fn hfsplus(
    img: &mut Image,
    offset: usize,
    size: usize,
    block: u32,
    forks: [(u32, u32); 4],
    journal: Option<(u32, u64, u64)>,
    files: &[HfsFile<'_>],
) {
    let mut h = vec![0u8; 512];
    h[..2].copy_from_slice(&0x482Bu16.to_be_bytes());
    h[2..4].copy_from_slice(&4u16.to_be_bytes());
    let attributes: u32 = if journal.is_some() { 1 << 13 } else { 0 } | 1 << 8;
    h[4..8].copy_from_slice(&attributes.to_be_bytes());
    if let Some((info_block, _, _)) = journal {
        h[12..16].copy_from_slice(&info_block.to_be_bytes());
    }
    h[40..44].copy_from_slice(&block.to_be_bytes());
    h[44..48].copy_from_slice(&((size as u64 / u64::from(block)) as u32).to_be_bytes());
    h[104..112].copy_from_slice(&[0xA5; 8]);
    for (i, &(start, count)) in forks.iter().enumerate() {
        let f = 112 + 80 * i;
        h[f..f + 8].copy_from_slice(&(u64::from(count) * u64::from(block)).to_be_bytes());
        h[f + 12..f + 16].copy_from_slice(&count.to_be_bytes());
        h[f + 16..f + 20].copy_from_slice(&start.to_be_bytes());
        h[f + 20..f + 24].copy_from_slice(&count.to_be_bytes());
    }
    img.put(offset + 1024, &h);
    img.put(offset + size - 1024, &h);
    const NODE: usize = 4096;
    let catalog = offset + forks[2].0 as usize * block as usize;
    let mut header = vec![0u8; NODE];
    header[8] = 1;
    header[10..12].copy_from_slice(&3u16.to_be_bytes());
    header[14..16].copy_from_slice(&1u16.to_be_bytes());
    let leaf = u32::from(!files.is_empty());
    header[16..20].copy_from_slice(&leaf.to_be_bytes());
    // Leaf records (the B-tree header's count; the walk does not read it).
    header[20..24].copy_from_slice(&((files.len() + 2) as u32 * leaf).to_be_bytes());
    header[24..28].copy_from_slice(&leaf.to_be_bytes());
    header[28..32].copy_from_slice(&leaf.to_be_bytes());
    header[32..34].copy_from_slice(&(NODE as u16).to_be_bytes());
    header[34..36].copy_from_slice(&516u16.to_be_bytes());
    header[36..40].copy_from_slice(&((forks[2].1 as usize * block as usize / NODE) as u32).to_be_bytes());
    img.put(catalog, &header);
    if !files.is_empty() {
        let mut node = vec![0u8; NODE];
        node[8] = 0xFF;
        node[9] = 1;
        let key = |parent: u32, name: &str| {
            let units: Vec<u16> = name.encode_utf16().collect();
            let mut k = Vec::new();
            k.extend_from_slice(&((6 + 2 * units.len()) as u16).to_be_bytes());
            k.extend_from_slice(&parent.to_be_bytes());
            k.extend_from_slice(&(units.len() as u16).to_be_bytes());
            for u in units {
                k.extend_from_slice(&u.to_be_bytes());
            }
            k
        };
        let mut records: Vec<Vec<u8>> = Vec::new();
        // The folder thread of the root and the root folder itself: records the walk must skip.
        let mut thread = key(2, "");
        thread.extend_from_slice(&3u16.to_be_bytes());
        thread.extend_from_slice(&[0u8; 10]);
        records.push(thread);
        let folder_record = |parent: u32, name: &str, id: u32| {
            let mut r = key(parent, name);
            let mut body = vec![0u8; 88];
            body[..2].copy_from_slice(&1u16.to_be_bytes());
            body[8..12].copy_from_slice(&id.to_be_bytes());
            r.extend_from_slice(&body);
            r
        };
        records.push(folder_record(1, "Macintosh HD", 2));
        // A file named "a/b/c.txt" lies in folder "b" of folder "a": each folder gets a record (number
        // from 50 on) the first time it is named.
        let mut folders: Vec<(u32, String, u32)> = Vec::new();
        for (i, f) in files.iter().enumerate() {
            let mut parent = 2u32;
            let mut parts: Vec<&str> = f.name.split('/').collect();
            let name = parts.pop().unwrap_or_default();
            for part in parts {
                parent = match folders.iter().find(|(p, n, _)| *p == parent && n == part) {
                    Some(&(_, _, id)) => id,
                    None => {
                        let id = 50 + folders.len() as u32;
                        folders.push((parent, part.to_owned(), id));
                        records.push(folder_record(parent, part, id));
                        id
                    }
                };
            }
            let mut r = key(parent, name);
            let mut body = vec![0u8; 248];
            body[..2].copy_from_slice(&2u16.to_be_bytes());
            body[8..12].copy_from_slice(&(100 + i as u32).to_be_bytes());
            body[88..96].copy_from_slice(&f.size.to_be_bytes());
            body[100..104].copy_from_slice(&f.blocks.to_be_bytes());
            body[104..108].copy_from_slice(&f.start.to_be_bytes());
            body[108..112].copy_from_slice(&f.blocks.to_be_bytes());
            r.extend_from_slice(&body);
            records.push(r);
        }
        node[10..12].copy_from_slice(&(records.len() as u16).to_be_bytes());
        let mut pos = 14usize;
        for (i, r) in records.iter().enumerate() {
            node[pos..pos + r.len()].copy_from_slice(r);
            let slot = NODE - 2 * (i + 1);
            node[slot..slot + 2].copy_from_slice(&(pos as u16).to_be_bytes());
            pos += r.len();
        }
        img.put(catalog + NODE, &node);
    }
    if let Some((info_block, j_offset, j_size)) = journal {
        let at = offset + info_block as usize * block as usize;
        img.be32(at, 1);
        img.be64(at + 36, j_offset);
        img.be64(at + 44, j_size);
    }
}

/// APFS container superblock with contiguous checkpoint areas and an object map.
pub(crate) fn apfs(
    img: &mut Image,
    offset: usize,
    size: usize,
    block: u32,
    desc: (u64, u32),
    data: (u64, u32),
    omap: (u64, u64),
) {
    let b = offset;
    let (omap, omap_root) = omap;
    img.le32(b + 32, 0x4253_584E);
    img.le32(b + 36, block);
    img.le64(b + 40, size as u64 / u64::from(block));
    img.put(b + 72, &[0x5C; 16]);
    img.le32(b + 104, desc.1);
    img.le32(b + 108, data.1);
    img.le64(b + 112, desc.0);
    img.le64(b + 120, data.0);
    img.le64(b + 160, omap);
    img.le64(b + (omap * u64::from(block)) as usize + 48, omap_root);
}

/// A file of a synthetic APFS volume: name, size and first extent (physical block, length in bytes).
pub(crate) struct ApfsFile<'a> {
    pub name: &'a str,
    pub size: u64,
    pub extent: (u64, u64),
}

/// One volume "Data" in a container made by [`apfs`] at `offset` whose object map is `(omap, omap_root)`:
/// the container map sends volume oid 1026 to block 70, whose object map (block 71, tree 72) sends the
/// file-system tree's oid 1028 to block 73, a root leaf with an inode and a file extent per file.
pub(crate) fn apfs_volume(
    img: &mut Image,
    offset: usize,
    block: u32,
    omap_root: u64,
    encrypted: bool,
    files: &[ApfsFile<'_>],
) {
    let bs = block as usize;
    let at = |n: u64| offset + n as usize * bs;
    img.le32(offset + 180, 100);
    img.le64(offset + 184, 1026);
    // A root leaf with fixed-size records: object map entries (oid, xid) -> (flags, size, paddr).
    let omap_leaf = |img: &mut Image, node: u64, oid: u64, paddr: u64| {
        let n = at(node);
        img.le32(n + 24, 0x4000_0002);
        img.le16(n + 32, 0x7);
        img.le32(n + 36, 1);
        img.le16(n + 40, 0);
        img.le16(n + 42, 4);
        img.le16(n + 56, 0);
        img.le16(n + 58, 16);
        img.le64(n + 60, oid);
        img.le64(n + 68, 1);
        let value = n + bs - 40 - 16;
        img.le32(value + 4, block);
        img.le64(value + 8, paddr);
    };
    omap_leaf(img, omap_root, 1026, 70);
    let sb = at(70);
    img.le32(sb + 32, 0x4253_5041);
    img.le64(sb + 128, 71);
    img.le64(sb + 136, 1028);
    img.le64(sb + 264, u64::from(!encrypted));
    img.put(sb + 704, b"Data");
    img.le64(at(71) + 48, 72);
    omap_leaf(img, 72, 1028, 73);
    // The file-system tree: a root leaf with variable-size records.
    let mut records: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for (i, f) in files.iter().enumerate() {
        let id = 16 + i as u64;
        let mut name = f.name.as_bytes().to_vec();
        name.push(0);
        let name_padded = name.len().div_ceil(8) * 8;
        let mut inode = vec![0u8; 92];
        // In the root folder (inode 2).
        inode[..8].copy_from_slice(&2u64.to_le_bytes());
        inode[8..16].copy_from_slice(&id.to_le_bytes());
        inode[80..82].copy_from_slice(&0o100_644u16.to_le_bytes());
        let mut blob = Vec::new();
        blob.extend_from_slice(&2u16.to_le_bytes());
        blob.extend_from_slice(&((name_padded + 40) as u16).to_le_bytes());
        blob.extend_from_slice(&[4, 0]);
        blob.extend_from_slice(&(name.len() as u16).to_le_bytes());
        blob.extend_from_slice(&[8, 0]);
        blob.extend_from_slice(&40u16.to_le_bytes());
        blob.extend_from_slice(&name);
        blob.resize(12 + name_padded, 0);
        let mut stream = vec![0u8; 40];
        stream[..8].copy_from_slice(&f.size.to_le_bytes());
        blob.extend_from_slice(&stream);
        inode.extend_from_slice(&blob);
        records.push(((id | 3 << 60).to_le_bytes().to_vec(), inode));
        let mut key = (id | 8 << 60).to_le_bytes().to_vec();
        key.extend_from_slice(&0u64.to_le_bytes());
        let mut value = vec![0u8; 24];
        value[..8].copy_from_slice(&f.extent.1.to_le_bytes());
        value[8..16].copy_from_slice(&f.extent.0.to_le_bytes());
        records.push((key, value));
    }
    let n = at(73);
    img.le32(n + 24, 0x2);
    img.le16(n + 32, 0x3);
    img.le32(n + 36, records.len() as u32);
    let toc_len = 8 * records.len();
    img.le16(n + 40, 0);
    img.le16(n + 42, toc_len as u16);
    let keys = n + 56 + toc_len;
    let values_end = n + bs - 40;
    let (mut k, mut v) = (0usize, 0usize);
    for (i, (key, value)) in records.iter().enumerate() {
        v += value.len();
        let e = n + 56 + 8 * i;
        img.le16(e, k as u16);
        img.le16(e + 2, key.len() as u16);
        img.le16(e + 4, v as u16);
        img.le16(e + 6, value.len() as u16);
        img.put(keys + k, key);
        img.put(values_end - v, value);
        k += key.len();
    }
}

/// Btrfs on one device: superblock at 64 KiB with one system chunk `(logical 1 MiB, physical 1 MiB,
/// 4 MiB)` holding the chunk-tree leaf, which lists that chunk and a metadata chunk `(logical 5 MiB,
/// physical 8 MiB, 8 MiB)`.
/// A file of a synthetic Btrfs volume: name, size and its first data extent as (logical address within
/// the data chunk at logical 16 MiB, length); `None` keeps the content inline in the tree.
pub(crate) struct BtrfsFile<'a> {
    pub name: &'a str,
    pub size: u64,
    pub extent: Option<(u64, u64)>,
    pub compressed: bool,
}

/// Btrfs volume of `size` bytes (at least 20 MiB) at `offset`: a system chunk (logical 1 MiB at 1 MiB),
/// a metadata chunk (logical 5 MiB at 8 MiB, holding the root tree at logical 5 MiB and the filesystem
/// tree at 5 MiB + 16 KiB) and a data chunk (logical 16 MiB at 16 MiB, 4 MiB), with `files` in the
/// filesystem tree as inodes 257 on.
pub(crate) fn btrfs(img: &mut Image, offset: usize, size: usize, label: &str, files: &[BtrfsFile<'_>]) {
    let b = offset + 65536;
    let sys_logical = 1u64 << 20;
    let sys_physical = 1u64 << 20;
    let sys_len = 4u64 << 20;
    let meta_logical = 5u64 << 20;
    let meta_physical = 8u64 << 20;
    let meta_len = 8u64 << 20;
    let data_logical = 16u64 << 20;
    let data_physical = 16u64 << 20;
    let data_len = 4u64 << 20;
    img.put(b + 32, &[0x77; 16]);
    img.le64(b + 48, 65536);
    img.put(b + 64, b"_BHRfS_M");
    img.le64(b + 72, 7);
    img.le64(b + 80, meta_logical);
    img.le64(b + 88, sys_logical);
    img.le64(b + 112, size as u64);
    img.le32(b + 144, 4096);
    img.le32(b + 148, 16384);
    img.le32(b + 152, 16384);
    img.le32(b + 156, 4096);
    img.le64(b + 201, 1);
    img.le64(b + 201 + 8, size as u64);
    img.put(b + 0x12B, label.as_bytes());
    let chunk = |logical: u64, length: u64, flags: u64, physical: u64| -> Vec<u8> {
        let mut c = vec![0u8; 17 + 80];
        c[..8].copy_from_slice(&256u64.to_le_bytes());
        c[8] = 228;
        c[9..17].copy_from_slice(&logical.to_le_bytes());
        let k = &mut c[17..];
        k[..8].copy_from_slice(&length.to_le_bytes());
        k[8..16].copy_from_slice(&3u64.to_le_bytes());
        k[16..24].copy_from_slice(&65536u64.to_le_bytes());
        k[24..32].copy_from_slice(&flags.to_le_bytes());
        k[32..36].copy_from_slice(&4096u32.to_le_bytes());
        k[36..40].copy_from_slice(&4096u32.to_le_bytes());
        k[40..44].copy_from_slice(&4096u32.to_le_bytes());
        k[44..46].copy_from_slice(&1u16.to_le_bytes());
        k[46..48].copy_from_slice(&1u16.to_le_bytes());
        k[48..56].copy_from_slice(&1u64.to_le_bytes());
        k[56..64].copy_from_slice(&physical.to_le_bytes());
        c
    };
    let sys = chunk(sys_logical, sys_len, 0x2, sys_physical);
    img.le32(b + 160, sys.len() as u32);
    img.put(b + 0x32B, &sys);
    let node = offset + sys_physical as usize;
    img.put(node + 32, &[0x77; 16]);
    img.le64(node + 48, sys_logical);
    img.le64(node + 80, 7);
    img.le64(node + 88, 3);
    img.le32(node + 96, 3);
    img.bytes[node + 100] = 0;
    let meta = chunk(meta_logical, meta_len, 0x4, meta_physical);
    let data = chunk(data_logical, data_len, 0x1, data_physical);
    for (i, c) in [&sys, &meta, &data].into_iter().enumerate() {
        let item = node + 101 + 25 * i;
        img.put(item, &c[..17]);
        let data_off = 100 + 80 * i;
        img.le32(item + 17, data_off as u32);
        img.le32(item + 21, 80);
        img.put(node + 101 + data_off, &c[17..]);
    }
    // A leaf holding `items` (object id, type, offset, data) at logical address `logical`.
    let mut leaf = |logical: u64, items: &[(u64, u8, u64, Vec<u8>)]| {
        let at = offset + (meta_physical + (logical - meta_logical)) as usize;
        img.le64(at + 48, logical);
        img.le32(at + 96, items.len() as u32);
        img.bytes[at + 100] = 0;
        let mut end = 16384 - 101;
        for (i, (id, kind, off, data)) in items.iter().enumerate() {
            end -= data.len();
            let item = at + 101 + 25 * i;
            img.le64(item, *id);
            img.bytes[item + 8] = *kind;
            img.le64(item + 9, *off);
            img.le32(item + 17, end as u32);
            img.le32(item + 21, data.len() as u32);
            img.put(at + 101 + end, data);
        }
    };
    let fs_tree = meta_logical + 16384;
    let mut root_item = vec![0u8; 439];
    root_item[176..184].copy_from_slice(&fs_tree.to_le_bytes());
    leaf(meta_logical, &[(5, 132, 0, root_item)]);
    let mut items: Vec<(u64, u8, u64, Vec<u8>)> = Vec::new();
    for (i, f) in files.iter().enumerate() {
        let id = 257 + i as u64;
        let mut inode = vec![0u8; 160];
        inode[16..24].copy_from_slice(&f.size.to_le_bytes());
        inode[52..56].copy_from_slice(&0o100_644u32.to_le_bytes());
        items.push((id, 1, 0, inode));
        let mut name = vec![0u8; 10];
        name[8..10].copy_from_slice(&(f.name.len() as u16).to_le_bytes());
        name.extend_from_slice(f.name.as_bytes());
        items.push((id, 12, 256, name));
        let mut extent = vec![0u8; 53];
        extent[8..16].copy_from_slice(&f.size.to_le_bytes());
        match f.extent {
            Some((logical, len)) => {
                extent[16] = u8::from(f.compressed);
                extent[20] = 1;
                extent[21..29].copy_from_slice(&(data_logical + logical).to_le_bytes());
                extent[29..37].copy_from_slice(&len.to_le_bytes());
                extent[45..53].copy_from_slice(&len.to_le_bytes());
            }
            None => {
                extent.truncate(21);
                extent.extend_from_slice(&vec![b'x'; f.size as usize]);
            }
        }
        items.push((id, 108, 0, extent));
    }
    leaf(fs_tree, &items);
}

/// XFS with two allocation groups of 4 KiB blocks, an internal log of 64 blocks at AG 1 block 8 and
/// the root inode 128 (AG 0, block 16).
pub(crate) fn xfs(img: &mut Image, offset: usize, size: usize, label: &str) {
    let b = offset;
    let dblocks = size as u64 / 4096;
    let agblocks = dblocks / 2;
    let agblklog = 64 - (agblocks - 1).leading_zeros();
    img.put(b, b"XFSB");
    img.be32(b + 4, 4096);
    img.be64(b + 8, dblocks);
    img.put(b + 32, &[0x3D; 16]);
    img.be64(b + 48, (1u64 << agblklog) | 8);
    img.be64(b + 56, 128);
    img.be32(b + 84, agblocks as u32);
    img.be32(b + 88, 2);
    img.be32(b + 96, 64);
    img.be16(b + 100, 0xB4B5);
    img.be16(b + 102, 512);
    img.be16(b + 104, 512);
    img.be16(b + 106, 8);
    img.put(b + 108, label.as_bytes());
    img.bytes[b + 120] = 12;
    img.bytes[b + 121] = 9;
    img.bytes[b + 122] = 9;
    img.bytes[b + 123] = 3;
    img.bytes[b + 124] = agblklog as u8;
}

/// One inode of a synthetic XFS volume: mode type bits, size, and the first extent as (file offset,
/// filesystem block, block count).
pub(crate) struct XfsInode {
    pub mode: u16,
    pub size: u64,
    pub extent: (u64, u64, u64),
}

/// The inode B-tree of AG 0 of a volume made by [`xfs`] at `offset`: its AGI (sector 2) with the tree's
/// root in block 3, a leaf record for the chunk at inode 128 (block 16, the root directory's chunk) in
/// which `inodes` are in use from index 0 on, version 3 inodes of 512 bytes in extents format.
pub(crate) fn xfs_inodes(img: &mut Image, offset: usize, inodes: &[XfsInode]) {
    let b = offset;
    img.put(b + 1024, b"XAGI");
    img.be32(b + 1024 + 20, 3);
    let leaf = b + 3 * 4096;
    img.put(leaf, b"IAB3");
    img.be16(leaf + 4, 0);
    img.be16(leaf + 6, 1);
    img.be32(leaf + 56, 128);
    let free = !((1u64 << inodes.len()) - 1);
    img.be64(leaf + 56 + 8, free);
    for (i, ino) in inodes.iter().enumerate() {
        let at = b + 16 * 4096 + i * 512;
        img.put(at, b"IN");
        img.be16(at + 2, ino.mode | 0o644);
        img.bytes[at + 4] = 3;
        img.bytes[at + 5] = 2;
        img.be64(at + 56, ino.size);
        img.be32(at + 76, 1);
        let (startoff, startblock, count) = ino.extent;
        img.be64(at + 176, (startoff << 9) | (startblock >> 43));
        img.be64(at + 184, (startblock << 21) | count);
    }
}

pub(crate) fn zfs(img: &mut Image, offset: usize) {
    img.le64(offset + 128 * 1024, 0x0000_0000_00BA_B10C);
    img.le64(offset + 256 * 1024 + 128 * 1024, 0x0000_0000_00BA_B10C);
}

pub(crate) fn luks1(img: &mut Image, offset: usize, payload_sectors: u32) {
    img.put(offset, b"LUKS\xba\xbe");
    img.be16(offset + 6, 1);
    img.put(offset + 8, b"aes");
    img.be32(offset + 104, payload_sectors);
    img.put(offset + 168, b"11111111-2222-3333-4444-555555555555");
}

pub(crate) fn luks2(img: &mut Image, offset: usize, hdr_size: u64, data_offset: u64, label: &str) {
    img.put(offset, b"LUKS\xba\xbe");
    img.be16(offset + 6, 2);
    img.be64(offset + 8, hdr_size);
    img.put(offset + 24, label.as_bytes());
    img.put(offset + 168, b"66666666-7777-8888-9999-000000000000");
    let json = format!(
        "{{\"keyslots\":{{}},\"segments\":{{\"0\":{{\"type\":\"crypt\",\"offset\":\"{data_offset}\",\"size\":\"dynamic\"}}}},\"config\":{{\"json_size\":\"12288\",\"keyslots_size\":\"16744448\"}}}}"
    );
    img.put(offset + 4096, json.as_bytes());
    img.put(offset + hdr_size as usize, b"LUKS\xba\xbe");
}

pub(crate) fn lvm(img: &mut Image, offset: usize, size: u64, metadata: (u64, u64)) {
    let b = offset + 512;
    img.put(b, b"LABELONE");
    img.le64(b + 8, 1);
    img.le32(b + 20, 32);
    img.put(b + 24, b"LVM2 001");
    let pv = b + 32;
    img.put(pv, b"abcdefghijklmnopqrstuvwxyz012345");
    img.le64(pv + 32, size);
    img.le64(pv + 40, 1 << 20);
    img.le64(pv + 48, 0);
    img.le64(pv + 72, metadata.0);
    img.le64(pv + 80, metadata.1);
}

pub(crate) fn md(img: &mut Image, offset: usize, name: &str) {
    let b = offset + 4096;
    img.le32(b, 0xA92B_4EFC);
    img.le32(b + 4, 1);
    img.put(b + 16, &[0x42; 16]);
    img.put(b + 32, name.as_bytes());
}

pub(crate) fn swap(img: &mut Image, offset: usize, pages: u32, label: &str) {
    img.le32(offset + 1024, 1);
    img.le32(offset + 1028, pages - 1);
    img.put(offset + 1036, &[0x11; 16]);
    img.put(offset + 1052, label.as_bytes());
    img.put(offset + 4086, b"SWAPSPACE2");
}

pub(crate) fn refs(img: &mut Image, offset: usize, size: usize) {
    img.put(offset + 3, b"ReFS    ");
    img.put(offset + 16, b"FSRS");
    img.le64(offset + 0x18, size as u64 / 512);
    img.le32(offset + 0x20, 512);
    img.le32(offset + 0x24, 8);
    img.le64(offset + 0x38, 0x0102_0304_0506_0708);
}

pub(crate) fn bitlocker(img: &mut Image, offset: usize) {
    img.put(offset, &[0xEB, 0x58, 0x90]);
    img.put(offset + 3, b"-FVE-FS-");
    img.le16(offset + 510, 0xAA55);
}
