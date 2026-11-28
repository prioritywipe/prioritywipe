//! Fills in a temporary folder, every one bounded by a byte limit or by a simulated free-space count, so
//! no test fills the volume it runs on; the full volume is tested on loop devices
//! (`scripts/verify-online.sh`).

use super::*;
#[cfg(any(windows, target_os = "linux"))]
use std::cell::Cell;

const MIB: u64 = 1 << 20;

/// A fresh temporary folder standing in for a volume's root.
struct Root(PathBuf);

impl Root {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("prioritywipe-fill-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temporary root");
        Self(path)
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn request(limit: Option<u64>) -> FillRequest {
    FillRequest {
        file_bytes: MIB,
        chunk_bytes: 256 << 10,
        limit_bytes: limit,
        progress_interval: Duration::ZERO,
        ..FillRequest::new(None)
    }
}

/// Bytes of the fill files in the fill folder under `root`.
fn on_disk(root: &Path) -> u64 {
    fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(FOLDER_PREFIX))
        .flat_map(|e| fs::read_dir(e.path()).into_iter().flatten().flatten())
        .filter(|e| e.file_name().to_string_lossy().starts_with("fill-"))
        // The file itself: a directory listing can show an older size for a file still open.
        .map(|e| fs::metadata(e.path()).map_or(0, |m| m.len()))
        .sum()
}

// The free space of a folder is queried on Windows and Linux only (`free_bytes`).
#[cfg(any(windows, target_os = "linux"))]
#[test]
fn a_limited_fill_writes_files_of_zeros_and_deletes_them() {
    let root = Root::new("limit");
    let mut seen = 0u64;
    let mut zeros = true;
    let outcome = fill(&root.0, &request(Some(3 * MIB)), &mut |p| {
        seen = seen.max(on_disk(&root.0));
        assert!(p.bytes_written <= p.target_bytes);
        // Every fill file holds zeros only.
        for folder in leftovers(&root.0) {
            for e in fs::read_dir(folder).expect("folder").flatten() {
                if e.file_name().to_string_lossy().starts_with("fill-") {
                    zeros &= fs::read(e.path()).expect("file").iter().all(|&b| b == 0);
                }
            }
        }
        Control::Continue
    })
    .expect("fill");
    assert_eq!(
        (outcome.bytes_written, outcome.files, outcome.stop),
        (3 * MIB, 3, FillStop::Limit)
    );
    assert_eq!(outcome.target_bytes, 3 * MIB);
    assert!(outcome.free_before > 3 * MIB);
    assert!(seen >= 2 * MIB && zeros);
    assert_eq!(outcome.remove_error, None);
    assert!(!outcome.folder.exists());
    assert!(leftovers(&root.0).is_empty());
}

#[test]
fn the_fill_stops_at_the_reserve_and_when_something_else_takes_the_space() {
    let root = Root::new("reserve");
    // A volume with 10 MiB free and a reserve of 8 MiB: 2 MiB are filled.
    let mut free = || -> io::Result<u64> { Ok(10 * MIB - on_disk(&root.0)) };
    let req = FillRequest {
        reserve_bytes: 8 * MIB,
        ..request(None)
    };
    let outcome = fill_with(&root.0, &req, 4096, &mut free, &mut |_| Control::Continue).expect("fill");
    assert_eq!(
        (outcome.bytes_written, outcome.stop),
        (2 * MIB, FillStop::Reserve)
    );

    // Something else writes as much as the fill does: the free space reaches the reserve of 6 MiB after
    // 2 MiB, which the query every 512 KiB notices.
    let mut free = || -> io::Result<u64> { Ok(10 * MIB - 2 * on_disk(&root.0)) };
    let req = FillRequest {
        reserve_bytes: 6 * MIB,
        ..request(None)
    };
    let outcome = fill_with(&root.0, &req, 4096, &mut free, &mut |_| Control::Continue).expect("fill");
    assert_eq!(
        (outcome.bytes_written, outcome.stop),
        (2 * MIB, FillStop::Reserve)
    );
    assert_eq!(outcome.target_bytes, 4 * MIB);
    assert!(leftovers(&root.0).is_empty());
}

// The free space of a folder is queried on Windows and Linux only (`free_bytes`).
#[cfg(any(windows, target_os = "linux"))]
#[test]
fn the_deadline_and_the_callback_stop_the_fill_and_the_folder_still_goes() {
    let root = Root::new("stop");
    let req = FillRequest {
        budget: Some(Duration::ZERO),
        ..request(Some(MIB))
    };
    let outcome = fill(&root.0, &req, &mut |_| Control::Continue).expect("fill");
    assert_eq!((outcome.bytes_written, outcome.stop), (0, FillStop::Budget));
    let calls = Cell::new(0);
    let outcome = fill(&root.0, &request(Some(4 * MIB)), &mut |_| {
        calls.set(calls.get() + 1);
        if calls.get() == 2 {
            Control::Stop
        } else {
            Control::Continue
        }
    })
    .expect("fill");
    assert_eq!(
        (outcome.bytes_written, outcome.stop),
        (512 << 10, FillStop::Cancelled)
    );
    assert!(leftovers(&root.0).is_empty() && !outcome.folder.exists());
}

