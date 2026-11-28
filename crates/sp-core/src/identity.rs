//! Checks that the disk about to be written is the drive the user confirmed.
//!
//! Windows names a disk by what its storage driver recorded when the drive arrived. When a drive is swapped
//! on a SATA port that sends no hot-plug notice, that record (model, serial, WWN) can still describe the
//! previous drive while reads and writes reach the new one; a drive of the same model and capacity then
//! passes every check of the storage descriptor. Two checks close that gap:
//!
//! - [`DriveCheck`]: the drive's own serial, read fresh with ATA IDENTIFY DEVICE or NVMe Identify
//!   Controller, against the serial Windows reports. A different serial refuses the run.
//! - [`TablePrint`]: a fingerprint of the partition-table area (LBA 0 to 33) that the scan takes when the
//!   disk is selected, compared with one taken once the disk or volume is locked for writing.
//!
//! The comparisons here are pure; the reads live in [`crate::devices`] and [`crate::firmware`].

use crate::block::{BlockDevice, BlockError};
use crate::devices::{BusType, DeviceError};
use crate::firmware::{AtaInfo, NvmeInfo};
use crate::fs::Layout;
use std::fmt;

/// The command a drive's own identity was read with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentitySource {
    /// ATA IDENTIFY DEVICE through ATA pass-through (SATA drives).
    Ata,
    /// NVMe Identify Controller through the storage protocol query.
    Nvme,
}

impl fmt::Display for IdentitySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Ata => "ATA IDENTIFY DEVICE",
            Self::Nvme => "NVMe Identify Controller",
        })
    }
}

/// Who the drive says it is, read from the drive rather than from the operating system's record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveIdentity {
    /// The command that returned it.
    pub source: IdentitySource,
    /// Model number.
    pub model: String,
    /// Serial number.
    pub serial: String,
    /// Firmware revision.
    pub firmware: String,
    /// World wide name (ATA words 108 to 111), when the drive reports one.
    pub wwn: Option<u64>,
}

impl DriveIdentity {
    /// From ATA IDENTIFY DEVICE data: serial in words 10 to 19, firmware in 23 to 26, model in 27 to 46,
    /// the world wide name in 108 to 111 (NAA 5). `None` when the data is not usable.
    #[must_use]
    pub fn from_ata(b: &[u8]) -> Option<Self> {
        let info = AtaInfo::parse(b)?;
        let w = |i: usize| u64::from(u16::from_le_bytes([b[2 * i], b[2 * i + 1]]));
        let wwn = w(108) << 48 | w(109) << 32 | w(110) << 16 | w(111);
        Some(Self {
            source: IdentitySource::Ata,
            model: clean(&info.model),
            serial: clean(&info.serial),
            firmware: clean(&info.firmware),
            wwn: (wwn >> 60 == 5).then_some(wwn),
        })
    }

    /// From an NVMe Identify Controller data structure. `None` when it is too short or names nothing.
    #[must_use]
    pub fn from_nvme(b: &[u8]) -> Option<Self> {
        let info = NvmeInfo::parse(b)?;
        let (model, serial) = (clean(&info.model), clean(&info.serial));
        if model.is_empty() && serial.is_empty() {
            return None;
        }
        Some(Self {
            source: IdentitySource::Nvme,
            model,
            serial,
            firmware: clean(&info.firmware),
            wwn: None,
        })
    }

    /// `HGST HUH721010ALE604, serial 8PKD3WQR, firmware LHGNW384, WWN 5000CCA2...`
    #[must_use]
    pub fn describe(&self) -> String {
        let or_none = |s: &str| {
            if s.is_empty() {
                "(none)".to_owned()
            } else {
                s.to_owned()
            }
        };
        let mut text = format!(
            "{}, serial {}, firmware {}",
            if self.model.is_empty() {
                "(no model)"
            } else {
                &self.model
            },
            or_none(&self.serial),
            or_none(&self.firmware)
        );
        if let Some(wwn) = self.wwn {
            text.push_str(&format!(", WWN {wwn:016X}"));
        }
        text
    }
}

/// The drive's own serial against the serial the operating system lists for the disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriveCheck {
    /// The drive reports the listed serial.
    Same(DriveIdentity),
    /// The drive reports another serial: the operating system has not re-identified the drive on that
    /// connection. Writing is refused.
    Different {
        /// The serial the operating system lists.
        listed: String,
        /// What the drive reports.
        drive: DriveIdentity,
    },
    /// The drive answered, but the two serials cannot be compared.
    NotComparable {
        /// What the drive reports.
        drive: DriveIdentity,
        /// Why not, completing "not compared: …".
        why: String,
    },
    /// The drive was not asked, or did not answer; the reason completes "not read: …".
    NotRead(String),
}

