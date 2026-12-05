# diskscan

Windows disk usage scanner. Shows the biggest folders and files, known Windows and dev space hogs, and how much used space the scan couldn't find. Read-only: it never deletes anything.

## Build and run (Windows)

Needs Rust stable (https://rustup.rs) and the MSVC build tools.

```powershell
git clone https://github.com/jjmss/diskscan.git
cd diskscan
cargo build --release
.\target\release\diskscan.exe C:\
```

Run it from an elevated terminal (Run as administrator) to read more folders.

## Options

```
diskscan [PATH] [--top 20] [--depth 3] [--min-size 100MB] [--json out.json]
```

- `PATH`: drive or folder to scan (default `C:\`)
- `--top`: number of largest files to list
- `--depth`: depth of the folder tree in the report and the JSON
- `--min-size`: hide smaller folders in the tree (`500MB`, `1GiB`, ...)
- `--json`: also write the full report as JSON, so two scans can be compared later

Always test with a release build: a debug build scans much slower.

## Without Rust

Download `diskscan.exe` from the latest release (https://github.com/jjmss/diskscan/releases) and run it from PowerShell:

```powershell
.\diskscan.exe C:\
```
