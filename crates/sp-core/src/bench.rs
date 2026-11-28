//! Short, read-only benchmark (about five seconds): sequential read throughput sampled at the start,
//! middle and end of the device, random 4 KiB read IOPS and 4 KiB reads in ascending order, so the planner
//! can turn a time budget into an estimated coverage. It runs on any [`BlockDevice`]. The physical-disk reader opens `\\.\PhysicalDriveN`
//! with read access only, so nothing in this module can write to a disk.

use crate::block::{BlockDevice, BlockError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Bytes per sequential read request with the default options (unbuffered, sector-aligned).
pub const CHUNK_BYTES: u64 = 64 * 1024 * 1024;
/// Bytes per random read request.
pub const RANDOM_IO_BYTES: u64 = 4096;
/// Smallest device the benchmark accepts with the default options: room for three whole chunks.
pub const MIN_DISK_BYTES: u64 = 3 * CHUNK_BYTES;
/// Most chunks one sequential sample reads; fast devices stop here before the time limit.
const MAX_SAMPLE_CHUNKS: u64 = 16;
/// The ordered sample reads 4 KiB every this fraction of the device, in ascending order.
const ORDERED_STEPS: u64 = 4096;
/// Alignment of the read buffer; a multiple of every logical sector size in use.
pub(crate) const BUFFER_ALIGN: usize = 4096;

/// Sizes and durations of the benchmark. The defaults are what physical disks get; tests use smaller ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BenchOptions {
    /// Bytes per sequential read request, rounded down to whole sectors. The device must hold three.
    pub chunk_bytes: u64,
    /// Time limit of one sequential sample; at least one chunk is always read.
    pub sequential_sample_time: Duration,
    /// Duration of the random-read sample.
    pub random_sample_time: Duration,
    /// Duration of the ordered-read sample.
    pub ordered_sample_time: Duration,
}

impl Default for BenchOptions {
    fn default() -> Self {
        Self {
            chunk_bytes: CHUNK_BYTES,
            sequential_sample_time: Duration::from_millis(1200),
            random_sample_time: Duration::from_secs(1),
            ordered_sample_time: Duration::from_millis(500),
        }
    }
}

impl BenchOptions {
    /// These options for a device of `size_bytes`: when the device cannot hold three chunks, the chunk
    /// shrinks to a third of its size in whole MiB (at least 1 MiB), so that a small test image still gets
    /// a benchmark. Large devices keep the options as they are.
    #[must_use]
    pub fn fitted_to(mut self, size_bytes: u64) -> Self {
        const MIB: u64 = 1 << 20;
        let third = size_bytes / 3 / MIB * MIB;
        if third < self.chunk_bytes {
            self.chunk_bytes = third.max(MIB);
        }
        self
    }
}

/// Measured read performance of one device.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BenchResult {
    /// Sequential read throughput in bytes per second to assume for a whole pass: the harmonic mean of the
    /// three samples below, which is the conservative average for a disk that slows down towards its end.
    pub sequential_bytes_per_sec: u64,
    /// Sequential read throughput at the start of the device, bytes per second.
    pub sequential_start_bytes_per_sec: u64,
    /// Sequential read throughput in the middle of the device, bytes per second.
    pub sequential_middle_bytes_per_sec: u64,
    /// Sequential read throughput at the end of the device, bytes per second.
    pub sequential_end_bytes_per_sec: u64,
    /// Random 4 KiB read operations per second.
    pub random_4k_iops: u32,
    /// 4 KiB reads per second in ascending order, a 4096th of the device apart: the access of writes made in
    /// offset order, which on a hard disk wait for the platter more than for a long seek (on a 4 TB USB disk
    /// the free-space run's writes took 3 to 12 ms where a random read took 29; docs/07). 0 when not
    /// measured (a report from before 2026-11-20).
    #[serde(default)]
    pub ordered_4k_iops: u32,
    /// Logical sector size reported by the device, bytes.
    pub sector_bytes: u32,
    /// Bytes read by the whole benchmark.
    pub bytes_read: u64,
    /// Wall-clock duration of the whole benchmark in seconds.
    pub elapsed_secs: f64,
}

