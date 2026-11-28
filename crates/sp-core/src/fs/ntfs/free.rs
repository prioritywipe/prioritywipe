//! Free-space analysis of an NTFS 3.1 volume: `$Bitmap` (free clusters), `$MFT:$BITMAP` (free
//! records), the clean state (`$Volume` flags, the `$LogFile` restart area), every non-resident
//! attribute of every record in use checked against `$Bitmap`, and the free records that still hold a
//! deleted file's record (name, size, runs, small resident content).

use super::{
    decode_runs, geometry, is_usn_journal, list_entries, read_runs, Mft, Record, Run, ATTR_ATTRIBUTE_LIST,
    ATTR_DATA, ATTR_END, ATTR_FILE_NAME, ATTR_INDEX_ALLOCATION, FIXUP_STRIDE, NAMESPACE_DOS, OEM,
    RECORD_ROOT, REFERENCE_MASK,
};
use crate::fs::free::{
    add_data_left, data_left_root, digest, read_exact, Checks, DataLeft, DataLeftKind, DeletedFile, Digest,
    FreeError, FreeSpace, Mode, Refusal, Scrub, ScrubKind, ScrubList, VolumeIdentity, VolumeMap,
};
use crate::fs::{le16, le32, le64, utf16_text, Extent, FsKind, Vol};
use std::collections::HashMap;

const ATTR_STANDARD_INFORMATION: u32 = 0x10;
const ATTR_VOLUME_INFORMATION: u32 = 0x70;
const ATTR_INDEX_ROOT: u32 = 0x90;
const ATTR_BITMAP: u32 = 0xB0;
/// Offset of the index header in an index block.
const INDEX_HEADER: usize = 0x18;
const RECORD_LOG_FILE: u64 = 2;
const RECORD_VOLUME: u64 = 3;
const RECORD_BITMAP: u64 = 6;
/// Records below this number are reserved for the system and never cleaned.
const FIRST_USER_RECORD: u64 = 24;
const VOLUME_IS_DIRTY: u16 = 0x0001;
const VOLUME_CHKDSK_UNDERWAY: u16 = 0x4000;
const RESTART_VOLUME_IS_CLEAN: u16 = 0x0002;
const LOGFILE_NO_CLIENT: u16 = 0xFFFF;
/// Records read per device access during the walk.
const WALK_RECORDS: u64 = 1024;
/// Largest `$Bitmap` or `$MFT:$BITMAP` read into memory.
const MAX_BITMAP_BYTES: u64 = 1 << 30;
/// The volume shadow copy store files in `System Volume Information`.
const SHADOW_COPY_PREFIX: &str = "{3808876b-c176-4e48-b7ae-04046e6cc752}";

/// Raw fields of one attribute that the record parser does not keep.
struct Field {
    kind: u32,
    name: String,
    resident: Option<Vec<u8>>,
    runs: Vec<Run>,
    lowest_vcn: u64,
    size: u64,
    initialized: u64,
}

fn fields(rec: &Record) -> Vec<Field> {
    let b = &rec.data;
    let mut out = Vec::new();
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
        let name = utf16_text(a, usize::from(le16(a, 10)), usize::from(a[9]));
        if a[8] == 0 {
            let value_len = le32(a, 16) as usize;
            let value_off = usize::from(le16(a, 20));
            let value = a.get(value_off..value_off + value_len).map(<[u8]>::to_vec);
            out.push(Field {
                kind,
                name,
                size: value_len as u64,
                initialized: value_len as u64,
                resident: value,
                runs: Vec::new(),
                lowest_vcn: 0,
            });
        } else if len >= 64 {
            let run_off = usize::from(le16(a, 32));
            out.push(Field {
                kind,
                name,
                resident: None,
                runs: decode_runs(a.get(run_off..).unwrap_or(&[])),
                lowest_vcn: le64(a, 16),
                size: le64(a, 48),
                initialized: le64(a, 56),
            });
        }
        off += len;
    }
    out
}

/// Undo the update sequence of a multi-sector structure in place; false when it does not check out.
fn apply_fixups(buf: &mut [u8]) -> bool {
    let usa_ofs = usize::from(le16(buf, 4));
    let usa_count = usize::from(le16(buf, 6));
    if usa_count < 2 || usa_ofs + 2 * usa_count > buf.len() || (usa_count - 1) * FIXUP_STRIDE > buf.len() {
        return false;
    }
    let usn = [buf[usa_ofs], buf[usa_ofs + 1]];
    for i in 1..usa_count {
        let pos = i * FIXUP_STRIDE - 2;
        if buf[pos..pos + 2] != usn {
            return false;
        }
        let fix = [buf[usa_ofs + 2 * i], buf[usa_ofs + 2 * i + 1]];
        buf[pos..pos + 2].copy_from_slice(&fix);
    }
    true
}

