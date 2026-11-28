//! GUID partition table: the protective MBR, the primary header and entry array at the start of the
//! device, and the backup entry array and header at its end. A damaged primary header is replaced by
//! the backup; every structure, present or expected, is recorded as a partition-table region.

use super::{crc32, guid_text, le32, le64, mbr, utf16_text, FsError, Partition, RegionKind, Scan, Vol};

const SIGNATURE: &[u8; 8] = b"EFI PART";
/// Smallest valid header.
const HEADER_BYTES: usize = 92;
/// Largest entry array read.
const MAX_ARRAY_BYTES: u64 = 4 * 1024 * 1024;

/// A GPT.
pub(super) struct Table {
    /// Disk GUID.
    pub disk_id: String,
    /// Partitions in entry order, numbered from 1.
    pub partitions: Vec<Partition>,
}

#[derive(Debug, Clone)]
struct Header {
    my_lba: u64,
    alternate_lba: u64,
    disk_guid: String,
    entries_lba: u64,
    entry_count: u64,
    entry_size: u64,
    entries_crc: u32,
}

impl Header {
    fn array_bytes(&self) -> u64 {
        self.entry_count * self.entry_size
    }
}

/// Why a header could not be used.
enum Invalid {
    NoSignature,
    Damaged(String),
}

fn parse_header(buf: &[u8], expected_lba: u64) -> Result<Header, Invalid> {
    if buf.len() < HEADER_BYTES || &buf[..8] != SIGNATURE {
        return Err(Invalid::NoSignature);
    }
    let header_size = le32(buf, 12) as usize;
    if header_size < HEADER_BYTES || header_size > buf.len() {
        return Err(Invalid::Damaged(format!("header size {header_size}")));
    }
    let mut copy = buf[..header_size].to_vec();
    copy[16..20].fill(0);
    if crc32(&copy) != le32(buf, 16) {
        return Err(Invalid::Damaged("bad header checksum".to_owned()));
    }
    let my_lba = le64(buf, 24);
    if my_lba != expected_lba {
        return Err(Invalid::Damaged(format!(
            "it claims to be at sector {my_lba} instead of {expected_lba}"
        )));
    }
    let entry_count = u64::from(le32(buf, 80));
    let entry_size = u64::from(le32(buf, 84));
    if entry_size < 128 || entry_size % 8 != 0 || entry_count == 0 {
        return Err(Invalid::Damaged(format!(
            "{entry_count} entries of {entry_size} bytes"
        )));
    }
    if entry_count * entry_size > MAX_ARRAY_BYTES {
        return Err(Invalid::Damaged(format!(
            "entry array of {} bytes",
            entry_count * entry_size
        )));
    }
    Ok(Header {
        my_lba,
        alternate_lba: le64(buf, 32),
        disk_guid: guid_text(&buf[56..72]),
        entries_lba: le64(buf, 72),
        entry_count,
        entry_size,
        entries_crc: le32(buf, 88),
    })
}

