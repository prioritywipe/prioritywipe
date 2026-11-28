//! The capacity probe for removable flash. A stick with counterfeit capacity reports more bytes than its
//! flash holds and maps the addresses past its real size onto lower ones, usually by ignoring the high
//! address bits: a write there lands on data lower down, and an overwrite of all free space would destroy
//! the files it is meant to keep. Other such devices drop those writes or fail them.
//!
//! The probe writes a marker into a low free sector `L` and one into `L + 2^k` for every power of two
//! from 1 MiB up to the volume's size where both sectors are free, flushes and reads every marker back.
//! A device that wraps at a power of two puts the marker of `L + 2^k` onto `L`, a sector the probe
//! saved, so no file is touched; one that drops or fails the writes does not give its markers back.
//! Either way the saved bytes are written back and the run is refused. When every marker reads back, the
//! marker sectors are overwritten with zeros, as the rest of the free space will be.

use crate::block::BlockDevice;
use crate::extent::covers;
use crate::fs::Extent;

/// Smallest distance between the two sectors of a pair.
const MIN_SPAN: u64 = 1 << 20;
/// Low free sectors tried as the first sector of a pair.
const BASES: usize = 64;
/// What every marker starts with.
const TAG: &[u8; 27] = b"PriorityWipe capacity probe";

/// What the probe found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Probe {
    /// Every marker read back; the sectors it wrote and then overwrote with zeros, in offset order.
    Passed(Vec<Extent>),
    /// A marker did not read back or a sector could not be read or written; the saved bytes were written
    /// back. The text says where and what.
    Failed(String),
}

/// The marker for the sector at `offset`: the tag, `nonce`, the offset, repeated over the sector.
fn marker(offset: u64, nonce: u64, sector: usize) -> Vec<u8> {
    let mut one = TAG.to_vec();
    one.extend_from_slice(&nonce.to_le_bytes());
    one.extend_from_slice(&offset.to_le_bytes());
    one.iter().copied().cycle().take(sector).collect()
}

/// The sectors to probe: pairs of a low free sector and the free sector a power of two above it, every
/// sector once, the low ones first. `free` is sorted and disjoint; `step` is the distance between the
/// low sectors tried (a cluster).
pub(crate) fn positions(free: &[Extent], size: u64, sector: u64, step: u64) -> Vec<u64> {
    let step = step.max(sector);
    let bases: Vec<u64> = free
        .iter()
        .flat_map(|e| {
            let first = e.offset.div_ceil(sector) * sector;
            (first..e.offset + e.len)
                .step_by(step as usize)
                .filter(move |&o| o + sector <= e.offset + e.len)
        })
        .take(BASES)
        .collect();
    let (mut low, mut high) = (Vec::new(), Vec::new());
    let mut span = MIN_SPAN;
    while bases.first().is_some_and(|&b| b + span + sector <= size) {
        if let Some(&base) = bases.iter().find(|&&b| covers(free, b + span, sector)) {
            low.push(base);
            high.push(base + span);
        }
        span *= 2;
    }
    low.sort_unstable();
    low.dedup();
    high.retain(|h| !low.contains(h));
    high.sort_unstable();
    high.dedup();
    low.extend(high);
    low
}

/// Probe `device` at `positions` (from [`positions`]) with markers that carry `nonce`.
pub(crate) fn run(device: &mut dyn BlockDevice, positions: &[u64], nonce: u64) -> Probe {
    let sector = device.sector_bytes().max(1) as usize;
    let mut saved = Vec::with_capacity(positions.len());
    for &at in positions {
        let mut buf = vec![0u8; sector];
        if let Err(e) = device.read_at(at, &mut buf) {
            return Probe::Failed(format!("the sector at byte {at} could not be read ({e})"));
        }
        saved.push(buf);
    }
    let failure = write_and_read_back(device, positions, nonce, sector);
    match failure {
        None => {
            let zeros = vec![0u8; sector];
            for &at in positions {
                if let Err(e) = device.write_at(at, &zeros) {
                    return Probe::Failed(format!("the sector at byte {at} could not be written ({e})"));
                }
            }
            if let Err(e) = device.flush() {
                return Probe::Failed(format!("the device could not be flushed ({e})"));
            }
            Probe::Passed(
                positions
                    .iter()
                    .map(|&offset| Extent {
                        offset,
                        len: sector as u64,
                    })
                    .collect(),
            )
        }
        Some((written, why)) => {
            // The high sectors first: on a device that wraps, the low ones are written last and win.
            for (&at, old) in positions[..written].iter().zip(&saved).rev() {
                let _ = device.write_at(at, old);
            }
            let _ = device.flush();
            Probe::Failed(why)
        }
    }
}