/// Errors from the benchmark.
#[derive(Debug, thiserror::Error)]
pub enum BenchError {
    /// Physical disks cannot be opened on this operating system yet.
    #[error("the benchmark is not implemented on this platform yet")]
    Unsupported,
    /// No disk has this number.
    #[error("disk {number} does not exist (run `prioritywipe list` to see the disk numbers)")]
    NotFound {
        /// The requested disk number.
        number: u32,
    },
    /// The disk cannot be opened for reading without elevated rights.
    #[error(
        "opening {path} for reading needs elevated rights: run PriorityWipe as administrator (Windows) or with \
         sudo (Linux)"
    )]
    AccessDenied {
        /// Device path that was refused.
        path: String,
    },
    /// The device is too small for three distinct samples.
    #[error("{target} is too small to benchmark ({size_bytes} bytes; at least {min_bytes} needed)")]
    TooSmall {
        /// Name of the device.
        target: String,
        /// Reported capacity in bytes.
        size_bytes: u64,
        /// Smallest capacity accepted with the options used.
        min_bytes: u64,
    },
    /// A transfer on the device failed.
    #[error(transparent)]
    Device(#[from] BlockError),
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

/// Run the read-only benchmark on physical disk `number` (`\\.\PhysicalDriveN` on Windows, the disk's
/// position in [`crate::devices::list`] on Linux).
///
/// Reads about five seconds' worth of data and writes nothing; a disk smaller than three default
/// sample chunks (a small stick) is sampled with chunks of a third of its size. Needs administrator
/// rights on Windows and root on Linux.
pub fn run(number: u32) -> Result<BenchResult, BenchError> {
    let device = open_physical(number)?;
    let options = BenchOptions::default().fitted_to(device.size_bytes());
    run_with(device.as_ref(), &options)
}

/// Open physical disk `number` for reading only, exactly as the benchmark does, so other read-only
/// modules (the layout scan) can work on it. Needs administrator rights on Windows and root on Linux.
pub fn open_physical(number: u32) -> Result<Box<dyn BlockDevice>, BenchError> {
    #[cfg(windows)]
    {
        Ok(Box::new(win::open_physical(number)?))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(linux::open_physical(number)?))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = number;
        Err(BenchError::Unsupported)
    }
}

/// Run the read-only benchmark with the default options on any block device.
pub fn run_on(device: &dyn BlockDevice) -> Result<BenchResult, BenchError> {
    run_with(device, &BenchOptions::default())
}

/// Run the read-only benchmark with `options` on any block device.
pub fn run_with(device: &dyn BlockDevice, options: &BenchOptions) -> Result<BenchResult, BenchError> {
    let size = device.size_bytes();
    let sector = device.sector_bytes();
    let min_bytes = options.chunk_bytes.saturating_mul(3);
    if size < min_bytes {
        return Err(BenchError::TooSmall {
            target: device.identity().name,
            size_bytes: size,
            min_bytes,
        });
    }
    let (chunk, io) = request_sizes(u64::from(sector), options.chunk_bytes);
    let regions = sample_regions(size / chunk, chunk);
    let mut buf = AlignedBuf::new(chunk as usize);
    let began = Instant::now();
    let mut bytes_read = 0u64;
    let mut rates = [0u64; 3];
    for (rate, region) in rates.iter_mut().zip(regions) {
        let (bytes, per_sec) =
            sequential_sample(device, &mut buf, chunk, region, options.sequential_sample_time)?;
        bytes_read += bytes;
        *rate = per_sec;
    }
    let (bytes, random_4k_iops) = random_sample(device, &mut buf, io, size, options.random_sample_time)?;
    bytes_read += bytes;
    let (bytes, ordered_4k_iops) = ordered_sample(device, &mut buf, io, size, options.ordered_sample_time)?;
    bytes_read += bytes;
    Ok(BenchResult {
        sequential_bytes_per_sec: harmonic_mean(&rates),
        sequential_start_bytes_per_sec: rates[0],
        sequential_middle_bytes_per_sec: rates[1],
        sequential_end_bytes_per_sec: rates[2],
        random_4k_iops,
        ordered_4k_iops,
        sector_bytes: sector,
        bytes_read,
        elapsed_secs: began.elapsed().as_secs_f64(),
    })
}

