//! Firmware-level sanitize for SSD/NVMe, a Purge technique of NIST SP 800-88 Rev. 2, where the operating
//! system allows it: capability detection first, then the command, then the drive's own status.
//!
//! [`detect`] reads, without writing anything, what the drive's controller says about itself: for NVMe
//! the Identify Controller data (model, serial, firmware, the Sanitize capabilities and the Format NVM
//! attributes) and the Sanitize Status log. [`recommend`] turns that, the bus and the media type into
//! the honest path for the drive: an NVMe Sanitize that Windows can issue to a data disk
//! (`IOCTL_STORAGE_REINITIALIZE_MEDIA`), or a bootable environment or vendor tool where desktop Windows
//! cannot pass the command, or the Full overwrite (the Clear technique) for rotational disks and USB
//! bridges. [`sanitize`] runs the NVMe Sanitize through the same checked opener as the overwrite (system
//! disk refused, identity re-checked, disk taken offline) and reads the Sanitize Status log afterwards;
//! only a log that reports success gets the Purge technique into its label. Whether the result is accepted
//! for the data that was on the drive is a decision of its owner (Rev. 2, section 4.5.2), and the status
//! relies on the vendor's implementation (section 3.1.1 and appendix B), so no label says more than that.
//!
//! A cryptographic erase is a Purge technique only under conditions this program cannot check
//! ([`CRYPTO_CONDITIONS`]; Rev. 2, section 3.2), so the block erase comes first where a drive offers both.
//! On flash, the ATA Secure Erase is a Clear, not a Purge (NIST SP 800-88 Rev. 1, Table A-8; Rev. 2 leaves
//! the techniques per device to IEEE 2883).
//!
//! For SATA drives [`detect`] reads the ATA IDENTIFY DEVICE data instead (security and sanitize feature
//! sets, the frozen state) and asks whether a host-protected area or a device configuration overlay hides
//! sectors past the reported capacity (READ NATIVE MAX ADDRESS EXT, DEVICE CONFIGURATION IDENTIFY). These
//! three commands only read; resetting a hidden area is not done in this version.

use crate::devices::{BusType, DeviceError, Disk, MediaType};
use crate::identity::TablePrint;
use std::fmt;

/// The conditions under which a cryptographic erase is a Purge technique (NIST SP 800-88 Rev. 2, section 3.2).
pub const CRYPTO_CONDITIONS: &str = "a crypto erase counts as a Purge technique only if the drive always encrypted \
                                     its data with strong keys and no sensitive data was stored on it unencrypted, \
                                     which PriorityWipe cannot check";

/// Size of the NVMe Identify Controller data structure.
pub const IDENTIFY_BYTES: usize = 4096;
/// Size of the NVMe Sanitize Status log page.
pub const SANITIZE_LOG_BYTES: usize = 512;
/// Size of the ATA IDENTIFY DEVICE and DEVICE CONFIGURATION IDENTIFY data.
pub const ATA_DATA_BYTES: usize = 512;

/// What an ATA (SATA) drive reports in its IDENTIFY DEVICE data.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AtaInfo {
    /// Model number.
    pub model: String,
    /// Serial number.
    pub serial: String,
    /// Firmware revision.
    pub firmware: String,
    /// User-addressable sectors: the capacity the drive reports now.
    pub sectors: u64,
    /// `Some(true)` for a rotational disk, `Some(false)` for a solid-state drive, `None` when not reported.
    pub rotational: Option<bool>,
    /// The Security feature set is supported.
    pub security: bool,
    /// A user password is set.
    pub security_enabled: bool,
    /// The drive is locked.
    pub security_locked: bool,
    /// The drive is frozen: security commands, including Secure Erase, are refused until a power cycle.
    pub security_frozen: bool,
    /// Enhanced Secure Erase is supported.
    pub enhanced_erase: bool,
    /// Minutes Secure Erase takes, when reported.
    pub erase_minutes: Option<u32>,
    /// Minutes Enhanced Secure Erase takes, when reported.
    pub enhanced_erase_minutes: Option<u32>,
    /// The Sanitize feature set is supported.
    pub sanitize: bool,
    /// Sanitize with Crypto Scramble is supported.
    pub sanitize_crypto: bool,
    /// Sanitize with Overwrite is supported.
    pub sanitize_overwrite: bool,
    /// Sanitize with Block Erase is supported.
    pub sanitize_block: bool,
    /// The Host Protected Area feature set is supported.
    pub hpa: bool,
    /// A host-protected area is set: sectors past `sectors` are hidden.
    pub hpa_enabled: bool,
    /// The Device Configuration Overlay feature set is supported.
    pub dco: bool,
}

impl AtaInfo {
    /// Parse IDENTIFY DEVICE data; `None` when it is too short, empty, or from a packet (ATAPI) device.
    #[must_use]
    pub fn parse(b: &[u8]) -> Option<Self> {
        if b.len() < ATA_DATA_BYTES || b.iter().all(|&x| x == 0) {
            return None;
        }
        let w = |i: usize| u16::from_le_bytes([b[2 * i], b[2 * i + 1]]);
        if w(0) & 0x8000 != 0 {
            return None;
        }
        // ATA strings hold two characters per word, the first in the high byte.
        let text = |first: usize, last: usize| {
            let bytes: Vec<u8> = (first..=last).flat_map(|i| w(i).to_be_bytes()).collect();
            String::from_utf8_lossy(&bytes).trim().to_owned()
        };
        let sectors = if w(83) & (1 << 10) != 0 {
            u64::from(w(100)) | u64::from(w(101)) << 16 | u64::from(w(102)) << 32 | u64::from(w(103)) << 48
        } else {
            u64::from(w(60)) | u64::from(w(61)) << 16
        };
        let rotational = match w(217) {
            1 => Some(false),
            0x0401..=0xFFFE => Some(true),
            _ => None,
        };
        let minutes = |v: u16| match u32::from(v & 0x7FFF) * 2 {
            0 => None,
            m => Some(m),
        };
        let security = w(82) & 0x2 != 0 || w(128) & 0x1 != 0;
        Some(Self {
            serial: text(10, 19),
            firmware: text(23, 26),
            model: text(27, 46),
            sectors,
            rotational,
            security,
            security_enabled: w(128) & 0x2 != 0,
            security_locked: w(128) & 0x4 != 0,
            security_frozen: w(128) & 0x8 != 0,
            enhanced_erase: w(128) & 0x20 != 0,
            erase_minutes: minutes(w(89)),
            enhanced_erase_minutes: minutes(w(90)),
            sanitize: w(59) & (1 << 12) != 0,
            sanitize_crypto: w(59) & (1 << 13) != 0,
            sanitize_overwrite: w(59) & (1 << 14) != 0,
            sanitize_block: w(59) & (1 << 15) != 0,
            hpa: w(82) & (1 << 10) != 0,
            hpa_enabled: w(85) & (1 << 10) != 0,
            dco: w(83) & (1 << 11) != 0,
        })
    }

    /// True when the drive offers a firmware erase: ATA Sanitize or Secure Erase.
    #[must_use]
    pub fn any_erase(&self) -> bool {
        self.sanitize || self.security
    }
}

