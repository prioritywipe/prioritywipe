//! Block-device abstraction: the one interface through which the engine reads and, later, writes storage.
//! Two in-process backends live here, a RAM disk and an image file, so the engine can be developed and
//! tested without a physical drive. The physical-disk backend implements the same trait (today only a
//! read-only one exists, in [`crate::bench`]). Every transfer is checked against the device size and must be
//! a whole number of sectors at a sector-aligned offset, as real disks require.

use crate::devices::{Disk, MediaType};
use std::fmt;
use std::fs::File;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

/// Smallest sector size a backend accepts.
pub const MIN_SECTOR_BYTES: u32 = 512;
/// Largest sector size a backend accepts.
pub const MAX_SECTOR_BYTES: u32 = 64 * 1024;

/// Who a device is, for messages, plans and reports.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Identity {
    /// Short name that reads well in a sentence: `disk 1`, `image D:\tmp\test.img`, `RAM disk`.
    pub name: String,
    /// Where the device lives: `\\.\PhysicalDrive1`, the image path, or `memory`.
    pub path: String,
    /// Operating-system disk number when the device is a physical disk.
    pub disk_number: Option<u32>,
    /// Capacity in bytes.
    pub size_bytes: u64,
    /// Rotational or solid-state; `Unknown` for virtual disks.
    pub media: MediaType,
    /// True when the device is known to hold the running operating system.
    pub is_system: bool,
}

impl fmt::Display for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)
    }
}

impl From<&Disk> for Identity {
    fn from(d: &Disk) -> Self {
        Self {
            name: format!("disk {}", d.number),
            path: d.path.clone(),
            disk_number: Some(d.number),
            size_bytes: d.size_bytes,
            media: d.media,
            is_system: d.is_system,
        }
    }
}

/// Errors from block devices.
#[derive(Debug, thiserror::Error)]
pub enum BlockError {
    /// The size is not a whole number of sectors, or the sector size is out of range.
    #[error(
        "invalid geometry: {size_bytes} bytes with {sector_bytes}-byte sectors (the sector size must be a \
         power of two between {MIN_SECTOR_BYTES} and {MAX_SECTOR_BYTES} bytes and the size a whole number \
         of sectors)"
    )]
    Geometry {
        /// Requested capacity in bytes.
        size_bytes: u64,
        /// Requested sector size in bytes.
        sector_bytes: u32,
    },
    /// The offset or the length is not a whole number of sectors.
    #[error(
        "transfer of {len} bytes at offset {offset} is not a whole number of {sector_bytes}-byte sectors"
    )]
    Unaligned {
        /// Requested offset in bytes.
        offset: u64,
        /// Requested length in bytes.
        len: u64,
        /// Sector size of the device.
        sector_bytes: u32,
    },
    /// The transfer would reach past the end of the device.
    #[error(
        "transfer of {len} bytes at offset {offset} reaches past the end of the device ({size_bytes} bytes)"
    )]
    OutOfRange {
        /// Requested offset in bytes.
        offset: u64,
        /// Requested length in bytes.
        len: u64,
        /// Capacity of the device in bytes.
        size_bytes: u64,
    },
    /// A write was attempted on a device opened for reading only.
    #[error("{name} is open for reading only")]
    ReadOnly {
        /// Name of the device.
        name: String,
    },
    /// An operating-system call failed.
    #[error("{context}: {source}")]
    Io {
        /// What was being done.
        context: String,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
}

/// Random-access storage addressed in bytes: a RAM buffer, an image file or a physical disk.
///
/// Transfers are whole sectors at sector-aligned offsets and either complete or fail; a read fills the
/// whole buffer. Implementations validate every transfer with [`check_range`].
pub trait BlockDevice {
    /// Capacity in bytes.
    fn size_bytes(&self) -> u64;
    /// Logical sector size in bytes.
    fn sector_bytes(&self) -> u32;
    /// Who the device is, for messages and reports.
    fn identity(&self) -> Identity;
    /// Fill `buf` with the bytes starting at `offset`.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockError>;
    /// Store `buf` at `offset`.
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), BlockError>;
    /// Make earlier writes durable.
    fn flush(&mut self) -> Result<(), BlockError>;
}

