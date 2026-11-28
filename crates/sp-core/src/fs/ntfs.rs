//! NTFS: boot sector and its backup at the end of the volume, then the system files reached through
//! the master file table: `$MFT` itself, `$MFTMirr`, `$LogFile`, `$Bitmap` and the change journal
//! `$UsnJrnl:$J`. The MFT position comes from the boot sector, never from a fixed cluster number.
//! Then every record of the MFT is read once for the file heads: the first extent of the unnamed
//! `$DATA` stream of every file in use whose content is not resident in its record.

use super::{
    le16, le32, le64, regions_from_runs, utf16_text, Filesystem, Folders, FsError, FsKind, RegionKind, Runs,
    Scan, Vol,
};

pub(super) mod free;

const OEM: &[u8; 8] = b"NTFS    ";
/// Update-sequence stride: fixups protect every 512 bytes of a record.
const FIXUP_STRIDE: usize = 512;
const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
const ATTR_FILE_NAME: u32 = 0x30;
const ATTR_VOLUME_NAME: u32 = 0x60;
const ATTR_DATA: u32 = 0x80;
const ATTR_INDEX_ALLOCATION: u32 = 0xA0;
/// Record number of the root directory.
const RECORD_ROOT: u64 = 5;
const ATTR_END: u32 = 0xFFFF_FFFF;
const RECORD_MFT_MIRROR: u64 = 1;
const RECORD_LOG_FILE: u64 = 2;
const RECORD_VOLUME: u64 = 3;
const RECORD_BITMAP: u64 = 6;
const RECORD_EXTEND: u64 = 11;
/// Records searched for `$UsnJrnl`, which lives in `$Extend` and is created early in the volume's life.
const USN_SEARCH_RECORDS: u64 = 256;
/// Most runs decoded from one attribute.
const MAX_RUNS: usize = 4096;
/// First record of ordinary files: records 0-15 are the system files, 16-23 are reserved.
const FIRST_FILE_RECORD: u64 = 24;
/// Records read per device access while walking the MFT for file heads.
const WALK_RECORDS: u64 = 1024;
/// Most bytes read from a non-resident attribute list.
const MAX_LIST_BYTES: u64 = 256 * 1024;
/// The record number inside an MFT reference; the upper 16 bits hold the sequence number.
const REFERENCE_MASK: u64 = 0xFFFF_FFFF_FFFF;

struct Geometry {
    bps: u64,
    cluster: u64,
    record: u64,
    total_sectors: u64,
    mft_lcn: u64,
    mft_mirror_lcn: u64,
}

fn geometry(b: &[u8]) -> Option<Geometry> {
    let bps = u64::from(le16(b, 11));
    if !(256..=4096).contains(&bps) || !bps.is_power_of_two() || le16(b, 510) != 0xAA55 {
        return None;
    }
    let raw = b[13];
    let spc: u64 = match raw {
        0 => return None,
        1..=0x80 => u64::from(raw),
        _ => 1u64.checked_shl(256 - u32::from(raw))?,
    };
    if !spc.is_power_of_two() {
        return None;
    }
    let cluster = bps * spc;
    if cluster > 64 * 1024 * 1024 {
        return None;
    }
    let total_sectors = le64(b, 40);
    let cpr = b[64] as i8;
    let record = if cpr < 0 {
        1u64.checked_shl(u32::from(cpr.unsigned_abs()))?
    } else {
        u64::from(cpr as u8) * cluster
    };
    if total_sectors == 0 || !(256..=65536).contains(&record) || !record.is_power_of_two() {
        return None;
    }
    Some(Geometry {
        bps,
        cluster,
        record,
        total_sectors,
        mft_lcn: le64(b, 48),
        mft_mirror_lcn: le64(b, 56),
    })
}

/// One extent of a non-resident attribute, in clusters. `lcn` is `None` for a sparse run.
#[derive(Debug, Clone, Copy)]
struct Run {
    vcn: u64,
    lcn: Option<u64>,
    clusters: u64,
}

