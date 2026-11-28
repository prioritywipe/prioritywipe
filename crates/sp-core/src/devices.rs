//! Disk discovery and the safety facts about each disk: identity, size, bus, media type, whether it carries
//! the running operating system, and which volumes it holds. This module is read-only: devices are opened
//! without data access and only property queries are issued, so nothing here can modify a disk.

use crate::identity::{DriveCheck, TablePrint};
use std::fmt;

/// How the disk is attached to the computer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BusType {
    /// SATA or legacy ATA.
    Sata,
    /// NVMe.
    Nvme,
    /// USB (external enclosure or dock; firmware commands may not pass through).
    Usb,
    /// SAS.
    Sas,
    /// SCSI, iSCSI or Fibre Channel.
    Scsi,
    /// Hardware RAID controller.
    Raid,
    /// Virtual or file-backed disk.
    Virtual,
    /// SD or MMC card.
    Card,
    /// Anything else.
    Other,
}

impl fmt::Display for BusType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::Sata => "SATA",
            Self::Nvme => "NVMe",
            Self::Usb => "USB",
            Self::Sas => "SAS",
            Self::Scsi => "SCSI",
            Self::Raid => "RAID",
            Self::Virtual => "virt",
            Self::Card => "card",
            Self::Other => "other",
        };
        f.write_str(s)
    }
}

/// Rotational or solid-state storage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MediaType {
    /// Rotational hard disk.
    Hdd,
    /// Solid-state disk (SATA SSD, NVMe, card).
    Ssd,
    /// The operating system did not say.
    Unknown,
}

impl fmt::Display for MediaType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Hdd => "HDD",
            Self::Ssd => "SSD",
            Self::Unknown => "?",
        })
    }
}

/// One physical disk as reported by the operating system.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Disk {
    /// Disk number: `\\.\PhysicalDriveN` on Windows; on Linux the position of the disk in the list,
    /// which is sorted by device name.
    pub number: u32,
    /// Device path used to address the disk.
    pub path: String,
    /// Vendor and model string.
    pub model: String,
    /// Serial number as reported by the device (may be empty or hex-encoded on some USB bridges).
    pub serial: String,
    /// Capacity in bytes.
    pub size_bytes: u64,
    /// Bus the disk is attached to.
    pub bus: BusType,
    /// Rotational or solid-state.
    pub media: MediaType,
    /// Whether the operating system reports the media as removable.
    pub removable: bool,
    /// True when the running operating system lives on this disk. Such disks are never selectable.
    pub is_system: bool,
    /// Drive letters (Windows) or mount points of the volumes on this disk.
    pub volumes: Vec<String>,
}

/// Errors from disk discovery.
#[derive(Debug, thiserror::Error)]
pub enum DeviceError {
    /// Discovery, or write access, is not implemented on this operating system yet.
    #[error("disk discovery and disk access are not implemented on this platform yet")]
    Unsupported,
    /// The disk holds the running operating system and is never written.
    #[error("disk {number} holds the running operating system and is never selectable")]
    SystemDisk {
        /// Operating-system disk number.
        number: u32,
    },
    /// A volume of the system disk that the running system needs.
    #[error(
        "the volume at that place of disk {number} is {why}; on the disk of the running operating system only \
         data volumes are overwritten offline"
    )]
    SystemVolume {
        /// Operating-system disk number.
        number: u32,
        /// What the volume is.
        why: String,
    },
    /// No disk has this number.
    #[error("disk {number} does not exist (run `prioritywipe list` to see the disk numbers)")]
    NotFound {
        /// Operating-system disk number.
        number: u32,
    },
    /// The disk could not be opened for writing without elevated rights.
    #[error(
        "opening {path} for writing needs elevated rights: run PriorityWipe as administrator (Windows) or with \
         sudo (Linux)"
    )]
    AccessDenied {
        /// Device path.
        path: String,
    },
    /// The device behind the number is not the listed disk any more.
    #[error(
        "disk {number} is now {model} (serial {serial}), not the listed {expected_model} (serial \
         {expected_serial}); run `prioritywipe list` again and check the number"
    )]
    Changed {
        /// Operating-system disk number.
        number: u32,
        /// Model found now.
        model: String,
        /// Serial found now.
        serial: String,
        /// Model that was listed.
        expected_model: String,
        /// Serial that was listed.
        expected_serial: String,
    },
    /// The drive on the disk's connection answers with another serial than the one the operating system
    /// lists: Windows has not re-identified a drive swapped while the computer ran.
    #[error(
        "disk {number} is not the drive Windows names: Windows reports serial {listed}, but the drive on that \
         connection answers with serial {drive_serial} ({drive_model}). Windows has not re-identified a drive \
         that was swapped while the computer ran. No changes were made. Rescan the devices with `pnputil \
         /scan-devices` in an administrator prompt, or restart the computer, then run `prioritywipe list` again"
    )]
    NotReidentified {
        /// Operating-system disk number.
        number: u32,
        /// Serial the operating system lists.
        listed: String,
        /// Serial the drive itself reports.
        drive_serial: String,
        /// Model the drive itself reports.
        drive_model: String,
    },
    /// The partition-table area is not what the scan read when the disk was selected.
    #[error(
        "the start of disk {number} (its partition-table area, LBA 0 to 33) is not what the scan read: the \
         disk was changed, or swapped for another drive, since it was selected. No changes were made. Run the \
         command again; after swapping a drive while the computer ran, rescan the devices with `pnputil \
         /scan-devices` in an administrator prompt, or restart the computer, first"
    )]
    TableChanged {
        /// Operating-system disk number.
        number: u32,
    },
    /// The operating system marks the disk read-only.
    #[error("disk {number} is marked read-only by the operating system; nothing can be written to it")]
    ReadOnly {
        /// Operating-system disk number.
        number: u32,
    },
    /// An operating-system call failed.
    #[error("{context}: {source}")]
    Io {
        /// What was being done.
        context: String,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
}

/// List the physical disks of this computer, read-only.
///
/// Disks that cannot be opened (for example because of missing privileges) are skipped; the caller can
/// suggest running with elevated rights when the list is empty.
pub fn list() -> Result<Vec<Disk>, DeviceError> {
    #[cfg(windows)]
    {
        win::list()
    }
    #[cfg(target_os = "linux")]
    {
        linux::list()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Err(DeviceError::Unsupported)
    }
}

/// What the user types to confirm a write to `disk`: its serial number when that tells it apart from the
/// other disks of `all`, else `disk N`. A serial does not tell disks apart when it is empty or another
/// disk reports it too: the slots of a card reader all report the reader's serial (the four slots of one
/// reader gave 000000001211 each), so typing it would not say which card is meant.
#[must_use]
pub fn confirmation_token(disk: &Disk, all: &[Disk]) -> String {
    let serial = disk.serial.trim();
    let shared = all
        .iter()
        .any(|other| other.number != disk.number && other.serial.trim() == serial);
    // A serial that cannot be read back from the screen (control characters, punctuation only) is no
    // token either.
    if !serial.chars().any(char::is_alphanumeric) || shared {
        format!("disk {}", disk.number)
    } else {
        disk.serial.clone()
    }
}

/// Open the physical disk `disk` (a record from [`list`]) for unbuffered, write-through reading and
/// writing: the one way the engine writes to a real disk.
///
/// The system disk is refused. The device behind the number must still carry the listed path, model
/// and serial, and must not be marked read-only. On Windows the drive itself is asked for its serial
/// as well ([`check_drive_identity`]), and a drive that answers with another one is refused. None of
/// its filesystems may stay mounted while it is written: on Windows the disk is taken offline, and
/// dropping the device brings it back online; on Linux its filesystems are unmounted, its swap is
/// switched off and the device is opened exclusively, and dropping it asks the kernel to read the
/// partition table again. Either way the operating system reads the disk's layout again afterwards.
/// Once the disk is taken out of use, its partition-table area must still have the fingerprint `table`
/// that the scan took when the disk was selected ([`crate::fs::Layout::table`]). Needs administrator
/// rights (root on Linux).
pub fn open_for_writing(
    disk: &Disk,
    table: &TablePrint,
) -> Result<Box<dyn crate::block::BlockDevice>, DeviceError> {
    if disk.is_system {
        return Err(DeviceError::SystemDisk { number: disk.number });
    }
    #[cfg(windows)]
    {
        win::open_for_writing(disk, table).map(|d| Box::new(d) as Box<dyn crate::block::BlockDevice>)
    }
    #[cfg(target_os = "linux")]
    {
        linux::open_for_writing(disk, table).map(|d| Box::new(d) as Box<dyn crate::block::BlockDevice>)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = table;
        Err(DeviceError::Unsupported)
    }
}

/// Open one volume of the physical disk `disk` (a record from [`list`]) for writing: the partition that
/// starts at byte `offset` and holds `len` bytes, as a device whose byte 0 is the partition's first byte.
/// Only that volume is taken out of use. On Windows it is locked and dismounted while the disk's other
/// volumes stay mounted; dropping the device unlocks it, and Windows mounts it again on the next access.
/// On Linux its filesystem is unmounted and the partition is opened exclusively; it stays unmounted
/// afterwards. On the system disk only data volumes are opened ([`system_volume_refusal`]); a volume in
/// use cannot be locked or unmounted and is refused too. The device behind the number must still carry
/// the listed model and serial (on Windows the drive itself is asked too, see [`check_drive_identity`]),
/// the partition must be where the scan found it, and once the volume is locked the disk's
/// partition-table area must still have the fingerprint `table` the scan took. Needs administrator
/// rights (root on Linux).
pub fn open_volume_for_writing(
    disk: &Disk,
    offset: u64,
    len: u64,
    table: &TablePrint,
) -> Result<Box<dyn crate::block::BlockDevice>, DeviceError> {
    if let Some(why) = system_volume_refusal(disk, offset, len) {
        return Err(DeviceError::SystemVolume {
            number: disk.number,
            why,
        });
    }
    #[cfg(windows)]
    {
        win::open_volume_for_writing(disk, offset, len, table)
            .map(|d| Box::new(d) as Box<dyn crate::block::BlockDevice>)
    }
    #[cfg(target_os = "linux")]
    {
        linux::open_volume_for_writing(disk, offset, len, table)
            .map(|d| Box::new(d) as Box<dyn crate::block::BlockDevice>)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (offset, len, table);
        Err(DeviceError::Unsupported)
    }
}

