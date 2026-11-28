//! Master boot record: the four primary entries and the chain of extended boot records that holds the
//! logical partitions. Records the MBR sector and every EBR sector as partition-table regions.

use super::{le16, le32, FsError, Partition, RegionKind, Scan, Vol};

/// Longest EBR chain followed.
const MAX_EBRS: usize = 128;

/// An MBR partition table.
pub(super) struct Table {
    /// Disk signature as eight hex digits.
    pub disk_id: String,
    /// Primary partitions in slot order, then the logical partitions in chain order.
    pub partitions: Vec<Partition>,
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    status: u8,
    kind: u8,
    start: u32,
    sectors: u32,
}

impl Entry {
    fn is_empty(self) -> bool {
        self.kind == 0
    }

    fn plausible(self) -> bool {
        matches!(self.status, 0x00 | 0x80) && self.kind != 0 && self.start != 0 && self.sectors != 0
    }

    fn is_extended(self) -> bool {
        matches!(self.kind, 0x05 | 0x0F | 0x85)
    }
}

/// The four entries of a boot record, or `None` without the `55 AA` signature.
fn entries(sector: &[u8]) -> Option<[Entry; 4]> {
    if sector.len() < 512 || le16(sector, 510) != 0xAA55 {
        return None;
    }
    let at = |slot: usize| {
        let off = 446 + slot * 16;
        Entry {
            status: sector[off],
            kind: sector[off + 4],
            start: le32(sector, off + 8),
            sectors: le32(sector, off + 12),
        }
    };
    Some([at(0), at(1), at(2), at(3)])
}

/// True when the sector holds a usable partition table: at least one entry, all non-empty entries
/// plausible.
pub(super) fn is_table(sector: &[u8]) -> bool {
    entries(sector)
        .is_some_and(|e| e.iter().any(|x| !x.is_empty()) && e.iter().all(|x| x.is_empty() || x.plausible()))
}

/// True when the sector carries the GPT protective entry (type `EE`).
pub(super) fn has_protective_entry(sector: &[u8]) -> bool {
    entries(sector).is_some_and(|e| e.iter().any(|x| x.kind == 0xEE))
}

/// Read the MBR table of the device whose first sector is `head`.
pub(super) fn read(vol: &Vol<'_>, head: &[u8], out: &mut Scan) -> Result<Option<Table>, FsError> {
    let Some(primary) = entries(head) else {
        return Ok(None);
    };
    if !is_table(head) {
        if primary.iter().any(|x| !x.is_empty()) {
            vol.warn(
                out,
                "the first sector has a boot signature but no valid partition table",
            );
        }
        return Ok(None);
    }
    let sector = vol.sector_bytes();
    vol.region(out, RegionKind::BootRecord, "MBR", 0, 512);
    let mut partitions = Vec::new();
    let mut extended = Vec::new();
    for (slot, e) in primary.iter().enumerate() {
        if e.is_empty() {
            continue;
        }
        if e.is_extended() {
            extended.push(u64::from(e.start));
        } else {
            partitions.push(partition(
                slot as u32 + 1,
                *e,
                u64::from(e.start) * sector,
                sector,
                false,
            ));
        }
    }
    for start in extended {
        walk_extended(vol, out, start, &mut partitions)?;
    }
    Ok(Some(Table {
        disk_id: format!("{:08X}", le32(head, 440)),
        partitions,
    }))
}

/// Follow the EBR chain that starts at sector `ext_start`, adding logical partitions numbered from 5.
fn walk_extended(
    vol: &Vol<'_>,
    out: &mut Scan,
    ext_start: u64,
    partitions: &mut Vec<Partition>,
) -> Result<(), FsError> {
    let sector = vol.sector_bytes();
    let mut ebr = ext_start;
    let mut seen: Vec<u64> = Vec::new();
    let mut number = 5 + partitions.iter().filter(|p| p.logical).count() as u32;
    loop {
        if seen.contains(&ebr) || seen.len() >= MAX_EBRS {
            vol.warn(
                out,
                format!("the extended-partition chain loops at sector {ebr}; it is cut there"),
            );
            return Ok(());
        }
        seen.push(ebr);
        let Some(buf) = vol.read(ebr * sector, 512)? else {
            vol.warn(
                out,
                format!("extended boot record at sector {ebr} lies past the end of the device"),
            );
            return Ok(());
        };
        let Some(e) = entries(&buf) else {
            vol.warn(
                out,
                format!("extended boot record at sector {ebr} has no boot signature"),
            );
            return Ok(());
        };
        vol.region(
            out,
            RegionKind::BootRecord,
            format!("EBR {}", seen.len()),
            ebr * sector,
            512,
        );
        if !e[0].is_empty() && e[0].sectors != 0 {
            partitions.push(partition(
                number,
                e[0],
                (ebr + u64::from(e[0].start)) * sector,
                sector,
                true,
            ));
            number += 1;
        }
        if e[1].is_extended() && e[1].start != 0 {
            ebr = ext_start + u64::from(e[1].start);
        } else {
            return Ok(());
        }
    }
}

fn partition(number: u32, e: Entry, offset: u64, sector: u64, logical: bool) -> Partition {
    Partition {
        number,
        offset,
        size_bytes: u64::from(e.sectors) * sector,
        type_id: format!("{:02X}", e.kind),
        type_name: type_name(e.kind).to_owned(),
        name: String::new(),
        logical,
        filesystem: None,
    }
}

/// Common MBR partition type bytes.
fn type_name(kind: u8) -> &'static str {
    match kind {
        0x01 => "FAT12",
        0x04 | 0x06 | 0x0E => "FAT16",
        0x05 | 0x0F | 0x85 => "Extended",
        0x07 => "NTFS or exFAT",
        0x0B | 0x0C => "FAT32",
        0x11 | 0x14 | 0x16 | 0x1B | 0x1C | 0x1E => "Hidden FAT",
        0x17 => "Hidden NTFS",
        0x27 => "Windows recovery",
        0x42 => "Windows dynamic disk",
        0x82 => "Linux swap",
        0x83 => "Linux",
        0x8E => "Linux LVM",
        0xA5 => "FreeBSD",
        0xA6 => "OpenBSD",
        0xA9 => "NetBSD",
        0xAB => "Apple boot",
        0xAF => "Apple HFS",
        0xBF => "Solaris",
        0xEE => "GPT protective",
        0xEF => "EFI system",
        0xFB => "VMware VMFS",
        0xFD => "Linux RAID",
        _ => "Unknown",
    }
}