/// Write the markers, flush and read them back, the last first. `None` when every marker read back;
/// otherwise how many markers were written and what went wrong.
fn write_and_read_back(
    device: &mut dyn BlockDevice,
    positions: &[u64],
    nonce: u64,
    sector: usize,
) -> Option<(usize, String)> {
    for (i, &at) in positions.iter().enumerate() {
        if let Err(e) = device.write_at(at, &marker(at, nonce, sector)) {
            return Some((i, format!("the sector at byte {at} could not be written ({e})")));
        }
    }
    if let Err(e) = device.flush() {
        return Some((positions.len(), format!("the device could not be flushed ({e})")));
    }
    let mut buf = vec![0u8; sector];
    for &at in positions.iter().rev() {
        let why = match device.read_at(at, &mut buf) {
            Err(e) => format!("the marker written at byte {at} could not be read back ({e})"),
            Ok(()) if buf == marker(at, nonce, sector) => continue,
            Ok(()) if buf.starts_with(TAG) => {
                // The offset follows the tag and the nonce.
                let from = TAG.len() + 8;
                let other = u64::from_le_bytes(buf[from..from + 8].try_into().unwrap_or_default());
                format!("the sector at byte {at} holds the marker written at byte {other}")
            }
            Ok(()) => format!("the marker written at byte {at} did not read back"),
        };
        return Some((positions.len(), why));
    }
    None
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::block::{BlockError, Identity, MemDisk};

    const MIB: u64 = 1 << 20;

    /// A stick with counterfeit capacity: it reports `size` bytes but holds only `real.size_bytes()`.
    /// Past that, with `wrap` it ignores the high address bits; without, it drops writes and reads zeros.
    pub(crate) struct Counterfeit {
        pub(crate) real: MemDisk,
        pub(crate) size: u64,
        pub(crate) wrap: bool,
    }

    impl Counterfeit {
        fn real_offset(&self, offset: u64) -> Option<u64> {
            let real = self.real.size_bytes();
            match (offset < real, self.wrap) {
                (true, _) => Some(offset),
                (false, true) => Some(offset % real),
                (false, false) => None,
            }
        }
    }

    impl BlockDevice for Counterfeit {
        fn size_bytes(&self) -> u64 {
            self.size
        }

        fn sector_bytes(&self) -> u32 {
            self.real.sector_bytes()
        }

        fn identity(&self) -> Identity {
            Identity {
                size_bytes: self.size,
                ..self.real.identity()
            }
        }

        // Sector by sector, as the stick's controller maps them.
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockError> {
            let sector = self.sector_bytes() as usize;
            for (i, part) in buf.chunks_mut(sector).enumerate() {
                match self.real_offset(offset + (i * sector) as u64) {
                    Some(at) => self.real.read_at(at, part)?,
                    None => part.fill(0),
                }
            }
            Ok(())
        }

        fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), BlockError> {
            let sector = self.sector_bytes() as usize;
            for (i, part) in buf.chunks(sector).enumerate() {
                if let Some(at) = self.real_offset(offset + (i * sector) as u64) {
                    self.real.write_at(at, part)?;
                }
            }
            Ok(())
        }

        fn flush(&mut self) -> Result<(), BlockError> {
            self.real.flush()
        }
    }

    fn extent(offset: u64, len: u64) -> Extent {
        Extent { offset, len }
    }

    /// A RAM disk whose every byte is its offset's low byte, so a restored sector is told from a zeroed one.
    fn patterned(size: u64) -> MemDisk {
        let mut disk = MemDisk::new(size, 512).expect("disk");
        let bytes: Vec<u8> = (0..size).map(|i| i as u8 ^ (i >> 9) as u8).collect();
        disk.write_at(0, &bytes).expect("fill");
        disk
    }

    #[test]
    fn pairs_are_a_low_free_sector_and_one_a_power_of_two_above_it() {
        let free = [extent(0, 64 * MIB)];
        assert_eq!(
            positions(&free, 64 * MIB, 512, 4096),
            [0, MIB, 2 * MIB, 4 * MIB, 8 * MIB, 16 * MIB, 32 * MIB]
        );
        // The first free sectors have no free partner 1 MiB up; a later one has.
        let free = [extent(8192, 8192), extent(3 * MIB, 61 * MIB)];
        assert_eq!(
            positions(&free, 64 * MIB, 512, 4096),
            [
                8192,
                3 * MIB,
                4 * MIB,
                4 * MIB + 8192,
                5 * MIB,
                8 * MIB + 8192,
                16 * MIB + 8192,
                32 * MIB + 8192
            ]
        );
        // Too small a volume for a pair.
        assert!(positions(&[extent(0, MIB)], MIB, 512, 4096).is_empty());
    }

    #[test]
    fn a_device_that_keeps_every_marker_passes_and_the_markers_are_zeroed() {
        let mut disk = patterned(16 * MIB);
        let before = disk.contents().to_vec();
        let at = positions(&[extent(0, 16 * MIB)], 16 * MIB, 512, 4096);
        assert_eq!(at, [0, MIB, 2 * MIB, 4 * MIB, 8 * MIB]);
        let Probe::Passed(sectors) = run(&mut disk, &at, 7) else {
            panic!("the probe failed");
        };
        assert_eq!(sectors, at.iter().map(|&o| extent(o, 512)).collect::<Vec<_>>());
        for (i, (x, y)) in before.iter().zip(disk.contents()).enumerate() {
            let in_marker = at.iter().any(|&o| (o..o + 512).contains(&(i as u64)));
            assert_eq!(*y, if in_marker { 0 } else { *x }, "byte {i}");
        }
    }

    #[test]
    fn a_stick_with_counterfeit_capacity_fails_and_gets_its_bytes_back() {
        for wrap in [true, false] {
            let mut stick = Counterfeit {
                real: patterned(4 * MIB),
                size: 16 * MIB,
                wrap,
            };
            let before = stick.real.contents().to_vec();
            let at = positions(&[extent(0, 16 * MIB)], 16 * MIB, 512, 4096);
            let Probe::Failed(why) = run(&mut stick, &at, 7) else {
                panic!("the probe passed (wrap {wrap})");
            };
            let expected = if wrap {
                "the sector at byte 4194304 holds the marker written at byte 8388608"
            } else {
                "the marker written at byte 8388608 did not read back"
            };
            assert_eq!(why, expected);
            assert_eq!(stick.real.contents(), before.as_slice(), "wrap {wrap}");
        }
    }
}