/// Sectors a drive hides past its reported capacity, from READ NATIVE MAX ADDRESS EXT and DEVICE
/// CONFIGURATION IDENTIFY.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct HiddenArea {
    /// Sectors the drive reports now (IDENTIFY DEVICE).
    pub reported_sectors: u64,
    /// Sectors up to the native maximum address, when it could be read: a larger value means a
    /// host-protected area.
    pub native_sectors: Option<u64>,
    /// Sectors up to the factory maximum of the configuration overlay, when it could be read: a value
    /// above the native one means a device configuration overlay.
    pub dco_sectors: Option<u64>,
}

impl HiddenArea {
    /// Sectors past the reported capacity that neither the overwrite nor the operating system reaches.
    #[must_use]
    pub fn hidden_sectors(&self) -> u64 {
        let top = self
            .native_sectors
            .into_iter()
            .chain(self.dco_sectors)
            .max()
            .unwrap_or(self.reported_sectors);
        top.saturating_sub(self.reported_sectors)
    }
}

/// Maximum LBA of DEVICE CONFIGURATION IDENTIFY data (words 3 to 6) as a sector count; `None` when the
/// data is too short or empty.
#[must_use]
pub fn dco_sectors(b: &[u8]) -> Option<u64> {
    let bytes: [u8; 8] = b.get(6..14)?.try_into().ok()?;
    match u64::from_le_bytes(bytes) {
        0 => None,
        max => Some(max + 1),
    }
}

/// Sector count from the task-file registers that READ NATIVE MAX ADDRESS EXT returns: the low 24 bits of
/// the maximum address in `current` (LBA low, mid and high at indexes 2 to 4), the high 24 bits in
/// `previous`.
#[must_use]
pub fn native_sectors(previous: &[u8; 8], current: &[u8; 8]) -> u64 {
    let lba = u64::from(current[2])
        | u64::from(current[3]) << 8
        | u64::from(current[4]) << 16
        | u64::from(previous[2]) << 24
        | u64::from(previous[3]) << 32
        | u64::from(previous[4]) << 40;
    lba + 1
}

/// Size of `ATA_PASS_THROUGH_EX` on 64-bit Windows: the header the data buffer follows.
pub const ATA_HEADER_BYTES: usize = 48;
/// `ATA_FLAGS_DRDY_REQUIRED`: wait for the drive to be ready.
pub const ATA_FLAGS_DRDY_REQUIRED: u16 = 0x01;
/// `ATA_FLAGS_DATA_IN`: the command returns data.
pub const ATA_FLAGS_DATA_IN: u16 = 0x02;
/// `ATA_FLAGS_48BIT_COMMAND`: the previous task file holds the high bytes.
pub const ATA_FLAGS_48BIT_COMMAND: u16 = 0x08;

/// An `ATA_PASS_THROUGH_EX` request (64-bit layout) with `data_len` bytes of data buffer after the
/// header: `command` with `features` in the current task file, the device register in LBA mode.
#[must_use]
pub fn ata_request(command: u8, features: u8, flags: u16, data_len: usize) -> Vec<u8> {
    let mut b = vec![0u8; ATA_HEADER_BYTES + data_len];
    b[0..2].copy_from_slice(&(ATA_HEADER_BYTES as u16).to_le_bytes());
    b[2..4].copy_from_slice(&flags.to_le_bytes());
    b[8..12].copy_from_slice(&(data_len as u32).to_le_bytes());
    b[12..16].copy_from_slice(&10u32.to_le_bytes()); // timeout in seconds
    if data_len > 0 {
        b[24..32].copy_from_slice(&(ATA_HEADER_BYTES as u64).to_le_bytes());
    }
    // Current task file: features, sector count, LBA low, mid, high, device, command, reserved.
    b[40] = features;
    b[45] = 0x40;
    b[46] = command;
    b
}

/// What an NVMe controller reports about itself and its sanitize support.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NvmeInfo {
    /// Model number.
    pub model: String,
    /// Serial number.
    pub serial: String,
    /// Firmware revision.
    pub firmware: String,
    /// Sanitize with Crypto Erase is supported (SANICAP bit 0).
    pub sanitize_crypto: bool,
    /// Sanitize with Block Erase is supported (SANICAP bit 1).
    pub sanitize_block: bool,
    /// Sanitize with Overwrite is supported (SANICAP bit 2).
    pub sanitize_overwrite: bool,
    /// Format NVM is supported (OACS bit 1).
    pub format: bool,
    /// Format NVM can erase cryptographically (FNA bit 2).
    pub format_crypto: bool,
}

impl NvmeInfo {
    /// Parse an Identify Controller data structure; `None` when it is too short.
    #[must_use]
    pub fn parse(b: &[u8]) -> Option<Self> {
        if b.len() < 528 {
            return None;
        }
        let text = |range: std::ops::Range<usize>| String::from_utf8_lossy(&b[range]).trim().to_owned();
        let oacs = u16::from_le_bytes([b[256], b[257]]);
        let sanicap = u32::from_le_bytes([b[328], b[329], b[330], b[331]]);
        let fna = b[524];
        Some(Self {
            serial: text(4..24),
            model: text(24..64),
            firmware: text(64..72),
            sanitize_crypto: sanicap & 0x1 != 0,
            sanitize_block: sanicap & 0x2 != 0,
            sanitize_overwrite: sanicap & 0x4 != 0,
            format: oacs & 0x2 != 0,
            format_crypto: fna & 0x4 != 0,
        })
    }

    /// True when the controller supports any Sanitize operation.
    #[must_use]
    pub fn any_sanitize(&self) -> bool {
        self.sanitize_crypto || self.sanitize_block || self.sanitize_overwrite
    }
}

/// The state the NVMe Sanitize Status log reports (SSTAT bits 2:0).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SanitizeState {
    /// The drive was never sanitized.
    Never,
    /// The last sanitize completed successfully.
    Completed,
    /// A sanitize is in progress.
    InProgress,
    /// The last sanitize failed.
    Failed,
    /// The last sanitize completed without deallocation.
    CompletedNoDeallocate,
    /// A value the specification does not define.
    Unknown,
}

impl fmt::Display for SanitizeState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Never => "never sanitized",
            Self::Completed => "last sanitize completed successfully",
            Self::InProgress => "sanitize in progress",
            Self::Failed => "last sanitize failed",
            Self::CompletedNoDeallocate => "last sanitize completed without deallocation",
            Self::Unknown => "state not reported",
        })
    }
}

/// The NVMe Sanitize Status log page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SanitizeLog {
    /// Progress of a sanitize in progress, 0 to 65535 (65535 when none runs).
    pub progress: u16,
    /// State of the last or the running sanitize.
    pub state: SanitizeState,
    /// Overwrite passes completed (SSTAT bits 7:3).
    pub passes: u8,
}

impl SanitizeLog {
    /// Parse a Sanitize Status log page; `None` when it is too short.
    #[must_use]
    pub fn parse(b: &[u8]) -> Option<Self> {
        if b.len() < 4 {
            return None;
        }
        let sstat = u16::from_le_bytes([b[2], b[3]]);
        let state = match sstat & 0x7 {
            0 => SanitizeState::Never,
            1 => SanitizeState::Completed,
            2 => SanitizeState::InProgress,
            3 => SanitizeState::Failed,
            4 => SanitizeState::CompletedNoDeallocate,
            _ => SanitizeState::Unknown,
        };
        Some(Self {
            progress: u16::from_le_bytes([b[0], b[1]]),
            state,
            passes: ((sstat >> 3) & 0x1F) as u8,
        })
    }

