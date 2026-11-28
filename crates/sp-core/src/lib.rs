//! SupperPupper engine: the library behind PriorityWipe, a media-sanitization utility for the owner's own
//! drives (NIST SP 800-88 / IEEE 2883 practice).
//!
//! The engine is a pipeline of modules: [`devices`] finds disks and applies the safety rules, [`block`]
//! is the storage interface every other module reads and writes through (RAM disk and image file for
//! development and tests, physical disks for real runs), [`identity`] checks that the disk about to be
//! written is the drive the user confirmed, [`bench`] measures a device, [`fs`] reads
//! partition and filesystem layouts (read-only), [`plan`] turns a time budget into an ordered work list,
//! [`write`] executes it in the priority order of [`filetype`], [`firmware`] drives SSD/NVMe sanitize commands and [`report`] records what was
//! done. Implemented so far: `devices`, `block`, the read-only `bench`, the read-only `fs` scan, `plan`
//! (the work list built from the scan and the benchmark, plus the quick display-only estimate),
//! `report` (JSON and text records of a run), `write` (the executor of a plan on a block device, which
//! records its phases for the report) and `firmware` (NVMe capability detection, the recommended
//! sanitize path, and the NVMe Sanitize on Windows with its status-log check).

pub mod bench;
pub mod block;
pub mod devices;
mod extent;
pub mod filetype;
pub mod fill;
pub mod firmware;
pub mod freespace;
pub mod fs;
pub mod identity;
pub mod plan;
pub mod report;
pub mod write;

/// Engine version, embedded in every report.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Product name used in reports and user-facing text.
pub const PRODUCT_NAME: &str = "PriorityWipe";

/// Copyright, licence and warranty notice, as `--version` prints it after the version (the GNU format) and
/// the About section of the window shows it.
pub const LICENSE_NOTICE: &str = "Copyright (C) 2026 Aleksandr Reznik
License GPL-3.0-or-later: GNU GPL version 3 or later <https://www.gnu.org/licenses/gpl.html>.
This is free software: you are free to change and redistribute it.
There is NO WARRANTY, to the extent permitted by law.";

/// Shown with every confirmation before a write (the README's Disclaimer says more).
pub const CONFIRM_NOTE: &str = "Check the disk and your backups: PriorityWipe cannot undo this.";

/// The last line of every report: what it is and what it is not.
pub const REPORT_NOTICE: &str = "This report is an unsigned record of what PriorityWipe did. It is not a \
                                 certificate of erasure or of compliance with any standard.";