/// Heap buffer whose usable slice starts on a [`BUFFER_ALIGN`] boundary, as unbuffered reads and writes
/// require.
pub(crate) struct AlignedBuf {
    storage: Vec<u8>,
    offset: usize,
}

impl AlignedBuf {
    pub(crate) fn new(len: usize) -> Self {
        let storage = vec![0u8; len + BUFFER_ALIGN];
        let offset = storage.as_ptr().align_offset(BUFFER_ALIGN);
        Self { storage, offset }
    }

    /// Bytes available from the aligned start. Only the disk writers of Windows and Linux ask.
    #[cfg(any(windows, target_os = "linux"))]
    pub(crate) fn capacity(&self) -> usize {
        self.storage.len() - self.offset
    }

    pub(crate) fn slice(&mut self, len: usize) -> &mut [u8] {
        &mut self.storage[self.offset..self.offset + len]
    }
}

/// Request sizes for a device with `sector` bytes per sector: (sequential chunk, random read size), both
/// whole multiples of the sector size and as close to `chunk_bytes` and [`RANDOM_IO_BYTES`] as that allows.
fn request_sizes(sector: u64, chunk_bytes: u64) -> (u64, u64) {
    let chunk_bytes = chunk_bytes.max(RANDOM_IO_BYTES);
    let sector = sector.clamp(512, chunk_bytes);
    let chunk = (chunk_bytes / sector) * sector;
    let random = RANDOM_IO_BYTES.div_ceil(sector) * sector;
    (chunk, random)
}

/// Byte ranges `(start, limit)` of the start, middle and end samples on a device holding `chunks` whole
/// chunks of `chunk` bytes. Each range spans at most [`MAX_SAMPLE_CHUNKS`] chunks; the middle one is centred.
fn sample_regions(chunks: u64, chunk: u64) -> [(u64, u64); 3] {
    let span = chunks.clamp(1, MAX_SAMPLE_CHUNKS);
    let middle = (chunks - span) / 2;
    [(0, span), (middle, middle + span), (chunks - span, chunks)].map(|(a, b)| (a * chunk, b * chunk))
}

/// Harmonic mean of throughput samples: the average rate of a pass that covers equal space at each rate.
/// Zero when any sample is zero.
fn harmonic_mean(samples: &[u64]) -> u64 {
    if samples.is_empty() || samples.contains(&0) {
        return 0;
    }
    let inverse_sum: f64 = samples.iter().map(|&s| 1.0 / s as f64).sum();
    (samples.len() as f64 / inverse_sum).round() as u64
}

/// Bytes per second for `bytes` transferred in `elapsed`.
fn rate(bytes: u64, elapsed: Duration) -> u64 {
    (bytes as f64 / elapsed.as_secs_f64().max(1e-6)).round() as u64
}

/// Read whole chunks from `start` towards `limit` for at most `time`, at least one.
/// Returns bytes read and bytes per second.
fn sequential_sample(
    device: &dyn BlockDevice,
    buf: &mut AlignedBuf,
    chunk: u64,
    (start, limit): (u64, u64),
    time: Duration,
) -> Result<(u64, u64), BenchError> {
    let began = Instant::now();
    let deadline = began + time;
    let mut offset = start;
    let mut bytes = 0u64;
    while offset + chunk <= limit {
        device.read_at(offset, buf.slice(chunk as usize))?;
        bytes += chunk;
        offset += chunk;
        if Instant::now() >= deadline {
            break;
        }
    }
    Ok((bytes, rate(bytes, began.elapsed())))
}

