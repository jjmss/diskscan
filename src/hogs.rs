//! Known Windows space hogs and developer junk, found in the scanned tree.

use crate::size;
use crate::tree::{DirNode, normalize};
use serde::Serialize;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize)]
pub struct Hog {
    pub label: String,
    pub path: String,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct JunkLocation {
    pub path: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct JunkCategory {
    pub name: String,
    pub total: u64,
    pub count: usize,
    /// Largest 10 locations.
    pub top: Vec<JunkLocation>,
}

fn env_path(var: &str) -> Option<PathBuf> {
    std::env::var_os(var).filter(|v| !v.is_empty()).map(|v| resolve(Path::new(&v)))
}

/// Expand 8.3 short names (TEMP is often `C:\Users\JOHNDO~1\...`) by
/// canonicalizing, and drop the `\\?\` prefix canonicalize adds.
fn resolve(p: &Path) -> PathBuf {
    match fs::canonicalize(p) {
        Ok(c) => {
            let s = c.to_string_lossy();
            match s.strip_prefix(r"\\?\") {
                Some(rest) if !rest.starts_with("UNC\\") => PathBuf::from(rest),
                _ => c,
            }
        }
        Err(_) => p.to_path_buf(),
    }
}

fn system_drive() -> PathBuf {
    let d = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    PathBuf::from(format!("{d}\\"))
}

fn windows_dir() -> PathBuf {
    env_path("SystemRoot").unwrap_or_else(|| system_drive().join("Windows"))
}

/// Size of a single file, read from its parent's directory listing so it
/// works on locked files like pagefile.sys.
fn file_from_listing(path: &Path) -> Option<u64> {
    let parent = path.parent()?;
    let name = path.file_name()?.to_string_lossy().to_lowercase();
    for entry in fs::read_dir(parent).ok()?.flatten() {
        if entry.file_name().to_string_lossy().to_lowercase() == name {
            let md = entry.metadata().ok()?;
            #[cfg(windows)]
            let attrs = std::os::windows::fs::MetadataExt::file_attributes(&md);
            #[cfg(not(windows))]
            let attrs = 0;
            return Some(size::file_size(&entry.path(), attrs, md.len()).on_disk);
        }
    }
    None
}

pub fn known_hogs(root: &DirNode, root_path: &Path, virtual_disks: &[crate::tree::FileEntry]) -> Vec<Hog> {
    let drive = system_drive();
    let windir = windows_dir();
    let mut hogs = Vec::new();

    for (label, name) in [
        ("Hibernation file", "hiberfil.sys"),
        ("Page file", "pagefile.sys"),
        ("Swap file", "swapfile.sys"),
    ] {
        let p = drive.join(name);
        if let Some(size) = file_from_listing(&p) {
            hogs.push(Hog { label: label.into(), path: p.display().to_string(), size, note: None });
        }
    }

    let mut dirs: Vec<(&str, PathBuf, Option<&str>)> = vec![
        ("Windows Update downloads", windir.join("SoftwareDistribution").join("Download"), None),
        ("Windows Installer cache", windir.join("Installer"), Some("don't delete by hand")),
        ("Previous Windows install", drive.join("Windows.old"), Some("remove with Disk Cleanup")),
        ("Recycle Bin", drive.join("$Recycle.Bin"), Some("other users' bins need admin to read")),
    ];
    if let Some(temp) = env_path("TEMP") {
        dirs.push(("Temp folder (%TEMP%)", temp, None));
    }
    dirs.push((
        "Component store (WinSxS)",
        windir.join("WinSxS"),
        Some("overreported: most files are hard links into System32. Real size: Dism /Online /Cleanup-Image /AnalyzeComponentStore"),
    ));

    for (label, path, note) in dirs {
        if let Some(node) = root.find(root_path, &path) {
            hogs.push(Hog {
                label: label.into(),
                path: path.display().to_string(),
                size: node.size,
                note: note.map(Into::into),
            });
        }
    }

    if let Some(local) = env_path("LOCALAPPDATA") {
        let prefix = format!("{}/", normalize(&local));
        for vd in virtual_disks {
            if normalize(Path::new(&vd.path)).starts_with(&prefix) {
                hogs.push(Hog {
                    label: "Virtual disk (WSL / Docker)".into(),
                    path: vd.path.clone(),
                    size: vd.size,
                    note: None,
                });
            }
        }
    }
    hogs
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Junk {
    NodeModules,
    RustTarget,
    BuildCache,
}

const CATEGORY_NAMES: [&str; 5] = [
    "node_modules",
    "Rust target dirs",
    ".next / dist / build caches",
    "Cargo registry",
    "Package manager caches (npm / pnpm / yarn / pip)",
];

/// Decide whether a directory is dev junk, from its name and flags.
fn classify_dir(dir: &DirNode, parent: &DirNode) -> Option<Junk> {
    let name = dir.name.to_ascii_lowercase();
    match name.as_str() {
        "node_modules" => Some(Junk::NodeModules),
        "target" if dir.has_cachedir_tag => Some(Junk::RustTarget),
        ".next" | ".nuxt" | ".svelte-kit" | ".turbo" | ".parcel-cache" | ".angular" => Some(Junk::BuildCache),
        "dist" | "build" if parent.has_package_json => Some(Junk::BuildCache),
        _ => None,
    }
}

fn package_cache_dirs() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(local) = env_path("LOCALAPPDATA") {
        for rel in ["npm-cache", "pnpm\\store", "pnpm-cache", "Yarn\\Cache", "Yarn\\Berry\\cache", "pip\\cache", "uv\\cache"] {
            out.push(local.join(rel));
        }
    }
    if let Some(roaming) = env_path("APPDATA") {
        out.push(roaming.join("npm-cache"));
    }
    out
}

fn cargo_registry() -> Option<PathBuf> {
    env_path("CARGO_HOME")
        .or_else(|| env_path("USERPROFILE").map(|p| p.join(".cargo")))
        .map(|p| p.join("registry"))
}

fn category(name: &str, mut locs: Vec<JunkLocation>) -> JunkCategory {
    locs.sort_by_key(|l| std::cmp::Reverse(l.size));
    let total = locs.iter().map(|l| l.size).sum();
    let count = locs.len();
    locs.truncate(10);
    JunkCategory { name: name.into(), total, count, top: locs }
}

pub fn dev_junk(root: &DirNode, root_path: &Path) -> Vec<JunkCategory> {
    dev_junk_with(root, root_path, cargo_registry(), package_cache_dirs())
}

fn dev_junk_with(
    root: &DirNode,
    root_path: &Path,
    cargo_registry: Option<PathBuf>,
    package_caches: Vec<PathBuf>,
) -> Vec<JunkCategory> {
    // Fixed locations first; the tree walk below stops at them so nothing
    // is counted twice.
    let mut fixed_paths: HashSet<String> = HashSet::new();
    let mut fixed = |paths: Vec<PathBuf>| -> Vec<JunkLocation> {
        let mut out = Vec::new();
        for p in paths {
            let key = normalize(&p);
            if fixed_paths.contains(&key) {
                continue;
            }
            if let Some(node) = root.find(root_path, &p) {
                fixed_paths.insert(key);
                out.push(JunkLocation { path: p.display().to_string(), size: node.size });
            }
        }
        out
    };
    let registry = fixed(cargo_registry.into_iter().collect());
    let caches = fixed(package_caches);

    let mut found: [Vec<JunkLocation>; 3] = Default::default();
    walk_junk(root, root_path.to_path_buf(), &fixed_paths, &mut found);
    let [node_modules, targets, builds] = found;

    vec![
        category(CATEGORY_NAMES[0], node_modules),
        category(CATEGORY_NAMES[1], targets),
        category(CATEGORY_NAMES[2], builds),
        category(CATEGORY_NAMES[3], registry),
        category(CATEGORY_NAMES[4], caches),
    ]
}

fn walk_junk(node: &DirNode, path: PathBuf, skip: &HashSet<String>, found: &mut [Vec<JunkLocation>; 3]) {
    for child in &node.children {
        let child_path = path.join(&child.name);
        if !skip.is_empty() && skip.contains(&normalize(&child_path)) {
            continue;
        }
        match classify_dir(child, node) {
            // Don't descend: nested node_modules etc. are already included.
            Some(kind) => found[kind as usize]
                .push(JunkLocation { path: child_path.display().to_string(), size: child.size }),
            None => walk_junk(child, child_path, skip, found),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str, size: u64, children: Vec<DirNode>) -> DirNode {
        DirNode { name: name.into(), own_size: size, children, ..Default::default() }
    }

    #[test]
    fn finds_dev_junk_without_double_counting() {
        let mut target = dir("target", 500, vec![]);
        target.has_cachedir_tag = true;
        let mut web = dir(
            "web",
            1,
            vec![
                dir("node_modules", 100, vec![dir("pkg", 0, vec![dir("node_modules", 40, vec![])])]),
                dir("dist", 30, vec![]),
                dir(".next", 20, vec![]),
            ],
        );
        web.has_package_json = true;
        let mut root = dir(
            "/r",
            0,
            vec![
                web,
                dir("rust", 0, vec![target, dir("src", 1, vec![])]),
                // Not a JS project and no CACHEDIR.TAG: not junk.
                dir("other", 0, vec![dir("build", 70, vec![]), dir("target", 80, vec![])]),
                dir("cache", 0, vec![dir("npm", 60, vec![dir("node_modules", 5, vec![])])]),
            ],
        );
        root.finish_recursive();

        let cats = dev_junk_with(&root, Path::new("/r"), None, vec![PathBuf::from("/r/cache/npm")]);
        let by_name = |n: &str| cats.iter().find(|c| c.name == n).unwrap();

        let nm = by_name("node_modules");
        assert_eq!((nm.count, nm.total), (1, 140));
        assert_eq!(by_name("Rust target dirs").total, 500);
        let builds = by_name(".next / dist / build caches");
        assert_eq!((builds.count, builds.total), (2, 50));
        // node_modules inside the npm cache is counted only as the cache.
        assert_eq!(by_name("Package manager caches (npm / pnpm / yarn / pip)").total, 65);
        assert_eq!(by_name("Cargo registry").count, 0);
    }
}