    /// True when the log reports a completed sanitize.
    #[must_use]
    pub fn succeeded(&self) -> bool {
        matches!(
            self.state,
            SanitizeState::Completed | SanitizeState::CompletedNoDeallocate
        )
    }
}

/// What the drive reported, as far as the operating system let it.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Capabilities {
    /// NVMe controller data; `None` for other drives or when the query is not passed through.
    pub nvme: Option<NvmeInfo>,
    /// NVMe Sanitize Status log, when it could be read.
    pub sanitize_log: Option<SanitizeLog>,
    /// ATA IDENTIFY DEVICE data of a SATA drive; `None` for other drives or when the command is not
    /// passed through (RAID controllers, most USB bridges).
    #[serde(default)]
    pub ata: Option<AtaInfo>,
    /// Sectors hidden past the reported capacity of a SATA drive, when they could be asked for.
    #[serde(default)]
    pub hidden: Option<HiddenArea>,
    /// Why the controller data could not be read, when it could not.
    pub note: Option<String>,
}

impl Capabilities {
    /// What the drive reported, one line each, for the command line and the window.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let yes = |b: bool| if b { "yes" } else { "no" };
        let mut out = Vec::new();
        if let Some(n) = &self.nvme {
            out.push(format!(
                "NVMe controller: {}, serial {}, firmware {}",
                n.model, n.serial, n.firmware
            ));
            out.push(format!(
                "Sanitize: crypto erase {}, block erase {}, overwrite {}; Format NVM {}, cryptographic format {}",
                yes(n.sanitize_crypto),
                yes(n.sanitize_block),
                yes(n.sanitize_overwrite),
                yes(n.format),
                yes(n.format_crypto)
            ));
        }
        if let Some(log) = &self.sanitize_log {
            out.push(format!("Sanitize status log: {}", log.state));
        }
        if let Some(a) = &self.ata {
            let kind = match a.rotational {
                Some(true) => ", rotational",
                Some(false) => ", solid-state",
                None => "",
            };
            out.push(format!(
                "ATA drive: {}, serial {}, firmware {}, {} sectors{kind}",
                a.model, a.serial, a.firmware, a.sectors
            ));
            out.push(format!(
                "Sanitize: {} (crypto scramble {}, block erase {}, overwrite {})",
                yes(a.sanitize),
                yes(a.sanitize_crypto),
                yes(a.sanitize_block),
                yes(a.sanitize_overwrite)
            ));
            let mut security = format!(
                "Security: {}, enhanced erase {}, password set {}, locked {}, frozen {}",
                yes(a.security),
                yes(a.enhanced_erase),
                yes(a.security_enabled),
                yes(a.security_locked),
                yes(a.security_frozen)
            );
            if let Some(m) = a.enhanced_erase_minutes.or(a.erase_minutes) {
                security.push_str(&format!("; erase takes about {m} min"));
            }
            out.push(security);
            out.push(format!(
                "Host protected area: supported {}, set {}; device configuration overlay: supported {}",
                yes(a.hpa),
                yes(a.hpa_enabled),
                yes(a.dco)
            ));
        }
        if let Some(h) = &self.hidden {
            let hidden = h.hidden_sectors();
            out.push(if hidden == 0 {
                "No sectors are hidden past the reported capacity.".to_owned()
            } else {
                format!(
                    "{hidden} sectors are hidden past the reported capacity (host protected area or device \
                     configuration overlay): neither the overwrite nor the operating system reaches them, \
                     and this version does not reset them."
                )
            });
        }
        if self.nvme.is_none() && self.ata.is_none() {
            out.push("Controller data: none".to_owned());
        }
        if let Some(note) = &self.note {
            out.push(format!("Note: {note}"));
        }
        out
    }
}

/// Sanitize method of an NVMe Sanitize command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Method {
    /// Changes the media encryption key: all data becomes unreadable at once.
    CryptoErase,
    /// Erases every block of the media.
    BlockErase,
}

impl fmt::Display for Method {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::CryptoErase => "crypto erase",
            Self::BlockErase => "block erase",
        })
    }
}

/// The path recommended for one drive.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case", tag = "path")]
pub enum Recommendation {
    /// An NVMe Sanitize issued by PriorityWipe (Windows data disks): a Purge technique once the Sanitize
    /// Status log reports success, for a crypto erase under [`CRYPTO_CONDITIONS`].
    NvmeSanitize {
        /// The method to use: block erase where supported, crypto erase otherwise.
        method: Method,
    },
    /// A firmware sanitize exists but this system cannot issue it: a bootable environment or the
    /// vendor's tool is needed for it; the Full overwrite is the Clear technique meanwhile.
    BootableOrVendor {
        /// What to use and why.
        reason: String,
    },
    /// The Full overwrite tier (the Clear technique) is the path.
    Overwrite {
        /// Why no firmware command is recommended.
        reason: String,
    },
}

impl Recommendation {
    /// One sentence for the user.
    #[must_use]
    pub fn text(&self) -> String {
        match self {
            Self::NvmeSanitize {
                method: Method::BlockErase,
            } => "NVMe Sanitize (block erase) through Windows: a NIST SP 800-88 Rev. 2 Purge technique once the \
                  drive's sanitize status log reports success (`prioritywipe sanitize <disk>`)."
                .to_owned(),
            Self::NvmeSanitize {
                method: Method::CryptoErase,
            } => format!(
                "NVMe Sanitize (crypto erase, the drive offers no block erase) through Windows (`prioritywipe \
                 sanitize <disk>`): {CRYPTO_CONDITIONS} (NIST SP 800-88 Rev. 2, section 3.2)."
            ),
            Self::BootableOrVendor { reason } | Self::Overwrite { reason } => reason.clone(),
        }
    }
}