/// Ask the drive itself who it is and compare its serial with the one `disk` lists: ATA IDENTIFY
/// DEVICE for a SATA drive, NVMe Identify Controller for an NVMe drive. Windows names a disk by what its
/// driver recorded when the drive arrived, which can still be the previous drive after a swap on a port
/// that sends no hot-plug notice; the drive's own answer cannot be stale that way. The disk is opened
/// with read and write access, which ATA pass-through needs, but only the identify command is sent.
/// Drives behind a USB bridge or a RAID controller, virtual disks and card readers are not asked, and
/// drivers that pass neither command give no answer: the result says so. Needs administrator rights;
/// Windows only in this version.
#[must_use]
pub fn check_drive_identity(disk: &Disk) -> DriveCheck {
    #[cfg(windows)]
    {
        win::check_drive_identity(disk)
    }
    #[cfg(not(windows))]
    {
        let _ = disk;
        DriveCheck::NotRead("the drive's own identity is read on Windows only in this version".to_owned())
    }
}

/// Refuse with [`DeviceError::TableChanged`] unless the first bytes of `device`, which reads disk
/// `number` from its byte 0, still have the fingerprint `expected`; nothing is compared when `expected`
/// covers no bytes.
#[cfg(any(windows, target_os = "linux"))]
fn check_table(
    device: &dyn crate::block::BlockDevice,
    number: u32,
    expected: &TablePrint,
) -> Result<(), DeviceError> {
    if expected.is_empty() {
        return Ok(());
    }
    let now = TablePrint::read(device, expected.bytes).map_err(|e| DeviceError::Io {
        context: format!("read the partition-table area of disk {number}"),
        source: std::io::Error::other(e.to_string()),
    })?;
    if now == *expected {
        Ok(())
    } else {
        Err(DeviceError::TableChanged { number })
    }
}

/// [`check_table`] through a read-only handle of disk `number`, for the check after one of its volumes
/// is locked.
#[cfg(any(windows, target_os = "linux"))]
fn check_table_of_disk(number: u32, expected: &TablePrint) -> Result<(), DeviceError> {
    if expected.is_empty() {
        return Ok(());
    }
    let reader = crate::bench::open_physical(number).map_err(|e| DeviceError::Io {
        context: format!("open disk {number} to read its partition-table area"),
        source: std::io::Error::other(e.to_string()),
    })?;
    check_table(reader.as_ref(), number, expected)
}

/// Why the volume of `disk` that starts at byte `offset` and holds `len` bytes must not be overwritten
/// offline, or `None`: always `None` unless `disk` is the system disk. There, on Windows, the volume of the
/// running Windows and every volume without a drive letter or mount folder (the boot, reserved and
/// recovery partitions) are refused; on Linux a partition mounted at `/`, `/boot`, `/boot/efi`, `/efi`,
/// `/usr` or `/var`. Reads only. The text completes "the volume is …".
#[must_use]
pub fn system_volume_refusal(disk: &Disk, offset: u64, len: u64) -> Option<String> {
    if !disk.is_system {
        return None;
    }
    #[cfg(windows)]
    {
        win::system_volume_refusal(disk.number, offset, len)
    }
    #[cfg(target_os = "linux")]
    {
        linux::system_volume_refusal(disk, offset, len)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (offset, len);
        Some("on a system this version cannot check".to_owned())
    }
}

/// The same checked opener as [`open_for_writing`], returning the Windows writer itself so that the
/// firmware path can issue its command on the offline handle.
#[cfg(windows)]
pub(crate) fn open_physical_writer(
    disk: &Disk,
    table: &TablePrint,
) -> Result<win::PhysicalWriter, DeviceError> {
    if disk.is_system {
        return Err(DeviceError::SystemDisk { number: disk.number });
    }
    win::open_for_writing(disk, table)
}

/// Pure parsers of the Linux device layer, kept apart from the sysfs reads so that they are tested on
/// every platform.
#[cfg(any(target_os = "linux", test))]
mod linux_parse {
    use super::BusType;
    use std::collections::BTreeMap;

    /// True for the mount points the running system needs, whose partitions are never overwritten.
    pub(super) fn needed_mount(target: &str) -> bool {
        matches!(target, "/" | "/boot" | "/boot/efi" | "/efi" | "/usr" | "/var")
    }

    /// `(source, mount point)` of every `/proc/mounts` line whose source is a device path; the octal
    /// escapes of mount points (`\040` for a space) are resolved.
    pub(super) fn parse_mounts(text: &str) -> Vec<(String, String)> {
        text.lines()
            .filter_map(|line| {
                let mut fields = line.split_whitespace();
                let source = fields.next()?;
                let target = fields.next()?;
                source
                    .starts_with("/dev/")
                    .then(|| (source.to_owned(), unescape(target)))
            })
            .collect()
    }

    /// Device paths of `/proc/swaps` (its first line is the header).
    pub(super) fn parse_swaps(text: &str) -> Vec<String> {
        text.lines()
            .skip(1)
            .filter_map(|line| line.split_whitespace().next())
            .filter(|source| source.starts_with("/dev/"))
            .map(str::to_owned)
            .collect()
    }

    /// The `E:KEY=VALUE` properties of a udev database record (`/run/udev/data/b<major>:<minor>`).
    pub(super) fn parse_udev(text: &str) -> BTreeMap<String, String> {
        text.lines()
            .filter_map(|line| line.strip_prefix("E:"))
            .filter_map(|line| line.split_once('='))
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .collect()
    }

    /// `\ooo` octal escapes resolved, as `/proc/mounts` writes them.
    fn unescape(s: &str) -> String {
        let bytes = s.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                if let Some(value) = bytes.get(i + 1..i + 4).and_then(octal) {
                    out.push(value);
                    i += 4;
                    continue;
                }
            }
            out.push(bytes[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    fn octal(digits: &[u8]) -> Option<u8> {
        if digits.len() != 3 || !digits.iter().all(|d| (b'0'..=b'7').contains(d)) {
            return None;
        }
        let value = digits.iter().fold(0u32, |acc, d| acc * 8 + u32::from(d - b'0'));
        u8::try_from(value).ok()
    }

    /// `\xHH` escapes of a udev `*_ENC` property resolved.
    pub(super) fn decode_udev_enc(s: &str) -> String {
        let bytes = s.as_bytes();
        let mut out = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\\' && bytes.get(i + 1) == Some(&b'x') {
                if let Some(value) = bytes
                    .get(i + 2..i + 4)
                    .and_then(|h| std::str::from_utf8(h).ok())
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
                {
                    out.push(value);
                    i += 4;
                    continue;
                }
            }
            out.push(bytes[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).trim().to_owned()
    }

    /// Sort key that keeps `sda` before `sdb` and `loop2` before `loop10`: the name split into runs of
    /// text and runs of digits.
    pub(super) fn natural_key(name: &str) -> Vec<(String, u64)> {
        let mut key = Vec::new();
        let mut text = String::new();
        let mut digits = String::new();
        for c in name.chars() {
            if c.is_ascii_digit() {
                digits.push(c);
            } else {
                if !digits.is_empty() {
                    key.push((std::mem::take(&mut text), digits.parse().unwrap_or(u64::MAX)));
                    digits.clear();
                }
                text.push(c);
            }
        }
        key.push((text, digits.parse().unwrap_or(0)));
        key
    }

    /// Whole disks among the entries of `/sys/block`: the common disk names, plus loop devices that have
    /// a backing file.
    pub(super) fn is_whole_disk(name: &str, loop_has_backing_file: bool) -> bool {
        const PREFIXES: [&str; 6] = ["sd", "hd", "vd", "xvd", "nvme", "mmcblk"];
        if PREFIXES.iter().any(|p| name.starts_with(p)) {
            return true;
        }
        name.starts_with("loop") && loop_has_backing_file
    }

    /// Bus from the udev `ID_BUS` property, the device path's position behind a USB controller, the
    /// device name and the vendor string (`ATA` for SATA disks behind libata).
    pub(super) fn bus_of(id_bus: Option<&str>, via_usb: bool, name: &str, vendor: &str) -> BusType {
        let ata = vendor.eq_ignore_ascii_case("ATA");
        match id_bus {
            Some("usb") => BusType::Usb,
            Some("ata") => BusType::Sata,
            Some("nvme") => BusType::Nvme,
            Some("scsi") if ata => BusType::Sata,
            Some("scsi") => BusType::Scsi,
            _ if via_usb => BusType::Usb,
            _ if name.starts_with("nvme") => BusType::Nvme,
            _ if name.starts_with("vd") || name.starts_with("xvd") || name.starts_with("loop") => {
                BusType::Virtual
            }
            _ if name.starts_with("mmcblk") => BusType::Card,
            _ if ata => BusType::Sata,
            _ if name.starts_with("sd") || name.starts_with("hd") => BusType::Scsi,
            _ => BusType::Other,
        }
    }

    /// True when the mount points show the running system: the root filesystem or swap.
    pub(super) fn holds_system(volumes: &[String]) -> bool {
        volumes.iter().any(|v| v == "/" || v == "[swap]")
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn mounts_and_swaps_are_parsed_with_escapes() {
            let mounts = "sysfs /sys sysfs rw 0 0\n/dev/sda2 / ext4 rw,relatime 0 0\n/dev/sdb1 /mnt/my\\040disk ntfs3 rw 0 0\n/dev/mapper/vg-home /home ext4 rw 0 0\n";
            assert_eq!(
                parse_mounts(mounts),
                [
                    ("/dev/sda2".to_owned(), "/".to_owned()),
                    ("/dev/sdb1".to_owned(), "/mnt/my disk".to_owned()),
                    ("/dev/mapper/vg-home".to_owned(), "/home".to_owned()),
                ]
            );
            let swaps = "Filename\t\t\t\tType\t\tSize\tUsed\tPriority\n/dev/sda3                               partition\t8388604\t0\t-2\n/swapfile file 1024 0 -3\n";
            assert_eq!(parse_swaps(swaps), ["/dev/sda3"]);
        }

        #[test]
        fn udev_records_and_encodings_are_parsed() {
            let record = "S:disk/by-id/ata-WDC_WD10EZEX-00BN5A0_WD-WCC3F1234567\nE:ID_BUS=ata\nE:ID_MODEL=WDC_WD10EZEX-00BN5A0\nE:ID_MODEL_ENC=WDC\\x20WD10EZEX-00BN5A0\\x20\\x20\nE:ID_SERIAL_SHORT=WD-WCC3F1234567\n";
            let udev = parse_udev(record);
            assert_eq!(udev.get("ID_BUS").map(String::as_str), Some("ata"));
            assert_eq!(
                udev.get("ID_SERIAL_SHORT").map(String::as_str),
                Some("WD-WCC3F1234567")
            );
            assert_eq!(decode_udev_enc(&udev["ID_MODEL_ENC"]), "WDC WD10EZEX-00BN5A0");
            assert!(!udev.contains_key("S"));
            assert_eq!(parse_mounts("/dev/sdc1 /mnt/a\\ ext4 rw 0 0\n")[0].1, "/mnt/a\\");
        }

        #[test]
        fn names_sort_naturally_and_disks_are_recognized() {
            let mut names = vec!["sdb", "loop10", "sda", "loop2", "nvme1n1", "nvme0n1", "mmcblk0"];
            names.sort_by_key(|n| natural_key(n));
            assert_eq!(
                names,
                ["loop2", "loop10", "mmcblk0", "nvme0n1", "nvme1n1", "sda", "sdb"]
            );
            assert!(is_whole_disk("sda", false));
            assert!(is_whole_disk("nvme0n1", false));
            assert!(is_whole_disk("loop0", true));
            assert!(!is_whole_disk("loop0", false));
            assert!(!is_whole_disk("sr0", false));
            assert!(!is_whole_disk("dm-0", false));
            assert!(!is_whole_disk("zram0", false));
        }

        #[test]
        fn bus_and_system_detection() {
            assert_eq!(bus_of(Some("usb"), false, "sdb", ""), BusType::Usb);
            assert_eq!(bus_of(Some("ata"), false, "sda", "ATA"), BusType::Sata);
            assert_eq!(bus_of(Some("scsi"), false, "sda", "ATA"), BusType::Sata);
            assert_eq!(bus_of(Some("scsi"), false, "sda", "SEAGATE"), BusType::Scsi);
            assert_eq!(bus_of(None, true, "sdc", ""), BusType::Usb);
            assert_eq!(bus_of(None, false, "nvme0n1", ""), BusType::Nvme);
            assert_eq!(bus_of(None, false, "vda", ""), BusType::Virtual);
            assert_eq!(bus_of(None, false, "loop0", ""), BusType::Virtual);
            assert_eq!(bus_of(None, false, "mmcblk0", ""), BusType::Card);
            assert_eq!(bus_of(None, false, "sda", "ATA"), BusType::Sata);
            assert_eq!(bus_of(None, false, "sda", ""), BusType::Scsi);
            assert!(holds_system(&["/home".to_owned(), "/".to_owned()]));
            assert!(holds_system(&["[swap]".to_owned()]));
            assert!(!holds_system(&["/mnt/data".to_owned()]));
            assert!(!holds_system(&[]));
        }
    }
}

/// The Linux device layer: whole disks from `/sys/block`, their properties from sysfs and the udev
/// database, and their mount points and swap from `/proc`, mapped back through partitions and
/// device-mapper slaves. Reads only.
#[cfg(target_os = "linux")]
mod linux {
    use super::linux_parse::{
        bus_of, decode_udev_enc, holds_system, is_whole_disk, natural_key, needed_mount, parse_mounts,
        parse_swaps, parse_udev,
    };
    use super::{DeviceError, Disk, MediaType};
    use crate::bench::{linux_geometry, AlignedBuf, BUFFER_ALIGN};
    use crate::block::{check_range, read_exact_at, write_all_at, BlockDevice, BlockError, Identity};
    use crate::identity::TablePrint;
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    use std::path::Path;

    const SYS_BLOCK: &str = "/sys/block";
    /// Deepest chain of device-mapper devices followed to the disks below.
    const MAX_DM_DEPTH: usize = 8;

    /// A sysfs attribute, trimmed; `None` when missing or empty.
    fn attribute(path: &Path) -> Option<String> {
        fs::read_to_string(path)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    /// Names of the whole disks, in natural order.
    fn disk_names(sys: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(sys)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|name| is_whole_disk(name, sys.join(name).join("loop/backing_file").exists()))
                    .collect()
            })
            .unwrap_or_default();
        names.sort_by_key(|n| natural_key(n));
        names
    }