impl DriveCheck {
    /// One line for the plan output under the disk's identity.
    #[must_use]
    pub fn line(&self) -> String {
        match self {
            Self::Same(drive) => format!(
                "Drive identity ({}): {}; matches the serial Windows reports.",
                drive.source,
                drive.describe()
            ),
            Self::Different { listed, drive } => format!(
                "Drive identity ({}): {}; Windows reports serial {listed}.",
                drive.source,
                drive.describe()
            ),
            Self::NotComparable { drive, why } => format!(
                "Drive identity ({}): {}; not compared: {why}.",
                drive.source,
                drive.describe()
            ),
            Self::NotRead(why) => {
                format!("Drive identity: not read ({why}); the serial above is the one Windows reports.")
            }
        }
    }

    /// The refusal of disk `number` when the drive answered with another serial.
    #[must_use]
    pub fn refusal(&self, number: u32) -> Option<DeviceError> {
        match self {
            Self::Different { listed, drive } => Some(DeviceError::NotReidentified {
                number,
                listed: listed.clone(),
                drive_serial: drive.serial.clone(),
                drive_model: drive.model.clone(),
            }),
            _ => None,
        }
    }
}

/// Compare the serial the operating system lists, `listed`, with what the drive itself reports.
///
/// Spaces, dashes, dots and underscores are ignored and letters compared without case. A serial whose
/// two-character groups the driver left in the drive's byte order, and one encoded as hexadecimal ASCII
/// (some bridges do that), count as the same. Not compared: an empty serial on either side, and a listed
/// name that Windows made itself (with underscores or a final dot, such as the EUI-64 of an NVMe
/// namespace) when it does not match.
#[must_use]
pub fn check(listed: &str, drive: DriveIdentity) -> DriveCheck {
    let listed = listed.trim();
    if listed.is_empty() {
        return DriveCheck::NotComparable {
            drive,
            why: "Windows reports no serial for this disk".to_owned(),
        };
    }
    if normalized(&drive.serial).is_empty() {
        return DriveCheck::NotComparable {
            drive,
            why: "the drive reports no serial".to_owned(),
        };
    }
    if same_serial(listed, &drive.serial) {
        return DriveCheck::Same(drive);
    }
    if listed.contains('_') || listed.ends_with('.') {
        return DriveCheck::NotComparable {
            drive,
            why: format!(
                "Windows names this disk {listed}, an identifier of its own (such as the EUI-64 of an NVMe \
                 namespace) rather than the drive's serial"
            ),
        };
    }
    DriveCheck::Different {
        listed: listed.to_owned(),
        drive,
    }
}

/// Whether the drive is asked for its own identity on bus `bus`: SATA, NVMe, SAS and SCSI. A USB bridge,
/// a RAID controller, a card reader or a virtual disk answers for the drive itself, or passes no
/// identify command, so its answer would say nothing about the drive.
#[must_use]
pub fn asks_drive(bus: BusType) -> bool {
    matches!(bus, BusType::Sata | BusType::Nvme | BusType::Sas | BusType::Scsi)
}

/// Why the drive on bus `bus` is not asked, completing "not read: …".
#[must_use]
pub fn not_asked(bus: BusType) -> String {
    match bus {
        BusType::Usb => "a USB bridge answers for the drive behind it".to_owned(),
        BusType::Raid => "a RAID controller answers for the drives behind it".to_owned(),
        BusType::Virtual => "a virtual disk has no drive of its own".to_owned(),
        BusType::Card => "card readers pass no identify command".to_owned(),
        _ => format!("no identify command is sent on a {bus} connection"),
    }
}

/// An identify string without the spaces and NUL bytes that pad its field.
fn clean(s: &str) -> String {
    s.trim_matches(|c: char| c == ' ' || c.is_whitespace()).to_owned()
}

fn normalized(s: &str) -> String {
    s.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// `s` with each pair of characters swapped, the last one left alone when the length is odd.
fn swap_pairs(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    chars
        .chunks(2)
        .flat_map(|pair| pair.iter().rev().copied())
        .collect()
}

/// `s` decoded as hexadecimal ASCII when it is that: an even number of hex digits that decode to
/// printable characters.
fn hex_ascii(s: &str) -> Option<String> {
    if s.is_empty() || s.len() % 2 != 0 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let bytes: Vec<u8> = (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16))
        .collect::<Result<_, _>>()
        .ok()?;
    bytes
        .iter()
        .all(|&b| b == b' ' || b.is_ascii_graphic())
        .then(|| String::from_utf8_lossy(&bytes).into_owned())
}

