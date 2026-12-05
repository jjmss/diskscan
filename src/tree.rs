//! In-memory directory tree with sizes rolled up to parents, plus the
//! top-N largest files heap.

use serde::Serialize;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::path::Path;

#[derive(Debug, Default, Clone)]
pub struct DirNode {
    pub name: String,
    /// Bytes on disk of files directly in this directory.
    pub own_size: u64,
    pub own_files: u64,
    pub own_cloud: u64,
    /// Totals including all descendants. Valid after `finish`.
    pub size: u64,
    pub files: u64,
    pub cloud_only: u64,
    /// Sorted largest first after `finish`.
    pub children: Vec<DirNode>,
    /// Directory contains a CACHEDIR.TAG file (Rust target dirs and others).
    pub has_cachedir_tag: bool,
    /// Directory contains a package.json (marks dist/build as JS output).
    pub has_package_json: bool,
    /// The directory itself could not be listed.
    pub unreadable: bool,
}

impl DirNode {
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into(), ..Default::default() }
    }

    /// Roll up totals from this node's own files and its (already finished)
    /// children, and sort children by size.
    pub fn finish(&mut self) {
        self.size = self.own_size;
        self.files = self.own_files;
        self.cloud_only = self.own_cloud;
        for c in &self.children {
            self.size += c.size;
            self.files += c.files;
            self.cloud_only += c.cloud_only;
        }
        self.children.sort_unstable_by(|a, b| b.size.cmp(&a.size).then_with(|| a.name.cmp(&b.name)));
        self.children.shrink_to_fit();
    }

    /// `finish` the whole subtree, bottom up.
    #[cfg(test)]
    pub fn finish_recursive(&mut self) {
        for c in &mut self.children {
            c.finish_recursive();
        }
        self.finish();
    }

    pub fn dir_count(&self) -> u64 {
        1 + self.children.iter().map(DirNode::dir_count).sum::<u64>()
    }

    /// Find the node for `target`, where `self` is the node for `root`.
    /// Case-insensitive, `/` and `\` both accepted.
    pub fn find(&self, root: &Path, target: &Path) -> Option<&DirNode> {
        let root = normalize(root);
        let target = normalize(target);
        let rest = if target == root {
            ""
        } else if root.ends_with('/') {
            target.strip_prefix(root.as_str())?
        } else {
            target.strip_prefix(root.as_str())?.strip_prefix('/')?
        };
        let mut node = self;
        for part in rest.split('/').filter(|p| !p.is_empty()) {
            node = node.children.iter().find(|c| c.name.to_lowercase() == part)?;
        }
        Some(node)
    }
}