/// The value of a `$DATA` or `$BITMAP` attribute, resident or read from its runs.
fn value(vol: &Vol<'_>, f: &Field, cluster: u64, max: u64, what: &str) -> Result<Vec<u8>, FreeError> {
    if f.size > max {
        return Err(Refusal::MapIncomplete(format!("{what} is larger than {} bytes", max)).into());
    }
    if let Some(v) = &f.resident {
        return Ok(v.clone());
    }
    let data = read_runs(vol, &f.runs, cluster, f.size)?;
    if (data.len() as u64) < f.size {
        return Err(Refusal::MapIncomplete(format!("{what} could not be read completely")).into());
    }
    Ok(data)
}

fn bit(bits: &[u8], i: u64) -> bool {
    bits.get((i / 8) as usize)
        .is_some_and(|b| b & (1 << (i % 8)) != 0)
}

/// Whether the `$LogFile` restart area says the volume was shut down cleanly (the rule of ntfs-3g): the
/// newer of the two restart pages has no client in use or the clean flag; a log that is all 0xFF is
/// empty and clean.
fn log_clean(log: &[u8]) -> bool {
    if log.len() >= 8192 && log[..8192].iter().all(|&b| b == 0xFF) {
        return true;
    }
    let page_size = match le32(log, 0x10) as usize {
        n if n.is_power_of_two() && (512..=65536).contains(&n) => n,
        _ => 4096,
    };
    let mut best: Option<(u64, bool)> = None;
    for start in [0, page_size] {
        let Some(page) = log.get(start..start + page_size) else {
            continue;
        };
        if &page[..4] != b"RSTR" && &page[..4] != b"CHKD" {
            continue;
        }
        let mut page = page.to_vec();
        if !apply_fixups(&mut page) {
            continue;
        }
        let ra = usize::from(le16(&page, 0x18));
        if ra + 0x10 > page.len() {
            continue;
        }
        let lsn = le64(&page, ra);
        let clean = le16(&page, ra + 0x0C) == LOGFILE_NO_CLIENT
            || le16(&page, ra + 0x0E) & RESTART_VOLUME_IS_CLEAN != 0;
        if best.map_or(true, |(l, _)| lsn > l) {
            best = Some((lsn, clean));
        }
    }
    best.is_some_and(|(_, clean)| clean)
}

/// The record's name from `$FILE_NAME`, preferring the long name, with its parent record.
fn name_and_parent(rec: &Record) -> Option<(String, u64)> {
    let mut found: Option<(String, u64)> = None;
    for f in fields(rec) {
        let Some(v) = f.resident.filter(|v| f.kind == ATTR_FILE_NAME && v.len() >= 66) else {
            continue;
        };
        let name = utf16_text(&v, 66, usize::from(v[64]));
        let parent = le64(&v, 0) & REFERENCE_MASK;
        if v[65] != NAMESPACE_DOS {
            return Some((name, parent));
        }
        found = Some((name, parent));
    }
    found
}

/// Location of record `n` on the volume when it lies inside one run of the MFT.
fn record_offset(mft: &Mft, n: u64) -> Option<u64> {
    let start = n * mft.record;
    let end = start + mft.record;
    mft.runs.iter().find_map(|r| {
        let lcn = r.lcn?;
        let run_start = r.vcn * mft.cluster;
        let run_end = (r.vcn + r.clusters) * mft.cluster;
        (run_start <= start && end <= run_end).then(|| lcn * mft.cluster + start - run_start)
    })
}

/// What a live record contributes to the data-left counts.
struct LiveRecord {
    parent: u64,
    name: String,
    directory: bool,
    size: u64,
}