fn same_serial(listed: &str, drive: &str) -> bool {
    // The drive's ATA string was right-aligned in its field: an odd padding shifts the pairs by one.
    let wanted = [
        normalized(drive),
        normalized(&swap_pairs(drive)),
        normalized(&swap_pairs(&format!(" {drive}"))),
    ];
    let decoded = hex_ascii(listed.trim());
    std::iter::once(listed)
        .chain(decoded.as_deref())
        .map(normalized)
        .any(|l| !l.is_empty() && wanted.contains(&l))
}

/// Sectors at the start of a disk that hold the partition tables: the MBR (LBA 0), the GPT header (LBA 1)
/// and its 128 entries (LBA 2 to 33 with 512-byte sectors).
pub const TABLE_SECTORS: u64 = 34;

/// A fingerprint of the partition-table area: LBA 0 to 33, cut where the first partition begins. The scan
/// takes it when a disk is selected ([`Layout::table`]) and the opener compares it with one taken after
/// the disk is taken offline or the volume is locked. The digest is for comparisons within one run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TablePrint {
    /// Bytes covered from byte 0; zero when nothing is compared.
    pub bytes: u64,
    /// Digest of those bytes.
    pub digest: u64,
}

impl TablePrint {
    /// The bytes the fingerprint of a device with `layout` covers: LBA 0 to 33, cut where the first
    /// partition begins, so that no filesystem's own sectors are included; nothing when a filesystem
    /// occupies the device directly, since its boot sector and allocation table change while it is
    /// mounted.
    #[must_use]
    pub fn area(layout: &Layout) -> u64 {
        if layout.whole_disk.is_some() {
            return 0;
        }
        let sector = u64::from(layout.sector_bytes.max(1));
        let first = layout
            .partitions
            .iter()
            .map(|p| p.offset)
            .min()
            .unwrap_or(u64::MAX);
        let end = (TABLE_SECTORS * sector).min(layout.size_bytes).min(first);
        end / sector * sector
    }

    /// The fingerprint of the first `bytes` of `dev` (a whole number of its sectors).
    pub fn read(dev: &dyn BlockDevice, bytes: u64) -> Result<Self, BlockError> {
        if bytes == 0 {
            return Ok(Self::default());
        }
        let len = bytes as usize;
        let mut buf = crate::bench::AlignedBuf::new(len);
        let data = buf.slice(len);
        dev.read_at(0, data)?;
        Ok(Self {
            bytes,
            digest: crate::fs::free::digest(data),
        })
    }

    /// True when nothing is compared.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.bytes == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::MemDisk;
    use crate::fs::{Filesystem, FsKind, Partition, Scheme};

    /// IDENTIFY DEVICE data with the ATA strings and words 108 to 111 set.
    fn ata(serial: &str, model: &str, firmware: &str, wwn: u64) -> Vec<u8> {
        let mut b = vec![0u8; 512];
        let mut put = |first: usize, words: usize, text: &str| {
            // Right-aligned like a drive's serial field; two characters per word, the first in the high byte.
            let padded = format!("{text:>width$}", width = words * 2);
            for (i, pair) in padded.as_bytes().chunks(2).enumerate() {
                b[2 * (first + i)] = pair[1];
                b[2 * (first + i) + 1] = pair[0];
            }
        };
        put(10, 10, serial);
        put(23, 4, firmware);
        put(27, 20, model);
        for (i, shift) in [48u32, 32, 16, 0].into_iter().enumerate() {
            let word = ((wwn >> shift) & 0xFFFF) as u16;
            b[2 * (108 + i)..2 * (108 + i) + 2].copy_from_slice(&word.to_le_bytes());
        }
        b
    }

    fn drive(serial: &str) -> DriveIdentity {
        DriveIdentity {
            source: IdentitySource::Ata,
            model: "HGST HUH721010ALE604".into(),
            serial: serial.into(),
            firmware: "LHGNW384".into(),
            wwn: None,
        }
    }

