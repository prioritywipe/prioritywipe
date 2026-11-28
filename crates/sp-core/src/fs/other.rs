//! Containers and remaining signatures. ZFS: the four vdev labels. LUKS: the headers and key slots
//! (LUKS2 data offset from the JSON area). LVM2: the label and the metadata areas. Linux RAID members
//! and swap: their headers. ReFS and BitLocker: recognized, boot sector only.

use super::{
    be16, be64, hex, le32, le64, padded_text, uuid_text, Filesystem, FsError, FsKind, RegionKind, Scan, Vol,
};

const ZFS_LABEL_BYTES: u64 = 256 * 1024;
const ZFS_UBERBLOCK_OFFSET: u64 = 128 * 1024;
const ZFS_UBERBLOCK_MAGIC: u64 = 0x0000_0000_00BA_B10C;
const LUKS_MAGIC: &[u8; 6] = b"LUKS\xba\xbe";
const LUKS2_MAX_HEADER: u64 = 4 << 20;
const LVM_LABEL: &[u8; 8] = b"LABELONE";
const LVM_TYPE: &[u8; 8] = b"LVM2 001";
const MD_MAGIC: u32 = 0xA92B_4EFC;
const SWAP_PAGE: usize = 4096;
const REFS_OEM: &[u8; 8] = b"ReFS    ";
const BITLOCKER_OEM: &[u8; 8] = b"-FVE-FS-";

pub(super) fn probe_zfs(vol: &Vol<'_>, _head: &[u8], out: &mut Scan) -> Result<Option<Filesystem>, FsError> {
    if vol.len() < 4 * ZFS_LABEL_BYTES {
        return Ok(None);
    }
    let mut found = false;
    for label in 0..2u64 {
        if let Some(b) = vol.read(label * ZFS_LABEL_BYTES + ZFS_UBERBLOCK_OFFSET, 8)? {
            if le64(&b, 0) == ZFS_UBERBLOCK_MAGIC || be64(&b, 0) == ZFS_UBERBLOCK_MAGIC {
                found = true;
                break;
            }
        }
    }
    if !found {
        return Ok(None);
    }
    let size = vol.len() / ZFS_LABEL_BYTES * ZFS_LABEL_BYTES;
    for (i, offset) in [
        0,
        ZFS_LABEL_BYTES,
        size - 2 * ZFS_LABEL_BYTES,
        size - ZFS_LABEL_BYTES,
    ]
    .into_iter()
    .enumerate()
    {
        vol.region(
            out,
            RegionKind::Label,
            format!("vdev label {i}"),
            offset,
            ZFS_LABEL_BYTES,
        );
    }
    vol.warn(
        out,
        "ZFS pool metadata (the meta-object set) is scattered and is not located",
    );
    Ok(Some(Filesystem {
        kind: FsKind::Zfs,
        label: String::new(),
        id: String::new(),
        block_bytes: 0,
        size_bytes: 0,
    }))
}

pub(super) fn probe_luks(vol: &Vol<'_>, head: &[u8], out: &mut Scan) -> Result<Option<Filesystem>, FsError> {
    if head.len() < 512 || &head[..6] != LUKS_MAGIC {
        return Ok(None);
    }
    let version = be16(head, 6);
    let id = padded_text(&head[168..208]);
    match version {
        1 => {
            let payload = u64::from(super::be32(head, 104)) * 512;
            vol.region(
                out,
                RegionKind::Header,
                "LUKS1 header and key slots",
                0,
                payload.max(4096),
            );
            Ok(Some(Filesystem {
                kind: FsKind::Luks,
                label: String::new(),
                id,
                block_bytes: 0,
                size_bytes: 0,
            }))
        }
        2 => {
            let hdr_size = be64(head, 8);
            if !(4096..=LUKS2_MAX_HEADER).contains(&hdr_size) {
                vol.warn(
                    out,
                    "LUKS2 header with an invalid size; the container is not parsed",
                );
                return Ok(None);
            }
            let data_offset = match vol.read(4096, (hdr_size - 4096) as usize)? {
                Some(json) => luks2_data_offset(&json),
                None => None,
            };
            let len = match data_offset {
                Some(n) if n >= 2 * hdr_size => n,
                _ => {
                    vol.warn(
                        out,
                        "the LUKS2 JSON area names no data segment; both headers are located",
                    );
                    2 * hdr_size
                }
            };
            vol.region(out, RegionKind::Header, "LUKS2 headers and key slots", 0, len);
            Ok(Some(Filesystem {
                kind: FsKind::Luks,
                label: padded_text(&head[24..72]),
                id,
                block_bytes: 0,
                size_bytes: 0,
            }))
        }
        _ => {
            vol.warn(
                out,
                format!("LUKS version {version} is not supported; the container is not parsed"),
            );
            Ok(None)
        }
    }
}

/// Smallest offset of a `crypt` segment in a LUKS2 JSON area.
fn luks2_data_offset(json: &[u8]) -> Option<u64> {
    let end = json.iter().position(|&b| b == 0).unwrap_or(json.len());
    let value: serde_json::Value = serde_json::from_slice(&json[..end]).ok()?;
    value
        .get("segments")?
        .as_object()?
        .values()
        .filter(|s| s.get("type").and_then(|t| t.as_str()) == Some("crypt"))
        .filter_map(|s| s.get("offset")?.as_str()?.parse::<u64>().ok())
        .min()
}