    /// The whole disk that holds the block device `name`: the disk itself, or the disk whose sysfs
    /// directory lists `name` as a partition.
    fn disk_of(sys: &Path, disks: &[String], name: &str) -> Option<String> {
        if disks.iter().any(|d| d == name) {
            return Some(name.to_owned());
        }
        disks.iter().find(|d| sys.join(d).join(name).is_dir()).cloned()
    }

    /// The block devices below a device-mapper device, device-mapper devices in between resolved.
    fn dm_leaves(sys: &Path, dm: &str, depth: usize, out: &mut Vec<String>) {
        if depth > MAX_DM_DEPTH {
            return;
        }
        let Ok(entries) = fs::read_dir(sys.join(dm).join("slaves")) else {
            return;
        };
        for slave in entries.flatten() {
            let name = slave.file_name().to_string_lossy().into_owned();
            if name.starts_with("dm-") {
                dm_leaves(sys, &name, depth + 1, out);
            } else {
                out.push(name);
            }
        }
    }

    /// The `dm-N` device called `name` in `/dev/mapper`.
    fn dm_by_name(sys: &Path, name: &str) -> Option<String> {
        fs::read_dir(sys).ok()?.flatten().find_map(|e| {
            let dm = e.file_name().to_string_lossy().into_owned();
            (dm.starts_with("dm-") && attribute(&sys.join(&dm).join("dm/name")).as_deref() == Some(name))
                .then_some(dm)
        })
    }

    /// The whole disks behind a mount source such as `/dev/sda2`, `/dev/nvme0n1p1`, `/dev/dm-0` or
    /// `/dev/mapper/vg-root`.
    fn disks_of_source(sys: &Path, disks: &[String], source: &str) -> Vec<String> {
        let Some(name) = source.strip_prefix("/dev/") else {
            return Vec::new();
        };
        let dm = match name.strip_prefix("mapper/") {
            Some(mapper) => dm_by_name(sys, mapper),
            None if name.starts_with("dm-") => Some(name.to_owned()),
            None => None,
        };
        let leaves = match dm {
            Some(dm) => {
                let mut leaves = Vec::new();
                dm_leaves(sys, &dm, 0, &mut leaves);
                leaves
            }
            None => vec![name.to_owned()],
        };
        let mut found: Vec<String> = leaves
            .iter()
            .filter_map(|leaf| disk_of(sys, disks, leaf))
            .collect();
        found.sort();
        found.dedup();
        found
    }

    /// Mount points (and `[swap]`) per whole disk.
    fn volumes_by_disk(
        sys: &Path,
        disks: &[String],
        mounts: &[(String, String)],
        swaps: &[String],
    ) -> BTreeMap<String, Vec<String>> {
        let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let entries = mounts
            .iter()
            .map(|(source, target)| (source.as_str(), target.as_str()))
            .chain(swaps.iter().map(|source| (source.as_str(), "[swap]")));
        for (source, target) in entries {
            for disk in disks_of_source(sys, disks, source) {
                let volumes = map.entry(disk).or_default();
                if !volumes.iter().any(|v| v == target) {
                    volumes.push(target.to_owned());
                }
            }
        }
        map
    }

    /// The record of one whole disk from its sysfs directory and udev database entry.
    fn disk_record(number: u32, name: &str, sys: &Path, volumes: Vec<String>) -> Disk {
        let dir = sys.join(name);
        let udev = attribute(&dir.join("dev"))
            .and_then(|devno| fs::read_to_string(format!("/run/udev/data/b{devno}")).ok())
            .map(|text| parse_udev(&text))
            .unwrap_or_default();
        let vendor = attribute(&dir.join("device/vendor")).unwrap_or_default();
        let mut model = attribute(&dir.join("device/model"))
            .or_else(|| udev.get("ID_MODEL_ENC").map(|m| decode_udev_enc(m)))
            .or_else(|| udev.get("ID_MODEL").map(|m| m.replace('_', " ")))
            .unwrap_or_default();
        if name.starts_with("loop") {
            model = match attribute(&dir.join("loop/backing_file")) {
                Some(file) => format!("Loop device, {file}"),
                None => "Loop device".to_owned(),
            };
        } else if model.is_empty() {
            model = "(unknown model)".to_owned();
        }
        if !vendor.is_empty() && !vendor.eq_ignore_ascii_case("ATA") && !model.starts_with(&vendor) {
            model = format!("{vendor} {model}");
        }
        let serial = udev
            .get("ID_SERIAL_SHORT")
            .cloned()
            .or_else(|| attribute(&dir.join("device/serial")))
            .unwrap_or_default();
        let size_bytes = attribute(&dir.join("size"))
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
            .saturating_mul(512);
        let removable = attribute(&dir.join("removable")).as_deref() == Some("1");
        let media = if name.starts_with("loop") {
            MediaType::Unknown
        } else {
            match attribute(&dir.join("queue/rotational")).as_deref() {
                Some("1") => MediaType::Hdd,
                Some("0") => MediaType::Ssd,
                _ => MediaType::Unknown,
            }
        };
        let via_usb = fs::canonicalize(dir.join("device"))
            .map(|p| p.to_string_lossy().contains("/usb"))
            .unwrap_or(false);
        let bus = bus_of(udev.get("ID_BUS").map(String::as_str), via_usb, name, &vendor);
        let is_system = holds_system(&volumes);
        Disk {
            number,
            path: format!("/dev/{name}"),
            model,
            serial,
            size_bytes,
            bus,
            media,
            removable,
            is_system,
            volumes,
        }
    }

