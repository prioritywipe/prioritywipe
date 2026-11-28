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