/// Accept a capacity and sector size: a power-of-two sector size within the supported range and a non-zero
/// size that is a whole number of sectors.
pub fn check_geometry(size_bytes: u64, sector_bytes: u32) -> Result<(), BlockError> {
    let sector_ok =
        sector_bytes.is_power_of_two() && (MIN_SECTOR_BYTES..=MAX_SECTOR_BYTES).contains(&sector_bytes);
    if !sector_ok || size_bytes == 0 || size_bytes % u64::from(sector_bytes) != 0 {
        return Err(BlockError::Geometry {
            size_bytes,
            sector_bytes,
        });
    }
    Ok(())
}

/// Accept one transfer of `len` bytes at `offset` on a device of `size_bytes` with `sector_bytes` sectors.
pub fn check_range(size_bytes: u64, sector_bytes: u32, offset: u64, len: usize) -> Result<(), BlockError> {
    let len = len as u64;
    let sector = u64::from(sector_bytes.max(1));
    if offset % sector != 0 || len % sector != 0 {
        return Err(BlockError::Unaligned {
            offset,
            len,
            sector_bytes,
        });
    }
    match offset.checked_add(len) {
        Some(end) if end <= size_bytes => Ok(()),
        _ => Err(BlockError::OutOfRange {
            offset,
            len,
            size_bytes,
        }),
    }
}

/// RAM-backed disk, zero-filled at creation. For unit tests and development.
#[derive(Debug)]
pub struct MemDisk {
    data: Vec<u8>,
    sector_bytes: u32,
}

impl MemDisk {
    /// Allocate a zero-filled disk of `size_bytes` with `sector_bytes` sectors.
    pub fn new(size_bytes: u64, sector_bytes: u32) -> Result<Self, BlockError> {
        check_geometry(size_bytes, sector_bytes)?;
        let len = usize::try_from(size_bytes).map_err(|_| BlockError::Geometry {
            size_bytes,
            sector_bytes,
        })?;
        Ok(Self {
            data: vec![0; len],
            sector_bytes,
        })
    }

    /// The whole contents, for assertions in tests.
    #[must_use]
    pub fn contents(&self) -> &[u8] {
        &self.data
    }
}

impl BlockDevice for MemDisk {
    fn size_bytes(&self) -> u64 {
        self.data.len() as u64
    }

    fn sector_bytes(&self) -> u32 {
        self.sector_bytes
    }

    fn identity(&self) -> Identity {
        Identity {
            name: "RAM disk".to_owned(),
            path: "memory".to_owned(),
            disk_number: None,
            size_bytes: self.size_bytes(),
            media: MediaType::Unknown,
            is_system: false,
        }
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        check_range(self.size_bytes(), self.sector_bytes, offset, buf.len())?;
        let start = offset as usize;
        buf.copy_from_slice(&self.data[start..start + buf.len()]);
        Ok(())
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), BlockError> {
        check_range(self.size_bytes(), self.sector_bytes, offset, buf.len())?;
        let start = offset as usize;
        self.data[start..start + buf.len()].copy_from_slice(buf);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        Ok(())
    }
}

/// Image file used as a disk: byte `n` of the device is byte `n` of the file. A new image is created
/// zero-filled; no data is written until the image is used.
#[derive(Debug)]
pub struct FileDisk {
    file: File,
    path: PathBuf,
    size_bytes: u64,
    sector_bytes: u32,
    writable: bool,
}

impl FileDisk {
    /// Open an existing image for reading only, with `sector_bytes` as its sector size.
    pub fn open(path: impl AsRef<Path>, sector_bytes: u32) -> Result<Self, BlockError> {
        Self::open_with(path.as_ref(), None, sector_bytes)
    }