pub(in crate::fs) fn read(vol: &Vol<'_>, head: &[u8], mode: Mode) -> Result<Option<FreeSpace>, FreeError> {
    if head.len() < 512 || &head[3..11] != OEM {
        return Ok(None);
    }
    let Some(g) = geometry(head) else {
        return Ok(None);
    };
    let mut checks = Checks::new(mode);
    let device_sector = vol.sector_bytes();
    if g.bps < device_sector || g.bps % device_sector != 0 {
        return Err(Refusal::SectorSize {
            fs: g.bps,
            device: device_sector,
        }
        .into());
    }
    if g.total_sectors * g.bps > vol.len() {
        return Err(Refusal::LargerThanPartition.into());
    }
    let cluster = g.cluster;
    let total_clusters = g.total_sectors * g.bps / cluster;
    let rec0_raw = read_exact(vol, g.mft_lcn * cluster, g.record, "the first MFT record")?;
    let rec0 = Record::parse(rec0_raw)
        .ok_or_else(|| Refusal::MapIncomplete("the first MFT record is damaged".to_owned()))?;
    let f0 = fields(&rec0);
    let data0 = f0
        .iter()
        .find(|f| f.kind == ATTR_DATA && f.name.is_empty() && f.lowest_vcn == 0 && f.resident.is_none())
        .ok_or_else(|| Refusal::MapIncomplete("the MFT has no data runs".to_owned()))?;
    let mft_initialized = data0.initialized.min(data0.size);
    let mut runs: Vec<Run> = data0.runs.clone();
    let mut mft = Mft {
        runs: runs.clone(),
        cluster,
        record: g.record,
    };
    if let Some(list) = f0.iter().find(|f| f.kind == ATTR_ATTRIBUTE_LIST) {
        let bytes = value(vol, list, cluster, 1 << 20, "the MFT's attribute list")?;
        for entry in list_entries(&bytes) {
            if entry.kind != ATTR_DATA || !entry.name.is_empty() || entry.record == 0 {
                continue;
            }
            let ext = mft.record(vol, entry.record)?.ok_or_else(|| {
                Refusal::MapIncomplete("an extension record of the MFT cannot be read".to_owned())
            })?;
            for f in fields(&ext) {
                if f.kind == ATTR_DATA && f.name.is_empty() && f.resident.is_none() && f.lowest_vcn > 0 {
                    runs.extend(f.runs.iter().map(|r| Run {
                        vcn: r.vcn + f.lowest_vcn,
                        ..*r
                    }));
                }
            }
            runs.sort_by_key(|r| r.vcn);
            mft.runs = runs.clone();
        }
    }
    let mapped: u64 = runs.iter().map(|r| r.clusters).sum::<u64>() * cluster;
    if mapped < mft_initialized || runs.iter().any(|r| r.lcn.is_none()) {
        return Err(Refusal::MapIncomplete("the MFT's runs do not cover it".to_owned()).into());
    }
    let mft_bitmap_field = f0
        .iter()
        .find(|f| f.kind == ATTR_BITMAP && f.name.is_empty())
        .ok_or_else(|| Refusal::MapIncomplete("the MFT has no bitmap".to_owned()))?;
    let mft_bitmap = value(vol, mft_bitmap_field, cluster, MAX_BITMAP_BYTES, "the MFT bitmap")?;

    // $Volume: version and flags.
    let volume = mft
        .record(vol, RECORD_VOLUME)?
        .ok_or_else(|| Refusal::MapIncomplete("the $Volume record cannot be read".to_owned()))?;
    let info = fields(&volume)
        .into_iter()
        .find(|f| f.kind == ATTR_VOLUME_INFORMATION)
        .and_then(|f| f.resident)
        .filter(|v| v.len() >= 12)
        .ok_or_else(|| Refusal::MapIncomplete("the volume information cannot be read".to_owned()))?;
    if (info[8], info[9]) != (3, 1) {
        return Err(Refusal::NtfsVersion(info[8], info[9]).into());
    }
    let flags = le16(&info, 10);
    if flags & VOLUME_IS_DIRTY != 0 {
        checks.state(Refusal::Dirty("the volume flags mark it as dirty".to_owned()))?;
    }
    if flags & VOLUME_CHKDSK_UNDERWAY != 0 {
        checks.state(Refusal::Dirty("a chkdsk of the volume did not finish".to_owned()))?;
    }
    let label = fields(&volume)
        .into_iter()
        .find(|f| f.kind == 0x60)
        .and_then(|f| f.resident)
        .map(|v| utf16_text(&v, 0, v.len() / 2))
        .unwrap_or_default();

    // $LogFile: clean restart area.
    let log_record = mft
        .record(vol, RECORD_LOG_FILE)?
        .ok_or_else(|| Refusal::MapIncomplete("the $LogFile record cannot be read".to_owned()))?;
    let log_field = fields(&log_record)
        .into_iter()
        .find(|f| f.kind == ATTR_DATA && f.name.is_empty())
        .ok_or_else(|| Refusal::MapIncomplete("the $LogFile has no data".to_owned()))?;
    let log_size = log_field.size;
    let log_head = read_runs(vol, &log_field.runs, cluster, log_size.min(128 * 1024))?;
    if !log_clean(&log_head) {
        checks.state(Refusal::LogNotClean)?;
    }

    // $Bitmap: the free clusters.
    let bitmap_record = mft
        .record(vol, RECORD_BITMAP)?
        .ok_or_else(|| Refusal::MapIncomplete("the $Bitmap record cannot be read".to_owned()))?;
    let bitmap_field = fields(&bitmap_record)
        .into_iter()
        .find(|f| f.kind == ATTR_DATA && f.name.is_empty())
        .ok_or_else(|| Refusal::MapIncomplete("$Bitmap has no data".to_owned()))?;
    let bitmap = value(vol, &bitmap_field, cluster, MAX_BITMAP_BYTES, "$Bitmap")?;
    if (bitmap.len() as u64) * 8 < total_clusters {
        return Err(Refusal::MapIncomplete("$Bitmap is shorter than the cluster count".to_owned()).into());
    }
    let mut map = VolumeMap::new(g.bps, cluster, 0, 0, total_clusters);
    for c in 0..total_clusters {
        if !bit(&bitmap, c) {
            map.set_free(c);
        }
    }
    let mut alloc = Digest::default();
    alloc.add(0, &bitmap);
    alloc.add(1, &mft_bitmap);
    map.alloc_digest = alloc.finish();

    // Every record: live ones are checked against $Bitmap, free ones that still hold a record are cleaned.
    let records = (mft_initialized / g.record).min(mft_bitmap.len() as u64 * 8);
    let mut live = Digest::default();
    let mut scrubs = ScrubList::default();
    let mut deleted: Vec<DeletedFile> = Vec::new();
    let mut deleted_records = 0u64;
    let mut skipped = 0u64;
    let mut live_records: HashMap<u64, LiveRecord> = HashMap::new();
    let mut data_left: Vec<DataLeft> = vec![DataLeft {
        kind: DataLeftKind::LogFile,
        files: 0,
        bytes: log_size,
    }];
    let mut n = 0u64;
    while n < records {
        let count = WALK_RECORDS.min(records - n);
        let block = mft
            .read(vol, n * g.record, (count * g.record) as usize)?
            .ok_or_else(|| Refusal::MapIncomplete(format!("MFT records from {n} on cannot be read")))?;
        for (i, raw) in block.chunks_exact(g.record as usize).enumerate() {
            let number = n + i as u64;
            let in_bitmap = bit(&mft_bitmap, number);
            let file = &raw[..4] == b"FILE";
            let flag = file && le16(raw, 22) & 1 != 0;
            if in_bitmap != flag && file {
                skipped += 1;
            }
            if in_bitmap || flag {
                let rec = Record::parse(raw.to_vec()).ok_or_else(|| {
                    Refusal::MapIncomplete(format!("MFT record {number} is in use but damaged"))
                })?;
                // The record's used part is what must stay unchanged; its unused space may be cleared.
                live.add(number, &used_part(&rec));
                if number == RECORD_ROOT || number >= FIRST_USER_RECORD {
                    if let (true, Some(offset)) = (has_slack(&rec), record_offset(&mft, number)) {
                        scrubs.push(Scrub {
                            offset,
                            len: g.record as u32,
                            digest: digest(raw),
                            kind: ScrubKind::NtfsRecordSlack(number),
                            records: 0,
                        });
                    }
                    if !rec.is_extension() && rec.is_directory() {
                        index_scrubs(vol, &mft, number, &rec, &mut scrubs)?;
                    }
                }
                for f in fields(&rec) {
                    for r in &f.runs {
                        let Some(lcn) = r.lcn else { continue };
                        for c in lcn..lcn.saturating_add(r.clusters) {
                            if c >= total_clusters || map.is_free(c) {
                                return Err(Refusal::LiveClusterFree {
                                    what: format!("MFT record {number}"),
                                    cluster: c,
                                }
                                .into());
                            }
                        }
                    }
                }
                if rec.is_extension() {
                    continue;
                }
                if is_usn_journal(&rec) {
                    let size = fields(&rec)
                        .iter()
                        .find(|f| f.kind == ATTR_DATA && f.name == "$J")
                        .map_or(0, |f| f.size);
                    add_data_left(&mut data_left, DataLeftKind::UsnJournal, 0, size);
                }
                if let Some((name, parent)) = name_and_parent(&rec) {
                    let size = fields(&rec)
                        .iter()
                        .find(|f| f.kind == ATTR_DATA && f.name.is_empty() && f.lowest_vcn == 0)
                        .map_or(0, |f| f.size);
                    if parent == RECORD_ROOT && !rec.is_directory() {
                        let lower = name.to_ascii_lowercase();
                        let kind = match lower.as_str() {
                            "pagefile.sys" | "swapfile.sys" => Some(DataLeftKind::PageFile),
                            "hiberfil.sys" => Some(DataLeftKind::Hibernation),
                            _ => None,
                        };
                        if let Some(kind) = kind {
                            add_data_left(&mut data_left, kind, 1, size);
                        }
                        if kind == Some(DataLeftKind::Hibernation) && hibernated(vol, &rec, cluster)? {
                            checks.state(Refusal::Hibernated)?;
                        }
                    }
                    live_records.insert(
                        number,
                        LiveRecord {
                            parent,
                            name,
                            directory: rec.is_directory(),
                            size,
                        },
                    );
                }
                continue;
            }
            if !file || number < FIRST_USER_RECORD {
                continue;
            }
            // A free record whose sectors do not all carry its update sequence number (torn by a write
            // that landed in part) cannot be trusted or patched; it is left alone and counted.
            let Some(rec) = Record::parse(raw.to_vec()) else {
                skipped += 1;
                continue;
            };
            let d = &rec.data;
            let attrs = usize::from(le16(d, 0x14));
            let usa_ofs = usize::from(le16(d, 4));
            let usa_count = usize::from(le16(d, 6));
            let shape_ok = le32(d, 0x2C) == number as u32
                && u64::from(le32(d, 0x1C)) == g.record
                && usa_count == g.record as usize / FIXUP_STRIDE + 1
                && usa_ofs + 2 * usa_count <= attrs
                && attrs % 8 == 0
                && attrs + 8 <= d.len();
            if !shape_ok {
                skipped += 1;
                continue;
            }
            let holds = le32(d, attrs) != ATTR_END || d[attrs + 8..].iter().any(|&b| b != 0);
            if !holds {
                continue;
            }
            let Some(offset) = record_offset(&mft, number) else {
                skipped += 1;
                continue;
            };
            let base = !rec.is_extension();
            scrubs.push(Scrub {
                offset,
                len: g.record as u32,
                digest: digest(raw),
                kind: ScrubKind::NtfsRecord(number),
                records: u32::from(base),
            });
            if base {
                deleted_records += 1;
                if let Some(file) = deleted_file(vol, &mft, number, &rec, cluster)? {
                    deleted.push(file);
                }
            }
        }
        n += count;
    }

    // Files below the Recycle Bin and similar folders, and the shadow copy store.
    let mut tags: HashMap<u64, DataLeftKind> = HashMap::new();
    let mut system_volume_information = None;
    for (&number, r) in &live_records {
        if r.parent == RECORD_ROOT && r.directory {
            if let Some(kind) = data_left_root(&r.name) {
                tags.insert(number, kind);
            }
            if r.name.eq_ignore_ascii_case("System Volume Information") {
                system_volume_information = Some(number);
            }
        }
    }
    for r in live_records.values() {
        if r.directory {
            continue;
        }
        if Some(r.parent) == system_volume_information
            && r.name.to_ascii_lowercase().starts_with(SHADOW_COPY_PREFIX)
        {
            add_data_left(&mut data_left, DataLeftKind::ShadowCopies, 1, r.size);
            continue;
        }
        let mut at = r.parent;
        for _ in 0..64 {
            if let Some(&kind) = tags.get(&at) {
                add_data_left(&mut data_left, kind, 1, r.size);
                break;
            }
            match live_records.get(&at) {
                Some(p) if at != RECORD_ROOT => at = p.parent,
                _ => break,
            }
        }
    }
    map.live_digest = live.finish();
    Ok(Some(FreeSpace {
        identity: VolumeIdentity {
            fs: FsKind::Ntfs,
            id: format!("{:016X}", le64(head, 72)),
            label,
            cluster_bytes: cluster,
            clusters: total_clusters,
            bytes: g.total_sectors * g.bps,
        },
        map,
        deleted,
        scrubs: scrubs.into_sorted(),
        records: deleted_records,
        records_skipped: skipped,
        data_left,
        warnings: checks.warnings,
    }))
}