#[test]
fn a_failed_query_is_an_error_and_leaves_nothing_behind() {
    let root = Root::new("error");
    let mut calls = 0;
    let mut free = || {
        calls += 1;
        if calls == 1 {
            Ok(100 * MIB)
        } else {
            Err(io::Error::other("gone"))
        }
    };
    // A reserve, so that the free space is asked again (and a limit, so that nothing could fill the real
    // volume if it were not).
    let req = FillRequest {
        reserve_bytes: MIB,
        ..request(Some(8 * MIB))
    };
    let err = fill_with(&root.0, &req, 4096, &mut free, &mut |_| Control::Continue).expect_err("fails");
    assert_eq!(err.context, "the free space");
    assert!(leftovers(&root.0).is_empty());
    assert!(fs::read_dir(&root.0).expect("root").next().is_none());
}

#[test]
fn leftovers_are_found_by_their_marker_only() {
    let root = Root::new("leftovers");
    let ours = root.0.join(format!("{FOLDER_PREFIX}1-2"));
    let unmarked = root.0.join(format!("{FOLDER_PREFIX}3-4"));
    let other = root.0.join("Photos");
    for dir in [&ours, &unmarked, &other] {
        fs::create_dir(dir).expect("folder");
        fs::write(dir.join("fill-000000.bin"), [0u8; 16]).expect("file");
    }
    fs::write(ours.join(MARKER), MARKER_TEXT).expect("marker");
    assert_eq!(leftovers(&root.0), vec![ours.clone()]);
    assert_eq!(remove_leftovers(&root.0).expect("removed"), 1);
    assert!(!ours.exists() && unmarked.exists() && other.exists());
}

// The free space of a folder is queried on Windows and Linux only (`free_bytes`).
#[cfg(any(windows, target_os = "linux"))]
#[test]
fn the_free_space_and_the_cluster_size_of_a_folder_can_be_queried() {
    let root = Root::new("query");
    assert!(free_bytes(&root.0).expect("free space") > 0);
    let unit = cluster_bytes(&root.0).expect("cluster size");
    assert!(unit >= 512 && unit.is_power_of_two(), "{unit}");
}

#[test]
fn the_volume_of_the_running_system_is_recognized() {
    let system = if cfg!(windows) {
        PathBuf::from(std::env::var_os("SystemRoot").expect("SystemRoot"))
    } else {
        PathBuf::from("/")
    };
    assert!(is_system_volume(&system));
    assert!(!is_system_volume(Path::new("/no/such/folder/anywhere")));
}

/// Files of the MFT takeover in the fill folder under `root`.
fn taken(root: &Path) -> u64 {
    leftovers(root)
        .iter()
        .flat_map(|folder| fs::read_dir(folder.join("mft")).into_iter().flatten().flatten())
        .map(|dir| fs::read_dir(dir.path()).map_or(0, |files| files.count() as u64))
        .sum()
}

#[test]
fn the_mft_takeover_goes_on_until_the_mft_grows() {
    let root = Root::new("takeover");
    // The first 600 small files reuse free records (their directory entries take 100 bytes each); every
    // file after them makes the MFT grow by a record of 1 KiB.
    let mut free = || -> io::Result<u64> {
        let n = taken(&root.0);
        let records = n.min(600) * 100 + n.saturating_sub(600) * 1024;
        Ok(100 * MIB - records - on_disk(&root.0))
    };
    let req = FillRequest {
        takeover: true,
        reserve_bytes: MIB,
        ..request(Some(MIB))
    };
    let outcome = fill_with(&root.0, &req, 4096, &mut free, &mut |_| Control::Continue).expect("fill");
    // Batches of 256: the third (files 513 to 768) takes 88 reused and 168 new records, more than half a
    // record per file.
    assert_eq!((outcome.takeover_files, outcome.takeover_complete), (768, true));
    assert_eq!((outcome.bytes_written, outcome.stop), (MIB, FillStop::Limit));
    assert!(leftovers(&root.0).is_empty());
    let mut report = Report::new(
        crate::report::RunKind::FreeSpace,
        crate::devices::Disk {
            number: 0,
            path: "memory".into(),
            model: "Mounted volume".into(),
            serial: String::new(),
            size_bytes: 0,
            bus: crate::devices::BusType::Other,
            media: crate::devices::MediaType::Unknown,
            removable: false,
            is_system: false,
            volumes: Vec::new(),
        },
    );
    outcome.record_in(&mut report, false, MIB);
    let online = report.online.as_ref().expect("online record");
    assert_eq!(
        (online.mft_takeover_files, online.mft_takeover_complete),
        (768, true)
    );
    assert!(report
        .notes
        .iter()
        .any(|n| n.starts_with("MFT takeover: 768 small files")));
    assert!(report
        .label
        .starts_with("Time-budgeted online free-space overwrite"));
    assert!(is_ntfs("NTFS") && is_ntfs("fuseblk") && !is_ntfs("ext4"));
}