pub(super) fn probe_lvm(vol: &Vol<'_>, head: &[u8], out: &mut Scan) -> Result<Option<Filesystem>, FsError> {
    let label_at = (0..4usize).map(|s| s * 512).find(|&off| {
        head.len() >= off + 512 && &head[off..off + 8] == LVM_LABEL && &head[off + 24..off + 32] == LVM_TYPE
    });
    let Some(label_at) = label_at else {
        return Ok(None);
    };
    vol.region(out, RegionKind::Header, "LVM2 label", label_at as u64, 512);
    let pv = label_at + le32(head, label_at + 20) as usize;
    let mut fs = Filesystem {
        kind: FsKind::Lvm,
        label: String::new(),
        id: String::new(),
        block_bytes: 0,
        size_bytes: 0,
    };
    if head.len() < pv + 40 {
        vol.warn(
            out,
            "the LVM2 physical-volume header lies outside the first 64 KiB; metadata areas are not located",
        );
        return Ok(Some(fs));
    }
    fs.id = padded_text(&head[pv..pv + 32]);
    fs.size_bytes = le64(head, pv + 32);
    let mut pos = pv + 40;
    let mut list = 0;
    while head.len() >= pos + 16 {
        let (offset, size) = (le64(head, pos), le64(head, pos + 8));
        pos += 16;
        if offset == 0 && size == 0 {
            list += 1;
            if list == 2 {
                break;
            }
            continue;
        }
        if list == 1 {
            vol.region(out, RegionKind::Header, "LVM2 metadata area", offset, size);
        }
    }
    vol.warn(out, "logical volumes inside the LVM2 volume group are not parsed");
    Ok(Some(fs))
}

pub(super) fn probe_md(vol: &Vol<'_>, head: &[u8], out: &mut Scan) -> Result<Option<Filesystem>, FsError> {
    let at = [4096usize, 0]
        .into_iter()
        .find(|&off| le32(head, off) == MD_MAGIC && head.len() >= off + 256);
    let Some(at) = at else {
        return Ok(None);
    };
    vol.region(out, RegionKind::Header, "RAID superblock", at as u64, 4096);
    vol.warn(
        out,
        "the array's filesystem spans several members and is not parsed",
    );
    Ok(Some(Filesystem {
        kind: FsKind::MdRaid,
        label: padded_text(&head[at + 32..at + 64]),
        id: hex(&head[at + 16..at + 32]),
        block_bytes: 0,
        size_bytes: 0,
    }))
}

pub(super) fn probe_swap(vol: &Vol<'_>, head: &[u8], out: &mut Scan) -> Result<Option<Filesystem>, FsError> {
    let Some(sig) = head.get(SWAP_PAGE - 10..SWAP_PAGE) else {
        return Ok(None);
    };
    if sig != b"SWAPSPACE2" && sig != b"SWAP-SPACE" {
        return Ok(None);
    }
    vol.region(out, RegionKind::Header, "swap header", 0, SWAP_PAGE as u64);
    let last_page = u64::from(le32(head, 1028));
    Ok(Some(Filesystem {
        kind: FsKind::Swap,
        label: padded_text(&head[1052..1068]),
        id: uuid_text(&head[1036..1052]),
        block_bytes: SWAP_PAGE as u32,
        size_bytes: (last_page + 1) * SWAP_PAGE as u64,
    }))
}

pub(super) fn probe_refs(vol: &Vol<'_>, head: &[u8], out: &mut Scan) -> Result<Option<Filesystem>, FsError> {
    if head.len() < 512 || &head[3..11] != REFS_OEM {
        return Ok(None);
    }
    let bps = u64::from(le32(head, 0x20));
    let spc = u64::from(le32(head, 0x24));
    let sectors = le64(head, 0x18);
    let bps = if bps.is_power_of_two() && (512..=4096).contains(&bps) {
        bps
    } else {
        512
    };
    vol.region(out, RegionKind::BootSector, "", 0, bps);
    vol.warn(
        out,
        "ReFS metadata is not located; overwrite the whole partition for certainty",
    );
    Ok(Some(Filesystem {
        kind: FsKind::Refs,
        label: String::new(),
        id: format!("{:016X}", le64(head, 0x38)),
        block_bytes: (bps * spc).min(u64::from(u32::MAX)) as u32,
        size_bytes: sectors * bps,
    }))
}

pub(super) fn probe_bitlocker(
    vol: &Vol<'_>,
    head: &[u8],
    out: &mut Scan,
) -> Result<Option<Filesystem>, FsError> {
    if head.len() < 512 || &head[3..11] != BITLOCKER_OEM {
        return Ok(None);
    }
    vol.region(out, RegionKind::BootSector, "", 0, 512);
    vol.warn(
        out,
        "BitLocker volume: the data is protected by its key; the metadata blocks are not located",
    );
    Ok(Some(Filesystem {
        kind: FsKind::BitLocker,
        label: String::new(),
        id: String::new(),
        block_bytes: 0,
        size_bytes: 0,
    }))
}