    /// Unmount every filesystem of the whole disk `name` (deepest mount point first) and switch off its
    /// swap, so that it can be opened exclusively. A disk that a device-mapper or RAID device holds is
    /// refused: unmounting cannot release it.
    fn release(sys: &Path, name: &str, number: u32) -> Result<(), DeviceError> {
        let disks = vec![name.to_owned()];
        let mut holders: Vec<String> = Vec::new();
        let partitions: Vec<String> = fs::read_dir(sys.join(name))
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|p| p.starts_with(name) && sys.join(name).join(p).join("partition").exists())
                    .collect()
            })
            .unwrap_or_default();
        for dir in std::iter::once(sys.join(name)).chain(partitions.iter().map(|p| sys.join(name).join(p))) {
            if let Ok(entries) = fs::read_dir(dir.join("holders")) {
                holders.extend(
                    entries
                        .flatten()
                        .map(|e| e.file_name().to_string_lossy().into_owned()),
                );
            }
        }
        let mounts = parse_mounts(&fs::read_to_string("/proc/mounts").unwrap_or_default());
        let swaps = parse_swaps(&fs::read_to_string("/proc/swaps").unwrap_or_default());
        let mut targets: Vec<&str> = mounts
            .iter()
            .filter(|(source, _)| !disks_of_source(sys, &disks, source).is_empty())
            .map(|(_, target)| target.as_str())
            .collect();
        targets.sort_by_key(|t| std::cmp::Reverse(t.len()));
        targets.dedup();
        let fail = |context: String, source: std::io::Error| match source.raw_os_error() {
            Some(libc::EPERM | libc::EACCES) => DeviceError::AccessDenied {
                path: format!("/dev/{name}"),
            },
            _ => DeviceError::Io { context, source },
        };
        for swap in swaps
            .iter()
            .filter(|s| !disks_of_source(sys, &disks, s).is_empty())
        {
            let c = std::ffi::CString::new(swap.as_str())
                .map_err(|e| fail(format!("swapoff {swap}"), e.into()))?;
            // SAFETY: `c` is a valid NUL-terminated path for the duration of the call.
            if unsafe { libc::swapoff(c.as_ptr()) } != 0 {
                return Err(fail(format!("swapoff {swap}"), std::io::Error::last_os_error()));
            }
        }
        for target in targets {
            let c =
                std::ffi::CString::new(target).map_err(|e| fail(format!("unmount {target}"), e.into()))?;
            // SAFETY: `c` is a valid NUL-terminated path for the duration of the call.
            if unsafe { libc::umount2(c.as_ptr(), 0) } != 0 {
                return Err(fail(
                    format!("unmount {target} of disk {number} (close the programs that use it)"),
                    std::io::Error::last_os_error(),
                ));
            }
        }
        if !holders.is_empty() {
            return Err(DeviceError::Io {
                context: format!(
                    "disk {number} is held by {} (device-mapper, LVM, encryption or RAID); deactivate it first",
                    holders.join(", ")
                ),
                source: std::io::Error::from_raw_os_error(libc::EBUSY),
            });
        }
        Ok(())
    }

    /// Read-write view of `/dev/<disk>` or of one of its partitions: direct, synchronous and exclusive.
    /// Dropping the view of a whole disk asks the kernel to read the partition table again.
    pub(super) struct PhysicalWriter {
        file: fs::File,
        number: u32,
        path: String,
        name: String,
        sector: u32,
        size: u64,
        media: MediaType,
        whole_disk: bool,
        bounce: Option<AlignedBuf>,
    }

    /// The partition of disk `name` that starts at byte `offset` and holds `len` bytes, by its sysfs
    /// `start` and `size` (in 512-byte units).
    fn partition_at(sys: &Path, name: &str, offset: u64, len: u64) -> Option<String> {
        fs::read_dir(sys.join(name)).ok()?.flatten().find_map(|e| {
            let part = e.file_name().to_string_lossy().into_owned();
            let dir = sys.join(name).join(&part);
            let number = |file: &str| attribute(&dir.join(file)).and_then(|s| s.parse::<u64>().ok());
            (dir.join("partition").exists()
                && number("start").map(|s| s * 512) == Some(offset)
                && number("size").map(|s| s * 512) == Some(len))
            .then_some(part)
        })
    }

    /// Unmount the filesystems of the partition `part` of disk `number` (deepest mount point first) so
    /// that it can be opened exclusively. A partition that is swap, or that a device-mapper or RAID
    /// device holds, is refused.
    fn release_partition(sys: &Path, disk: &str, part: &str, number: u32) -> Result<(), DeviceError> {
        let source = format!("/dev/{part}");
        let busy = |what: String| DeviceError::Io {
            context: what,
            source: std::io::Error::from_raw_os_error(libc::EBUSY),
        };
        let holders: Vec<String> = fs::read_dir(sys.join(disk).join(part).join("holders"))
            .map(|entries| {
                entries
                    .flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        if !holders.is_empty() {
            return Err(busy(format!(
                "{source} of disk {number} is held by {} (device-mapper, LVM, encryption or RAID)",
                holders.join(", ")
            )));
        }
        let swaps = parse_swaps(&fs::read_to_string("/proc/swaps").unwrap_or_default());
        if swaps.contains(&source) {
            return Err(busy(format!("{source} of disk {number} is swap space in use")));
        }
        let mounts = parse_mounts(&fs::read_to_string("/proc/mounts").unwrap_or_default());
        let mut targets: Vec<&str> = mounts
            .iter()
            .filter(|(s, _)| *s == source)
            .map(|(_, t)| t.as_str())
            .collect();
        targets.sort_by_key(|t| std::cmp::Reverse(t.len()));
        targets.dedup();
        for target in targets {
            let c = std::ffi::CString::new(target).map_err(|e| DeviceError::Io {
                context: format!("unmount {target}"),
                source: e.into(),
            })?;
            // SAFETY: `c` is a valid NUL-terminated path for the duration of the call.
            if unsafe { libc::umount2(c.as_ptr(), 0) } != 0 {
                let source_error = std::io::Error::last_os_error();
                return Err(match source_error.raw_os_error() {
                    Some(libc::EPERM | libc::EACCES) => DeviceError::AccessDenied { path: source },
                    _ => DeviceError::Io {
                        context: format!(
                            "unmount {target} of disk {number} (close the programs that use it)"
                        ),
                        source: source_error,
                    },
                });
            }
        }
        Ok(())
    }

    /// Why the partition of the system disk `disk` at `offset` must not be written: see
    /// [`super::system_volume_refusal`].
    pub(super) fn system_volume_refusal(disk: &Disk, offset: u64, len: u64) -> Option<String> {
        let name = disk.path.trim_start_matches("/dev/");
        let Some(part) = partition_at(Path::new(SYS_BLOCK), name, offset, len) else {
            return Some("not a partition Linux knows".to_owned());
        };
        let source = format!("/dev/{part}");
        parse_mounts(&fs::read_to_string("/proc/mounts").unwrap_or_default())
            .into_iter()
            .find(|(s, t)| *s == source && needed_mount(t))
            .map(|(_, t)| format!("mounted at {t}, which the running system needs"))
    }

    /// Open the partition of `disk` at `offset` for writing: see [`super::open_volume_for_writing`].
    pub(super) fn open_volume_for_writing(
        disk: &Disk,
        offset: u64,
        len: u64,
        table: &TablePrint,
    ) -> Result<PhysicalWriter, DeviceError> {
        let number = disk.number;
        let current = list()?
            .into_iter()
            .find(|d| d.number == number)
            .ok_or(DeviceError::NotFound { number })?;
        if current.path != disk.path || current.model != disk.model || current.serial != disk.serial {
            return Err(DeviceError::Changed {
                number,
                model: current.model,
                serial: current.serial,
                expected_model: disk.model.clone(),
                expected_serial: disk.serial.clone(),
            });
        }
        if let Some(why) = super::system_volume_refusal(&current, offset, len) {
            return Err(DeviceError::SystemVolume { number, why });
        }
        let sys = Path::new(SYS_BLOCK);
        let name = disk.path.trim_start_matches("/dev/");
        let part = partition_at(sys, name, offset, len).ok_or_else(|| DeviceError::Io {
            context: format!(
                "find the partition at byte {offset} of disk {number}: the layout changed since the scan"
            ),
            source: std::io::Error::from(std::io::ErrorKind::NotFound),
        })?;
        let read_only = |dir: &Path| attribute(&dir.join("ro")).as_deref() == Some("1");
        if read_only(&sys.join(name)) || read_only(&sys.join(name).join(&part)) {
            return Err(DeviceError::ReadOnly { number });
        }
        release_partition(sys, name, &part, number)?;
        let path = format!("/dev/{part}");
        let file = fs::File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_DIRECT | libc::O_DSYNC | libc::O_EXCL)
            .open(&path)
            .map_err(|source| match source.raw_os_error() {
                Some(libc::EACCES | libc::EPERM) => DeviceError::AccessDenied { path: path.clone() },
                Some(libc::EBUSY) => DeviceError::Io {
                    context: format!("open {path} exclusively: the partition is still in use"),
                    source,
                },
                _ => DeviceError::Io {
                    context: format!("open {path} for writing"),
                    source,
                },
            })?;
        let (sector, size) = linux_geometry(&file).map_err(|source| DeviceError::Io {
            context: format!("query the geometry of {path}"),
            source,
        })?;
        if size != len {
            return Err(DeviceError::Io {
                context: format!("{path} holds {size} bytes, the partition {len}"),
                source: std::io::Error::from(std::io::ErrorKind::InvalidData),
            });
        }
        let writer = PhysicalWriter {
            file,
            number,
            name: format!("disk {number}, partition {part}"),
            path,
            sector: sector.max(512),
            size,
            media: disk.media,
            whole_disk: false,
            bounce: None,
        };
        super::check_table_of_disk(number, table)?;
        Ok(writer)
    }

    /// `BLKRRPART` = `_IO(0x12, 95)`: re-read the partition table.
    const BLKRRPART: u64 = (0x12 << 8) | 95;

    /// Open `disk` for writing: see [`super::open_for_writing`] for the checks.
    pub(super) fn open_for_writing(disk: &Disk, table: &TablePrint) -> Result<PhysicalWriter, DeviceError> {
        let number = disk.number;
        let current = list()?
            .into_iter()
            .find(|d| d.number == number)
            .ok_or(DeviceError::NotFound { number })?;
        if current.path != disk.path || current.model != disk.model || current.serial != disk.serial {
            return Err(DeviceError::Changed {
                number,
                model: current.model,
                serial: current.serial,
                expected_model: disk.model.clone(),
                expected_serial: disk.serial.clone(),
            });
        }
        if current.is_system {
            return Err(DeviceError::SystemDisk { number });
        }
        let sys = Path::new(SYS_BLOCK);
        let name = disk.path.trim_start_matches("/dev/");
        if attribute(&sys.join(name).join("ro")).as_deref() == Some("1") {
            return Err(DeviceError::ReadOnly { number });
        }
        release(sys, name, number)?;
        let path = disk.path.clone();
        let file = fs::File::options()
            .read(true)
            .write(true)
            .custom_flags(libc::O_DIRECT | libc::O_DSYNC | libc::O_EXCL)
            .open(&path)
            .map_err(|source| match source.raw_os_error() {
                Some(libc::ENOENT) => DeviceError::NotFound { number },
                Some(libc::EACCES | libc::EPERM) => DeviceError::AccessDenied { path: path.clone() },
                Some(libc::EBUSY) => DeviceError::Io {
                    context: format!("open {path} exclusively: the disk is still in use"),
                    source,
                },
                _ => DeviceError::Io {
                    context: format!("open {path} for writing"),
                    source,
                },
            })?;
        let (sector, size) = linux_geometry(&file).map_err(|source| DeviceError::Io {
            context: format!("query the geometry of {path}"),
            source,
        })?;
        let writer = PhysicalWriter {
            file,
            number,
            name: format!("disk {number}"),
            path,
            sector: sector.max(512),
            size,
            media: disk.media,
            whole_disk: true,
            bounce: None,
        };
        super::check_table(&writer, number, table)?;
        Ok(writer)
    }

    impl Drop for PhysicalWriter {
        fn drop(&mut self) {
            let _ = self.file.sync_all();
            if self.whole_disk {
                // SAFETY: BLKRRPART takes no argument; the descriptor is open for the duration of the call.
                let _ = unsafe { libc::ioctl(self.file.as_raw_fd(), BLKRRPART as _) };
            }
        }
    }

    impl BlockDevice for PhysicalWriter {
        fn size_bytes(&self) -> u64 {
            self.size
        }

        fn sector_bytes(&self) -> u32 {
            self.sector
        }

        fn identity(&self) -> Identity {
            Identity {
                name: self.name.clone(),
                path: self.path.clone(),
                disk_number: Some(self.number),
                size_bytes: self.size,
                media: self.media,
                is_system: false,
            }
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockError> {
            check_range(self.size, self.sector, offset, buf.len())?;
            let result = if buf.as_ptr().align_offset(BUFFER_ALIGN) == 0 {
                read_exact_at(&self.file, offset, buf)
            } else {
                let mut bounce = AlignedBuf::new(buf.len());
                let aligned = bounce.slice(buf.len());
                read_exact_at(&self.file, offset, aligned).map(|()| buf.copy_from_slice(aligned))
            };
            result.map_err(|source| BlockError::Io {
                context: format!("read {} bytes at offset {offset} of {}", buf.len(), self.path),
                source,
            })
        }

        fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), BlockError> {
            check_range(self.size, self.sector, offset, buf.len())?;
            let result = if buf.as_ptr().align_offset(BUFFER_ALIGN) == 0 {
                write_all_at(&self.file, offset, buf)
            } else {
                // Direct writes need an aligned buffer: copy through one that is kept for reuse.
                let bounce = match &mut self.bounce {
                    Some(b) if b.capacity() >= buf.len() => b,
                    slot => slot.insert(AlignedBuf::new(buf.len())),
                };
                let aligned = bounce.slice(buf.len());
                aligned.copy_from_slice(buf);
                write_all_at(&self.file, offset, aligned)
            };
            result.map_err(|source| BlockError::Io {
                context: format!("write {} bytes at offset {offset} of {}", buf.len(), self.path),
                source,
            })
        }

        fn flush(&mut self) -> Result<(), BlockError> {
            // Writes are synchronous; fsync also empties the disk's own cache.
            self.file.sync_all().map_err(|source| BlockError::Io {
                context: format!("flush {}", self.path),
                source,
            })
        }
    }

    pub(super) fn list() -> Result<Vec<Disk>, DeviceError> {
        let sys = Path::new(SYS_BLOCK);
        let names = disk_names(sys);
        let mounts = parse_mounts(&fs::read_to_string("/proc/mounts").unwrap_or_default());
        let swaps = parse_swaps(&fs::read_to_string("/proc/swaps").unwrap_or_default());
        let mut volumes = volumes_by_disk(sys, &names, &mounts, &swaps);
        Ok(names
            .iter()
            .enumerate()
            .map(|(i, name)| disk_record(i as u32, name, sys, volumes.remove(name).unwrap_or_default()))
            .collect())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_partition_is_found_by_its_start_and_size() {
            let sys = std::env::temp_dir().join(format!("prioritywipe-sysfs-{}", std::process::id()));
            let _ = fs::remove_dir_all(&sys);
            for (part, start, size) in [("sdx1", 2048u64, 4096u64), ("sdx2", 6144, 8192)] {
                let dir = sys.join("sdx").join(part);
                fs::create_dir_all(&dir).expect("fake sysfs");
                fs::write(dir.join("partition"), "1\n").expect("write");
                fs::write(dir.join("start"), format!("{start}\n")).expect("write");
                fs::write(dir.join("size"), format!("{size}\n")).expect("write");
            }
            fs::create_dir_all(sys.join("sdx").join("queue")).expect("fake sysfs");
            assert_eq!(
                partition_at(&sys, "sdx", 6144 * 512, 8192 * 512).as_deref(),
                Some("sdx2")
            );
            assert_eq!(
                partition_at(&sys, "sdx", 2048 * 512, 4096 * 512).as_deref(),
                Some("sdx1")
            );
            assert_eq!(partition_at(&sys, "sdx", 2048 * 512, 8192 * 512), None);
            assert_eq!(partition_at(&sys, "sdy", 0, 512), None);
            let _ = fs::remove_dir_all(&sys);
        }

        #[test]
        fn the_disk_list_reads_sysfs_without_privileges() {
            let disks = list().expect("sysfs is readable");
            for d in &disks {
                assert!(d.path.starts_with("/dev/"), "{d:?}");
                assert!(!d.model.is_empty(), "{d:?}");
                assert_eq!(d.is_system, holds_system(&d.volumes), "{d:?}");
            }
            let numbers: Vec<u32> = disks.iter().map(|d| d.number).collect();
            assert_eq!(numbers, (0..disks.len() as u32).collect::<Vec<_>>());
        }
    }
}

