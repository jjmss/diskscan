//! Volume info, elevation check, and the text and JSON report.

use crate::hogs::{Hog, JunkCategory};
use crate::tree::{DirNode, FileEntry, TreeJson};
use crate::walk::SkippedPath;
use bytesize::ByteSize;
use serde::Serialize;
use std::fmt::Write as _;
use std::path::Path;

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Volume {
    pub total: u64,
    pub used: u64,
    pub free: u64,
}

#[cfg(windows)]
pub fn volume(path: &Path) -> Option<Volume> {
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide = crate::size::to_wide(path);
    let (mut avail, mut total, mut free) = (0u64, 0u64, 0u64);
    // SAFETY: null-terminated path and valid out pointers.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) };
    (ok != 0).then(|| Volume { total, used: total.saturating_sub(free), free })
}

#[cfg(not(windows))]
pub fn volume(_path: &Path) -> Option<Volume> {
    None
}

/// Whether the process token is elevated (running as admin).
#[cfg(windows)]
pub fn is_elevated() -> Option<bool> {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: GetCurrentProcess is a pseudo handle; token is closed below.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let mut elev = TOKEN_ELEVATION { TokenIsElevated: 0 };
    let mut len = 0u32;
    // SAFETY: buffer is a TOKEN_ELEVATION of the size passed.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            (&mut elev as *mut TOKEN_ELEVATION).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
    };
    unsafe { CloseHandle(token) };
    (ok != 0).then_some(elev.TokenIsElevated != 0)
}

#[cfg(not(windows))]
pub fn is_elevated() -> Option<bool> {
    None
}

#[derive(Debug, Serialize)]
pub struct Stats {
    pub seconds: f64,
    pub files: u64,
    pub dirs: u64,
    pub files_per_sec: f64,
    pub reparse_points_skipped: u64,
    pub compressed_or_sparse_files: u64,
}

#[derive(Debug, Serialize)]
pub struct Errors {
    pub count: usize,
    pub paths: Vec<SkippedPath>,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub tool_version: &'static str,
    pub scanned_at_unix: u64,
    pub path: String,
    pub is_volume_root: bool,
    pub volume: Option<Volume>,
    pub scanned: u64,
    pub cloud_only: u64,
    /// used - scanned; only set when scanning a volume root.
    pub unaccounted: Option<i64>,
    pub elevated: Option<bool>,
    pub depth: usize,
    pub tree: TreeJson,
    pub top_files: Vec<FileEntry>,
    pub hogs: Vec<Hog>,
    pub dev_junk: Vec<JunkCategory>,
    pub errors: Errors,
    pub stats: Stats,
}

pub struct PrintOptions {
    pub depth: usize,
    pub min_size: u64,
}

fn sz(n: u64) -> String {
    ByteSize(n).display().iec().to_string()
}

/// Show the --min-size value in the units it was most likely given in.
fn threshold(n: u64) -> String {
    if n % 1000 == 0 { ByteSize(n).display().si().to_string() } else { sz(n) }
}

fn signed_sz(n: i64) -> String {
    if n < 0 { format!("-{}", sz(n.unsigned_abs())) } else { sz(n as u64) }
}

/// 1234567 -> "1,234,567"
pub fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn pct(part: u64, whole: u64) -> String {
    if whole == 0 { "    -".into() } else { format!("{:5.1}%", part as f64 * 100.0 / whole as f64) }
}

fn heading(out: &mut String, title: &str) {
    let _ = writeln!(out, "\n{title}\n{}", "-".repeat(title.chars().count()));
}

