//! Parallel directory walk. Builds the `DirNode` tree, the top-N files list
//! and the list of paths that couldn't be read.

use crate::size::{self, FILE_ATTRIBUTE_DIRECTORY};
use crate::tree::{DirNode, FileEntry, TopN};
use rayon::prelude::*;
use serde::Serialize;
use std::fs::{self, Metadata};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Live counters, read by the progress spinner.
#[derive(Default)]
pub struct Progress {
    pub files: AtomicU64,
    pub dirs: AtomicU64,
    pub bytes: AtomicU64,
    pub errors: AtomicU64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkippedPath {
    pub path: String,
    pub error: String,
}

pub struct ScanResult {
    pub root: DirNode,
    pub top_files: Vec<FileEntry>,
    pub skipped: Vec<SkippedPath>,
    /// All *.vhdx / *.vhd files found (filtered by location in hogs).
    pub virtual_disks: Vec<FileEntry>,
    /// Junctions, symlinks and mount points that were not followed.
    pub reparse_skipped: u64,
    /// Files whose on-disk size came from GetCompressedFileSizeW.
    pub compressed_files: u64,
}

struct Ctx<'a> {
    top_n: usize,
    progress: &'a Progress,
    skipped: Mutex<Vec<SkippedPath>>,
    virtual_disks: Mutex<Vec<FileEntry>>,
    reparse_skipped: AtomicU64,
    compressed_files: AtomicU64,
}

impl Ctx<'_> {
    fn skip(&self, path: &Path, err: &std::io::Error) {
        self.progress.errors.fetch_add(1, Relaxed);
        self.skipped
            .lock()
            .unwrap()
            .push(SkippedPath { path: path.display().to_string(), error: err.to_string() });
    }
}

pub fn scan(root: &Path, top_n: usize, progress: &Progress) -> ScanResult {
    let ctx = Ctx {
        top_n,
        progress,
        skipped: Mutex::new(Vec::new()),
        virtual_disks: Mutex::new(Vec::new()),
        reparse_skipped: AtomicU64::new(0),
        compressed_files: AtomicU64::new(0),
    };
    let (root_node, top) = scan_dir(root, root.display().to_string(), &ctx);
    let mut virtual_disks = ctx.virtual_disks.into_inner().unwrap();
    virtual_disks.sort_by_key(|f| std::cmp::Reverse(f.size));
    ScanResult {
        root: root_node,
        top_files: top.into_sorted(),
        skipped: ctx.skipped.into_inner().unwrap(),
        virtual_disks,
        reparse_skipped: ctx.reparse_skipped.into_inner(),
        compressed_files: ctx.compressed_files.into_inner(),
    }
}

/// What the walker needs from one directory entry.
struct EntryInfo {
    is_dir: bool,
    attrs: u32,
    len: u64,
}

#[cfg(windows)]
fn entry_info(md: &Metadata) -> Option<EntryInfo> {
    use std::os::windows::fs::MetadataExt;
    let attrs = md.file_attributes();
    Some(EntryInfo { is_dir: attrs & FILE_ATTRIBUTE_DIRECTORY != 0, attrs, len: md.file_size() })
}

/// Non-Windows fallback so the tool can be developed and tested elsewhere.
/// Symlinks are skipped entirely.
#[cfg(not(windows))]
fn entry_info(md: &Metadata) -> Option<EntryInfo> {
    let ft = md.file_type();
    if ft.is_symlink() {
        return None;
    }
    let is_dir = ft.is_dir();
    Some(EntryInfo { is_dir, attrs: if is_dir { FILE_ATTRIBUTE_DIRECTORY } else { 0 }, len: md.len() })
}