    #[test]
    fn ata_identify_gives_model_serial_firmware_and_wwn() {
        let b = ata(
            "8PKD3WQR",
            "HGST HUH721010ALE604",
            "LHGNW384",
            0x5000_CCA2_6ABC_DEF0,
        );
        let id = DriveIdentity::from_ata(&b).expect("parses");
        assert_eq!(id.source, IdentitySource::Ata);
        assert_eq!(id.serial, "8PKD3WQR");
        assert_eq!(id.model, "HGST HUH721010ALE604");
        assert_eq!(id.firmware, "LHGNW384");
        assert_eq!(id.wwn, Some(0x5000_CCA2_6ABC_DEF0));
        assert_eq!(
            id.describe(),
            "HGST HUH721010ALE604, serial 8PKD3WQR, firmware LHGNW384, WWN 5000CCA26ABCDEF0"
        );
        // A world wide name needs NAA 5; anything else is not one.
        let no_wwn = ata("8PKD3WQR", "HGST HUH721010ALE604", "LHGNW384", 0);
        assert_eq!(DriveIdentity::from_ata(&no_wwn).expect("parses").wwn, None);
        assert_eq!(DriveIdentity::from_ata(&[0u8; 512]), None);
        assert_eq!(DriveIdentity::from_ata(&b[..100]), None);
    }

    #[test]
    fn nvme_identify_gives_model_serial_and_firmware() {
        let mut b = vec![0u8; 4096];
        b[4..24].copy_from_slice(b"S4EWNX0N123456      ");
        b[24..64].copy_from_slice(format!("{:<40}", "Samsung SSD 970 EVO Plus 1TB").as_bytes());
        b[64..72].copy_from_slice(b"2B2QEXM7");
        let id = DriveIdentity::from_nvme(&b).expect("parses");
        assert_eq!(id.source, IdentitySource::Nvme);
        assert_eq!(id.serial, "S4EWNX0N123456");
        assert_eq!(id.model, "Samsung SSD 970 EVO Plus 1TB");
        assert_eq!(id.firmware, "2B2QEXM7");
        assert_eq!(
            DriveIdentity::from_nvme(&[0u8; 4096]),
            None,
            "an empty answer names nothing"
        );
    }

    #[test]
    fn the_same_serial_passes_in_the_forms_drivers_report() {
        let same = |listed: &str, serial: &str| matches!(check(listed, drive(serial)), DriveCheck::Same(_));
        assert!(same("8PKD3WQR", "8PKD3WQR"));
        assert!(same("  8pkd3wqr ", "8PKD3WQR"), "spaces and case");
        assert!(
            same("P8DKW3RQ", "8PKD3WQR"),
            "pairs left in the drive's byte order"
        );
        assert!(
            same("W -DMW4C0N214365", "WD-WMC4N0123456"),
            "an odd length padded to an odd offset"
        );
        assert!(same("WD-WMC4N0123456", "WD-WMC4N0123456"));
        assert!(
            same("WD WMC4N0123456", "WD-WMC4N0123456"),
            "punctuation is ignored"
        );
        assert!(
            same("2020202038504B4433575152", "8PKD3WQR"),
            "hexadecimal ASCII with its padding"
        );
        assert!(
            same("5038444B573352512020", "8PKD3WQR"),
            "hexadecimal ASCII in the drive's byte order"
        );
    }

    #[test]
    fn a_drive_swapped_behind_a_stale_record_is_refused() {
        // 2026-11-04: Windows kept the serial of the HGST it had seen on the port; the drive now there is
        // another HGST of the same model and capacity.
        let result = check("8PKD3WQR", drive("2TJ0AB1D"));
        assert!(
            matches!(&result, DriveCheck::Different { listed, drive } if listed == "8PKD3WQR" && drive.serial == "2TJ0AB1D"),
            "{result:?}"
        );
        let err = result.refusal(4).expect("refused").to_string();
        assert!(err.contains("Windows reports serial 8PKD3WQR"), "{err}");
        assert!(err.contains("answers with serial 2TJ0AB1D"), "{err}");
        assert!(err.contains("No changes were made"), "{err}");
        assert!(err.contains("pnputil /scan-devices"), "{err}");
        assert!(err.contains("restart"), "{err}");
        assert!(result.line().contains("Windows reports serial 8PKD3WQR"));
        // A serial that merely starts or ends like the listed one is another drive.
        assert!(matches!(
            check("8PKD3WQR", drive("8PKD3WQ")),
            DriveCheck::Different { .. }
        ));
        assert!(matches!(
            check("8PKD3WQR", drive("X8PKD3WQR")),
            DriveCheck::Different { .. }
        ));
    }