/// Decode a data-run list.
fn decode_runs(b: &[u8]) -> Vec<Run> {
    let mut runs = Vec::new();
    let mut pos = 0usize;
    let mut lcn: i64 = 0;
    let mut vcn: u64 = 0;
    while pos < b.len() && runs.len() < MAX_RUNS {
        let header = b[pos];
        if header == 0 {
            break;
        }
        let len_bytes = usize::from(header & 0x0F);
        let off_bytes = usize::from(header >> 4);
        if len_bytes == 0 || len_bytes > 8 || off_bytes > 8 || pos + 1 + len_bytes + off_bytes > b.len() {
            break;
        }
        let mut clusters = 0u64;
        for i in (0..len_bytes).rev() {
            clusters = (clusters << 8) | u64::from(b[pos + 1 + i]);
        }
        let run_lcn = if off_bytes == 0 {
            None
        } else {
            let field = &b[pos + 1 + len_bytes..pos + 1 + len_bytes + off_bytes];
            let mut delta: i64 = if field[off_bytes - 1] & 0x80 != 0 { -1 } else { 0 };
            for &byte in field.iter().rev() {
                delta = (delta << 8) | i64::from(byte);
            }
            lcn = lcn.wrapping_add(delta);
            if lcn < 0 {
                break;
            }
            Some(lcn as u64)
        };
        runs.push(Run {
            vcn,
            lcn: run_lcn,
            clusters,
        });
        vcn += clusters;
        pos += 1 + len_bytes + off_bytes;
    }
    runs
}

/// Byte ranges of the physical runs, consecutive runs merged.
fn run_bytes(runs: &[Run], cluster: u64) -> Vec<(u64, u64)> {
    let mut out = Runs::default();
    for r in runs {
        if let Some(lcn) = r.lcn {
            out.push(lcn.saturating_mul(cluster), r.clusters.saturating_mul(cluster));
        }
    }
    out.into_vec()
}

/// One attribute of a record.
struct Attr<'a> {
    kind: u32,
    name: String,
    resident: Option<&'a [u8]>,
    runs: Vec<Run>,
    /// First virtual cluster the runs describe; 0 unless a non-resident attribute is split over
    /// several records.
    lowest_vcn: u64,
    /// Size of the attribute's value in bytes: the file size for a `$DATA` stream.
    size: u64,
}

/// Where the content of a file starts.
enum Content {
    /// The file is empty or has no allocated cluster.
    None,
    /// The content lies inside the MFT record itself.
    Resident,
    /// The content starts in the run of `clusters` clusters at `lcn`; the file holds `size` bytes.
    Head { lcn: u64, clusters: u64, size: u64 },
}

impl Content {
    fn of(a: &Attr<'_>) -> Self {
        if a.size == 0 {
            return Self::None;
        }
        if a.resident.is_some() {
            return Self::Resident;
        }
        a.runs
            .iter()
            .find_map(|r| match r.lcn {
                Some(lcn) if r.clusters > 0 => Some(Self::Head {
                    lcn,
                    clusters: r.clusters,
                    size: a.size,
                }),
                _ => None,
            })
            .unwrap_or(Self::None)
    }
}

/// The unnamed `$DATA` stream from its start, when `attrs` holds it.
fn unnamed_data<'a, 'b>(attrs: &'b [Attr<'a>]) -> Option<&'b Attr<'a>> {
    attrs
        .iter()
        .find(|a| a.kind == ATTR_DATA && a.name.is_empty() && a.lowest_vcn == 0)
}

/// A file record with its fixups applied.
struct Record {
    data: Vec<u8>,
}

impl Record {
    fn parse(mut data: Vec<u8>) -> Option<Record> {
        if data.len() < 48 || &data[..4] != b"FILE" {
            return None;
        }
        let usa_ofs = usize::from(le16(&data, 4));
        let usa_count = usize::from(le16(&data, 6));
        if usa_count < 2
            || usa_ofs + 2 * usa_count > data.len()
            || (usa_count - 1) * FIXUP_STRIDE > data.len()
        {
            return None;
        }
        let usn = [data[usa_ofs], data[usa_ofs + 1]];
        for i in 1..usa_count {
            let pos = i * FIXUP_STRIDE - 2;
            if data[pos..pos + 2] != usn {
                return None;
            }
            let fix = [data[usa_ofs + 2 * i], data[usa_ofs + 2 * i + 1]];
            data[pos..pos + 2].copy_from_slice(&fix);
        }
        Some(Record { data })
    }

    fn in_use(&self) -> bool {
        le16(&self.data, 22) & 1 != 0
    }

    fn is_directory(&self) -> bool {
        le16(&self.data, 22) & 2 != 0
    }