/// Lowercase, forward slashes, no trailing slash (except for a root like `c:/`).
pub fn normalize(p: &Path) -> String {
    let mut s = p.to_string_lossy().to_lowercase().replace('\\', "/");
    while s.len() > 1 && s.ends_with('/') && !s.ends_with(":/") {
        s.pop();
    }
    s
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FileEntry {
    pub path: String,
    pub size: u64,
}

/// Keeps the N largest files seen. Merged from per-directory heaps.
#[derive(Debug)]
pub struct TopN {
    cap: usize,
    heap: BinaryHeap<Reverse<(u64, String)>>,
}

impl TopN {
    pub fn new(cap: usize) -> Self {
        Self { cap, heap: BinaryHeap::new() }
    }

    /// Whether a file of this size would make the list. Check this before
    /// building the path string.
    pub fn accepts(&self, size: u64) -> bool {
        if self.cap == 0 {
            return false;
        }
        self.heap.len() < self.cap || self.heap.peek().is_some_and(|Reverse((min, _))| size > *min)
    }

    pub fn push(&mut self, size: u64, path: String) {
        if !self.accepts(size) {
            return;
        }
        self.heap.push(Reverse((size, path)));
        if self.heap.len() > self.cap {
            self.heap.pop();
        }
    }

    pub fn merge(&mut self, other: TopN) {
        for Reverse((size, path)) in other.heap {
            self.push(size, path);
        }
    }

    pub fn into_sorted(self) -> Vec<FileEntry> {
        // into_sorted_vec on Reverse gives largest first.
        self.heap
            .into_sorted_vec()
            .into_iter()
            .map(|Reverse((size, path))| FileEntry { path, size })
            .collect()
    }
}

/// JSON form of the tree, cut off at a depth.
#[derive(Debug, Serialize)]
pub struct TreeJson {
    pub name: String,
    pub size: u64,
    pub files: u64,
    pub cloud_only: u64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unreadable: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<TreeJson>,
}

impl TreeJson {
    pub fn from_node(node: &DirNode, depth: usize) -> Self {
        Self {
            name: node.name.clone(),
            size: node.size,
            files: node.files,
            cloud_only: node.cloud_only,
            unreadable: node.unreadable,
            children: if depth == 0 {
                Vec::new()
            } else {
                node.children.iter().map(|c| TreeJson::from_node(c, depth - 1)).collect()
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str, own_size: u64, own_files: u64, children: Vec<DirNode>) -> DirNode {
        DirNode { name: name.into(), own_size, own_files, children, ..Default::default() }
    }

    fn sample() -> DirNode {
        let mut root = dir(
            "C:\\",
            10,
            1,
            vec![
                dir("Small", 5, 2, vec![]),
                dir("Users", 0, 0, vec![dir("me", 100, 10, vec![dir("Docs", 50, 5, vec![])])]),
                dir("Windows", 300, 30, vec![]),
            ],
        );
        root.children[0].own_cloud = 7;
        root.finish_recursive();
        root
    }

    #[test]
    fn sizes_roll_up_to_parents() {
        let root = sample();
        assert_eq!(root.size, 10 + 5 + 100 + 50 + 300);
        assert_eq!(root.files, 1 + 2 + 10 + 5 + 30);
        assert_eq!(root.cloud_only, 7);
        let users = root.children.iter().find(|c| c.name == "Users").unwrap();
        assert_eq!(users.size, 150);
        assert_eq!(users.files, 15);
        assert_eq!(root.dir_count(), 6);
    }

    #[test]
    fn children_sorted_largest_first() {
        let root = sample();
        let names: Vec<_> = root.children.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["Windows", "Users", "Small"]);
    }

    #[test]
    fn find_is_case_insensitive_and_handles_drive_root() {
        let root = sample();
        let r = Path::new("C:\\");
        assert_eq!(root.find(r, Path::new("c:\\users\\ME\\docs")).unwrap().size, 50);
        assert_eq!(root.find(r, Path::new("C:/Users/me/")).unwrap().size, 150);
        assert_eq!(root.find(r, Path::new("C:\\")).unwrap().size, root.size);
        assert!(root.find(r, Path::new("C:\\Nope")).is_none());
        assert!(root.find(r, Path::new("D:\\Users")).is_none());
    }

    #[test]
    fn find_with_non_root_scan_path() {
        let root = sample();
        let r = Path::new("C:\\Data\\");
        assert_eq!(root.find(r, Path::new("C:\\Data\\Windows")).unwrap().size, 300);
        assert!(root.find(r, Path::new("C:\\DataX\\Windows")).is_none());
    }

    #[test]
    fn top_n_keeps_largest() {
        let mut a = TopN::new(3);
        for (s, p) in [(5, "a"), (1, "b"), (9, "c"), (3, "d")] {
            a.push(s, p.into());
        }
        let mut b = TopN::new(3);
        b.push(7, "e".into());
        b.push(2, "f".into());
        a.merge(b);
        assert!(!a.accepts(4));
        assert!(a.accepts(6));
        let sizes: Vec<u64> = a.into_sorted().iter().map(|f| f.size).collect();
        assert_eq!(sizes, [9, 7, 5]);
    }

    #[test]
    fn top_zero_keeps_nothing() {
        let mut t = TopN::new(0);
        t.push(100, "x".into());
        assert!(t.into_sorted().is_empty());
    }

    #[test]
    fn json_tree_stops_at_depth() {
        let root = sample();
        let j = TreeJson::from_node(&root, 1);
        assert_eq!(j.children.len(), 3);
        assert!(j.children.iter().all(|c| c.children.is_empty()));
    }
}