/// The path for `disk` with the capabilities `caps`. Pure: no device is touched.
#[must_use]
pub fn recommend(disk: &Disk, caps: &Capabilities) -> Recommendation {
    if disk.bus == BusType::Usb {
        return Recommendation::Overwrite {
            reason: "USB bridges rarely pass firmware sanitize commands through; use the Full overwrite \
                     tier (the NIST SP 800-88 Rev. 2 Clear technique), or connect the drive directly to run a \
                     firmware sanitize."
                .to_owned(),
        };
    }
    if disk.bus == BusType::Raid {
        return Recommendation::Overwrite {
            reason: "RAID volume: firmware commands reach the controller, not the member drives. The Full \
                     overwrite tier clears the volume's logical space (the NIST SP 800-88 Rev. 2 Clear \
                     technique, for the volume only); for a Purge technique, sanitize each member drive on its \
                     own (the controller's or the drive vendor's tool, or after taking it out of the array)."
                .to_owned(),
        };
    }
    if let Some(nvme) = &caps.nvme {
        if cfg!(windows) && (nvme.sanitize_crypto || nvme.sanitize_block) {
            let method = if nvme.sanitize_block {
                Method::BlockErase
            } else {
                Method::CryptoErase
            };
            return Recommendation::NvmeSanitize { method };
        }
        if nvme.any_sanitize() || nvme.format_crypto {
            let mut reason = "The drive supports a firmware erase that this system cannot issue (an NVMe Format \
                              or Sanitize method that is not passed to a data disk here); use a bootable Linux \
                              environment (nvme-cli) or the vendor's tool for a Purge technique. The Full \
                              overwrite tier is the Clear technique and does not reach spare areas."
                .to_owned();
            if !nvme.sanitize_block && (nvme.sanitize_crypto || nvme.format_crypto) {
                reason.push_str(" Note that ");
                reason.push_str(CRYPTO_CONDITIONS);
                reason.push('.');
            }
            return Recommendation::BootableOrVendor { reason };
        }
        return Recommendation::Overwrite {
            reason: "The NVMe controller reports no sanitize or cryptographic format support; use the Full \
                     overwrite tier (the NIST SP 800-88 Rev. 2 Clear technique), which does not reach spare \
                     areas of flash."
                .to_owned(),
        };
    }
    match (disk.bus, disk.media) {
        (BusType::Nvme, _) => Recommendation::BootableOrVendor {
            reason: "The NVMe controller data could not be read here (often a RAID or vendor driver in \
                     between); use a bootable Linux environment (nvme-cli) or the vendor's tool for a \
                     Purge technique. The Full overwrite tier is the Clear technique and does not reach \
                     spare areas."
                .to_owned(),
        },
        _ if caps
            .ata
            .as_ref()
            .is_some_and(|a| a.rotational == Some(false) || disk.media == MediaType::Ssd) =>
        {
            let a = caps.ata.as_ref().expect("checked above");
            let mut reason = if a.sanitize {
                let methods: Vec<&str> = [
                    (a.sanitize_crypto, "crypto scramble"),
                    (a.sanitize_block, "block erase"),
                    (a.sanitize_overwrite, "overwrite"),
                ]
                .iter()
                .filter(|(on, _)| *on)
                .map(|(_, name)| *name)
                .collect();
                let purge = if a.sanitize_block {
                    "Its block erase is a NIST SP 800-88 Purge technique".to_owned()
                } else if a.sanitize_crypto {
                    format!("Note that {CRYPTO_CONDITIONS}")
                } else {
                    "Ask the drive's vendor whether it is a Purge technique for this drive".to_owned()
                };
                format!(
                    "SATA SSD with ATA Sanitize ({}): issue it from a bootable environment (hdparm --sanitize on \
                     a Linux boot medium; Windows passes it in WinPE only) or the vendor's tool. {purge}; the \
                     Full overwrite tier is the Clear technique and does not reach spare areas.",
                    methods.join(", ")
                )
            } else if a.security {
                format!(
                    "SATA SSD without ATA Sanitize, with Secure Erase{}: on flash, NIST SP 800-88 Rev. 1 counts \
                     Secure Erase as a Clear, not a Purge{}. Issue it from a bootable environment (hdparm on a \
                     Linux boot medium) or use the vendor's tool, and ask the vendor what the drive offers as a \
                     Purge. The Full overwrite tier is the Clear technique and does not reach spare areas.",
                    if a.enhanced_erase {
                        " and Enhanced Secure Erase"
                    } else {
                        ""
                    },
                    if a.enhanced_erase {
                        ", and advises against the Enhanced mode unless the manufacturer confirms what it does"
                    } else {
                        ""
                    }
                )
            } else {
                "SATA SSD without ATA Sanitize or Secure Erase: the Full overwrite tier is the Clear technique and \
                 does not reach spare areas; the vendor's tool may offer more."
                    .to_owned()
            };
            if a.security_frozen && a.any_erase() {
                reason.push_str(
                    " The drive is frozen now (the computer's firmware locks it at start-up): a suspend and \
                     resume, or connecting it after start-up, usually clears that.",
                );
            }
            if a.any_erase() {
                Recommendation::BootableOrVendor { reason }
            } else {
                Recommendation::Overwrite { reason }
            }
        }
        (_, MediaType::Ssd) => Recommendation::BootableOrVendor {
            reason: "SATA SSD: ATA Sanitize and Secure Erase are only available from a bootable environment \
                     (Windows allows them in WinPE only; hdparm on a Linux boot medium) or the vendor's tool. \
                     The ATA Sanitize block erase is a NIST SP 800-88 Purge technique; Secure Erase on flash is \
                     only a Clear (Rev. 1). The Full overwrite tier is the Clear technique and does not reach \
                     spare areas."
                .to_owned(),
        },
        (_, MediaType::Hdd) => Recommendation::Overwrite {
            reason: "Rotational disk: one Full overwrite pass is the NIST SP 800-88 Rev. 2 Clear technique and \
                     the practical path."
                .to_owned(),
        },
        _ => Recommendation::Overwrite {
            reason: "The media type is unknown and no firmware data is available; use the Full overwrite \
                     tier (the NIST SP 800-88 Rev. 2 Clear technique), which does not reach any spare areas of \
                     flash."
                .to_owned(),
        },
    }
}

/// Errors from the firmware path.
#[derive(Debug, thiserror::Error)]
pub enum FirmwareError {
    /// Firmware commands are not implemented on this platform.
    #[error("firmware sanitize is not implemented on this platform")]
    Unsupported,
    /// The drive does not support the requested method.
    #[error("{target} does not report support for an NVMe sanitize with {method}")]
    NotSupported {
        /// Name of the drive.
        target: String,
        /// The requested method.
        method: Method,
    },
    /// Opening or checking the drive failed.
    #[error(transparent)]
    Device(#[from] DeviceError),
    /// The operating system refused or failed the command.
    #[error("{context}: {source}")]
    Io {
        /// What was being done.
        context: String,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
}

/// The result of a firmware sanitize.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SanitizeOutcome {
    /// The method used.
    pub method: Method,
    /// The Sanitize Status log read after the command; `None` when it could not be read.
    pub log: Option<SanitizeLog>,
    /// Seconds the command took.
    pub elapsed_secs: u64,
}

impl SanitizeOutcome {
    /// True when the log reports a completed sanitize: the condition for naming the Purge technique.
    #[must_use]
    pub fn verified(&self) -> bool {
        self.log.is_some_and(|l| l.succeeded())
    }