/// Read the GPT of the device whose first bytes are `head`. `None` when neither header carries the
/// signature.
pub(super) fn read(vol: &Vol<'_>, head: &[u8], out: &mut Scan) -> Result<Option<Table>, FsError> {
    let sector = vol.sector_bytes();
    let sectors = vol.len() / sector;
    if sectors < 2 {
        return Ok(None);
    }
    let last = sectors - 1;
    let primary_buf = match head.get(sector as usize..2 * sector as usize) {
        Some(b) => Some(b.to_vec()),
        None => vol.read(sector, sector as usize)?,
    };
    let primary = primary_buf.map_or(Err(Invalid::NoSignature), |b| parse_header(&b, 1));
    let backup = match vol.read(last * sector, sector as usize)? {
        Some(b) => parse_header(&b, last),
        None => Err(Invalid::NoSignature),
    };
    let (header, backup_header) = match (primary, backup) {
        (Ok(p), Ok(b)) => (p, Some(b)),
        (Ok(p), Err(Invalid::NoSignature)) => {
            vol.warn(out, "the backup GPT header is missing from the last sector");
            (p, None)
        }
        (Ok(p), Err(Invalid::Damaged(why))) => {
            vol.warn(out, format!("the backup GPT header is damaged ({why})"));
            (p, None)
        }
        (Err(Invalid::NoSignature), Err(Invalid::NoSignature)) => return Ok(None),
        (Err(Invalid::NoSignature), Ok(b)) => {
            vol.warn(
                out,
                "the primary GPT header is missing; the backup at the last sector was used",
            );
            (b.clone(), Some(b))
        }
        (Err(Invalid::Damaged(why)), Ok(b)) => {
            vol.warn(
                out,
                format!("the primary GPT header is damaged ({why}); the backup was used"),
            );
            (b.clone(), Some(b))
        }
        (Err(Invalid::Damaged(why)), Err(backup_err)) => {
            let backup_why = match backup_err {
                Invalid::NoSignature => "missing".to_owned(),
                Invalid::Damaged(w) => format!("damaged: {w}"),
            };
            vol.warn(
                out,
                format!(
                    "the primary GPT header is damaged ({why}) and the backup is {backup_why}; the \
                     partition entries are not read"
                ),
            );
            record_expected_regions(vol, out, sector, last);
            return Ok(Some(Table {
                disk_id: String::new(),
                partitions: Vec::new(),
            }));
        }
        (Err(Invalid::NoSignature), Err(Invalid::Damaged(why))) => {
            vol.warn(
                out,
                format!(
                    "the primary GPT header is missing and the backup is damaged ({why}); the \
                     partition entries are not read"
                ),
            );
            record_expected_regions(vol, out, sector, last);
            return Ok(Some(Table {
                disk_id: String::new(),
                partitions: Vec::new(),
            }));
        }
    };
    if !mbr::has_protective_entry(head) {
        vol.warn(
            out,
            "the protective MBR is missing or does not mark the disk as GPT",
        );
    }
    let partitions = read_entries(vol, out, &header, sectors)?;
    record_regions(vol, out, sector, last, &header, backup_header.as_ref());
    Ok(Some(Table {
        disk_id: header.disk_guid.clone(),
        partitions,
    }))
}

fn read_entries(
    vol: &Vol<'_>,
    out: &mut Scan,
    header: &Header,
    sectors: u64,
) -> Result<Vec<Partition>, FsError> {
    let sector = vol.sector_bytes();
    let Some(array) = vol.read(header.entries_lba * sector, header.array_bytes() as usize)? else {
        vol.warn(
            out,
            format!(
                "the GPT entry array at sector {} lies past the end of the device",
                header.entries_lba
            ),
        );
        return Ok(Vec::new());
    };
    if crc32(&array) != header.entries_crc {
        vol.warn(
            out,
            "the GPT entry array has a bad checksum; its entries are used as found",
        );
    }
    let mut partitions = Vec::new();
    for i in 0..header.entry_count as usize {
        let e = &array[i * header.entry_size as usize..(i + 1) * header.entry_size as usize];
        let type_guid = &e[..16];
        if type_guid.iter().all(|&b| b == 0) {
            continue;
        }
        let first = le64(e, 32);
        let last = le64(e, 40);
        let number = i as u32 + 1;
        if first > last || first == 0 {
            vol.warn(
                out,
                format!("GPT entry {number} has an impossible range (sectors {first}-{last}) and is skipped"),
            );
            continue;
        }
        if last >= sectors {
            vol.warn(
                out,
                format!("GPT entry {number} reaches past the end of the device"),
            );
        }
        let type_id = guid_text(type_guid);
        partitions.push(Partition {
            number,
            offset: first * sector,
            size_bytes: (last - first + 1) * sector,
            type_name: type_name(&type_id).to_owned(),
            type_id,
            name: utf16_text(e, 56, 36),
            logical: false,
            filesystem: None,
        });
    }
    Ok(partitions)
}

/// Record the protective MBR, both headers and both entry arrays.
fn record_regions(
    vol: &Vol<'_>,
    out: &mut Scan,
    sector: u64,
    last: u64,
    header: &Header,
    backup: Option<&Header>,
) {
    let array_sectors = header.array_bytes().div_ceil(sector);
    let (primary_entries, alternate) = if header.my_lba == 1 {
        (header.entries_lba, header.alternate_lba)
    } else {
        (2, header.my_lba)
    };
    if alternate != last {
        vol.warn(
            out,
            format!("the GPT header points to a backup at sector {alternate}, not the last sector {last}"),
        );
    }
    vol.region(out, RegionKind::BootRecord, "protective MBR", 0, sector);
    vol.region(out, RegionKind::GptHeader, "primary", sector, sector);
    vol.region(
        out,
        RegionKind::GptEntries,
        "primary",
        primary_entries * sector,
        array_sectors * sector,
    );
    let backup_entries = backup.map_or(last.saturating_sub(array_sectors), |b| b.entries_lba);
    vol.region(
        out,
        RegionKind::GptEntries,
        "backup",
        backup_entries * sector,
        array_sectors * sector,
    );
    vol.region(out, RegionKind::GptHeader, "backup", last * sector, sector);
    if alternate != last && alternate < last {
        vol.region(
            out,
            RegionKind::GptHeader,
            "alternate",
            alternate * sector,
            sector,
        );
    }
}