/// Whether `hiberfil.sys` (record `rec`) holds a hibernated system: its first bytes read `hibr` or
/// `wake`, in either case.
fn hibernated(vol: &Vol<'_>, rec: &Record, cluster: u64) -> Result<bool, FreeError> {
    let Some(f) = fields(rec)
        .into_iter()
        .find(|f| f.kind == ATTR_DATA && f.name.is_empty() && f.lowest_vcn == 0)
    else {
        return Ok(false);
    };
    let head = match &f.resident {
        Some(v) => v.clone(),
        None => read_runs(vol, &f.runs, cluster, 512.min(f.size))?,
    };
    Ok(head.len() >= 4 && matches!(&head[..4], b"hibr" | b"HIBR" | b"wake" | b"WAKE"))
}

/// What free record `number` says about the deleted file it held. Attributes that were moved to
/// extension records (a fragmented file's runs, a large directory's index) are looked up through the
/// attribute list, in those extension records that still name this record as their base.
fn deleted_file(
    vol: &Vol<'_>,
    mft: &Mft,
    number: u64,
    rec: &Record,
    cluster: u64,
) -> Result<Option<DeletedFile>, FreeError> {
    let Some((name, _)) = name_and_parent(rec) else {
        return Ok(None);
    };
    let mut fs = fields(rec);
    let list = match fs.iter().find(|f| f.kind == ATTR_ATTRIBUTE_LIST) {
        Some(Field {
            resident: Some(v), ..
        }) => v.clone(),
        Some(f) => read_runs(vol, &f.runs, cluster, f.size.min(1 << 20))?,
        None => Vec::new(),
    };
    let mut seen: Vec<u64> = Vec::new();
    for entry in list_entries(&list) {
        if entry.record == number || seen.contains(&entry.record) {
            continue;
        }
        seen.push(entry.record);
        if let Some(ext) = mft.record(vol, entry.record)? {
            if ext.base_record() == number {
                fs.extend(fields(&ext));
            }
        }
    }
    // A deleted record may hold anything: extents that do not fit in 64 bits are dropped.
    let extent = |lcn: u64, clusters: u64| {
        Some(Extent {
            offset: lcn.checked_mul(cluster)?,
            len: clusters.checked_mul(cluster)?,
        })
    };
    let changed = fs
        .iter()
        .find(|f| f.kind == ATTR_STANDARD_INFORMATION)
        .and_then(|f| f.resident.as_ref())
        .filter(|v| v.len() >= 24)
        .map_or(0, |v| le64(v, 8).max(le64(v, 16)));
    if rec.is_directory() {
        let extents: Vec<Extent> = fs
            .iter()
            .filter(|f| f.kind == ATTR_INDEX_ALLOCATION)
            .flat_map(|f| f.runs.iter())
            .filter_map(|r| extent(r.lcn?, r.clusters))
            .collect();
        return Ok(Some(DeletedFile::new(name, 0, changed, true, extents)));
    }
    let Some(data) = fs
        .iter()
        .find(|f| f.kind == ATTR_DATA && f.name.is_empty() && f.lowest_vcn == 0)
    else {
        return Ok(None);
    };
    let extents = data
        .runs
        .iter()
        .find(|r| r.lcn.is_some() && r.clusters > 0)
        .and_then(|r| extent(r.lcn?, r.clusters.min(data.size.div_ceil(cluster).max(1))))
        .into_iter()
        .collect();
    Ok(Some(DeletedFile::new(name, data.size, changed, false, extents)))
}