#[cfg(windows)]
mod win {
    use super::{BusType, DeviceError, Disk, MediaType};
    use crate::bench::{AlignedBuf, BUFFER_ALIGN};
    use crate::block::{check_range, read_exact_at, write_all_at, BlockDevice, BlockError, Identity};
    use crate::identity::{self, DriveCheck, TablePrint};
    use std::collections::BTreeMap;
    use std::ffi::c_void;
    use std::fs::File;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::ptr;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, GetLogicalDrives,
        GetVolumePathNamesForVolumeNameW, FILE_FLAG_NO_BUFFERING, FILE_FLAG_WRITE_THROUGH, FILE_SHARE_READ,
        FILE_SHARE_WRITE, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Ioctl::{
        PropertyStandardQuery, StorageDeviceProperty, StorageDeviceSeekPenaltyProperty,
        FSCTL_ALLOW_EXTENDED_DASD_IO, FSCTL_DISMOUNT_VOLUME, FSCTL_LOCK_VOLUME, FSCTL_UNLOCK_VOLUME,
        IOCTL_DISK_GET_DISK_ATTRIBUTES, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, IOCTL_DISK_GET_LENGTH_INFO,
        IOCTL_DISK_SET_DISK_ATTRIBUTES, IOCTL_DISK_UPDATE_PROPERTIES, IOCTL_STORAGE_QUERY_PROPERTY,
        STORAGE_PROPERTY_QUERY,
    };
    use windows_sys::Win32::System::SystemInformation::GetWindowsDirectoryW;
    use windows_sys::Win32::System::IO::DeviceIoControl;

    /// Highest `PhysicalDriveN` number probed.
    const MAX_DISKS: u32 = 64;
    /// `ERROR_MORE_DATA`: the call succeeded but the buffer was too small for everything.
    const ERROR_MORE_DATA: i32 = 234;
    const ERROR_INVALID_FUNCTION: i32 = 1;
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_PATH_NOT_FOUND: i32 = 3;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_NOT_READY: i32 = 21;
    const ERROR_NOT_SUPPORTED: i32 = 50;
    /// `DISK_ATTRIBUTE_OFFLINE` and `DISK_ATTRIBUTE_READ_ONLY` of `GET_DISK_ATTRIBUTES`.
    const DISK_ATTRIBUTE_OFFLINE: u64 = 0x1;
    const DISK_ATTRIBUTE_READ_ONLY: u64 = 0x2;
    /// Size of `SET_DISK_ATTRIBUTES`.
    const SET_DISK_ATTRIBUTES_BYTES: usize = 40;
    /// Times `FSCTL_LOCK_VOLUME` is tried before the volume counts as in use, and the pause in between.
    const LOCK_TRIES: u32 = 10;
    const LOCK_PAUSE: std::time::Duration = std::time::Duration::from_millis(500);