    /// The standards label of the run.
    #[must_use]
    pub fn label(&self) -> String {
        if self.verified() {
            match self.method {
                Method::BlockErase => {
                    "Firmware sanitize (block erase): the drive reported success (NIST SP 800-88 \
                                       Rev. 2 Purge technique)"
                        .to_owned()
                }
                Method::CryptoErase => format!(
                    "Firmware sanitize (crypto erase): the drive reported success (NIST SP 800-88 Rev. 2: \
                     {CRYPTO_CONDITIONS})"
                ),
            }
        } else {
            format!(
                "Firmware sanitize ({}) not verified: the drive's sanitize status log does not report \
                 success; not a Purge",
                self.method
            )
        }
    }
}

/// Read what the drive's controller reports, without writing anything. Needs administrator rights on
/// Windows for the protocol query; without them the capabilities carry a note instead of data.
pub fn detect(disk: &Disk) -> Result<Capabilities, FirmwareError> {
    #[cfg(windows)]
    {
        Ok(win::detect(disk))
    }
    #[cfg(not(windows))]
    {
        let _ = disk;
        Ok(Capabilities {
            note: Some("firmware queries are not implemented on this platform".to_owned()),
            ..Capabilities::default()
        })
    }
}

/// Run an NVMe Sanitize with `method` on `disk`, then read the Sanitize Status log. The disk is opened
/// through the checked write path (system disk refused, identity re-checked with the operating system
/// and the drive, read-only refused, disk taken offline for the command and brought back online
/// afterwards, the partition-table area compared with `table`, the fingerprint the scan took when the
/// disk was selected). `timeout_secs` bounds the command; the caller has asked for the typed
/// confirmation before.
pub fn sanitize(
    disk: &Disk,
    method: Method,
    timeout_secs: u32,
    table: &TablePrint,
) -> Result<SanitizeOutcome, FirmwareError> {
    #[cfg(windows)]
    {
        win::sanitize(disk, method, timeout_secs, table)
    }
    #[cfg(not(windows))]
    {
        let _ = (disk, method, timeout_secs, table);
        Err(FirmwareError::Unsupported)
    }
}

/// What the drive itself reports about who it is, asked through the disk handle `h`: NVMe Identify
/// Controller for a drive on the NVMe bus, ATA IDENTIFY DEVICE otherwise (ATA pass-through needs a
/// handle with read and write access). Only the identify command is sent; `None` when the driver does
/// not pass it or the drive refuses it.
#[cfg(windows)]
pub(crate) fn drive_identity(
    h: windows_sys::Win32::Foundation::HANDLE,
    bus: BusType,
) -> Option<crate::identity::DriveIdentity> {
    win::drive_identity(h, bus)
}

/// `STORAGE_REINITIALIZE_MEDIA` for `method`: version and size 16, the timeout, and the sanitize option
/// word (method in bits 3:0: 1 block erase, 2 crypto erase).
#[must_use]
pub fn reinitialize_request(method: Method, timeout_secs: u32) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[0..4].copy_from_slice(&16u32.to_le_bytes());
    b[4..8].copy_from_slice(&16u32.to_le_bytes());
    b[8..12].copy_from_slice(&timeout_secs.to_le_bytes());
    let option: u32 = match method {
        Method::BlockErase => 1,
        Method::CryptoErase => 2,
    };
    b[12..16].copy_from_slice(&option.to_le_bytes());
    b
}

/// An `IOCTL_STORAGE_QUERY_PROPERTY` buffer for an NVMe protocol-specific query: the property query
/// header, the `STORAGE_PROTOCOL_SPECIFIC_DATA` (protocol NVMe, `data_type`, `value`, `sub_value`, the
/// data right after it, `len` bytes) and room for the data.
#[must_use]
pub fn protocol_query(property_id: i32, data_type: u32, value: u32, sub_value: u32, len: usize) -> Vec<u8> {
    const SPECIFIC: usize = 40;
    let mut b = vec![0u8; 8 + SPECIFIC + len];
    b[0..4].copy_from_slice(&property_id.to_le_bytes());
    // QueryType 0 = PropertyStandardQuery.
    let p = 8;
    b[p..p + 4].copy_from_slice(&3i32.to_le_bytes()); // ProtocolTypeNvme
    b[p + 4..p + 8].copy_from_slice(&data_type.to_le_bytes());
    b[p + 8..p + 12].copy_from_slice(&value.to_le_bytes());
    b[p + 12..p + 16].copy_from_slice(&sub_value.to_le_bytes());
    b[p + 16..p + 20].copy_from_slice(&(SPECIFIC as u32).to_le_bytes());
    b[p + 20..p + 24].copy_from_slice(&(len as u32).to_le_bytes());
    b
}

/// The data of a protocol-specific query's answer: the descriptor (version, size) is followed by the
/// `STORAGE_PROTOCOL_SPECIFIC_DATA`, whose offset and length fields locate the data relative to it.
#[must_use]
pub fn protocol_answer(b: &[u8]) -> Option<&[u8]> {
    let p = 8;
    let field = |o: usize| {
        b.get(o..o + 4)
            .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]) as usize)
    };
    let offset = field(p + 16)?;
    let len = field(p + 20)?;
    b.get(p + offset..p + offset + len)
}

#[cfg(windows)]
mod win {
    use super::{
        ata_request, dco_sectors, native_sectors, protocol_answer, protocol_query, reinitialize_request,
        AtaInfo, Capabilities, FirmwareError, HiddenArea, Method, NvmeInfo, SanitizeLog, SanitizeOutcome,
        ATA_DATA_BYTES, ATA_FLAGS_48BIT_COMMAND, ATA_FLAGS_DATA_IN, ATA_FLAGS_DRDY_REQUIRED,
        ATA_HEADER_BYTES, IDENTIFY_BYTES, SANITIZE_LOG_BYTES,
    };
    use crate::devices::{self, BusType, Disk};
    use crate::identity::{DriveIdentity, TablePrint};
    use std::ffi::c_void;
    use std::fs::File;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::ptr;
    use std::time::Instant;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
    use windows_sys::Win32::System::Ioctl::{
        NVMeDataTypeIdentify, NVMeDataTypeLogPage, StorageAdapterProtocolSpecificProperty,
        StorageDeviceProtocolSpecificProperty, IOCTL_STORAGE_QUERY_PROPERTY,
        IOCTL_STORAGE_REINITIALIZE_MEDIA,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;

    const CNS_CONTROLLER: u32 = 1;
    const LOG_SANITIZE_STATUS: u32 = 0x81;
    /// `IOCTL_ATA_PASS_THROUGH`: `CTL_CODE(IOCTL_SCSI_BASE, 0x040B, METHOD_BUFFERED, FILE_READ_ACCESS |
    /// FILE_WRITE_ACCESS)`.
    const IOCTL_ATA_PASS_THROUGH: u32 = 0x0004_D02C;
    const ATA_IDENTIFY_DEVICE: u8 = 0xEC;
    const ATA_READ_NATIVE_MAX_ADDRESS_EXT: u8 = 0x27;
    const ATA_DEVICE_CONFIGURATION: u8 = 0xB1;
    const DCO_IDENTIFY: u8 = 0xC2;
    /// Status register bit 0: the command failed.
    const ATA_STATUS_ERROR: u8 = 0x01;

    /// One ATA command through `IOCTL_ATA_PASS_THROUGH`: the data it returned and the previous and
    /// current task files, or `None` when the operating system or the drive refused it.
    fn ata(
        h: HANDLE,
        command: u8,
        features: u8,
        flags: u16,
        data_len: usize,
    ) -> Option<(Vec<u8>, [u8; 8], [u8; 8])> {
        let request = ata_request(command, features, flags, data_len);
        let mut answer = vec![0u8; request.len()];
        ioctl(h, IOCTL_ATA_PASS_THROUGH, &request, &mut answer).ok()?;
        let previous: [u8; 8] = answer[32..40].try_into().ok()?;
        let current: [u8; 8] = answer[40..48].try_into().ok()?;
        // The status register sits where the command was sent.
        if current[6] & ATA_STATUS_ERROR != 0 {
            return None;
        }
        Some((answer[ATA_HEADER_BYTES..].to_vec(), previous, current))
    }

    /// IDENTIFY DEVICE and, for a drive with the HPA or DCO feature set, the hidden-area queries. Only
    /// commands that read are sent.
    fn ata_detect(h: HANDLE) -> Option<(AtaInfo, HiddenArea)> {
        let (data, _, _) = ata(
            h,
            ATA_IDENTIFY_DEVICE,
            0,
            ATA_FLAGS_DRDY_REQUIRED | ATA_FLAGS_DATA_IN,
            ATA_DATA_BYTES,
        )?;
        let info = AtaInfo::parse(&data)?;
        let native = info
            .hpa
            .then(|| {
                ata(
                    h,
                    ATA_READ_NATIVE_MAX_ADDRESS_EXT,
                    0,
                    ATA_FLAGS_DRDY_REQUIRED | ATA_FLAGS_48BIT_COMMAND,
                    0,
                )
            })
            .flatten()
            .map(|(_, previous, current)| native_sectors(&previous, &current));
        let dco = info
            .dco
            .then(|| {
                ata(
                    h,
                    ATA_DEVICE_CONFIGURATION,
                    DCO_IDENTIFY,
                    ATA_FLAGS_DRDY_REQUIRED | ATA_FLAGS_DATA_IN,
                    ATA_DATA_BYTES,
                )
            })
            .flatten()
            .and_then(|(data, _, _)| dco_sectors(&data));
        let hidden = HiddenArea {
            reported_sectors: info.sectors,
            native_sectors: native,
            dco_sectors: dco,
        };
        Some((info, hidden))
    }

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

    /// An NVMe protocol-specific query on `h`; the answer's data.
    fn query(h: HANDLE, property: i32, data_type: i32, value: u32, len: usize) -> std::io::Result<Vec<u8>> {
        let request = protocol_query(property, data_type as u32, value, 0, len);
        let mut answer = vec![0u8; request.len()];
        ioctl(h, IOCTL_STORAGE_QUERY_PROPERTY, &request, &mut answer)?;
        protocol_answer(&answer)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| std::io::Error::other("the answer holds no protocol data"))
    }