/// The record `fresh` (as read, with its update sequence) rewritten as an empty record that is not in
/// use: the header up to the first attribute kept (sequence number, LSN, links, base reference), the
/// attributes replaced by the end marker, the rest zeroed, the update sequence written again with the
/// same number. Keeping the number keeps the record readable when a hard stop lands only some of its
/// sectors: each sector still ends in the number its header names, so the record is the old one in
/// part and the empty one in part, still a free record that the next run finds and empties. `None`
/// when `fresh` is not a free record of number `number` in the expected shape.
#[must_use]
pub(crate) fn clean_record(fresh: &[u8], number: u64) -> Option<Vec<u8>> {
    let rec = Record::parse(fresh.to_vec())?;
    let d = &rec.data;
    let attrs = usize::from(le16(d, 0x14));
    let usa_ofs = usize::from(le16(d, 4));
    let usa_count = usize::from(le16(d, 6));
    let ok = le16(d, 0x16) & 1 == 0
        && le32(d, 0x2C) == number as u32
        && le32(d, 0x1C) as usize == d.len()
        && usa_count == d.len() / FIXUP_STRIDE + 1
        && usa_ofs + 2 * usa_count <= attrs
        && attrs % 8 == 0
        && attrs + 8 <= d.len();
    if !ok {
        return None;
    }
    let mut out = d.clone();
    out[attrs..attrs + 4].copy_from_slice(&ATTR_END.to_le_bytes());
    out[attrs + 4..].fill(0);
    out[0x18..0x1C].copy_from_slice(&(((attrs + 8).div_ceil(8) * 8) as u32).to_le_bytes());
    encode_fixups(&mut out, usa_ofs, usa_count, le16(fresh, usa_ofs));
    Some(out)
}