/// Random `io`-byte reads at aligned offsets over the whole device for `time`.
/// Returns bytes read and operations per second.
fn random_sample(
    device: &dyn BlockDevice,
    buf: &mut AlignedBuf,
    io: u64,
    size: u64,
    time: Duration,
) -> Result<(u64, u32), BenchError> {
    let slots = (size / io).max(1);
    let mut state = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
        | 1;
    let began = Instant::now();
    let mut ops = 0u64;
    let mut bytes = 0u64;
    while began.elapsed() < time {
        // xorshift64: enough spread for sampling positions; no cryptographic use.
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        device.read_at((state % slots) * io, buf.slice(io as usize))?;
        ops += 1;
        bytes += io;
    }
    let per_sec = ops as f64 / began.elapsed().as_secs_f64().max(1e-6);
    Ok((bytes, per_sec.round() as u32))
}

/// `io`-byte reads from the start of the device upwards, each [`ORDERED_STEPS`]th of the device past the
/// one before, for `time` (back at the start when the end is reached). Returns bytes read and operations
/// per second.
fn ordered_sample(
    device: &dyn BlockDevice,
    buf: &mut AlignedBuf,
    io: u64,
    size: u64,
    time: Duration,
) -> Result<(u64, u32), BenchError> {
    let step = (size / ORDERED_STEPS / io).max(1) * io;
    let began = Instant::now();
    let (mut ops, mut bytes, mut offset) = (0u64, 0u64, 0u64);
    while began.elapsed() < time {
        if offset + io > size {
            offset = 0;
        }
        device.read_at(offset, buf.slice(io as usize))?;
        ops += 1;
        bytes += io;
        offset += step;
    }
    let per_sec = ops as f64 / began.elapsed().as_secs_f64().max(1e-6);
    Ok((bytes, per_sec.round() as u32))
}

#[cfg(windows)]
mod win {
    use super::{AlignedBuf, BenchError, BUFFER_ALIGN};
    use crate::block::{check_range, read_exact_at, BlockDevice, BlockError, Identity};
    use crate::devices::MediaType;
    use std::fs::File;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::ptr;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_NO_BUFFERING, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    use windows_sys::Win32::System::Ioctl::IOCTL_DISK_GET_DRIVE_GEOMETRY_EX;
    use windows_sys::Win32::System::IO::DeviceIoControl;

    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_PATH_NOT_FOUND: i32 = 3;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_MORE_DATA: i32 = 234;

    /// Read-only view of `\\.\PhysicalDriveN`, opened with `GENERIC_READ` and `FILE_FLAG_NO_BUFFERING`.
    /// The handle has no write access, so `write_at` always fails.
    pub(super) struct PhysicalReader {
        file: File,
        number: u32,
        path: String,
        sector: u32,
        size: u64,
    }

    /// Open physical disk `number` for unbuffered reading only.
    pub(super) fn open_physical(number: u32) -> Result<PhysicalReader, BenchError> {
        let path = format!("\\\\.\\PhysicalDrive{number}");
        let file = open_read(number, &path)?;
        let (sector, size) = geometry(&file, &path)?;
        Ok(PhysicalReader {
            file,
            number,
            path,
            sector: sector.max(512),
            size,
        })
    }