    /// Owned device handle, closed on drop.
    struct Handle(HANDLE);

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: the handle was returned by CreateFileW and is closed exactly once.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    /// Open a device path with zero data access: enough for property queries, and no way to read or write
    /// disk contents through it.
    fn open_query(path: &str) -> std::io::Result<Handle> {
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 string that outlives the call.
        let h = unsafe {
            CreateFileW(
                wide.as_ptr(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null(),
                OPEN_EXISTING,
                0,
                ptr::null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(Handle(h))
        }
    }

    /// Issue a buffered control code and return the number of output bytes.
    fn ioctl(h: HANDLE, code: u32, input: &[u8], output: &mut [u8]) -> std::io::Result<usize> {
        let mut returned = 0u32;
        // SAFETY: both buffers are valid for their stated lengths for the duration of the call.
        let ok = unsafe {
            DeviceIoControl(
                h,
                code,
                input.as_ptr().cast::<c_void>(),
                input.len() as u32,
                output.as_mut_ptr().cast::<c_void>(),
                output.len() as u32,
                &mut returned,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(returned as usize)
        }
    }

    /// `IOCTL_STORAGE_QUERY_PROPERTY` for one property id.
    fn query_property(h: HANDLE, property_id: i32, output: &mut [u8]) -> std::io::Result<usize> {
        let query = STORAGE_PROPERTY_QUERY {
            PropertyId: property_id,
            QueryType: PropertyStandardQuery,
            AdditionalParameters: [0],
        };
        // SAFETY: a plain-data struct viewed as bytes for the length of its own size.
        let bytes = unsafe {
            std::slice::from_raw_parts(
                (&query as *const STORAGE_PROPERTY_QUERY).cast::<u8>(),
                std::mem::size_of::<STORAGE_PROPERTY_QUERY>(),
            )
        };
        ioctl(h, IOCTL_STORAGE_QUERY_PROPERTY, bytes, output)
    }

    fn u32_at(b: &[u8], off: usize) -> u32 {
        b.get(off..off + 4)
            .map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    fn i64_at(b: &[u8], off: usize) -> i64 {
        b.get(off..off + 8).map_or(0, |s| {
            i64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
        })
    }

    fn u64_at(b: &[u8], off: usize) -> u64 {
        i64_at(b, off) as u64
    }

    /// NUL-terminated ASCII string at `off` inside `b` (empty when `off` is 0 or out of range).
    fn cstr_at(b: &[u8], off: usize) -> String {
        if off == 0 || off >= b.len() {
            return String::new();
        }
        let tail = &b[off..];
        let end = tail.iter().position(|&c| c == 0).unwrap_or(tail.len());
        // Control characters go: an old USB stick reported the single byte 0x1F as its serial
        // (2026-11-05), which printed as nothing and would have been the typed confirmation.
        String::from_utf8_lossy(&tail[..end])
            .chars()
            .filter(|c| !c.is_control())
            .collect::<String>()
            .trim()
            .to_owned()
    }

    fn bus_from_raw(raw: i32) -> BusType {
        match raw {
            3 | 11 => BusType::Sata,     // BusTypeAta, BusTypeSata
            17 => BusType::Nvme,         // BusTypeNvme
            7 => BusType::Usb,           // BusTypeUsb
            10 => BusType::Sas,          // BusTypeSas
            1 | 6 | 9 => BusType::Scsi,  // BusTypeScsi, BusTypeFibre, BusTypeiScsi
            8 => BusType::Raid,          // BusTypeRAID
            14..=16 => BusType::Virtual, // BusTypeVirtual, FileBackedVirtual, Spaces
            12 | 13 => BusType::Card,    // BusTypeSd, BusTypeMmc
            _ => BusType::Other,
        }
    }

    /// Model, serial, bus and removable flag from `STORAGE_DEVICE_DESCRIPTOR`.
    fn device_descriptor(h: HANDLE) -> std::io::Result<(String, String, BusType, bool)> {
        let mut buf = vec![0u8; 2048];
        let n = query_property(h, StorageDeviceProperty, &mut buf)?;
        let b = &buf[..n.min(buf.len())];
        let vendor = cstr_at(b, u32_at(b, 12) as usize);
        let product = cstr_at(b, u32_at(b, 16) as usize);
        let serial = cstr_at(b, u32_at(b, 24) as usize);
        let bus = bus_from_raw(u32_at(b, 28) as i32);
        let removable = b.get(10).copied().unwrap_or(0) != 0;
        let model = match (vendor.is_empty(), product.is_empty()) {
            (false, false) => format!("{vendor} {product}"),
            (true, false) => product,
            (false, true) => vendor,
            (true, true) => String::from("(unknown model)"),
        };
        Ok((model, serial, bus, removable))
    }

    /// `DEVICE_SEEK_PENALTY_DESCRIPTOR`: a seek penalty means rotational media.
    fn media_type(h: HANDLE) -> MediaType {
        let mut buf = [0u8; 16];
        match query_property(h, StorageDeviceSeekPenaltyProperty, &mut buf) {
            Ok(n) if n >= 9 => {
                if buf[8] != 0 {
                    MediaType::Hdd
                } else {
                    MediaType::Ssd
                }
            }
            _ => MediaType::Unknown,
        }
    }

    /// Bytes per sector (offset 20) and capacity (`DiskSize`, offset 24) from `DISK_GEOMETRY_EX`, which
    /// needs no data access rights.
    fn geometry(h: HANDLE) -> std::io::Result<(u32, u64)> {
        let mut buf = [0u8; 512];
        match ioctl(h, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX, &[], &mut buf) {
            Ok(_) => {}
            Err(e) if e.raw_os_error() == Some(ERROR_MORE_DATA) => {}
            Err(e) => return Err(e),
        }
        Ok((u32_at(&buf, 20), i64_at(&buf, 24).max(0) as u64))
    }

    /// The disk's attribute bits from `GET_DISK_ATTRIBUTES` (offset 8 of its 16 bytes).
    fn disk_attributes(h: HANDLE) -> std::io::Result<u64> {
        let mut buf = [0u8; 16];
        ioctl(h, IOCTL_DISK_GET_DISK_ATTRIBUTES, &[], &mut buf)?;
        Ok(u64_at(&buf, 8))
    }

    /// A `SET_DISK_ATTRIBUTES` request, not persisted across reboots, that sets or clears the offline
    /// bit: version (4 bytes), persist flag (1 byte, zero), reserved (3), attributes (8), mask (8),
    /// reserved (16).
    fn offline_request(offline: bool) -> [u8; SET_DISK_ATTRIBUTES_BYTES] {
        let mut b = [0u8; SET_DISK_ATTRIBUTES_BYTES];
        b[..4].copy_from_slice(&(SET_DISK_ATTRIBUTES_BYTES as u32).to_le_bytes());
        let attributes = if offline { DISK_ATTRIBUTE_OFFLINE } else { 0 };
        b[8..16].copy_from_slice(&attributes.to_le_bytes());
        b[16..24].copy_from_slice(&DISK_ATTRIBUTE_OFFLINE.to_le_bytes());
        b
    }

    /// Take the disk offline (its volumes are dismounted) or bring it back online.
    fn set_offline(h: HANDLE, offline: bool) -> std::io::Result<()> {
        ioctl(
            h,
            IOCTL_DISK_SET_DISK_ATTRIBUTES,
            &offline_request(offline),
            &mut [],
        )
        .map(|_| ())
    }

    /// Read-write view of `\\.\PhysicalDriveN`, unbuffered and write-through, opened while the disk is
    /// offline so that none of its volumes stays mounted; or of one volume, `\\?\Volume{GUID}`, locked and
    /// dismounted. Dropping it unlocks the volume, or brings the disk back online when this handle took
    /// it offline and asks the operating system to read the disk's layout again.
    pub(crate) struct PhysicalWriter {
        file: File,
        number: u32,
        path: String,
        name: String,
        sector: u32,
        size: u64,
        media: MediaType,
        took_offline: bool,
        locked: bool,
        bounce: Option<AlignedBuf>,
    }

    /// The drive's own identity, asked through `h`, against `serial`: see
    /// [`super::check_drive_identity`].
    fn drive_check(h: HANDLE, bus: BusType, serial: &str) -> DriveCheck {
        if !identity::asks_drive(bus) {
            return DriveCheck::NotRead(identity::not_asked(bus));
        }
        match crate::firmware::drive_identity(h, bus) {
            Some(drive) => identity::check(serial, drive),
            None => DriveCheck::NotRead(format!(
                "the driver passes no {} command to the drive",
                if bus == BusType::Nvme {
                    "NVMe Identify"
                } else {
                    "ATA IDENTIFY"
                }
            )),
        }
    }

    /// [`drive_check`] through `path` opened with read and write access, which ATA pass-through needs;
    /// only the identify command is sent.
    fn drive_check_at(path: &str, bus: BusType, serial: &str) -> DriveCheck {
        if !identity::asks_drive(bus) {
            return DriveCheck::NotRead(identity::not_asked(bus));
        }
        match File::options()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(path)
        {
            Ok(file) => drive_check(file.as_raw_handle(), bus, serial),
            Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED) => DriveCheck::NotRead(format!(
                "the identify command to {path} needs administrator rights"
            )),
            Err(e) => DriveCheck::NotRead(format!(
                "{path} could not be opened for the identify command: {e}"
            )),
        }
    }

    /// See [`super::check_drive_identity`].
    pub(super) fn check_drive_identity(disk: &Disk) -> DriveCheck {
        drive_check_at(
            &format!("\\\\.\\PhysicalDrive{}", disk.number),
            disk.bus,
            &disk.serial,
        )
    }

    /// Open `disk` for writing: see [`super::open_for_writing`] for the checks.
    pub(super) fn open_for_writing(disk: &Disk, table: &TablePrint) -> Result<PhysicalWriter, DeviceError> {
        let number = disk.number;
        let path = format!("\\\\.\\PhysicalDrive{number}");
        let file = File::options()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH)
            .open(&path)
            .map_err(|source| match source.raw_os_error() {
                Some(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) => DeviceError::NotFound { number },
                Some(ERROR_ACCESS_DENIED) => DeviceError::AccessDenied { path: path.clone() },
                _ => DeviceError::Io {
                    context: format!("open {path} for writing"),
                    source,
                },
            })?;
        let h = file.as_raw_handle();
        let io = |context: String, source| DeviceError::Io { context, source };
        let (model, serial, bus, _) =
            device_descriptor(h).map_err(|e| io(format!("query the properties of {path}"), e))?;
        if model != disk.model || serial != disk.serial {
            return Err(DeviceError::Changed {
                number,
                model,
                serial,
                expected_model: disk.model.clone(),
                expected_serial: disk.serial.clone(),
            });
        }
        // The descriptor is what the driver recorded when the drive arrived; ask the drive too.
        if let Some(refusal) = drive_check(h, bus, &serial).refusal(number) {
            return Err(refusal);
        }
        let (sector, size) = geometry(h).map_err(|e| io(format!("query the geometry of {path}"), e))?;
        let attributes = disk_attributes(h).map_err(|e| io(format!("query the attributes of {path}"), e))?;
        if attributes & DISK_ATTRIBUTE_READ_ONLY != 0 {
            return Err(DeviceError::ReadOnly { number });
        }
        let took_offline = attributes & DISK_ATTRIBUTE_OFFLINE == 0;
        if took_offline {
            set_offline(h, true).map_err(|e| io(format!("take {path} offline"), e))?;
        }
        let writer = PhysicalWriter {
            file,
            number,
            path,
            name: format!("disk {number}"),
            sector: sector.max(512),
            size,
            media: disk.media,
            took_offline,
            locked: false,
            bounce: None,
        };
        // Dropping the writer brings the disk back online when this refuses it.
        super::check_table(&writer, number, table)?;
        Ok(writer)
    }

    /// The volume of disk `number` that occupies exactly `len` bytes from byte `offset`, as its
    /// `\\?\Volume{GUID}` path without the trailing backslash; `None` when no volume does.
    fn find_volume(number: u32, offset: u64, len: u64) -> std::io::Result<Option<String>> {
        let mut name = [0u16; 64];
        // SAFETY: the buffer and its length in UTF-16 units are passed correctly.
        let find = unsafe { FindFirstVolumeW(name.as_mut_ptr(), name.len() as u32) };
        if find == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        let mut found = None;
        loop {
            let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
            let listed = String::from_utf16_lossy(&name[..end]);
            let path = listed.trim_end_matches('\\');
            if let Ok(h) = open_query(path) {
                let mut buf = [0u8; 8 + 24 * 4];
                let one_extent = ioctl(h.0, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], &mut buf).is_ok()
                    && u32_at(&buf, 0) == 1;
                if one_extent
                    && u32_at(&buf, 8) == number
                    && u64_at(&buf, 16) == offset
                    && u64_at(&buf, 24) == len
                {
                    found = Some(path.to_owned());
                }
            }
            // SAFETY: `find` is the open search handle; the buffer is passed as above.
            let more = unsafe { FindNextVolumeW(find, name.as_mut_ptr(), name.len() as u32) } != 0;
            if found.is_some() || !more {
                break;
            }
        }
        // SAFETY: the search handle is closed exactly once.
        unsafe {
            FindVolumeClose(find);
        }
        Ok(found)
    }

    /// The drive letters and mount folders of the volume `volume` (`\\?\Volume{GUID}`), such as `C:\`.
    fn mount_points(volume: &str) -> Vec<String> {
        let wide: Vec<u16> = format!("{volume}\\")
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut buf = vec![0u16; 4096];
        let mut len = 0u32;
        // SAFETY: `wide` is NUL-terminated, `buf` holds as many units as passed and `len` is a valid place.
        let ok = unsafe {
            GetVolumePathNamesForVolumeNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32, &mut len)
        };
        if ok == 0 {
            return Vec::new();
        }
        buf[..(len as usize).min(buf.len())]
            .split(|&c| c == 0)
            .filter(|s| !s.is_empty())
            .map(String::from_utf16_lossy)
            .collect()
    }