    /// Number of the base record this record continues; 0 for a base record.
    fn base_record(&self) -> u64 {
        le64(&self.data, 32) & REFERENCE_MASK
    }

    /// True for an extension record: one that continues the attributes of a base record.
    fn is_extension(&self) -> bool {
        self.base_record() != 0
    }

    fn attributes(&self) -> Vec<Attr<'_>> {
        let b = &self.data;
        let mut attrs = Vec::new();
        let mut off = usize::from(le16(b, 20));
        while off + 16 <= b.len() {
            let kind = le32(b, off);
            if kind == ATTR_END {
                break;
            }
            let len = le32(b, off + 4) as usize;
            if len < 24 || off + len > b.len() {
                break;
            }
            let a = &b[off..off + len];
            let name_len = usize::from(a[9]);
            let name_off = usize::from(le16(a, 10));
            let name = utf16_text(a, name_off, name_len);
            let (resident, runs, lowest_vcn, size) = if a[8] == 0 {
                let value_len = le32(a, 16) as usize;
                let value_off = usize::from(le16(a, 20));
                (
                    a.get(value_off..value_off + value_len),
                    Vec::new(),
                    0,
                    value_len as u64,
                )
            } else {
                let run_off = usize::from(le16(a, 32));
                (
                    None,
                    decode_runs(a.get(run_off..).unwrap_or(&[])),
                    le64(a, 16),
                    le64(a, 48),
                )
            };
            attrs.push(Attr {
                kind,
                name,
                resident,
                runs,
                lowest_vcn,
                size,
            });
            off += len;
        }
        attrs
    }

    fn has(&self, kind: u32) -> bool {
        self.attributes().iter().any(|a| a.kind == kind)
    }

    /// Runs of the `$DATA` stream called `name` (empty for the unnamed stream).
    fn data_runs(&self, name: &str) -> Vec<Run> {
        self.attributes()
            .into_iter()
            .filter(|a| a.kind == ATTR_DATA && a.name == name)
            .flat_map(|a| a.runs)
            .collect()
    }
}

/// The MFT's own extents, used to read any record by number.
struct Mft {
    runs: Vec<Run>,
    cluster: u64,
    record: u64,
}

impl Mft {
    /// `len` bytes at `offset` within the MFT, or `None` when the range is not mapped.
    fn read(&self, vol: &Vol<'_>, offset: u64, len: usize) -> Result<Option<Vec<u8>>, FsError> {
        let mut data = Vec::with_capacity(len);
        let mut pos = offset;
        while data.len() < len {
            let vcn = pos / self.cluster;
            let Some(run) = self
                .runs
                .iter()
                .find(|r| r.vcn <= vcn && vcn < r.vcn + r.clusters)
            else {
                return Ok(None);
            };
            let Some(lcn) = run.lcn else {
                return Ok(None);
            };
            let within = pos - run.vcn * self.cluster;
            let avail = run.clusters * self.cluster - within;
            let n = avail.min((len - data.len()) as u64) as usize;
            let Some(chunk) = vol.read(lcn * self.cluster + within, n)? else {
                return Ok(None);
            };
            data.extend_from_slice(&chunk);
            pos += n as u64;
        }
        Ok(Some(data))
    }

    fn record(&self, vol: &Vol<'_>, number: u64) -> Result<Option<Record>, FsError> {
        Ok(self
            .read(vol, number * self.record, self.record as usize)?
            .and_then(Record::parse))
    }

    /// Number of records the MFT holds.
    fn records(&self) -> u64 {
        self.runs.iter().map(|r| r.clusters).sum::<u64>() * self.cluster / self.record
    }
}

