//! Per-file size and attribute logic.
//!
//! Everything here is plain functions over the Win32 attribute bits, so it can
//! be unit tested with fake values. The only Win32 calls are
//! `GetCompressedFileSizeW` (compressed/sparse files) and `FindFirstFileW`
//! (to read a directory's reparse tag).

use std::path::Path;

pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
pub const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x200;
pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
pub const FILE_ATTRIBUTE_COMPRESSED: u32 = 0x800;
pub const FILE_ATTRIBUTE_OFFLINE: u32 = 0x1000;
pub const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;

/// Bit set in reparse tags that point somewhere else (junctions, symlinks,
/// mount points). See `IsReparseTagNameSurrogate`.
pub const REPARSE_TAG_NAME_SURROGATE: u32 = 0x2000_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeClass {
    /// Use the logical size from the directory listing.
    Logical,
    /// Online-only cloud file (OneDrive etc.): takes no space on disk.
    CloudOnly,
    /// Compressed or sparse: ask NTFS for the real allocated size.
    Physical,
}

pub fn classify(attrs: u32) -> SizeClass {
    if attrs & (FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS | FILE_ATTRIBUTE_OFFLINE) != 0 {
        SizeClass::CloudOnly
    } else if attrs & (FILE_ATTRIBUTE_COMPRESSED | FILE_ATTRIBUTE_SPARSE_FILE) != 0 {
        SizeClass::Physical
    } else {
        SizeClass::Logical
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FileSize {
    /// Bytes counted as used on disk.
    pub on_disk: u64,
    /// Logical bytes of online-only files (not on disk, tracked separately).
    pub cloud_only: u64,
}

/// Size of one file. `physical` is only called for compressed/sparse files;
/// if it fails, the logical size is used.
pub fn file_size_with(attrs: u32, logical: u64, physical: impl FnOnce() -> Option<u64>) -> FileSize {
    match classify(attrs) {
        SizeClass::Logical => FileSize { on_disk: logical, cloud_only: 0 },
        SizeClass::CloudOnly => FileSize { on_disk: 0, cloud_only: logical },
        SizeClass::Physical => FileSize { on_disk: physical().unwrap_or(logical), cloud_only: 0 },
    }
}

pub fn file_size(path: &Path, attrs: u32, logical: u64) -> FileSize {
    file_size_with(attrs, logical, || compressed_size(path))
}

/// Whether the walker should go into a directory with these attributes.
///
/// Plain directories: yes. Reparse-point directories: only when the tag is
/// known and is not a name surrogate. Junctions, symlinks and mount points
/// are skipped (they cause double counting and loops), but OneDrive
/// placeholder folders, which are also reparse points, are still scanned.
/// `reparse_tag` is only called for reparse points.
pub fn should_descend(attrs: u32, reparse_tag: impl FnOnce() -> Option<u32>) -> bool {
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        return true;
    }
    match reparse_tag() {
        Some(tag) => tag & REPARSE_TAG_NAME_SURROGATE == 0,
        None => false,
    }
}

/// Null-terminated UTF-16 path for Win32 calls, with the `\\?\` prefix
/// added for long absolute paths.
#[cfg(windows)]
pub fn to_wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let s = path.as_os_str();
    let mut out: Vec<u16> = Vec::with_capacity(s.len() + 8);
    let bytes = s.as_encoded_bytes();
    let is_drive_abs = bytes.len() >= 3 && bytes[1] == b':' && (bytes[2] == b'\\' || bytes[2] == b'/');
    if s.len() >= 248 && is_drive_abs {
        out.extend(r"\\?\".encode_utf16());
        // Verbatim paths must use backslashes.
        out.extend(s.encode_wide().map(|c| if c == b'/' as u16 { b'\\' as u16 } else { c }));
    } else {
        out.extend(s.encode_wide());
    }
    out.push(0);
    out
}

#[cfg(windows)]
pub fn compressed_size(path: &Path) -> Option<u64> {
    use windows_sys::Win32::Foundation::{GetLastError, NO_ERROR, SetLastError};
    use windows_sys::Win32::Storage::FileSystem::{GetCompressedFileSizeW, INVALID_FILE_SIZE};
    let wide = to_wide(path);
    let mut high: u32 = 0;
    // SAFETY: `wide` is null-terminated and outlives the call; `high` is a valid out pointer.
    let low = unsafe {
        SetLastError(NO_ERROR);
        GetCompressedFileSizeW(wide.as_ptr(), &mut high)
    };
    if low == INVALID_FILE_SIZE && unsafe { GetLastError() } != NO_ERROR {
        return None;
    }
    Some((u64::from(high) << 32) | u64::from(low))
}

#[cfg(not(windows))]
pub fn compressed_size(_path: &Path) -> Option<u64> {
    None
}

/// Reparse tag of a file or directory, from `FindFirstFileW` (it's in
/// `dwReserved0` when the entry is a reparse point).
#[cfg(windows)]
pub fn reparse_tag(path: &Path) -> Option<u32> {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, WIN32_FIND_DATAW};
    let wide = to_wide(path);
    // SAFETY: WIN32_FIND_DATAW is plain data; all-zero is valid.
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    // SAFETY: valid null-terminated path and out pointer; handle is closed below.
    let handle = unsafe { FindFirstFileW(wide.as_ptr(), &mut data) };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    unsafe { FindClose(handle) };
    if data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        Some(data.dwReserved0)
    } else {
        Some(0)
    }
}