    /// Open an image for reading and writing. A missing (or empty) file is created with `size_bytes`;
    /// an existing image keeps its size.
    pub fn open_or_create(
        path: impl AsRef<Path>,
        size_bytes: u64,
        sector_bytes: u32,
    ) -> Result<Self, BlockError> {
        Self::open_with(path.as_ref(), Some(size_bytes), sector_bytes)
    }

    fn open_with(path: &Path, create_size: Option<u64>, sector_bytes: u32) -> Result<Self, BlockError> {
        let io_error = |context: &str, source: io::Error| BlockError::Io {
            context: format!("{context} image {}", path.display()),
            source,
        };
        let writable = create_size.is_some();
        let mut options = File::options();
        options.read(true).write(writable);
        if let Some(size) = create_size {
            check_geometry(size, sector_bytes)?;
            options.create(true);
        }
        let file = options.open(path).map_err(|e| io_error("open", e))?;
        let mut size_bytes = file.metadata().map_err(|e| io_error("query", e))?.len();
        if size_bytes == 0 {
            if let Some(size) = create_size {
                file.set_len(size).map_err(|e| io_error("size", e))?;
                size_bytes = size;
            }
        }
        check_geometry(size_bytes, sector_bytes)?;
        Ok(Self {
            file,
            path: path.to_path_buf(),
            size_bytes,
            sector_bytes,
            writable,
        })
    }

    /// Path of the image file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// True when the image was opened for writing.
    #[must_use]
    pub fn is_writable(&self) -> bool {
        self.writable
    }

    fn io_error(&self, verb: &str, offset: u64, len: usize, source: io::Error) -> BlockError {
        BlockError::Io {
            context: format!(
                "{verb} {len} bytes at offset {offset} of image {}",
                self.path.display()
            ),
            source,
        }
    }
}

impl BlockDevice for FileDisk {
    fn size_bytes(&self) -> u64 {
        self.size_bytes
    }

    fn sector_bytes(&self) -> u32 {
        self.sector_bytes
    }

    fn identity(&self) -> Identity {
        let path = self.path.display().to_string();
        Identity {
            name: format!("image {path}"),
            path,
            disk_number: None,
            size_bytes: self.size_bytes,
            media: MediaType::Unknown,
            is_system: false,
        }
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        check_range(self.size_bytes, self.sector_bytes, offset, buf.len())?;
        read_exact_at(&self.file, offset, buf).map_err(|e| self.io_error("read", offset, buf.len(), e))
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), BlockError> {
        if !self.writable {
            return Err(BlockError::ReadOnly {
                name: self.identity().name,
            });
        }
        check_range(self.size_bytes, self.sector_bytes, offset, buf.len())?;
        write_all_at(&self.file, offset, buf).map_err(|e| self.io_error("write", offset, buf.len(), e))
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        if !self.writable {
            return Ok(());
        }
        self.file.sync_data().map_err(|source| BlockError::Io {
            context: format!("flush image {}", self.path.display()),
            source,
        })
    }
}

/// Fill `buf` from `file` starting at `offset`, without moving any shared cursor.
pub(crate) fn read_exact_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match positioned_read(file, offset, buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "read past the end of the file",
                ))
            }
            Ok(n) => {
                buf = &mut buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Store all of `buf` in `file` starting at `offset`, without moving any shared cursor.
pub(crate) fn write_all_at(file: &File, mut offset: u64, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match positioned_write(file, offset, buf) {
            Ok(0) => return Err(io::Error::new(ErrorKind::WriteZero, "the file accepted no data")),
            Ok(n) => {
                buf = &buf[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn positioned_read(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_read(buf, offset)
}

#[cfg(windows)]
fn positioned_write(file: &File, offset: u64, buf: &[u8]) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_write(buf, offset)
}

#[cfg(unix)]
fn positioned_read(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buf, offset)
}

#[cfg(unix)]
fn positioned_write(file: &File, offset: u64, buf: &[u8]) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.write_at(buf, offset)
}

/// Image file in the temporary directory, deleted when dropped.
#[cfg(test)]
pub(crate) struct TempImage(pub(crate) PathBuf);

#[cfg(test)]
impl TempImage {
    pub(crate) fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("prioritywipe-test-{}-{tag}.img", std::process::id()));
        let _ = std::fs::remove_file(&path);
        Self(path)
    }
}

