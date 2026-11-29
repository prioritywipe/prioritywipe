# Changelog

The release workflow puts the section of the released version into the release notes.

## 0.9.0 (preview)

The first public build. It is a preview: try it on drives that hold nothing you need, and read the Disclaimer in
README.md first.

- **Whole-disk overwrite with a time budget**: Quick (5 min), Standard (20 min), Thorough (60 min), your own number
  of minutes, or Full. Partition tables, filesystem metadata and the first blocks of files are overwritten first,
  then as much content as the time allows. Full is a complete pass. The time is planned from a write
  measurement taken after the confirmation.
- **Free-space overwrite that keeps the files**: offline on FAT, exFAT and NTFS volumes of disks other than the
  system disk (the volume is locked; records of deleted files first, then their first clusters, then the rest), or
  online through the filesystem of any mounted volume, the running system's included, with optional TRIM.
- **Firmware sanitize**: detection of what a SATA or NVMe drive supports and a recommendation; the NVMe Sanitize
  command on Windows, block erase where the drive offers it (not yet tested on a real NVMe drive).
- **Labels after NIST SP 800-88 Rev. 2**: a Full overwrite is the Clear technique, with what it cannot reach named in
  the label; a firmware erase is a Purge technique as the drive reports it, a crypto erase only under conditions.
- **Reports** in JSON and text that state the coverage and what the run could not reach.
- **Safety**: the system disk is refused, the run starts only after the disk's serial number is typed, the disk's
  identity is checked again before writing, and `--dry-run` writes nothing.
- A desktop window and a command line on Windows and Linux.

Known limits of this preview:

- macOS: the builds work on image files only; physical disks are not supported yet.
- The binaries are not signed yet: Windows SmartScreen and macOS Gatekeeper warn on first start.
- The timed tiers overwrite only part of a disk and are not a NIST Clear; the report says so.