fn scan_dir(path: &Path, name: String, ctx: &Ctx) -> (DirNode, TopN) {
    let mut node = DirNode::new(name);
    let mut top = TopN::new(ctx.top_n);

    let rd = match fs::read_dir(path) {
        Ok(rd) => rd,
        Err(e) => {
            ctx.skip(path, &e);
            node.unreadable = true;
            node.finish();
            return (node, top);
        }
    };

    let mut subdirs: Vec<(PathBuf, String)> = Vec::new();
    for entry in rd {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                ctx.skip(path, &e);
                continue;
            }
        };
        // On Windows this comes from the FindNextFileW data: no extra syscall,
        // and it works for locked files like pagefile.sys.
        let md = match entry.metadata() {
            Ok(md) => md,
            Err(e) => {
                ctx.skip(&entry.path(), &e);
                continue;
            }
        };
        let Some(info) = entry_info(&md) else { continue };
        let file_name = entry.file_name();

        if info.is_dir {
            let entry_path = entry.path();
            if size::should_descend(info.attrs, || size::reparse_tag(&entry_path)) {
                subdirs.push((entry_path, file_name.to_string_lossy().into_owned()));
            } else {
                ctx.reparse_skipped.fetch_add(1, Relaxed);
            }
            continue;
        }

        let fsize = size::file_size_with(info.attrs, info.len, || {
            ctx.compressed_files.fetch_add(1, Relaxed);
            size::compressed_size(&entry.path())
        });
        node.own_size += fsize.on_disk;
        node.own_cloud += fsize.cloud_only;
        node.own_files += 1;

        let fname = file_name.to_string_lossy();
        if fname.eq_ignore_ascii_case("CACHEDIR.TAG") {
            node.has_cachedir_tag = true;
        } else if fname.eq_ignore_ascii_case("package.json") {
            node.has_package_json = true;
        }
        if is_virtual_disk(&fname) {
            ctx.virtual_disks
                .lock()
                .unwrap()
                .push(FileEntry { path: entry.path().display().to_string(), size: fsize.on_disk });
        }
        if top.accepts(fsize.on_disk) {
            top.push(fsize.on_disk, entry.path().display().to_string());
        }
    }

    // Counters are updated once per directory to keep atomics off the hot path.
    let p = ctx.progress;
    p.dirs.fetch_add(1, Relaxed);
    p.files.fetch_add(node.own_files, Relaxed);
    p.bytes.fetch_add(node.own_size, Relaxed);

    let results: Vec<(DirNode, TopN)> =
        subdirs.into_par_iter().map(|(p, n)| scan_dir(&p, n, ctx)).collect();
    node.children.reserve_exact(results.len());
    for (child, child_top) in results {
        node.children.push(child);
        top.merge(child_top);
    }
    node.finish();
    (node, top)
}

fn is_virtual_disk(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".vhdx") || lower.ends_with(".vhd")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_a_real_temp_tree() {
        let base = std::env::temp_dir().join(format!("diskscan-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("a/b")).unwrap();
        fs::create_dir_all(base.join("proj/target")).unwrap();
        fs::write(base.join("top.bin"), vec![0u8; 1000]).unwrap();
        fs::write(base.join("a/x.bin"), vec![0u8; 300]).unwrap();
        fs::write(base.join("a/b/y.bin"), vec![0u8; 200]).unwrap();
        fs::write(base.join("proj/target/CACHEDIR.TAG"), b"Signature").unwrap();
        fs::write(base.join("disk.VHDX"), vec![0u8; 50]).unwrap();

        let progress = Progress::default();
        let r = scan(&base, 2, &progress);
        fs::remove_dir_all(&base).unwrap();

        assert_eq!(r.root.size, 1000 + 300 + 200 + 9 + 50);
        assert_eq!(r.root.files, 5);
        assert_eq!(r.root.children[0].name, "a");
        assert_eq!(r.root.children[0].size, 500);
        let target = &r.root.children.iter().find(|c| c.name == "proj").unwrap().children[0];
        assert!(target.has_cachedir_tag);
        assert_eq!(r.top_files.iter().map(|f| f.size).collect::<Vec<_>>(), [1000, 300]);
        assert_eq!(r.virtual_disks.len(), 1);
        assert!(r.skipped.is_empty());
        assert_eq!(progress.files.load(Relaxed), 5);
    }

    #[test]
    fn unreadable_root_is_recorded() {
        let r = scan(Path::new("/definitely/not/here"), 5, &Progress::default());
        assert!(r.root.unreadable);
        assert_eq!(r.skipped.len(), 1);
    }
}