#[cfg(test)]
impl Drop for TempImage {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KIB: u64 = 1024;

    fn pattern(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect()
    }

    #[test]
    fn ram_disk_round_trip() {
        let mut d = MemDisk::new(16 * KIB, 512).expect("geometry");
        assert_eq!(d.size_bytes(), 16 * KIB);
        assert_eq!(d.sector_bytes(), 512);
        assert_eq!(d.identity().name, "RAM disk");
        assert_eq!(d.identity().to_string(), "RAM disk");
        let data = pattern(1024, 7);
        d.write_at(512, &data).expect("write");
        d.write_at(15 * KIB, &data).expect("write up to the end");
        d.flush().expect("flush");
        let mut back = vec![0u8; 1024];
        d.read_at(512, &mut back).expect("read");
        assert_eq!(back, data);
        d.read_at(15 * KIB, &mut back).expect("read the end");
        assert_eq!(back, data);
        d.read_at(0, &mut back[..512]).expect("read the start");
        assert!(back[..512].iter().all(|&b| b == 0));
        assert_eq!(&d.contents()[512..1536], &data[..]);
    }

    #[test]
    fn image_file_round_trip_and_read_only_reopen() {
        let img = TempImage::new("roundtrip");
        let data = pattern(8192, 3);
        {
            let mut d = FileDisk::open_or_create(&img.0, 64 * KIB, 4096).expect("create");
            assert!(d.is_writable());
            assert_eq!(d.size_bytes(), 64 * KIB);
            assert_eq!(d.sector_bytes(), 4096);
            d.write_at(8192, &data).expect("write");
            d.write_at(56 * KIB, &data).expect("write up to the end");
            d.flush().expect("flush");
        }
        assert_eq!(std::fs::metadata(&img.0).expect("metadata").len(), 64 * KIB);

        let mut d = FileDisk::open(&img.0, 4096).expect("open read-only");
        assert!(!d.is_writable());
        assert_eq!(d.path(), img.0.as_path());
        assert!(d.identity().name.starts_with("image "));
        assert_eq!(d.identity().disk_number, None);
        let mut back = vec![0u8; 8192];
        d.read_at(8192, &mut back).expect("read");
        assert_eq!(back, data);
        d.read_at(56 * KIB, &mut back).expect("read the end");
        assert_eq!(back, data);
        d.read_at(0, &mut back).expect("read untouched sectors");
        assert!(back.iter().all(|&b| b == 0));
        let err = d.write_at(0, &data).expect_err("read-only");
        assert!(matches!(err, BlockError::ReadOnly { .. }), "{err}");
        d.flush().expect("flush is a no-op when read-only");

        let again = FileDisk::open_or_create(&img.0, 8 * KIB, 4096).expect("reopen");
        assert_eq!(again.size_bytes(), 64 * KIB, "an existing image keeps its size");
    }

    #[test]
    fn opening_a_missing_image_fails() {
        let img = TempImage::new("missing");
        let err = FileDisk::open(&img.0, 512).expect_err("no file");
        assert!(matches!(err, BlockError::Io { .. }), "{err}");
        assert!(err.to_string().starts_with("open image "), "{err}");
    }