/// Write the update sequence of a multi-sector structure whose fixups were applied: `usn` at
/// `usa_ofs`, the last two bytes of each sector saved behind it and replaced by `usn`.
fn encode_fixups(out: &mut [u8], usa_ofs: usize, usa_count: usize, usn: u16) {
    out[usa_ofs..usa_ofs + 2].copy_from_slice(&usn.to_le_bytes());
    for i in 1..usa_count {
        let pos = i * FIXUP_STRIDE - 2;
        let saved = [out[pos], out[pos + 1]];
        out[usa_ofs + 2 * i..usa_ofs + 2 * i + 2].copy_from_slice(&saved);
        out[pos..pos + 2].copy_from_slice(&usn.to_le_bytes());
    }
}

/// The part of a record in use that must stay unchanged: its bytes up to "bytes in use", fixups
/// applied, with the update sequence array left out (clearing the unused space may change the bytes
/// saved there).
fn used_part(rec: &Record) -> Vec<u8> {
    let d = &rec.data;
    let used = (le32(d, 0x18) as usize).min(d.len());
    let mut out = d[..used].to_vec();
    let usa_ofs = usize::from(le16(d, 4));
    let usa_end = (usa_ofs + 2 * usize::from(le16(d, 6))).min(used);
    if usa_ofs < usa_end {
        out[usa_ofs..usa_end].fill(0);
    }
    out
}