impl Report {
    pub fn render(&self, root: &DirNode, opts: &PrintOptions) -> String {
        let mut out = String::new();
        let o = &mut out;

        // 1. Volume
        heading(o, &format!("Volume: {}", self.path));
        if let Some(v) = self.volume {
            let _ = writeln!(o, "  Total       {:>12}", sz(v.total));
            let _ = writeln!(o, "  Used        {:>12}", sz(v.used));
            let _ = writeln!(o, "  Free        {:>12}", sz(v.free));
        }
        let _ = writeln!(o, "  Scanned     {:>12}", sz(self.scanned));
        if let Some(u) = self.unaccounted {
            let _ = writeln!(
                o,
                "  Unaccounted {:>12}   (used - scanned: restore points / System Volume Information, NTFS metadata, unreadable folders; can be negative because of hard links)",
                signed_sz(u)
            );
        } else if self.volume.is_some() {
            let _ = writeln!(o, "  (unaccounted is only shown when scanning a whole drive)");
        }
        if self.cloud_only > 0 {
            let _ = writeln!(o, "  Cloud-only  {:>12}   (online-only files, not on disk, not counted)", sz(self.cloud_only));
        }

        // 2. Top folders
        let used = self.volume.map_or(self.scanned, |v| v.used);
        heading(o, &format!("Top folders (depth {}, hiding < {})", opts.depth, threshold(opts.min_size)));
        let _ = writeln!(o, "  {:>12}  {:>6}  {:>12}  path", "size", "%used", "files");
        print_node(o, root, used, opts, 0, "", "");

        // 3. Top files
        heading(o, &format!("Largest {} files", self.top_files.len()));
        for f in &self.top_files {
            let _ = writeln!(o, "  {:>12}  {}", sz(f.size), f.path);
        }

        // 4. Known hogs
        heading(o, "Known space hogs");
        if self.hogs.is_empty() {
            let _ = writeln!(o, "  (none found in the scanned path)");
        }
        for h in &self.hogs {
            let _ = writeln!(o, "  {:>12}  {:<28}  {}", sz(h.size), h.label, h.path);
            if let Some(n) = &h.note {
                let _ = writeln!(o, "  {:>12}  note: {n}", "");
            }
        }

        // 5. Dev junk
        heading(o, "Dev junk");
        let junk_total: u64 = self.dev_junk.iter().map(|c| c.total).sum();
        for c in &self.dev_junk {
            let _ = writeln!(o, "  {:>12}  {} ({} found)", sz(c.total), c.name, thousands(c.count as u64));
            for l in &c.top {
                let _ = writeln!(o, "  {:>12}    {:>10}  {}", "", sz(l.size), l.path);
            }
        }
        let _ = writeln!(o, "  {:>12}  total", sz(junk_total));

        // 6. Errors
        heading(o, "Errors");
        let _ = writeln!(o, "  {} paths skipped", thousands(self.errors.count as u64));
        for s in self.errors.paths.iter().take(10) {
            let _ = writeln!(o, "    {}  ({})", s.path, s.error);
        }
        if self.errors.count > 10 {
            let _ = writeln!(o, "    ... use --json for the full list");
        }
        if self.errors.count > 0 && self.elevated == Some(false) {
            let _ = writeln!(o, "  Not running as admin: re-run from an elevated terminal to read more folders.");
        }

        // 7. Stats
        heading(o, "Stats");
        let s = &self.stats;
        let _ = writeln!(
            o,
            "  {:.1}s, {} files, {} folders, {} files/sec",
            s.seconds,
            thousands(s.files),
            thousands(s.dirs),
            thousands(s.files_per_sec as u64)
        );
        let _ = writeln!(
            o,
            "  {} junctions/symlinks not followed, {} compressed/sparse files measured on disk",
            thousands(s.reparse_points_skipped),
            thousands(s.compressed_or_sparse_files)
        );
        out
    }
}

fn print_node(o: &mut String, node: &DirNode, used: u64, opts: &PrintOptions, depth: usize, prefix: &str, branch: &str) {
    let name = if depth == 0 { node.name.clone() } else { format!("{branch}{}", node.name) };
    let flag = if node.unreadable { "  [unreadable]" } else { "" };
    let _ = writeln!(
        o,
        "  {:>12}  {}  {:>12}  {}{}{}",
        sz(node.size),
        pct(node.size, used),
        thousands(node.files),
        prefix,
        name,
        flag
    );
    if depth >= opts.depth {
        return;
    }
    let shown: Vec<&DirNode> = node.children.iter().filter(|c| c.size >= opts.min_size).collect();
    let child_prefix = if depth == 0 {
        String::new()
    } else {
        format!("{prefix}{}", if branch.starts_with('└') { "    " } else { "│   " })
    };
    for (i, c) in shown.iter().enumerate() {
        let b = if i + 1 == shown.len() { "└── " } else { "├── " };
        print_node(o, c, used, opts, depth + 1, &child_prefix, b);
    }
}

pub fn is_volume_root(path: &Path) -> bool {
    path.parent().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thousands_separators() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1000), "1,000");
        assert_eq!(thousands(1234567), "1,234,567");
    }

    #[test]
    fn tree_print_respects_depth_and_min_size() {
        let mut root = DirNode {
            name: "R".into(),
            children: vec![
                DirNode {
                    name: "big".into(),
                    own_size: 1000,
                    children: vec![DirNode { name: "deep".into(), own_size: 900, ..Default::default() }],
                    ..Default::default()
                },
                DirNode { name: "tiny".into(), own_size: 1, ..Default::default() },
            ],
            ..Default::default()
        };
        root.finish_recursive();
        let mut out = String::new();
        print_node(&mut out, &root, root.size, &PrintOptions { depth: 1, min_size: 10 }, 0, "", "");
        assert!(out.contains("└── big"));
        assert!(!out.contains("tiny"));
        assert!(!out.contains("deep"));
    }
}