    #[test]
    fn transfers_must_be_aligned_and_in_range() {
        let mut d = MemDisk::new(8 * KIB, 512).expect("geometry");
        let mut buf = vec![0u8; 1024];
        d.read_at(0, &mut buf).expect("aligned at the start");
        d.read_at(7 * KIB, &mut buf).expect("aligned up to the end");
        d.read_at(0, &mut []).expect("empty transfer");
        let err = d.read_at(100, &mut buf).expect_err("odd offset");
        assert!(matches!(err, BlockError::Unaligned { offset: 100, .. }), "{err}");
        let err = d.read_at(0, &mut buf[..100]).expect_err("odd length");
        assert!(matches!(err, BlockError::Unaligned { len: 100, .. }), "{err}");
        let err = d.read_at(7 * KIB + 512, &mut buf).expect_err("past the end");
        assert!(matches!(err, BlockError::OutOfRange { .. }), "{err}");
        let err = d.read_at(u64::MAX - 511, &mut buf).expect_err("offset overflow");
        assert!(matches!(err, BlockError::OutOfRange { .. }), "{err}");
        let err = d.write_at(512, &buf[..1000]).expect_err("odd write length");
        assert!(matches!(err, BlockError::Unaligned { len: 1000, .. }), "{err}");
        let err = d.write_at(8 * KIB, &buf[..512]).expect_err("write past the end");
        assert!(matches!(err, BlockError::OutOfRange { .. }), "{err}");

        let img = TempImage::new("range");
        let mut f = FileDisk::open_or_create(&img.0, 8 * KIB, 512).expect("create");
        f.read_at(7 * KIB, &mut buf).expect("aligned up to the end");
        assert!(matches!(
            f.read_at(1, &mut buf),
            Err(BlockError::Unaligned { .. })
        ));
        assert!(matches!(
            f.read_at(8 * KIB, &mut buf),
            Err(BlockError::OutOfRange { .. })
        ));
        assert!(matches!(f.write_at(3, &buf), Err(BlockError::Unaligned { .. })));
        assert!(matches!(
            f.write_at(8 * KIB - 512, &buf),
            Err(BlockError::OutOfRange { .. })
        ));
    }

    #[test]
    fn geometry_is_validated() {
        assert!(matches!(MemDisk::new(0, 512), Err(BlockError::Geometry { .. })));
        assert!(matches!(
            MemDisk::new(1000, 512),
            Err(BlockError::Geometry { .. })
        ));
        assert!(matches!(
            MemDisk::new(4096, 500),
            Err(BlockError::Geometry { .. })
        ));
        assert!(matches!(
            MemDisk::new(4096, 256),
            Err(BlockError::Geometry { .. })
        ));
        assert!(matches!(
            MemDisk::new(1 << 20, 1 << 17),
            Err(BlockError::Geometry { .. })
        ));
        assert!(MemDisk::new(4096, 4096).is_ok());
        assert!(MemDisk::new(1 << 20, MAX_SECTOR_BYTES).is_ok());
        assert!(check_geometry(1 << 20, 512).is_ok());
        let img = TempImage::new("geometry");
        assert!(FileDisk::open_or_create(&img.0, 1000, 512).is_err());
        assert!(!img.0.exists(), "a rejected geometry creates no file");
    }

    #[test]
    fn identity_of_a_physical_disk() {
        let d = Disk {
            number: 2,
            path: "\\\\.\\PhysicalDrive2".into(),
            model: "Example".into(),
            serial: "S2".into(),
            size_bytes: 4096,
            bus: crate::devices::BusType::Usb,
            media: MediaType::Hdd,
            removable: false,
            is_system: true,
            volumes: Vec::new(),
        };
        let id = Identity::from(&d);
        assert_eq!(id.name, "disk 2");
        assert_eq!(id.disk_number, Some(2));
        assert!(id.is_system);
        assert_eq!(id.media, MediaType::Hdd);
    }

    #[test]
    fn errors_read_well() {
        let err = check_range(4096, 512, 0, 513).expect_err("unaligned");
        assert_eq!(
            err.to_string(),
            "transfer of 513 bytes at offset 0 is not a whole number of 512-byte sectors"
        );
        let err = check_range(4096, 512, 4096, 512).expect_err("out of range");
        assert_eq!(
            err.to_string(),
            "transfer of 512 bytes at offset 4096 reaches past the end of the device (4096 bytes)"
        );
    }
}