/// The shape of a record in use whose unused space can be cleared: number `number`, its size the
/// record size, the update sequence and the attributes before "bytes in use".
fn slack_shape(d: &[u8], number: u64) -> Option<usize> {
    let used = le32(d, 0x18) as usize;
    let usa_ofs = usize::from(le16(d, 4));
    let usa_count = usize::from(le16(d, 6));
    let ok = le16(d, 0x16) & 1 == 1
        && le32(d, 0x2C) == number as u32
        && le32(d, 0x1C) as usize == d.len()
        && usa_count == d.len() / FIXUP_STRIDE + 1
        && usa_ofs + 2 * usa_count <= usize::from(le16(d, 0x14))
        && usize::from(le16(d, 0x14)) + 8 <= used
        && used <= d.len();
    ok.then_some(used)
}

/// True when the record in use holds bytes in its unused space.
fn has_slack(rec: &Record) -> bool {
    let d = &rec.data;
    let used = le32(d, 0x18) as usize;
    used < d.len() && d[used..].iter().any(|&b| b != 0)
}

/// The record in use `fresh` (as read) with its unused space cleared and the update sequence written
/// again with the same number; `None` when `fresh` is not record `number` in use in the expected shape.
#[must_use]
pub(crate) fn clean_record_slack(fresh: &[u8], number: u64) -> Option<Vec<u8>> {
    let rec = Record::parse(fresh.to_vec())?;
    let used = slack_shape(&rec.data, number)?;
    let usa_ofs = usize::from(le16(&rec.data, 4));
    let usa_count = usize::from(le16(&rec.data, 6));
    let mut out = rec.data;
    out[used..].fill(0);
    encode_fixups(&mut out, usa_ofs, usa_count, le16(fresh, usa_ofs));
    Some(out)
}

/// True when `now` is record `number` in use with nothing in its unused space.
#[must_use]
pub(crate) fn is_clean_record_slack(now: &[u8], number: u64) -> bool {
    Record::parse(now.to_vec()).is_some_and(|rec| {
        slack_shape(&rec.data, number).is_some_and(|used| rec.data[used..].iter().all(|&b| b == 0))
    })
}

/// The bytes of an index block (fixups applied) that its patch clears: in a block in use the space after
/// its entries, in an unused block every entry; `None` when its index header does not check out.
fn index_range(d: &[u8], used: bool) -> Option<std::ops::Range<usize>> {
    let h = INDEX_HEADER;
    let entries = le32(d, h) as usize;
    let length = le32(d, h + 4) as usize;
    let allocated = le32(d, h + 8) as usize;
    let usa_end = usize::from(le16(d, 4)) + 2 * usize::from(le16(d, 6));
    let ok = entries >= 0x10
        && entries <= length
        && length <= allocated
        && h + allocated <= d.len()
        && h + entries >= usa_end;
    ok.then(|| (if used { h + length } else { h + entries })..h + allocated)
}

/// The index block `fresh` (as read) with the space its patch clears cleared and the update sequence
/// written again with the same number; `None` when `fresh` is not the index block of `vcn` in the
/// expected shape.
#[must_use]
pub(crate) fn clean_index(fresh: &[u8], vcn: u64, used: bool) -> Option<Vec<u8>> {
    if fresh.len() < 0x40 || &fresh[..4] != b"INDX" {
        return None;
    }
    let mut d = fresh.to_vec();
    if !apply_fixups(&mut d) || le64(&d, 0x10) != vcn {
        return None;
    }
    let range = index_range(&d, used)?;
    d[range].fill(0);
    let usa_ofs = usize::from(le16(&d, 4));
    let usa_count = usize::from(le16(&d, 6));
    encode_fixups(&mut d, usa_ofs, usa_count, le16(fresh, usa_ofs));
    Some(d)
}

/// True when `now` is the index block of `vcn` with nothing where its patch clears.
#[must_use]
pub(crate) fn is_clean_index(now: &[u8], vcn: u64, used: bool) -> bool {
    if now.len() < 0x40 || &now[..4] != b"INDX" {
        return false;
    }
    let mut d = now.to_vec();
    apply_fixups(&mut d)
        && le64(&d, 0x10) == vcn
        && index_range(&d, used).is_some_and(|r| d[r].iter().all(|&b| b == 0))
}