pub(super) fn probe(vol: &Vol<'_>, head: &[u8], out: &mut Scan) -> Result<Option<Filesystem>, FsError> {
    if head.len() < 512 || &head[3..11] != OEM {
        return Ok(None);
    }
    let Some(g) = geometry(head) else {
        vol.warn(
            out,
            "NTFS signature with an invalid boot sector; the volume is not parsed",
        );
        return Ok(None);
    };
    let mut fs = Filesystem {
        kind: FsKind::Ntfs,
        label: String::new(),
        id: format!("{:016X}", le64(head, 72)),
        block_bytes: g.cluster as u32,
        size_bytes: g.total_sectors * g.bps,
    };
    vol.region(out, RegionKind::BootSector, "", 0, g.bps);
    vol.region(
        out,
        RegionKind::BackupBootSector,
        "",
        g.total_sectors * g.bps,
        g.bps,
    );
    let mft_offset = g.mft_lcn * g.cluster;
    let rec0 = match vol.read(mft_offset, g.record as usize)? {
        Some(data) => Record::parse(data),
        None => {
            vol.warn(
                out,
                "the $MFT start lies past the end of the volume; NTFS metadata is not located",
            );
            return Ok(Some(fs));
        }
    };
    let Some(rec0) = rec0 else {
        vol.warn(
            out,
            "the first $MFT record is damaged; NTFS metadata is not located",
        );
        vol.region(out, RegionKind::Mft, "first record", mft_offset, g.record);
        return Ok(Some(fs));
    };
    if rec0.has(ATTR_ATTRIBUTE_LIST) {
        vol.warn(
            out,
            "$MFT has an attribute list; extents beyond its base record are not located",
        );
    }
    let mft = Mft {
        runs: rec0.data_runs(""),
        cluster: g.cluster,
        record: g.record,
    };
    if mft.runs.is_empty() {
        vol.warn(
            out,
            "the first $MFT record lists no extents; only its start is located",
        );
        vol.region(out, RegionKind::Mft, "first record", mft_offset, g.record);
        return Ok(Some(fs));
    }
    regions_from_runs(vol, out, RegionKind::Mft, "", &run_bytes(&mft.runs, g.cluster));
    for (number, kind, name) in [
        (RECORD_MFT_MIRROR, RegionKind::MftMirror, "$MFTMirr"),
        (RECORD_LOG_FILE, RegionKind::LogFile, "$LogFile"),
        (RECORD_BITMAP, RegionKind::Bitmap, "$Bitmap"),
    ] {
        let runs = match mft.record(vol, number)? {
            Some(rec) => {
                if rec.has(ATTR_ATTRIBUTE_LIST) {
                    vol.warn(
                        out,
                        format!(
                            "{name} has an attribute list; extents beyond its base record are not located"
                        ),
                    );
                }
                rec.data_runs("")
            }
            None => {
                vol.warn(out, format!("MFT record {number} ({name}) could not be read"));
                Vec::new()
            }
        };
        let mut bytes = run_bytes(&runs, g.cluster);
        if bytes.is_empty() && number == RECORD_MFT_MIRROR {
            bytes.push((g.mft_mirror_lcn * g.cluster, (4 * g.record).max(g.cluster)));
        }
        regions_from_runs(vol, out, kind, "", &bytes);
    }
    if let Some(rec) = mft.record(vol, RECORD_VOLUME)? {
        if let Some(name) = rec
            .attributes()
            .into_iter()
            .find(|a| a.kind == ATTR_VOLUME_NAME)
            .and_then(|a| a.resident.map(|v| utf16_text(v, 0, v.len() / 2)))
        {
            fs.label = name;
        }
    }
    locate_usn_journal(vol, out, &mft)?;
    collect_file_heads(vol, out, &mft)?;
    Ok(Some(fs))
}

/// Find `$UsnJrnl` among the first records and record the runs of its `$J` stream.
fn locate_usn_journal(vol: &Vol<'_>, out: &mut Scan, mft: &Mft) -> Result<(), FsError> {
    let first = RECORD_EXTEND + 1;
    let last = mft.records().min(USN_SEARCH_RECORDS);
    if last <= first {
        return Ok(());
    }
    let count = last - first;
    let Some(block) = mft.read(vol, first * mft.record, (count * mft.record) as usize)? else {
        vol.warn(
            out,
            "the first $MFT records are not fully mapped; $UsnJrnl is not located",
        );
        return Ok(());
    };
    for chunk in block.chunks_exact(mft.record as usize) {
        let Some(rec) = Record::parse(chunk.to_vec()) else {
            continue;
        };
        if !rec.in_use() || !is_usn_journal(&rec) {
            continue;
        }
        if rec.has(ATTR_ATTRIBUTE_LIST) {
            vol.warn(
                out,
                "$UsnJrnl has an attribute list; extents beyond its base record are not located",
            );
        }
        let bytes = run_bytes(&rec.data_runs("$J"), mft.cluster);
        regions_from_runs(vol, out, RegionKind::UsnJournal, "$J", &bytes);
        return Ok(());
    }
    Ok(())
}