    /// Open the disk for unbuffered reading only (`GENERIC_READ`; no write access is requested).
    fn open_read(number: u32, path: &str) -> Result<File, BenchError> {
        File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_NO_BUFFERING)
            .open(path)
            .map_err(|source| match source.raw_os_error() {
                Some(ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) => BenchError::NotFound { number },
                Some(ERROR_ACCESS_DENIED) => BenchError::AccessDenied {
                    path: path.to_owned(),
                },
                _ => BenchError::Io {
                    context: format!("open {path} for reading"),
                    source,
                },
            })
    }

    /// `DISK_GEOMETRY_EX`: bytes per sector (offset 20) and disk size (offset 24).
    fn geometry(file: &File, path: &str) -> Result<(u32, u64), BenchError> {
        let mut buf = [0u8; 512];
        let mut returned = 0u32;
        // SAFETY: the output buffer is valid for its stated length for the duration of the call; no input.
        let ok = unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
                ptr::null(),
                0,
                buf.as_mut_ptr().cast(),
                buf.len() as u32,
                &mut returned,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            let source = std::io::Error::last_os_error();
            if source.raw_os_error() != Some(ERROR_MORE_DATA) {
                return Err(BenchError::Io {
                    context: format!("query geometry of {path}"),
                    source,
                });
            }
        }
        let sector = u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]);
        let size = i64::from_le_bytes([
            buf[24], buf[25], buf[26], buf[27], buf[28], buf[29], buf[30], buf[31],
        ]);
        Ok((sector, size.max(0) as u64))
    }

    impl BlockDevice for PhysicalReader {
        fn size_bytes(&self) -> u64 {
            self.size
        }

        fn sector_bytes(&self) -> u32 {
            self.sector
        }

        fn identity(&self) -> Identity {
            Identity {
                name: format!("disk {}", self.number),
                path: self.path.clone(),
                disk_number: Some(self.number),
                size_bytes: self.size,
                media: MediaType::Unknown,
                is_system: false,
            }
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockError> {
            check_range(self.size, self.sector, offset, buf.len())?;
            let result = if buf.as_ptr().align_offset(BUFFER_ALIGN) == 0 {
                read_exact_at(&self.file, offset, buf)
            } else {
                // Unbuffered reads need an aligned buffer: read through one and copy.
                let mut bounce = AlignedBuf::new(buf.len());
                let aligned = bounce.slice(buf.len());
                read_exact_at(&self.file, offset, aligned).map(|()| buf.copy_from_slice(aligned))
            };
            result.map_err(|source| BlockError::Io {
                context: format!("read {} bytes at offset {offset} of {}", buf.len(), self.path),
                source,
            })
        }

        fn write_at(&mut self, _offset: u64, _buf: &[u8]) -> Result<(), BlockError> {
            Err(BlockError::ReadOnly {
                name: self.identity().name,
            })
        }

        fn flush(&mut self) -> Result<(), BlockError> {
            Ok(())
        }
    }
}

#[cfg(target_os = "linux")]
pub(crate) use linux::geometry as linux_geometry;

#[cfg(target_os = "linux")]
mod linux {
    use super::{AlignedBuf, BenchError, BUFFER_ALIGN};
    use crate::block::{check_range, read_exact_at, BlockDevice, BlockError, Identity};
    use crate::devices::{self, MediaType};
    use std::fs::File;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;

    /// Read-only view of `/dev/<disk>`, opened with `O_DIRECT`. The descriptor has no write access, so
    /// `write_at` always fails.
    pub(super) struct PhysicalReader {
        file: File,
        number: u32,
        path: String,
        sector: u32,
        size: u64,
        media: MediaType,
    }