    #[test]
    fn serials_that_cannot_be_compared_are_not_refused() {
        let not_compared = |listed: &str, serial: &str| {
            let result = check(listed, drive(serial));
            assert!(result.refusal(1).is_none(), "{result:?}");
            matches!(result, DriveCheck::NotComparable { .. })
        };
        assert!(not_compared("", "8PKD3WQR"), "Windows lists no serial");
        assert!(not_compared("8PKD3WQR", "   "), "the drive reports none");
        assert!(
            not_compared("0025_3885_91B0_1234.", "S4EWNX0N123456"),
            "an NVMe EUI-64"
        );
        assert!(
            not_compared("E823_8FA6_BF53_0001_001B_448B_4A1B_2C3D.", "S4EWNX0N123456"),
            "an NGUID"
        );
        let read = DriveCheck::NotRead(not_asked(BusType::Usb));
        assert!(read.refusal(1).is_none());
        assert!(
            read.line().contains("not read (a USB bridge answers"),
            "{}",
            read.line()
        );
    }

    #[test]
    fn only_drives_on_direct_buses_are_asked() {
        for bus in [BusType::Sata, BusType::Nvme, BusType::Sas, BusType::Scsi] {
            assert!(asks_drive(bus), "{bus}");
        }
        for bus in [
            BusType::Usb,
            BusType::Raid,
            BusType::Virtual,
            BusType::Card,
            BusType::Other,
        ] {
            assert!(!asks_drive(bus), "{bus}");
            assert!(!not_asked(bus).is_empty());
        }
    }

    fn layout(scheme: Scheme, sector: u32, first: Option<u64>, whole_disk: bool) -> Layout {
        let partition = |offset| Partition {
            number: 1,
            offset,
            size_bytes: 1 << 20,
            type_id: String::new(),
            type_name: "Basic data".into(),
            name: String::new(),
            logical: false,
            filesystem: None,
        };
        Layout {
            target: "disk 4".into(),
            size_bytes: 64 << 20,
            sector_bytes: sector,
            scheme,
            disk_id: String::new(),
            partitions: first.map(partition).into_iter().collect(),
            whole_disk: whole_disk.then(|| Filesystem {
                kind: FsKind::Fat32,
                label: String::new(),
                id: String::new(),
                block_bytes: 4096,
                size_bytes: 64 << 20,
            }),
            regions: Vec::new(),
            extents: Vec::new(),
            metadata_bytes: 0,
            file_heads: Vec::new(),
            file_bytes: 0,
            resident_files: 0,
            warnings: Vec::new(),
            table: TablePrint::default(),
        }
    }

    #[test]
    fn the_table_area_stops_at_the_first_partition() {
        assert_eq!(
            TablePrint::area(&layout(Scheme::Gpt, 512, Some(1 << 20), false)),
            34 * 512
        );
        assert_eq!(
            TablePrint::area(&layout(Scheme::Gpt, 4096, Some(1 << 20), false)),
            34 * 4096
        );
        // An old MBR stick whose partition starts at sector 32: its boot sector is not part of the table.
        assert_eq!(
            TablePrint::area(&layout(Scheme::Mbr, 512, Some(32 * 512), false)),
            32 * 512
        );
        assert_eq!(
            TablePrint::area(&layout(Scheme::None, 512, None, false)),
            34 * 512,
            "a blank disk"
        );
        assert_eq!(
            TablePrint::area(&layout(Scheme::None, 512, None, true)),
            0,
            "a whole-disk filesystem"
        );
    }

    #[test]
    fn the_fingerprint_changes_with_the_table_and_only_with_it() {
        let mut disk = MemDisk::new(1 << 20, 512).expect("ram disk");
        disk.write_at(0, &[0x55; 512]).expect("write");
        let before = TablePrint::read(&disk, 34 * 512).expect("read");
        assert_eq!(before.bytes, 34 * 512);
        assert_eq!(
            TablePrint::read(&disk, 34 * 512).expect("read"),
            before,
            "the same bytes"
        );
        disk.write_at(34 * 512, &[0xAA; 512]).expect("write");
        assert_eq!(
            TablePrint::read(&disk, 34 * 512).expect("read"),
            before,
            "past the area"
        );
        disk.write_at(33 * 512, &[0xAA; 512]).expect("write");
        assert_ne!(
            TablePrint::read(&disk, 34 * 512).expect("read"),
            before,
            "the last sector of it"
        );
        let empty = TablePrint::read(&disk, 0).expect("read");
        assert!(empty.is_empty());
        assert!(
            TablePrint::read(&disk, 100).is_err(),
            "not a whole number of sectors"
        );
    }
}
