// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A raw disk image file.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;

use crate_core::block::BlockBackend;
use crate_core::{Error, Result};

/// What a guest's flush does to the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flush {
    /// fsync: durable against a crash of this process or the guest, which is
    /// what a flush promises here, at a fraction of the cost of the next.
    Data,
    /// On Apple systems F_FULLFSYNC, which also empties the drive's own cache
    /// and so survives power loss; elsewhere the same as `Data`.
    Full,
    /// Nothing: fastest, for scratch disks, but a host crash can lose recent
    /// writes.
    Ignore,
}

pub struct FileDisk {
    file: File,
    len: u64,
    read_only: bool,
    flush: Flush,
    discard_alignment: Option<u32>,
}

impl FileDisk {
    pub fn open(path: &Path, read_only: bool) -> Result<Self> {
        Self::open_with(path, read_only, Flush::Data)
    }

    pub fn open_with(path: &Path, read_only: bool, flush: Flush) -> Result<Self> {
        Self::open_with_discard(path, read_only, flush, false)
    }

    /// Only the writable raw guest image should opt in. If the volume cannot
    /// reclaim sparse extents the guest can still use the disk normally.
    pub fn open_with_discard(
        path: &Path,
        read_only: bool,
        flush: Flush,
        discard: bool,
    ) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(!read_only)
            .open(path)
            .map_err(|e| Error::io(format!("opening disk {}", path.display()), e))?;
        let metadata = file
            .metadata()
            .map_err(|e| Error::io(format!("reading the size of {}", path.display()), e))?;
        let discard_alignment = if discard && !read_only && metadata.is_file() {
            match probe_discard(path, &file, &metadata) {
                Ok(alignment) => {
                    crate_core::info!("disk: TRIM enabled (alignment {alignment} bytes)");
                    Some(alignment)
                }
                Err(e) => {
                    crate_core::warn!("disk: TRIM unavailable: {e}");
                    None
                }
            }
        } else {
            if discard {
                crate_core::warn!("disk: TRIM unavailable: requires a writable regular file");
            }
            None
        };
        Ok(FileDisk {
            file,
            len: metadata.len(),
            read_only,
            flush,
            discard_alignment,
        })
    }
}

impl BlockBackend for FileDisk {
    fn len(&self) -> u64 {
        self.len
    }
    fn read_only(&self) -> bool {
        self.read_only
    }
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.file.read_exact_at(buf, offset)
    }
    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.file.write_all_at(buf, offset)
    }
    fn discard_alignment(&self) -> Option<u32> {
        self.discard_alignment
    }
    #[cfg(target_vendor = "apple")]
    fn discard(&self, offset: u64, length: u64) -> io::Result<()> {
        let unit = self.discard_alignment.ok_or(io::ErrorKind::Unsupported)?;
        if let Some((start, size)) = whole_blocks(self.len, unit, offset, length)? {
            punch_hole(&self.file, start, size)?;
        }
        Ok(())
    }
    fn flush(&self) -> io::Result<()> {
        match self.flush {
            Flush::Data => self.file.sync_data(),
            #[cfg(target_vendor = "apple")]
            Flush::Full => {
                use std::os::fd::AsRawFd;
                // SAFETY: an fcntl with no argument on our own descriptor.
                match unsafe { libc::fcntl(self.file.as_raw_fd(), libc::F_FULLFSYNC) } {
                    -1 => Err(io::Error::last_os_error()),
                    _ => Ok(()),
                }
            }
            #[cfg(not(target_vendor = "apple"))]
            Flush::Full => self.file.sync_data(),
            Flush::Ignore => Ok(()),
        }
    }
}

// Round both edges *inwards*, including the final partial allocation unit.
// Validate the full request first, even if rounding would conceal a bad end.
#[cfg(any(test, target_vendor = "apple"))]
fn whole_blocks(
    capacity: u64,
    unit: u32,
    offset: u64,
    length: u64,
) -> io::Result<Option<(i64, i64)>> {
    let invalid = io::ErrorKind::InvalidInput;
    let end = offset.checked_add(length).ok_or(invalid)?;
    if length == 0 || !unit.is_power_of_two() || end > capacity || end > i64::MAX as u64 {
        return Err(invalid.into());
    }
    let unit = u64::from(unit);
    let first = offset.checked_next_multiple_of(unit).ok_or(invalid)?;
    let last = end - end % unit;
    Ok((last > first).then(|| (first as i64, (last - first) as i64)))
}

#[cfg(target_vendor = "apple")]
fn punch_hole(file: &File, offset: i64, length: i64) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    let request = libc::fpunchhole_t {
        fp_flags: 0,
        reserved: 0,
        fp_offset: offset,
        fp_length: length,
    };
    // SAFETY: this synchronous fcntl takes a pointer to a Darwin fpunchhole_t.
    // Both the input structure and the file descriptor live through the call.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &raw const request) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(target_vendor = "apple"))]