    fn identify(h: HANDLE) -> std::io::Result<Vec<u8>> {
        query(
            h,
            StorageAdapterProtocolSpecificProperty,
            NVMeDataTypeIdentify,
            CNS_CONTROLLER,
            IDENTIFY_BYTES,
        )
    }

    /// See [`super::drive_identity`].
    pub(super) fn drive_identity(h: HANDLE, bus: BusType) -> Option<DriveIdentity> {
        if bus == BusType::Nvme {
            return identify(h).ok().and_then(|b| DriveIdentity::from_nvme(&b));
        }
        let (data, _, _) = ata(
            h,
            ATA_IDENTIFY_DEVICE,
            0,
            ATA_FLAGS_DRDY_REQUIRED | ATA_FLAGS_DATA_IN,
            ATA_DATA_BYTES,
        )?;
        DriveIdentity::from_ata(&data)
    }

    fn sanitize_log(h: HANDLE) -> Option<SanitizeLog> {
        query(
            h,
            StorageDeviceProtocolSpecificProperty,
            NVMeDataTypeLogPage,
            LOG_SANITIZE_STATUS,
            SANITIZE_LOG_BYTES,
        )
        .ok()
        .and_then(|b| SanitizeLog::parse(&b))
    }

    pub(super) fn detect(disk: &Disk) -> Capabilities {
        let path = format!("\\\\.\\PhysicalDrive{}", disk.number);
        // Read access is enough for the property queries; nothing is ever written through this handle.
        let file = match File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .access_mode(0x8000_0000) // GENERIC_READ
            .open(&path)
        {
            Ok(f) => f,
            Err(e) => {
                return Capabilities {
                    note: Some(format!(
                    "{path} could not be opened for the firmware query ({e}); on Windows run PriorityWipe as \
                         administrator"
                )),
                    ..Capabilities::default()
                }
            }
        };
        let h = file.as_raw_handle();
        if let Some(nvme) = identify(h).ok().and_then(|b| NvmeInfo::parse(&b)) {
            return Capabilities {
                nvme: Some(nvme),
                sanitize_log: sanitize_log(h),
                ..Capabilities::default()
            };
        }
        drop(file);
        // ATA pass-through needs a handle with write access, although only IDENTIFY DEVICE, READ NATIVE MAX
        // ADDRESS EXT and DEVICE CONFIGURATION IDENTIFY are sent: commands that change nothing.
        let ata = File::options()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&path)
            .ok()
            .and_then(|file| ata_detect(file.as_raw_handle()));
        match ata {
            Some((info, hidden)) => Capabilities {
                ata: Some(info),
                hidden: Some(hidden),
                ..Capabilities::default()
            },
            None => Capabilities {
                note: Some(
                    "no controller data: the drive's driver passes neither the NVMe query nor ATA commands \
                     (RAID controllers and most USB bridges do not)"
                        .to_owned(),
                ),
                ..Capabilities::default()
            },
        }
    }

    pub(super) fn sanitize(
        disk: &Disk,
        method: Method,
        timeout_secs: u32,
        table: &TablePrint,
    ) -> Result<SanitizeOutcome, FirmwareError> {
        let caps = detect(disk);
        let supported = caps.nvme.as_ref().is_some_and(|n| match method {
            Method::CryptoErase => n.sanitize_crypto,
            Method::BlockErase => n.sanitize_block,
        });
        if !supported {
            return Err(FirmwareError::NotSupported {
                target: format!("disk {}", disk.number),
                method,
            });
        }
        let writer = devices::open_physical_writer(disk, table)?;
        let h = writer.raw_handle();
        let started = Instant::now();
        ioctl(
            h,
            IOCTL_STORAGE_REINITIALIZE_MEDIA,
            &reinitialize_request(method, timeout_secs),
            &mut [],
        )
        .map_err(|source| FirmwareError::Io {
            context: format!("NVMe sanitize ({method}) of disk {}", disk.number),
            source,
        })?;
        let log = sanitize_log(h);
        let elapsed_secs = started.elapsed().as_secs();
        drop(writer);
        Ok(SanitizeOutcome {
            method,
            log,
            elapsed_secs,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk(bus: BusType, media: MediaType) -> Disk {
        Disk {
            number: 2,
            path: "\\\\.\\PhysicalDrive2".into(),
            model: "Example".into(),
            serial: "S2".into(),
            size_bytes: 1_000_000_000,
            bus,
            media,
            removable: false,
            is_system: false,
            volumes: Vec::new(),
        }
    }

    fn identify(sanicap: u32, oacs: u16, fna: u8) -> Vec<u8> {
        let mut b = vec![0u8; IDENTIFY_BYTES];
        b[4..24].copy_from_slice(b"S3EVNX0K123456      ");
        b[24..64].copy_from_slice(&{
            let mut m = [b' '; 40];
            m[..22].copy_from_slice(b"Samsung SSD 970 EVO 1T");
            m
        });
        b[64..72].copy_from_slice(b"2B2QEXE7");
        b[256..258].copy_from_slice(&oacs.to_le_bytes());
        b[328..332].copy_from_slice(&sanicap.to_le_bytes());
        b[524] = fna;
        b
    }

    fn caps(nvme: Option<NvmeInfo>) -> Capabilities {
        Capabilities {
            nvme,
            ..Capabilities::default()
        }
    }

    /// IDENTIFY DEVICE data of a SATA drive: 48-bit capacity `sectors`, word 217 `rotation`, words 59,
    /// 82, 83, 85 and 128 as given.
    fn ata_identify(
        sectors: u64,
        rotation: u16,
        w59: u16,
        w82: u16,
        w83: u16,
        w85: u16,
        w128: u16,
    ) -> Vec<u8> {
        let mut words = [0u16; 256];
        let put = |words: &mut [u16; 256], first: usize, text: &str, len: usize| {
            let mut padded = text.as_bytes().to_vec();
            padded.resize(len * 2, b' ');
            for (i, pair) in padded.chunks(2).enumerate() {
                words[first + i] = u16::from_be_bytes([pair[0], pair[1]]);
            }
        };
        put(&mut words, 10, "WD-WCC4E1234567", 10);
        put(&mut words, 23, "82.00A82", 4);
        put(&mut words, 27, "WDC WD10EZEX-08WN4A0", 20);
        words[59] = w59;
        words[82] = w82;
        words[83] = w83 | (1 << 10);
        words[85] = w85;
        words[89] = 60;
        words[90] = 70;
        words[100] = (sectors & 0xFFFF) as u16;
        words[101] = (sectors >> 16 & 0xFFFF) as u16;
        words[102] = (sectors >> 32 & 0xFFFF) as u16;
        words[128] = w128;
        words[217] = rotation;
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    #[test]
    fn ata_identify_is_parsed() {
        let b = ata_identify(1_953_525_168, 7200, 0xF000, 0x0402, 0x0800, 0x0400, 0x0029);
        let a = AtaInfo::parse(&b).expect("parses");
        assert_eq!(a.model, "WDC WD10EZEX-08WN4A0");
        assert_eq!(a.serial, "WD-WCC4E1234567");
        assert_eq!(a.firmware, "82.00A82");
        assert_eq!(a.sectors, 1_953_525_168);
        assert_eq!(a.rotational, Some(true));
        assert!(a.sanitize && a.sanitize_crypto && a.sanitize_overwrite && a.sanitize_block);
        assert!(a.security && a.security_frozen && a.enhanced_erase && !a.security_locked);
        assert_eq!(
            (a.erase_minutes, a.enhanced_erase_minutes),
            (Some(120), Some(140))
        );
        assert!(a.hpa && a.hpa_enabled && a.dco);
        let ssd = AtaInfo::parse(&ata_identify(1000, 1, 0, 0, 0, 0, 0)).expect("parses");
        assert_eq!(ssd.rotational, Some(false));
        assert!(!ssd.any_erase());
        assert!(AtaInfo::parse(&[0u8; 512]).is_none());
        assert!(AtaInfo::parse(&[1u8; 100]).is_none());
        let mut atapi = ata_identify(1000, 1, 0, 0, 0, 0, 0);
        atapi[1] = 0x85;
        assert!(AtaInfo::parse(&atapi).is_none());
    }

    #[test]
    fn hidden_areas_and_ata_requests() {
        let mut dco = vec![0u8; 512];
        dco[6..14].copy_from_slice(&1_953_525_167u64.to_le_bytes());
        assert_eq!(dco_sectors(&dco), Some(1_953_525_168));
        assert_eq!(dco_sectors(&[0u8; 512]), None);
        // Max address 0x0000_7470_C0AF: low 24 bits in the current task file, high 24 in the previous.
        let current = [0, 0, 0xAF, 0xC0, 0x70, 0x40, 0, 0];
        let previous = [0, 0, 0x74, 0, 0, 0, 0, 0];
        assert_eq!(native_sectors(&previous, &current), 0x7470_C0B0);
        let h = HiddenArea {
            reported_sectors: 1_000_000,
            native_sectors: Some(1_000_000),
            dco_sectors: Some(1_200_000),
        };
        assert_eq!(h.hidden_sectors(), 200_000);
        assert_eq!(
            HiddenArea {
                native_sectors: None,
                dco_sectors: None,
                ..h
            }
            .hidden_sectors(),
            0
        );
        let r = ata_request(
            0xEC,
            0,
            ATA_FLAGS_DRDY_REQUIRED | ATA_FLAGS_DATA_IN,
            ATA_DATA_BYTES,
        );
        assert_eq!(r.len(), ATA_HEADER_BYTES + 512);
        assert_eq!(u16::from_le_bytes([r[0], r[1]]), 48);
        assert_eq!(u16::from_le_bytes([r[2], r[3]]), 0x03);
        assert_eq!(u32::from_le_bytes([r[8], r[9], r[10], r[11]]), 512);
        assert_eq!(u64::from_le_bytes(r[24..32].try_into().expect("8 bytes")), 48);
        assert_eq!((r[45], r[46]), (0x40, 0xEC));
        let native = ata_request(0x27, 0, ATA_FLAGS_DRDY_REQUIRED | ATA_FLAGS_48BIT_COMMAND, 0);
        assert_eq!(native.len(), 48);
        assert_eq!(u64::from_le_bytes(native[24..32].try_into().expect("8 bytes")), 0);
        let dco_identify = ata_request(0xB1, 0xC2, ATA_FLAGS_DRDY_REQUIRED | ATA_FLAGS_DATA_IN, 512);
        assert_eq!((dco_identify[40], dco_identify[46]), (0xC2, 0xB1));
    }

    #[test]
    fn sata_ssds_get_their_firmware_erase() {
        let ssd = disk(BusType::Sata, MediaType::Ssd);
        let a = AtaInfo::parse(&ata_identify(1000, 1, 0x3000, 0x0002, 0, 0, 0x0029)).expect("parses");
        let rec = recommend(
            &ssd,
            &Capabilities {
                ata: Some(a.clone()),
                ..Capabilities::default()
            },
        );
        let Recommendation::BootableOrVendor { reason } = &rec else {
            panic!("{rec:?}")
        };
        assert!(reason.contains("ATA Sanitize (crypto scramble)"), "{reason}");
        assert!(reason.contains(CRYPTO_CONDITIONS), "{reason}");
        // Secure Erase on flash is a Clear, never the Purge (NIST SP 800-88 Rev. 1, Table A-8).
        for enhanced_erase in [false, true] {
            let secure_erase = AtaInfo {
                sanitize: false,
                sanitize_crypto: false,
                sanitize_block: false,
                sanitize_overwrite: false,
                security: true,
                enhanced_erase,
                ..a.clone()
            };
            let text = recommend(
                &ssd,
                &Capabilities {
                    ata: Some(secure_erase),
                    ..Capabilities::default()
                },
            )
            .text();
            assert!(text.contains("as a Clear, not a Purge"), "{text}");
            assert_eq!(text.contains("advises against the Enhanced mode"), enhanced_erase);
        }
        let block = recommend(
            &ssd,
            &Capabilities {
                ata: Some(AtaInfo {
                    sanitize_block: true,
                    ..a.clone()
                }),
                ..Capabilities::default()
            },
        )
        .text();
        assert!(
            block.contains("block erase is a NIST SP 800-88 Purge technique"),
            "{block}"
        );
        assert!(!block.contains("crypto erase counts"), "{block}");
        assert!(reason.contains("frozen"), "{reason}");
        let plain = AtaInfo::parse(&ata_identify(1000, 1, 0, 0, 0, 0, 0)).expect("parses");
        assert!(matches!(
            recommend(
                &ssd,
                &Capabilities {
                    ata: Some(plain),
                    ..Capabilities::default()
                }
            ),
            Recommendation::Overwrite { .. }
        ));
        let lines = Capabilities {
            ata: Some(a),
            hidden: Some(HiddenArea {
                reported_sectors: 1000,
                native_sectors: Some(1100),
                dco_sectors: None,
            }),
            ..Capabilities::default()
        }
        .lines();
        assert!(
            lines[0].starts_with("ATA drive: WDC WD10EZEX-08WN4A0"),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|l| l.starts_with("100 sectors are hidden")),
            "{lines:?}"
        );
    }

    #[test]
    fn identify_controller_is_parsed() {
        let n = NvmeInfo::parse(&identify(0b011, 0b10, 0b100)).expect("parses");
        assert_eq!(n.model, "Samsung SSD 970 EVO 1T");
        assert_eq!(n.serial, "S3EVNX0K123456");
        assert_eq!(n.firmware, "2B2QEXE7");
        assert!(n.sanitize_crypto && n.sanitize_block && !n.sanitize_overwrite);
        assert!(n.format && n.format_crypto && n.any_sanitize());
        assert!(NvmeInfo::parse(&[0u8; 100]).is_none());
        let none = NvmeInfo::parse(&identify(0, 0, 0)).expect("parses");
        assert!(!none.any_sanitize() && !none.format && !none.format_crypto);
    }

    #[test]
    fn sanitize_log_states_are_parsed() {
        let log = |sprog: u16, sstat: u16| {
            let mut b = [0u8; SANITIZE_LOG_BYTES];
            b[0..2].copy_from_slice(&sprog.to_le_bytes());
            b[2..4].copy_from_slice(&sstat.to_le_bytes());
            SanitizeLog::parse(&b).expect("parses")
        };
        assert_eq!(log(0xFFFF, 0).state, SanitizeState::Never);
        let done = log(0xFFFF, 1 | (1 << 3));
        assert_eq!(
            (done.state, done.passes, done.progress),
            (SanitizeState::Completed, 1, 0xFFFF)
        );
        assert!(done.succeeded());
        assert_eq!(log(0x8000, 2).state, SanitizeState::InProgress);
        assert!(!log(0, 3).succeeded());
        assert!(log(0, 4).succeeded());
        assert_eq!(log(0, 7).state, SanitizeState::Unknown);
        assert!(SanitizeLog::parse(&[0, 0]).is_none());
    }

    #[test]
    fn recommendations_follow_bus_media_and_capabilities() {
        let nvme = |sanicap, fna| NvmeInfo::parse(&identify(sanicap, 0b10, fna));
        let usb = recommend(&disk(BusType::Usb, MediaType::Ssd), &caps(nvme(1, 0)));
        assert!(matches!(usb, Recommendation::Overwrite { .. }), "{usb:?}");
        let raid = recommend(&disk(BusType::Raid, MediaType::Ssd), &caps(None));
        assert!(raid.text().starts_with("RAID volume"), "{}", raid.text());
        let crypto = recommend(&disk(BusType::Nvme, MediaType::Ssd), &caps(nvme(0b001, 0)));
        let block = recommend(&disk(BusType::Nvme, MediaType::Ssd), &caps(nvme(0b010, 0)));
        let both = recommend(&disk(BusType::Nvme, MediaType::Ssd), &caps(nvme(0b011, 0)));
        // Everywhere: a crypto erase is never recommended without its conditions, a block erase without them.
        assert!(crypto.text().contains(CRYPTO_CONDITIONS), "{}", crypto.text());
        assert!(!block.text().contains("crypto erase counts"), "{}", block.text());
        assert_eq!(both, block, "the block erase comes first");
        if cfg!(windows) {
            assert_eq!(
                crypto,
                Recommendation::NvmeSanitize {
                    method: Method::CryptoErase
                }
            );
            assert_eq!(
                block,
                Recommendation::NvmeSanitize {
                    method: Method::BlockErase
                }
            );
            assert!(block.text().contains("Purge technique"));
        } else {
            assert!(matches!(crypto, Recommendation::BootableOrVendor { .. }));
        }
        let format_only = recommend(&disk(BusType::Nvme, MediaType::Ssd), &caps(nvme(0b100, 0b100)));
        assert!(
            matches!(format_only, Recommendation::BootableOrVendor { .. }),
            "{format_only:?}"
        );
        assert!(
            format_only.text().contains(CRYPTO_CONDITIONS),
            "{}",
            format_only.text()
        );
        let bare = recommend(&disk(BusType::Nvme, MediaType::Ssd), &caps(nvme(0, 0)));
        assert!(matches!(bare, Recommendation::Overwrite { .. }), "{bare:?}");
        let hidden = recommend(&disk(BusType::Nvme, MediaType::Ssd), &caps(None));
        assert!(
            matches!(hidden, Recommendation::BootableOrVendor { .. }),
            "{hidden:?}"
        );
        let sata_ssd = recommend(&disk(BusType::Sata, MediaType::Ssd), &caps(None));
        assert!(sata_ssd.text().contains("WinPE"), "{}", sata_ssd.text());
        assert!(
            sata_ssd.text().contains("Secure Erase on flash is only a Clear"),
            "{}",
            sata_ssd.text()
        );
        let hdd = recommend(&disk(BusType::Sata, MediaType::Hdd), &caps(None));
        assert!(matches!(hdd, Recommendation::Overwrite { .. }) && hdd.text().contains("Clear"));
        let json = serde_json::to_string(&crypto).expect("json");
        assert!(json.contains("\"path\":"), "{json}");
    }

    #[test]
    fn request_buffers_have_the_documented_layout() {
        let r = reinitialize_request(Method::CryptoErase, 600);
        assert_eq!(&r[0..4], &16u32.to_le_bytes());
        assert_eq!(&r[4..8], &16u32.to_le_bytes());
        assert_eq!(&r[8..12], &600u32.to_le_bytes());
        assert_eq!(&r[12..16], &2u32.to_le_bytes());
        assert_eq!(
            &reinitialize_request(Method::BlockErase, 1)[12..16],
            &1u32.to_le_bytes()
        );

        let q = protocol_query(49, 1, 1, 0, 4096);
        assert_eq!(q.len(), 8 + 40 + 4096);
        assert_eq!(&q[0..4], &49i32.to_le_bytes());
        assert_eq!(&q[4..8], &0u32.to_le_bytes());
        assert_eq!(&q[8..12], &3i32.to_le_bytes());
        assert_eq!(&q[24..28], &40u32.to_le_bytes());
        assert_eq!(&q[28..32], &4096u32.to_le_bytes());
        let mut answer = q.clone();
        answer[48] = 0xAB;
        let data = protocol_answer(&answer).expect("data");
        assert_eq!((data.len(), data[0]), (4096, 0xAB));
        assert!(protocol_answer(&answer[..100]).is_none());
    }

    #[test]
    fn outcome_labels_are_honest() {
        let log = |state| SanitizeLog {
            progress: 0xFFFF,
            state,
            passes: 0,
        };
        let ok = SanitizeOutcome {
            method: Method::BlockErase,
            log: Some(log(SanitizeState::Completed)),
            elapsed_secs: 3,
        };
        assert!(ok.verified() && ok.label().ends_with("(NIST SP 800-88 Rev. 2 Purge technique)"));
        let crypto = SanitizeOutcome {
            method: Method::CryptoErase,
            ..ok.clone()
        };
        assert!(crypto.verified() && crypto.label().contains(CRYPTO_CONDITIONS));
        let failed = SanitizeOutcome {
            log: Some(log(SanitizeState::Failed)),
            ..ok.clone()
        };
        assert!(!failed.verified() && failed.label().contains("not a Purge"));
        let unread = SanitizeOutcome { log: None, ..ok };
        assert!(!unread.verified() && unread.label().contains("not a Purge"));
    }
}