#[cfg(not(windows))]
pub fn reparse_tag(_path: &Path) -> Option<u32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003; // junction
    const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
    const IO_REPARSE_TAG_CLOUD_6: u32 = 0x9000_601A; // OneDrive folder

    #[test]
    fn plain_file_uses_logical_size() {
        let s = file_size_with(0x20, 1234, || panic!("should not query physical size"));
        assert_eq!(s, FileSize { on_disk: 1234, cloud_only: 0 });
    }

    #[test]
    fn cloud_only_counts_zero_on_disk() {
        for attrs in [FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_OFFLINE] {
            let s = file_size_with(attrs | FILE_ATTRIBUTE_REPARSE_POINT, 5000, || panic!("no physical query"));
            assert_eq!(s, FileSize { on_disk: 0, cloud_only: 5000 });
        }
    }

    #[test]
    fn cloud_only_wins_over_compressed() {
        let attrs = FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS | FILE_ATTRIBUTE_COMPRESSED;
        assert_eq!(classify(attrs), SizeClass::CloudOnly);
    }

    #[test]
    fn compressed_and_sparse_use_physical_size() {
        for attrs in [FILE_ATTRIBUTE_COMPRESSED, FILE_ATTRIBUTE_SPARSE_FILE] {
            let s = file_size_with(attrs, 10_000, || Some(4096));
            assert_eq!(s, FileSize { on_disk: 4096, cloud_only: 0 });
        }
    }

    #[test]
    fn physical_size_failure_falls_back_to_logical() {
        let s = file_size_with(FILE_ATTRIBUTE_COMPRESSED, 10_000, || None);
        assert_eq!(s.on_disk, 10_000);
    }

    #[test]
    fn descends_into_plain_dirs_without_tag_lookup() {
        assert!(should_descend(FILE_ATTRIBUTE_DIRECTORY, || panic!("no tag lookup")));
    }

    #[test]
    fn skips_junctions_and_symlinks() {
        let attrs = FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT;
        assert!(!should_descend(attrs, || Some(IO_REPARSE_TAG_MOUNT_POINT)));
        assert!(!should_descend(attrs, || Some(IO_REPARSE_TAG_SYMLINK)));
    }

    #[test]
    fn skips_reparse_dir_with_unknown_tag() {
        let attrs = FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT;
        assert!(!should_descend(attrs, || None));
    }

    #[test]
    fn descends_into_onedrive_placeholder_dirs() {
        let attrs = FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT;
        assert!(should_descend(attrs, || Some(IO_REPARSE_TAG_CLOUD_6)));
    }
}