fn probe_discard(_: &Path, _: &File, _: &std::fs::Metadata) -> io::Result<u32> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(target_vendor = "apple")]
fn probe_discard(path: &Path, disk: &File, metadata: &std::fs::Metadata) -> io::Result<u32> {
    use std::mem::MaybeUninit;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::sync::atomic::{AtomicU64, Ordering};

    if metadata.nlink() != 1 || !path.symlink_metadata()?.is_file() {
        return Err(io::Error::other("expected an unshared raw disk path"));
    }
    let mut fs = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the live disk descriptor and writable statfs buffer are valid.
    if unsafe { libc::fstatfs(disk.as_raw_fd(), fs.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstatfs succeeded. Use the allocation unit, not the I/O size.
    let unit = unsafe { fs.assume_init() }.f_bsize;
    if !unit.is_power_of_two() || !(512..=65536).contains(&unit) {
        return Err(io::Error::other("unsupported allocation unit"));
    }

    // Probe a private sibling, never the disk. Exclusively create and unlink
    // before writing, so even an interrupted probe leaves no data file.
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let name = format!(".crate-trim-{}-{id}", std::process::id());
    let scratch_path = path.with_file_name(name);
    let scratch = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&scratch_path)?;
    std::fs::remove_file(scratch_path)?;
    if scratch.metadata()?.dev() != metadata.dev() {
        return Err(io::Error::other("probe and image are on different volumes"));
    }

    // Check block accounting, both neighboring blocks and the logical length.
    let size = unit as usize;
    let mut expected = vec![0x5a; 6 * size];
    scratch.write_all_at(&expected, 0)?;
    scratch.sync_data()?;
    let before = scratch.metadata()?;
    punch_hole(&scratch, i64::from(unit), i64::from(unit) * 4)?;
    scratch.sync_data()?;
    let after = scratch.metadata()?;
    expected[size..5 * size].fill(0);
    let mut actual = vec![0; expected.len()];
    scratch.read_exact_at(&mut actual, 0)?;
    if after.len() != expected.len() as u64
        || after.blocks() >= before.blocks()
        || actual != expected
    {
        return Err(io::Error::other("sparse file verification failed"));
    }
    Ok(unit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discard_only_covers_whole_blocks_within_range() {
        let range = |off, len| whole_blocks(16384, 4096, off, len);
        assert_eq!(range(512, 12288).unwrap(), Some((4096, 8192)));
        assert_eq!(range(4096, 4096).unwrap(), Some((4096, 4096)));
        assert_eq!(range(12288, 4096).unwrap(), Some((12288, 4096)));
        assert_eq!(range(0, 16384).unwrap(), Some((0, 16384)));
        assert_eq!(range(1, 8190).unwrap(), None);
        assert_eq!(range(1024, 512).unwrap(), None);
        assert!(range(0, 0).is_err());
        assert!(range(0, 16385).is_err());
        assert!(range(16384, 1).is_err());
        assert!(range(u64::MAX - 511, 512).is_err());
        assert!(whole_blocks(u64::MAX, 4096, i64::MAX as u64, 1).is_err());
        assert!(whole_blocks(16384, 0, 0, 4096).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn discard_reclaims_real_space_and_preserves_neighbors() {
        use std::os::unix::fs::MetadataExt;

        let path = std::env::temp_dir().join(format!("crate-trim-test-{}", std::process::id()));
        let file = File::create_new(&path).unwrap();
        let mut expected = vec![0x67; 1024 * 1024];
        file.write_all_at(&expected, 0).unwrap();
        file.sync_data().unwrap();
        let before = file.metadata().unwrap();
        let disk = FileDisk::open_with_discard(&path, false, Flush::Data, true).unwrap();
        let unit = disk.discard_alignment().expect("requires sparse APFS") as usize;
        let len = expected.len();
        assert_eq!(disk.len(), len as u64);

        // The probe, rejected ranges and partial blocks must all be harmless.
        assert!(disk.discard(0, len as u64 + 1).is_err());
        assert!(disk.discard(u64::MAX, 1).is_err());
        disk.discard(1, unit as u64).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), expected);

        // Leave the two partially covered edge blocks intact.
        disk.discard(1, (len - 2) as u64).unwrap();
        disk.flush().unwrap();
        let after = file.metadata().unwrap();
        assert_eq!(after.len(), before.len());
        assert!(after.blocks() < before.blocks());
        expected[unit..len - unit].fill(0);
        assert_eq!(std::fs::read(&path).unwrap(), expected);

        // Sparse extents can be written again. Reopen without opting in.
        disk.write_at(&[1, 2, 3], unit as u64).unwrap();
        disk.flush().unwrap();
        drop(disk);
        expected[unit..unit + 3].copy_from_slice(&[1, 2, 3]);
        let reopened = FileDisk::open(&path, false).unwrap();
        assert_eq!(reopened.discard_alignment(), None);
        assert!(reopened.discard(0, len as u64).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), expected);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn reads_and_writes_a_file() {
        let path = std::env::temp_dir().join(format!("crate-disk-test-{}", std::process::id()));
        std::fs::write(&path, vec![7u8; 2048]).unwrap();
        let disk = FileDisk::open(&path, false).unwrap();
        assert_eq!(disk.len(), 2048);
        assert_eq!(disk.discard_alignment(), None);
        assert!(disk.discard(0, 2048).is_err());
        disk.write_at(&[1, 2, 3], 1000).unwrap();
        let mut buf = [0; 5];
        disk.read_at(&mut buf, 999).unwrap();
        assert_eq!(buf, [7, 1, 2, 3, 7]);
        assert!(disk.read_at(&mut buf, 2046).is_err(), "past the end");
        let ro = FileDisk::open_with_discard(&path, true, Flush::Data, true).unwrap();
        assert!(ro.read_only());
        assert_eq!(ro.discard_alignment(), None);
        assert!(ro.discard(0, 2048).is_err());
        assert!(ro.write_at(&[0], 0).is_err());
        std::fs::remove_file(&path).unwrap();
    }
}