/// Without a readable header, record where the structures of a standard 128-entry table would be.
fn record_expected_regions(vol: &Vol<'_>, out: &mut Scan, sector: u64, last: u64) {
    let array_sectors = (128 * 128u64).div_ceil(sector);
    vol.region(out, RegionKind::BootRecord, "protective MBR", 0, sector);
    vol.region(out, RegionKind::GptHeader, "primary", sector, sector);
    vol.region(
        out,
        RegionKind::GptEntries,
        "primary",
        2 * sector,
        array_sectors * sector,
    );
    vol.region(
        out,
        RegionKind::GptEntries,
        "backup",
        last.saturating_sub(array_sectors) * sector,
        array_sectors * sector,
    );
    vol.region(out, RegionKind::GptHeader, "backup", last * sector, sector);
}

/// Names of common partition type GUIDs.
fn type_name(guid: &str) -> &'static str {
    match guid {
        "C12A7328-F81F-11D2-BA4B-00A0C93EC93B" => "EFI system",
        "21686148-6449-6E6F-744E-656564454649" => "BIOS boot",
        "E3C9E316-0B5C-4DB8-817D-F92DF00215AE" => "Microsoft reserved",
        "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7" => "Basic data",
        "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC" => "Windows recovery",
        "5808C8AA-7E8F-42E0-85D2-E1E90434CFB3" => "Windows LDM metadata",
        "AF9B60A0-1431-4F62-BC68-3311714A69AD" => "Windows LDM data",
        "E75CAF8F-F680-4CEE-AFA3-B001E56EFC2D" => "Windows storage spaces",
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4" => "Linux filesystem",
        "0657FD6D-A4AB-43C4-84E5-0933C84B4F4F" => "Linux swap",
        "E6D6D379-F507-44C2-A23C-238F2A3DF928" => "Linux LVM",
        "A19D880F-05FC-4D3B-A006-743F0F84911E" => "Linux RAID",
        "CA7D7CCB-63ED-4C53-861C-1742536059CC" => "Linux LUKS",
        "933AC7E1-2EB4-4F13-B844-0E14E2AEF915" => "Linux home",
        "4F68BCE3-E8CD-4DB1-96E7-FBCAF984B709" => "Linux root (x86-64)",
        "B921B045-1DF0-41C3-AF44-4C6F280D3FAE" => "Linux root (ARM64)",
        "BC13C2FF-59E6-4262-A352-B275FD6F7172" => "Linux boot",
        "48465300-0000-11AA-AA11-00306543ECAC" => "Apple HFS+",
        "7C3457EF-0000-11AA-AA11-00306543ECAC" => "Apple APFS",
        "426F6F74-0000-11AA-AA11-00306543ECAC" => "Apple boot",
        "52414944-0000-11AA-AA11-00306543ECAC" => "Apple RAID",
        "6A898CC3-1DD2-11B2-99A6-080020736631" => "Solaris or ZFS",
        "516E7CB6-6ECF-11D6-8FF8-00022D09712B" => "FreeBSD UFS",
        "516E7CBA-6ECF-11D6-8FF8-00022D09712B" => "FreeBSD ZFS",
        "AA31E02A-400F-11DB-9590-000C2911D1B8" => "VMware VMFS",
        "9D275380-40AD-11DB-BF97-000C2911D1B8" => "VMware diagnostic",
        "FE3A2A5D-4F32-41A7-B725-ACCC3285A309" => "Chrome OS kernel",
        "3CB8E202-3B7E-47DD-8A3C-7FF2A13CFCEC" => "Chrome OS root",
        "D3BFE2DE-3DAF-11DF-BA40-E3A556D89593" => "Intel Rapid Start",
        _ => "Unknown",
    }
}