/// True for the record of `$Extend\$UsnJrnl`.
fn is_usn_journal(rec: &Record) -> bool {
    rec.attributes().iter().any(|a| {
        a.kind == ATTR_FILE_NAME
            && a.resident.is_some_and(|v| {
                v.len() >= 66
                    && le64(v, 0) & REFERENCE_MASK == RECORD_EXTEND
                    && utf16_text(v, 66, usize::from(v[64])) == "$UsnJrnl"
            })
    })
}

/// Walk every record of the MFT from [`FIRST_FILE_RECORD`] on and record the first extent of each file
/// in use whose content lies outside its record. Files whose content is resident are counted; records
/// not in use, extension records and the system files are skipped.
fn collect_file_heads(vol: &Vol<'_>, out: &mut Scan, mft: &Mft) -> Result<(), FsError> {
    let total = mft.records();
    let mut number = FIRST_FILE_RECORD;
    let mut outside = 0u64;
    let mut folders = Folders::new(RECORD_ROOT);
    if let Some(root) = mft.record(vol, RECORD_ROOT)? {
        directory_index(vol, out, mft, &root, RECORD_ROOT)?;
    }
    while number < total {
        let count = WALK_RECORDS.min(total - number);
        let Some(block) = mft.read(vol, number * mft.record, (count * mft.record) as usize)? else {
            vol.warn(
                out,
                format!(
                    "$MFT records from {number} on are not mapped; file heads beyond them are not located"
                ),
            );
            break;
        };
        for (i, chunk) in block.chunks_exact(mft.record as usize).enumerate() {
            let Some(rec) = Record::parse(chunk.to_vec()) else {
                continue;
            };
            if !rec.in_use() || rec.is_extension() {
                continue;
            }
            if rec.is_directory() {
                directory_index(vol, out, mft, &rec, number + i as u64)?;
                if out.names() {
                    let (name, parent) = file_name(&rec);
                    folders.folder(number + i as u64, parent, name);
                }
                continue;
            }
            match file_content(vol, mft, &rec, number + i as u64)? {
                Content::None => {}
                Content::Resident => out.resident_file(),
                Content::Head { lcn, clusters, size } => {
                    let len = clusters
                        .saturating_mul(mft.cluster)
                        .min(size.div_ceil(mft.cluster).saturating_mul(mft.cluster));
                    let (name, parent) = file_name(&rec);
                    let at = out.heads();
                    if !vol.file_head(out, lcn.saturating_mul(mft.cluster), len, size, &name) {
                        outside += 1;
                    }
                    folders.head(out, at, parent, &name);
                }
            }
        }
        number += count;
    }
    folders.finish(out);
    if outside > 0 {
        let what = if outside == 1 {
            "1 file record points".to_owned()
        } else {
            format!("{outside} file records point")
        };
        vol.warn(
            out,
            format!("{what} past the end of the volume; those file heads are skipped"),
        );
    }
    Ok(())
}

/// Record the index records of the directory in `rec` (record `number`; its non-resident
/// `$INDEX_ALLOCATION`), which hold the names of the files in it, as metadata. A large directory may keep
/// its index allocation in extension records, reached through its attribute list; those are followed
/// too. A small directory keeps its index inside its record, which the `$MFT` region covers already.
fn directory_index(
    vol: &Vol<'_>,
    out: &mut Scan,
    mft: &Mft,
    rec: &Record,
    number: u64,
) -> Result<(), FsError> {
    let attrs = rec.attributes();
    let mut runs: Vec<(u64, u64)> = Vec::new();
    for a in &attrs {
        if a.kind == ATTR_INDEX_ALLOCATION && a.resident.is_none() {
            runs.extend(run_bytes(&a.runs, mft.cluster));
        }
    }
    if let Some(list) = attrs.iter().find(|a| a.kind == ATTR_ATTRIBUTE_LIST) {
        let bytes = match list.resident {
            Some(value) => value.to_vec(),
            None => read_runs(vol, &list.runs, mft.cluster, list.size.min(MAX_LIST_BYTES))?,
        };
        let mut seen: Vec<u64> = Vec::new();
        for entry in list_entries(&bytes) {
            if entry.kind != ATTR_INDEX_ALLOCATION || entry.record == number || seen.contains(&entry.record) {
                continue;
            }
            seen.push(entry.record);
            let Some(ext) = mft.record(vol, entry.record)? else {
                continue;
            };
            if ext.base_record() != number {
                continue;
            }
            for a in ext.attributes() {
                if a.kind == ATTR_INDEX_ALLOCATION && a.resident.is_none() {
                    runs.extend(run_bytes(&a.runs, mft.cluster));
                }
            }
        }
    }
    regions_from_runs(vol, out, RegionKind::Directory, "", &runs);
    Ok(())
}