    /// Disk number, offset and length of the volume of drive `letter`, when it lies in one extent.
    #[cfg(test)]
    pub(super) fn volume_extent(letter: char) -> Option<(u32, u64, u64)> {
        let h = open_query(&format!("\\\\.\\{letter}:")).ok()?;
        let mut buf = [0u8; 8 + 24 * 4];
        ioctl(h.0, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], &mut buf).ok()?;
        (u32_at(&buf, 0) == 1).then(|| (u32_at(&buf, 8), u64_at(&buf, 16), u64_at(&buf, 24)))
    }

    /// Why the volume of the system disk `number` at `offset` must not be written: see
    /// [`super::system_volume_refusal`].
    pub(super) fn system_volume_refusal(number: u32, offset: u64, len: u64) -> Option<String> {
        let volume = match find_volume(number, offset, len) {
            Ok(Some(v)) => v,
            Ok(None) => return Some("not a volume Windows mounts".to_owned()),
            Err(e) => return Some(format!("not to be found among the volumes ({e})")),
        };
        let points = mount_points(&volume);
        if points.is_empty() {
            return Some(
                "a volume without a drive letter or mount folder (a boot, reserved or recovery partition)"
                    .to_owned(),
            );
        }
        let Some(windows) = windows_drive_letter() else {
            return Some("on a system whose Windows volume cannot be told".to_owned());
        };
        points
            .iter()
            .find(|p| p.to_ascii_uppercase().starts_with(&format!("{windows}:")))
            .map(|p| format!("the volume of the running Windows ({p})"))
    }

    /// Open the volume of `disk` at `offset` for writing: see [`super::open_volume_for_writing`].
    pub(super) fn open_volume_for_writing(
        disk: &Disk,
        offset: u64,
        len: u64,
        table: &TablePrint,
    ) -> Result<PhysicalWriter, DeviceError> {
        let number = disk.number;
        let disk_path = format!("\\\\.\\PhysicalDrive{number}");
        let io = |context: String, source| DeviceError::Io { context, source };
        let h = open_query(&disk_path).map_err(|source| match source.raw_os_error() {
            Some(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) => DeviceError::NotFound { number },
            _ => io(format!("open {disk_path}"), source),
        })?;
        let (model, serial, bus, _) =
            device_descriptor(h.0).map_err(|e| io(format!("query the properties of {disk_path}"), e))?;
        if model != disk.model || serial != disk.serial {
            return Err(DeviceError::Changed {
                number,
                model,
                serial,
                expected_model: disk.model.clone(),
                expected_serial: disk.serial.clone(),
            });
        }
        if let Some(refusal) = drive_check_at(&disk_path, bus, &serial).refusal(number) {
            return Err(refusal);
        }
        let (sector, _) = geometry(h.0).map_err(|e| io(format!("query the geometry of {disk_path}"), e))?;
        if disk_attributes(h.0).is_ok_and(|a| a & DISK_ATTRIBUTE_READ_ONLY != 0) {
            return Err(DeviceError::ReadOnly { number });
        }
        drop(h);
        let path = find_volume(number, offset, len)
            .map_err(|e| io("list the volumes".to_owned(), e))?
            .ok_or_else(|| {
                io(
                    format!(
                        "find the volume at byte {offset} of disk {number}: Windows has no volume there (a \
                         partition it does not mount, or the layout changed since the scan)"
                    ),
                    std::io::Error::from(std::io::ErrorKind::NotFound),
                )
            })?;
        let file = File::options()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH)
            .open(&path)
            .map_err(|source| match source.raw_os_error() {
                Some(ERROR_ACCESS_DENIED) => DeviceError::AccessDenied { path: path.clone() },
                _ => io(format!("open {path} for writing"), source),
            })?;
        let hv = file.as_raw_handle();
        // A volume handle reaches only as far as the filesystem says the volume goes: NTFS ends at its last
        // whole cluster, before the backup boot sector in the partition's last sector, and a read there
        // returns nothing. This lets the handle reach the whole partition; where a filesystem driver does
        // not take the request, a read past its end still fails with its offset.
        let _ = ioctl(hv, FSCTL_ALLOW_EXTENDED_DASD_IO, &[], &mut []);
        let mut tries = 1;
        while let Err(e) = ioctl(hv, FSCTL_LOCK_VOLUME, &[], &mut []) {
            if tries == LOCK_TRIES {
                return Err(io(
                    format!(
                        "lock the volume at byte {offset} of disk {number}: it is in use; close the programs \
                         and Explorer windows that use it"
                    ),
                    e,
                ));
            }
            tries += 1;
            std::thread::sleep(LOCK_PAUSE);
        }
        // From here on dropping the writer unlocks the volume.
        let mut writer = PhysicalWriter {
            file,
            number,
            path,
            name: format!("disk {number}, volume at byte {offset}"),
            sector: sector.max(512),
            size: 0,
            media: disk.media,
            took_offline: false,
            locked: true,
            bounce: None,
        };
        let hv = writer.file.as_raw_handle();
        ioctl(hv, FSCTL_DISMOUNT_VOLUME, &[], &mut [])
            .map_err(|e| io(format!("dismount {}", writer.path), e))?;
        let mut length = [0u8; 8];
        ioctl(hv, IOCTL_DISK_GET_LENGTH_INFO, &[], &mut length)
            .map_err(|e| io(format!("query the length of {}", writer.path), e))?;
        writer.size = u64_at(&length, 0);
        if writer.size != len {
            return Err(io(
                format!(
                    "the volume at byte {offset} of disk {number} holds {} bytes, the partition {len}",
                    writer.size
                ),
                std::io::Error::from(std::io::ErrorKind::InvalidData),
            ));
        }
        // Dropping the writer unlocks the volume when this refuses it.
        super::check_table_of_disk(number, table)?;
        Ok(writer)
    }

    impl PhysicalWriter {
        /// The device handle, for a control request on the offline disk.
        pub(crate) fn raw_handle(&self) -> HANDLE {
            self.file.as_raw_handle()
        }
    }

    impl Drop for PhysicalWriter {
        fn drop(&mut self) {
            let h = self.file.as_raw_handle();
            if self.locked {
                // Closing the handle unlocks the volume as well; this makes it explicit.
                let _ = ioctl(h, FSCTL_UNLOCK_VOLUME, &[], &mut []);
                return;
            }
            if self.took_offline {
                let _ = set_offline(h, false);
            }
            let _ = ioctl(h, IOCTL_DISK_UPDATE_PROPERTIES, &[], &mut []);
        }
    }

    impl BlockDevice for PhysicalWriter {
        fn size_bytes(&self) -> u64 {
            self.size
        }

        fn sector_bytes(&self) -> u32 {
            self.sector
        }

        fn identity(&self) -> Identity {
            Identity {
                name: self.name.clone(),
                path: self.path.clone(),
                disk_number: Some(self.number),
                size_bytes: self.size,
                media: self.media,
                is_system: false,
            }
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockError> {
            check_range(self.size, self.sector, offset, buf.len())?;
            let result = if buf.as_ptr().align_offset(BUFFER_ALIGN) == 0 {
                read_exact_at(&self.file, offset, buf)
            } else {
                let mut bounce = AlignedBuf::new(buf.len());
                let aligned = bounce.slice(buf.len());
                read_exact_at(&self.file, offset, aligned).map(|()| buf.copy_from_slice(aligned))
            };
            result.map_err(|source| BlockError::Io {
                context: format!("read {} bytes at offset {offset} of {}", buf.len(), self.path),
                source,
            })
        }

        fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), BlockError> {
            check_range(self.size, self.sector, offset, buf.len())?;
            let result = if buf.as_ptr().align_offset(BUFFER_ALIGN) == 0 {
                write_all_at(&self.file, offset, buf)
            } else {
                // Unbuffered writes need an aligned buffer: copy through one that is kept for reuse.
                let bounce = match &mut self.bounce {
                    Some(b) if b.capacity() >= buf.len() => b,
                    slot => slot.insert(AlignedBuf::new(buf.len())),
                };
                let aligned = bounce.slice(buf.len());
                aligned.copy_from_slice(buf);
                write_all_at(&self.file, offset, aligned)
            };
            result.map_err(|source| BlockError::Io {
                context: format!("write {} bytes at offset {offset} of {}", buf.len(), self.path),
                source,
            })
        }

        fn flush(&mut self) -> Result<(), BlockError> {
            // Every write is write-through; the flush empties the disk's own cache where the device
            // supports the request.
            let result = match self.file.sync_data() {
                // A FAT volume dismounted on a card reader answered the flush of its handle with "not
                // ready" (2026-11-04), with nothing wrong with the card: the disk under it takes the flush.
                Err(e) if self.locked && e.raw_os_error() == Some(ERROR_NOT_READY) => {
                    let disk = format!("\\\\.\\PhysicalDrive{}", self.number);
                    File::options()
                        .read(true)
                        .write(true)
                        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                        .open(&disk)
                        .and_then(|f| f.sync_data())
                        .map_err(|e| (disk, e))
                }
                other => other.map_err(|e| (self.path.clone(), e)),
            };
            match result {
                Ok(()) => Ok(()),
                Err((_, e))
                    if matches!(
                        e.raw_os_error(),
                        Some(ERROR_INVALID_FUNCTION | ERROR_NOT_SUPPORTED)
                    ) =>
                {
                    Ok(())
                }
                Err((path, source)) => Err(BlockError::Io {
                    context: format!("flush {path}"),
                    source,
                }),
            }
        }
    }

    /// Map disk number -> drive letters, via `IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS` on every logical drive.
    fn volumes_by_disk() -> BTreeMap<u32, Vec<String>> {
        let mut map: BTreeMap<u32, Vec<String>> = BTreeMap::new();
        // SAFETY: no arguments; returns a bitmask of present drive letters.
        let mask = unsafe { GetLogicalDrives() };
        for bit in 0..26u32 {
            if mask & (1 << bit) == 0 {
                continue;
            }
            let letter = char::from(b'A' + bit as u8);
            let Ok(h) = open_query(&format!("\\\\.\\{letter}:")) else {
                continue;
            };
            let mut buf = [0u8; 8 + 24 * 32];
            let ok = match ioctl(h.0, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, &[], &mut buf) {
                Ok(_) => true,
                Err(e) => e.raw_os_error() == Some(ERROR_MORE_DATA),
            };
            if !ok {
                continue;
            }
            let count = (u32_at(&buf, 0) as usize).min(32);
            for i in 0..count {
                let disk = u32_at(&buf, 8 + i * 24);
                let entry = map.entry(disk).or_default();
                let name = format!("{letter}:");
                if !entry.contains(&name) {
                    entry.push(name);
                }
            }
        }
        map
    }

    /// Drive letter of the Windows directory, e.g. `C`.
    fn windows_drive_letter() -> Option<char> {
        let mut buf = [0u16; 260];
        // SAFETY: the buffer length is passed correctly; the function writes at most that many UTF-16 units.
        let n = unsafe { GetWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
        if n == 0 || n >= buf.len() {
            return None;
        }
        let dir = String::from_utf16_lossy(&buf[..n]);
        let mut chars = dir.chars();
        let letter = chars.next()?;
        (chars.next() == Some(':')).then(|| letter.to_ascii_uppercase())
    }

    pub(super) fn list() -> Result<Vec<Disk>, DeviceError> {
        let volumes = volumes_by_disk();
        let system_volume = windows_drive_letter().map(|c| format!("{c}:"));
        let mut disks = Vec::new();
        for number in 0..MAX_DISKS {
            let path = format!("\\\\.\\PhysicalDrive{number}");
            let Ok(h) = open_query(&path) else { continue };
            let (model, serial, bus, removable) =
                device_descriptor(h.0).map_err(|source| DeviceError::Io {
                    context: format!("query properties of {path}"),
                    source,
                })?;
            let size_bytes = geometry(h.0).map_or(0, |(_, size)| size);
            let media = media_type(h.0);
            let vols = volumes.get(&number).cloned().unwrap_or_default();
            let is_system = system_volume.as_ref().is_some_and(|s| vols.contains(s));
            disks.push(Disk {
                number,
                path,
                model,
                serial,
                size_bytes,
                bus,
                media,
                removable,
                is_system,
                volumes: vols,
            });
        }
        Ok(disks)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn cstr_reads_until_nul_and_trims() {
            let b = b"\0\0\0\0ABC  \0rest";
            assert_eq!(cstr_at(b, 4), "ABC");
            assert_eq!(cstr_at(b, 0), "");
            assert_eq!(cstr_at(b, 99), "");
            // The stick of 2026-11-05: one control character as the serial.
            assert_eq!(cstr_at(b"\x1f\0", 0), "");
            assert_eq!(cstr_at(b"\0\x1f\0", 1), "");
            assert_eq!(cstr_at(b"\0A\x01B\0", 1), "AB");
        }

        #[test]
        fn bus_mapping_covers_common_values() {
            assert_eq!(bus_from_raw(11), BusType::Sata);
            assert_eq!(bus_from_raw(17), BusType::Nvme);
            assert_eq!(bus_from_raw(7), BusType::Usb);
            assert_eq!(bus_from_raw(42), BusType::Other);
        }

        #[test]
        fn little_endian_helpers() {
            let b = [1u8, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f];
            assert_eq!(u32_at(&b, 0), 1);
            assert_eq!(i64_at(&b, 4), i64::MAX);
            assert_eq!(u64_at(&b, 4), i64::MAX as u64);
            assert_eq!(u32_at(&b, 100), 0);
        }

        #[test]
        fn offline_request_has_the_documented_layout() {
            let on = offline_request(true);
            assert_eq!(&on[..4], &40u32.to_le_bytes());
            assert_eq!(on[4], 0, "not persisted");
            assert_eq!(u64_at(&on, 8), DISK_ATTRIBUTE_OFFLINE);
            assert_eq!(u64_at(&on, 16), DISK_ATTRIBUTE_OFFLINE);
            assert!(on[24..].iter().all(|&b| b == 0));
            let off = offline_request(false);
            assert_eq!(u64_at(&off, 8), 0);
            assert_eq!(u64_at(&off, 16), DISK_ATTRIBUTE_OFFLINE);
        }

        #[test]
        fn opening_a_missing_disk_for_writing_reports_it() {
            let disk = Disk {
                number: u32::MAX,
                path: String::new(),
                model: "none".into(),
                serial: String::new(),
                size_bytes: 0,
                bus: BusType::Other,
                media: MediaType::Unknown,
                removable: false,
                is_system: false,
                volumes: Vec::new(),
            };
            let Err(err) = open_for_writing(&disk, &TablePrint::default()) else {
                panic!("a disk with the highest possible number was opened");
            };
            assert!(
                matches!(
                    err,
                    DeviceError::NotFound { number: u32::MAX } | DeviceError::AccessDenied { .. }
                ),
                "{err}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_names_are_short() {
        assert_eq!(BusType::Nvme.to_string(), "NVMe");
        assert_eq!(MediaType::Hdd.to_string(), "HDD");
    }

    #[test]
    fn the_confirmation_is_the_serial_only_when_it_tells_the_disk_apart() {
        let slot = |number: u32, serial: &str| Disk {
            number,
            path: format!("\\\\.\\PhysicalDrive{number}"),
            model: "Generic MassStorageClass".into(),
            serial: serial.into(),
            size_bytes: 31_914_983_424,
            bus: BusType::Usb,
            media: MediaType::Unknown,
            removable: true,
            is_system: false,
            volumes: Vec::new(),
        };
        let hdd = Disk {
            model: "HGST HUH721010ALE604".into(),
            bus: BusType::Sata,
            removable: false,
            ..slot(4, "2TQ5MW8B")
        };
        // The four slots of one card reader report the reader's serial.
        let mut all = vec![hdd.clone()];
        all.extend((6..10).map(|n| slot(n, "000000001211")));
        assert_eq!(confirmation_token(&all[4], &all), "disk 9");
        assert_eq!(confirmation_token(&hdd, &all), "2TQ5MW8B");
        // Alone, the reader's serial tells it apart; a disk that reports none is named by number.
        assert_eq!(confirmation_token(&all[4], &all[4..]), "000000001211");
        assert_eq!(confirmation_token(&slot(3, " "), &all), "disk 3");
        // An old stick reported one control character as its serial (2026-11-05): nothing to type.
        assert_eq!(confirmation_token(&slot(10, "\u{1f}"), &all), "disk 10");
        assert_eq!(confirmation_token(&slot(10, "--"), &all), "disk 10");
    }

    #[test]
    fn the_system_disk_is_never_opened_for_writing() {
        let disk = Disk {
            number: 0,
            path: "\\\\.\\PhysicalDrive0".into(),
            model: "System".into(),
            serial: "S0".into(),
            size_bytes: 1000,
            bus: BusType::Nvme,
            media: MediaType::Ssd,
            removable: false,
            is_system: true,
            volumes: vec!["C:".into()],
        };
        let Err(err) = open_for_writing(&disk, &TablePrint::default()) else {
            panic!("the system disk was opened for writing");
        };
        assert!(matches!(err, DeviceError::SystemDisk { number: 0 }), "{err}");
        assert_eq!(
            err.to_string(),
            "disk 0 holds the running operating system and is never selectable"
        );
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn a_partition_table_changed_since_the_scan_is_refused() {
        use crate::block::{BlockDevice, MemDisk};
        let mut disk = MemDisk::new(1 << 20, 512).expect("ram disk");
        disk.write_at(0, &[0x55; 1024]).expect("write");
        let selected = TablePrint::read(&disk, 34 * 512).expect("read");
        assert!(check_table(&disk, 4, &selected).is_ok(), "unchanged");
        assert!(
            check_table(&disk, 4, &TablePrint::default()).is_ok(),
            "nothing to compare"
        );
        // Another drive behind the same number: an MBR where the scan saw a GPT.
        disk.write_at(512, &[0xA5; 512]).expect("write");
        let Err(err) = check_table(&disk, 4, &selected) else {
            panic!("a changed table was accepted");
        };
        assert!(matches!(err, DeviceError::TableChanged { number: 4 }), "{err}");
        let text = err.to_string();
        assert!(text.contains("No changes were made"), "{text}");
        assert!(text.contains("pnputil /scan-devices"), "{text}");
    }

    #[test]
    fn the_mount_points_the_system_needs_are_known() {
        for t in ["/", "/boot", "/boot/efi", "/efi", "/usr", "/var"] {
            assert!(linux_parse::needed_mount(t), "{t}");
        }
        for t in ["/media/stick", "/mnt/data", "/home", "/var/lib"] {
            assert!(!linux_parse::needed_mount(t), "{t}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn on_the_system_disk_only_data_volumes_may_be_opened() {
        // Reads only: where Windows has the volume of C:, which the check must refuse.
        let Some(letter) = std::env::var("SystemDrive").ok().and_then(|d| d.chars().next()) else {
            return;
        };
        let Some((number, offset, len)) = win::volume_extent(letter) else {
            return;
        };
        let Some(disk) = list()
            .ok()
            .and_then(|disks| disks.into_iter().find(|d| d.number == number))
        else {
            return;
        };
        assert!(disk.is_system, "{disk:?}");
        let why = system_volume_refusal(&disk, offset, len).expect("the system volume is refused");
        assert!(why.starts_with("the volume of the running Windows"), "{why}");
        // A place where no volume is, is refused too.
        assert!(system_volume_refusal(&disk, offset + 512, len).is_some());
        // Not the system disk: no refusal at all.
        let other = Disk {
            is_system: false,
            ..disk
        };
        assert_eq!(system_volume_refusal(&other, offset, len), None);
    }

    #[test]
    fn disk_serializes_to_json() {
        let d = Disk {
            number: 1,
            path: "\\\\.\\PhysicalDrive1".into(),
            model: "Example".into(),
            serial: "S1".into(),
            size_bytes: 1000,
            bus: BusType::Usb,
            media: MediaType::Ssd,
            removable: true,
            is_system: false,
            volumes: vec!["E:".into()],
        };
        let json = serde_json::to_string(&d).expect("serializes");
        assert!(json.contains("\"bus\":\"usb\""));
        assert!(json.contains("\"media\":\"ssd\""));
    }
}
