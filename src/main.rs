//! diskscan: shows where the space on a drive is going. Read-only.

mod hogs;
mod report;
mod size;
mod tree;
mod walk;

use bytesize::ByteSize;
use clap::Parser;
use indicatif::{ProgressBar, ProgressStyle};
use report::{Errors, PrintOptions, Report, Stats};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use walk::Progress;

#[derive(Parser, Debug)]
#[command(version, about = "Show where the space on a drive is going (read-only)")]
struct Args {
    /// Drive or folder to scan
    #[arg(default_value = default_path())]
    path: PathBuf,
    /// Number of largest files to list
    #[arg(long, default_value_t = 20)]
    top: usize,
    /// Folder tree depth in the report (and in --json)
    #[arg(long, default_value_t = 3)]
    depth: usize,
    /// Hide folders smaller than this in the tree, e.g. 500MB, 1GiB
    #[arg(long, default_value = "100MB")]
    min_size: ByteSize,
    /// Also write the full report as JSON to this file
    #[arg(long, value_name = "FILE")]
    json: Option<PathBuf>,
}

fn default_path() -> &'static str {
    if cfg!(windows) { "C:\\" } else { "/" }
}

/// `C:` means "current directory on C:" on Windows; the user means the drive.
fn normalize_arg(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    if s.len() == 2 && s.ends_with(':') && s.as_bytes()[0].is_ascii_alphabetic() {
        PathBuf::from(format!("{s}\\"))
    } else {
        p
    }
}

fn main() -> ExitCode {
    let args = Args::parse();
    let path = normalize_arg(args.path);
    if !path.is_dir() {
        eprintln!("diskscan: {} is not a folder", path.display());
        return ExitCode::FAILURE;
    }

    // Deep folder trees recurse deeply; give rayon workers room.
    rayon::ThreadPoolBuilder::new()
        .stack_size(16 * 1024 * 1024)
        .build_global()
        .expect("rayon pool");

    let progress = Progress::default();
    let spinner = ProgressBar::new_spinner();
    spinner.set_style(ProgressStyle::with_template("{spinner} {elapsed} {msg}").unwrap());
    spinner.enable_steady_tick(Duration::from_millis(100));

    let started = Instant::now();
    let done = std::sync::atomic::AtomicBool::new(false);
    let result = std::thread::scope(|s| {
        s.spawn(|| {
            while !done.load(Relaxed) {
                spinner.set_message(format!(
                    "{} files, {} folders, {} scanned, {} skipped",
                    report::thousands(progress.files.load(Relaxed)),
                    report::thousands(progress.dirs.load(Relaxed)),
                    ByteSize(progress.bytes.load(Relaxed)).display().iec(),
                    report::thousands(progress.errors.load(Relaxed)),
                ));
                std::thread::sleep(Duration::from_millis(150));
            }
        });
        let r = rayon::scope(|_| walk::scan(&path, args.top, &progress));
        done.store(true, Relaxed);
        r
    });
    let seconds = started.elapsed().as_secs_f64();
    spinner.finish_and_clear();

    let root = &result.root;
    let is_root = report::is_volume_root(&path);
    let volume = report::volume(&path);
    let unaccounted = volume.filter(|_| is_root).map(|v| v.used as i64 - root.size as i64);

    let report = Report {
        tool_version: env!("CARGO_PKG_VERSION"),
        scanned_at_unix: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        path: path.display().to_string(),
        is_volume_root: is_root,
        volume,
        scanned: root.size,
        cloud_only: root.cloud_only,
        unaccounted,
        elevated: report::is_elevated(),
        depth: args.depth,
        tree: tree::TreeJson::from_node(root, args.depth),
        top_files: result.top_files.clone(),
        hogs: hogs::known_hogs(root, &path, &result.virtual_disks),
        dev_junk: hogs::dev_junk(root, &path),
        errors: Errors { count: result.skipped.len(), paths: result.skipped.clone() },
        stats: Stats {
            seconds,
            files: root.files,
            dirs: root.dir_count(),
            files_per_sec: if seconds > 0.0 { root.files as f64 / seconds } else { 0.0 },
            reparse_points_skipped: result.reparse_skipped,
            compressed_or_sparse_files: result.compressed_files,
        },
    };

    print!("{}", report.render(root, &PrintOptions { depth: args.depth, min_size: args.min_size.as_u64() }));

    if let Some(json_path) = &args.json {
        let write = std::fs::File::create(json_path)
            .map_err(|e| e.to_string())
            .and_then(|f| serde_json::to_writer_pretty(std::io::BufWriter::new(f), &report).map_err(|e| e.to_string()));
        match write {
            Ok(()) => println!("\nJSON written to {}", json_path.display()),
            Err(e) => {
                eprintln!("diskscan: could not write {}: {e}", json_path.display());
                return ExitCode::FAILURE;
            }
        }
    }
    ExitCode::SUCCESS
}