/// Namespace of a `$FILE_NAME` that holds only the 8.3 short name.
const NAMESPACE_DOS: u8 = 2;

/// The file's name and the record number of its folder from a `$FILE_NAME` attribute of its base
/// record: the long (Win32 or POSIX) name when there is one, else the short name; an empty name (and
/// the root folder) when the record holds none.
fn file_name(rec: &Record) -> (String, u64) {
    let mut short = (String::new(), RECORD_ROOT);
    for a in rec.attributes() {
        let Some(v) = a.resident.filter(|v| a.kind == ATTR_FILE_NAME && v.len() >= 66) else {
            continue;
        };
        let name = utf16_text(v, 66, usize::from(v[64]));
        let parent = le64(v, 0) & REFERENCE_MASK;
        if v[65] != NAMESPACE_DOS {
            return (name, parent);
        }
        short = (name, parent);
    }
    short
}

/// The start of the unnamed `$DATA` stream of the file in `rec` (record `number`): from the record
/// itself, or from the extension record its attribute list points to.
fn file_content(vol: &Vol<'_>, mft: &Mft, rec: &Record, number: u64) -> Result<Content, FsError> {
    let attrs = rec.attributes();
    if let Some(a) = unnamed_data(&attrs) {
        return Ok(Content::of(a));
    }
    let Some(list) = attrs.iter().find(|a| a.kind == ATTR_ATTRIBUTE_LIST) else {
        return Ok(Content::None);
    };
    let bytes = match list.resident {
        Some(value) => value.to_vec(),
        None => read_runs(vol, &list.runs, mft.cluster, list.size.min(MAX_LIST_BYTES))?,
    };
    for entry in list_entries(&bytes) {
        if entry.kind != ATTR_DATA
            || !entry.name.is_empty()
            || entry.lowest_vcn != 0
            || entry.record == number
        {
            continue;
        }
        let Some(ext) = mft.record(vol, entry.record)? else {
            continue;
        };
        if ext.base_record() != number {
            continue;
        }
        let ext_attrs = ext.attributes();
        if let Some(a) = unnamed_data(&ext_attrs) {
            return Ok(Content::of(a));
        }
    }
    Ok(Content::None)
}

/// One entry of an attribute list: which attribute lives in which record.
struct ListEntry {
    kind: u32,
    name: String,
    lowest_vcn: u64,
    record: u64,
}

/// Decode the entries of an `$ATTRIBUTE_LIST` value.
fn list_entries(b: &[u8]) -> Vec<ListEntry> {
    let mut entries = Vec::new();
    let mut off = 0usize;
    while off + 26 <= b.len() {
        let len = usize::from(le16(b, off + 4));
        if len < 26 || off + len > b.len() {
            break;
        }
        let e = &b[off..off + len];
        entries.push(ListEntry {
            kind: le32(e, 0),
            name: utf16_text(e, usize::from(e[7]), usize::from(e[6])),
            lowest_vcn: le64(e, 8),
            record: le64(e, 16) & REFERENCE_MASK,
        });
        off += len;
    }
    entries
}

/// The first `len` bytes of a non-resident attribute, read run by run; a sparse run reads as zeros.
/// Shorter when the runs end or reach past the volume.
fn read_runs(vol: &Vol<'_>, runs: &[Run], cluster: u64, len: u64) -> Result<Vec<u8>, FsError> {
    let mut data = Vec::new();
    for run in runs {
        let left = len.saturating_sub(data.len() as u64);
        if left == 0 {
            break;
        }
        let n = run.clusters.saturating_mul(cluster).min(left) as usize;
        match run.lcn {
            None => data.resize(data.len() + n, 0),
            Some(lcn) => match vol.read(lcn.saturating_mul(cluster), n)? {
                Some(chunk) => data.extend_from_slice(&chunk),
                None => break,
            },
        }
    }
    Ok(data)
}