/// The volume offset of the `len` bytes at byte `start` of an attribute with `runs`, when they lie in
/// one run.
fn locate(runs: &[Run], cluster: u64, start: u64, len: u64) -> Option<u64> {
    runs.iter().find_map(|r| {
        let lcn = r.lcn?;
        let from = r.vcn * cluster;
        let to = (r.vcn + r.clusters) * cluster;
        (from <= start && start + len <= to).then(|| lcn * cluster + start - from)
    })
}

/// Patches for the index blocks of the directory in record `number` (its `$I30` index, extension
/// records followed through the attribute list): the unused space of each block in use, every entry of
/// each block the index bitmap marks unused. A block that does not lie in one run, or whose header does
/// not check out, is left alone.
fn index_scrubs(
    vol: &Vol<'_>,
    mft: &Mft,
    number: u64,
    rec: &Record,
    scrubs: &mut ScrubList,
) -> Result<(), FreeError> {
    let cluster = mft.cluster;
    let mut fs = fields(rec);
    let list = match fs.iter().find(|f| f.kind == ATTR_ATTRIBUTE_LIST) {
        Some(Field {
            resident: Some(v), ..
        }) => v.clone(),
        Some(f) => read_runs(vol, &f.runs, cluster, f.size.min(1 << 20))?,
        None => Vec::new(),
    };
    let mut seen: Vec<u64> = Vec::new();
    for entry in list_entries(&list) {
        if entry.record == number || seen.contains(&entry.record) {
            continue;
        }
        seen.push(entry.record);
        if let Some(ext) = mft.record(vol, entry.record)? {
            if ext.base_record() == number {
                fs.extend(fields(&ext));
            }
        }
    }
    let i30 = |f: &&Field, kind: u32| f.kind == kind && f.name == "$I30";
    let block = fs
        .iter()
        .find(|f| i30(f, ATTR_INDEX_ROOT))
        .and_then(|f| f.resident.as_ref())
        .filter(|v| v.len() >= 12)
        .map(|v| u64::from(le32(v, 8)))
        .filter(|b| b.is_power_of_two() && (512..=65_536).contains(b))
        .unwrap_or(4096);
    let mut runs: Vec<Run> = Vec::new();
    let mut size = 0;
    for f in fs
        .iter()
        .filter(|f| i30(f, ATTR_INDEX_ALLOCATION) && f.resident.is_none())
    {
        runs.extend(f.runs.iter().map(|r| Run {
            vcn: r.vcn + f.lowest_vcn,
            ..*r
        }));
        if f.lowest_vcn == 0 {
            size = f.size;
        }
    }
    if runs.is_empty() {
        return Ok(());
    }
    let bitmap = match fs.iter().find(|f| i30(f, ATTR_BITMAP)) {
        Some(Field {
            resident: Some(v), ..
        }) => Some(v.clone()),
        Some(f) => Some(read_runs(vol, &f.runs, cluster, f.size.min(1 << 20))?),
        None => None,
    };
    for i in 0..size / block {
        let Some(offset) = locate(&runs, cluster, i * block, block) else {
            continue;
        };
        let Some(raw) = vol.read(offset, block as usize)? else {
            continue;
        };
        let mut d = raw.clone();
        if &d[..4] != b"INDX" || !apply_fixups(&mut d) {
            continue;
        }
        let used = bitmap.as_ref().map_or(true, |b| bit(b, i));
        let Some(range) = index_range(&d, used) else {
            continue;
        };
        if d[range].iter().any(|&b| b != 0) {
            scrubs.push(Scrub {
                offset,
                len: block as u32,
                digest: digest(&raw),
                kind: ScrubKind::NtfsIndex {
                    vcn: le64(&d, 0x10),
                    used,
                },
                records: 0,
            });
        }
    }
    Ok(())
}

/// True when `now` is record `number` in the shape [`clean_record`] leaves.
#[must_use]
pub(crate) fn is_clean_record(now: &[u8], number: u64) -> bool {
    let Some(rec) = Record::parse(now.to_vec()) else {
        return false;
    };
    let d = &rec.data;
    let attrs = usize::from(le16(d, 0x14));
    le16(d, 0x16) & 1 == 0
        && le32(d, 0x2C) == number as u32
        && attrs + 8 <= d.len()
        && le32(d, attrs) == ATTR_END
        && d[attrs + 4..].iter().all(|&b| b == 0)
        && le32(d, 0x18) as usize == (attrs + 8).div_ceil(8) * 8
}