    /// Open the disk numbered `number` in [`devices::list`] for direct reading only.
    pub(super) fn open_physical(number: u32) -> Result<PhysicalReader, BenchError> {
        let disk = devices::list()
            .map_err(|e| BenchError::Io {
                context: "list the disks".to_owned(),
                source: std::io::Error::other(e.to_string()),
            })?
            .into_iter()
            .find(|d| d.number == number)
            .ok_or(BenchError::NotFound { number })?;
        let path = disk.path.clone();
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECT)
            .open(&path)
            .map_err(|source| match source.raw_os_error() {
                Some(libc::ENOENT) => BenchError::NotFound { number },
                Some(libc::EACCES | libc::EPERM) => BenchError::AccessDenied { path: path.clone() },
                _ => BenchError::Io {
                    context: format!("open {path} for reading"),
                    source,
                },
            })?;
        let (sector, size) = geometry(&file).unwrap_or((512, disk.size_bytes));
        Ok(PhysicalReader {
            file,
            number,
            path,
            sector: sector.max(512),
            size,
            media: disk.media,
        })
    }

    /// `BLKGETSIZE64` = `_IOR(0x12, 114, size_t)`, which the libc crate does not export.
    const BLKGETSIZE64: u64 =
        (2 << 30) | ((std::mem::size_of::<libc::size_t>() as u64) << 16) | (0x12 << 8) | 114;

    /// Logical sector size (`BLKSSZGET`) and capacity (`BLKGETSIZE64`) of an open block device.
    pub(crate) fn geometry(file: &File) -> std::io::Result<(u32, u64)> {
        let fd = file.as_raw_fd();
        let mut sector: libc::c_int = 0;
        let mut size: u64 = 0;
        // SAFETY: each request writes one value of the pointed-to type, which outlives the call.
        let sector_ok = unsafe { libc::ioctl(fd, libc::BLKSSZGET as _, &mut sector) } == 0;
        // SAFETY: as above, for a 64-bit size.
        let size_ok = unsafe { libc::ioctl(fd, BLKGETSIZE64 as _, &mut size) } == 0;
        if !sector_ok || !size_ok {
            return Err(std::io::Error::last_os_error());
        }
        Ok((u32::try_from(sector).unwrap_or(512), size))
    }

    impl BlockDevice for PhysicalReader {
        fn size_bytes(&self) -> u64 {
            self.size
        }

        fn sector_bytes(&self) -> u32 {
            self.sector
        }

        fn identity(&self) -> Identity {
            Identity {
                name: format!("disk {}", self.number),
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
                // Direct reads need an aligned buffer: read through one and copy.
                let mut bounce = AlignedBuf::new(buf.len());
                let aligned = bounce.slice(buf.len());
                read_exact_at(&self.file, offset, aligned).map(|()| buf.copy_from_slice(aligned))
            };
            result.map_err(|source| BlockError::Io {
                context: format!("read {} bytes at offset {offset} of {}", buf.len(), self.path),
                source,
            })
        }

        fn write_at(&mut self, _offset: u64, _buf: &[u8]) -> Result<(), BlockError> {
            Err(BlockError::ReadOnly {
                name: self.identity().name,
            })
        }

        fn flush(&mut self) -> Result<(), BlockError> {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_fit_small_devices() {
        let default = BenchOptions::default();
        assert_eq!(default.clone().fitted_to(1 << 40), default);
        assert_eq!(BenchOptions::default().fitted_to(160 << 20).chunk_bytes, 53 << 20);
        assert_eq!(BenchOptions::default().fitted_to(2 << 20).chunk_bytes, 1 << 20);
    }
    use crate::block::MemDisk;

    /// Small chunks and short samples, so a benchmark on a RAM disk takes a fraction of a second.
    fn quick_options() -> BenchOptions {
        BenchOptions {
            chunk_bytes: 4 << 20,
            sequential_sample_time: Duration::from_millis(50),
            random_sample_time: Duration::from_millis(50),
            ordered_sample_time: Duration::from_millis(50),
        }
    }

    #[test]
    fn rejects_missing_disk_number() {
        let err = run(u32::MAX).expect_err("no disk has this number");
        #[cfg(any(windows, target_os = "linux"))]
        assert!(matches!(err, BenchError::NotFound { number: u32::MAX }), "{err}");
        #[cfg(not(any(windows, target_os = "linux")))]
        assert!(matches!(err, BenchError::Unsupported), "{err}");
    }

    #[test]
    fn ram_disk_benchmark_measures_throughput() {
        let disk = MemDisk::new(64 << 20, 512).expect("ram disk");
        let r = run_with(&disk, &quick_options()).expect("benchmark");
        assert!(r.sequential_bytes_per_sec > 0, "{r:?}");
        assert!(r.sequential_start_bytes_per_sec > 0, "{r:?}");
        assert!(r.sequential_middle_bytes_per_sec > 0, "{r:?}");
        assert!(r.sequential_end_bytes_per_sec > 0, "{r:?}");
        assert!(r.random_4k_iops > 0 && r.ordered_4k_iops > 0, "{r:?}");
        assert_eq!(r.sector_bytes, 512);
        assert!(r.bytes_read >= 3 * (4 << 20), "{r:?}");
        assert!(r.elapsed_secs > 0.0, "{r:?}");
    }

    #[test]
    fn four_kib_sectors_keep_requests_aligned() {
        let disk = MemDisk::new(16 << 20, 4096).expect("ram disk");
        let options = BenchOptions {
            chunk_bytes: 1 << 20,
            ..quick_options()
        };
        let r = run_with(&disk, &options).expect("benchmark");
        assert_eq!(r.sector_bytes, 4096);
        assert!(r.sequential_bytes_per_sec > 0 && r.random_4k_iops > 0, "{r:?}");
    }

    #[test]
    fn small_ram_disk_is_refused_with_default_options() {
        let disk = MemDisk::new(64 << 20, 512).expect("ram disk");
        let err = run_on(&disk).expect_err("too small for 64 MiB chunks");
        assert!(
            matches!(
                err,
                BenchError::TooSmall {
                    size_bytes,
                    min_bytes: MIN_DISK_BYTES,
                    ..
                } if size_bytes == 64 << 20
            ),
            "{err}"
        );
        assert!(
            err.to_string().starts_with("RAM disk is too small to benchmark"),
            "{err}"
        );
    }

    #[test]
    fn request_sizes_are_sector_multiples() {
        assert_eq!(request_sizes(512, CHUNK_BYTES), (CHUNK_BYTES, 4096));
        assert_eq!(request_sizes(4096, CHUNK_BYTES), (CHUNK_BYTES, 4096));
        let (chunk, random) = request_sizes(520, CHUNK_BYTES);
        assert_eq!(chunk % 520, 0);
        assert!(chunk <= CHUNK_BYTES && chunk > CHUNK_BYTES - 520);
        assert_eq!(random, 4160);
        assert_eq!(request_sizes(0, CHUNK_BYTES), (CHUNK_BYTES, 4096));
        assert_eq!(request_sizes(4096, 4 << 20), (4 << 20, 4096));
        assert_eq!(request_sizes(512, 100), (4096, 4096));
    }

    #[test]
    fn regions_cover_start_middle_and_end() {
        let chunk = CHUNK_BYTES;
        let [start, middle, end] = sample_regions(1000, chunk);
        assert_eq!(start, (0, 16 * chunk));
        assert_eq!(middle, (492 * chunk, 508 * chunk));
        assert_eq!(end, (984 * chunk, 1000 * chunk));
        let [start, middle, end] = sample_regions(3, chunk);
        assert_eq!(start, (0, 3 * chunk));
        assert_eq!(middle, (0, 3 * chunk));
        assert_eq!(end, (0, 3 * chunk));
    }

    #[test]
    fn harmonic_mean_is_conservative() {
        assert_eq!(harmonic_mean(&[200, 150, 100]), 138);
        assert_eq!(harmonic_mean(&[100, 100, 100]), 100);
        assert_eq!(harmonic_mean(&[100, 0, 100]), 0);
        assert_eq!(harmonic_mean(&[]), 0);
    }

    #[test]
    fn rate_handles_zero_duration() {
        assert_eq!(rate(1000, Duration::from_secs(2)), 500);
        assert!(rate(1000, Duration::ZERO) >= 1000);
    }

    #[test]
    fn result_serializes_to_json() {
        let r = BenchResult {
            sequential_bytes_per_sec: 150_000_000,
            sequential_start_bytes_per_sec: 160_000_000,
            sequential_middle_bytes_per_sec: 150_000_000,
            sequential_end_bytes_per_sec: 140_000_000,
            random_4k_iops: 80,
            ordered_4k_iops: 160,
            sector_bytes: 512,
            bytes_read: 1 << 30,
            elapsed_secs: 4.8,
        };
        let json = serde_json::to_string(&r).expect("serializes");
        assert!(json.contains("\"random_4k_iops\":80"));
        // A report from before the ordered sample reads back with none measured.
        let old: BenchResult =
            serde_json::from_str(&json.replace(",\"ordered_4k_iops\":160", "")).expect("old report");
        assert_eq!(old.ordered_4k_iops, 0);
        assert!(json.contains("\"elapsed_secs\":4.8"));
    }
}
