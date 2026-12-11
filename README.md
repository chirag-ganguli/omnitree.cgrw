<p align="center">
  <img src="assets/icons/omnitree-256.png" width="128" height="128" alt="OmniTree logo">
</p>

<h1 align="center">OmniTree</h1>

<p align="center">
  A fast, open-source disk space analyzer for Windows and macOS, written in Rust.
  <br>
  <a href="https://chiragganguli.com/projects/omnitree/">Website</a> ·
  <a href="https://github.com/chirag-ganguli/omnitree.cgrw/releases">Download</a> ·
  <a href="https://github.com/chirag-ganguli/omnitree.cgrw/issues">Report a bug</a>
</p>

<p align="center">
  <a href="https://github.com/chirag-ganguli/omnitree.cgrw/actions/workflows/release.yaml"><img src="https://github.com/chirag-ganguli/omnitree.cgrw/actions/workflows/release.yaml/badge.svg" alt="Build status"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0-blue.svg" alt="License: GPL-3.0"></a>
</p>

---

OmniTree shows what is using space on a drive, as a sortable folder tree and an interactive treemap. Most analyzers ask the operating system about each file one at a time. OmniTree reads file system metadata in bulk instead:

- **Windows (NTFS):** reads the Master File Table (`$MFT`) straight off the volume and parses it on all CPU cores.
- **macOS (APFS/HFS+):** uses `getattrlistbulk(2)` to fetch hundreds of directory entries per system call.
- **Everything else** (exFAT, FAT32, network shares, single folders, Windows without admin rights): a parallel work-stealing directory scanner.

## Features

- **Folder tree and treemap.** Every folder is sorted largest first, with its share of the drive, allocated size, logical size and file count. Click a column header to sort by name, size or file count. The treemap uses the same colours as the file-type panel; click to select, double-click to zoom in, right-click to zoom out, or click any folder in the breadcrumb above it.
- **Cleanup suggestions.** After each scan, OmniTree groups data that's usually safe to remove: package and build caches (`node_modules`, `npm-cache`, Rust `target`, Python and Gradle caches), browser and app caches, temp folders, crash dumps, large logs and installers left in Downloads. Each category shows its total and says whether to delete it here or through Windows / macOS (Recycle Bin, old Windows installations, page and swap files).
- **Permanently deleted files (Windows, NTFS, administrator).** The Cleanup tab has a *Permanently deleted (recoverable)* category for files that were deleted for good (not in the Recycle Bin) but whose data is still on the drive. OmniTree reads freed `$MFT` records and checks the volume's cluster bitmap, so it lists only files with at least some clusters still unused. Files with some clusters reused are marked ⚠ and may recover damaged. Select a file and click **Recover…** to copy it to a folder you pick. Pick a different drive: saving to the same one can overwrite other deleted files. Compressed and encrypted files are not listed. These files never count towards folder sizes, the treemap or search.
- **System space, one click.** The *System space* tab lists space the operating system keeps for itself, with a button that cleans each item up after a plain-language confirmation. Nothing opens a console window. Windows: Recycle Bin, restore points, Windows Update downloads, shared update files, old update leftovers, the previous Windows version, the hibernation file and Docker. macOS: Trash, temporary Time Machine backups (asks for your password), old iOS simulators, Docker, and Xcode archives, Mail attachment copies, Messages photos and files, iPhone and iPad backups and Xcode device files (these go to the Trash). Docker cleanup never touches volumes. Sizes come from the scan, so scan a whole drive to see them. *Other system data* shows used space that can't be attributed to files. After a cleanup OmniTree reports how much space was freed and rescans.
- **Shred and wipe (separate from the Trash).** Select files or folders in any tab and click **Shred...** (or right-click). After one confirmation, where you also pick how to overwrite (1, 3 or 7 passes), the data is overwritten, renamed and removed. It never goes to the Recycle Bin. The **Shred** tab also has **Wipe free space**, which overwrites all unused space so earlier deletions can't be recovered, including the *Permanently deleted* list. System folders, your home folder, drive roots, links and cloud placeholders are never shredded. Overwriting can't reach copies kept by SSDs, snapshots, backups or cloud services, so for those erase the whole drive or use full-disk encryption.
- **Largest files.** One list of the 1,000 biggest files anywhere in the scan, whatever folder they're in.
- **True on-disk size.** Switch between *allocated* size (clusters actually used, so compressed, sparse and cloud-only files show their real cost) and *logical* size. Hardlinked files are counted once.
- **Any attached drive.** Internal disks, USB hard drives and SSDs, SD cards and network shares are listed with their name, type, file system and capacity. Drives plugged in while OmniTree is open appear automatically.
- **One file system per scan.** Scanning `/` on macOS or Linux doesn't wander into external drives, network mounts or `/proc`.
- **Instant search** across millions of files by name or extension (`node_modules`, `.vhdx`, `.mp4`), with each match's location shown.
- **File-type breakdown.** See which extensions use the most space and highlight them in the treemap.
- **Safe cleanup.** Move files or folders to the Recycle Bin / Trash after a confirmation prompt. Totals update in place without a rescan.
- **CSV export** of what you're looking at: the treemap's current folder, search results, the largest files or a cleanup category.
- **Keyboard friendly.** Arrow keys, Home/End and Page Up/Down move through the table; Left/Right collapse and expand folders; Enter focuses the treemap on the selection.
- **Automatic updates** from GitHub Releases, with SHA-256 verification. Nothing is installed until you click *Update now*.

## Download

Get the latest build from the [Releases page](https://github.com/chirag-ganguli/omnitree.cgrw/releases).

| Platform | File | Notes |
| --- | --- | --- |
| Windows 10/11 (x64) | `OmniTree-windows-x64-setup.exe` | Installer. Adds a Start menu entry and an uninstaller. |
| Windows 10/11 (x64) | `OmniTree-windows-x64.exe` / `.zip` | Portable. Runs without installing. |
| macOS 11+ (Apple Silicon and Intel) | `OmniTree-macos-universal.dmg` | Drag `OmniTree.app` to Applications. |

Each file has a matching `.sha256` checksum next to it.

Tagged releases (`v*`) are stable. The `nightly` release is rebuilt from every push to `main`.

### Windows

1. Run the installer or the portable `.exe`.
2. The builds aren't code-signed yet, so SmartScreen may warn about an unrecognised publisher. Click **More info → Run anyway**.
3. Accept the administrator (UAC) prompt. OmniTree needs it to read the raw `$MFT`. If it can't read the `$MFT`, it falls back to the slower scanner and the status bar says why.

### macOS

1. Open the `.dmg` and drag **OmniTree.app** to **Applications**.
2. The app is ad-hoc signed rather than notarised, so Gatekeeper blocks the first launch. Clear the quarantine flag once:

   ```sh
   xattr -cr /Applications/OmniTree.app
   ```

3. Optional: to measure protected folders such as `~/Library/Containers` or the whole startup disk, enable OmniTree under **System Settings → Privacy & Security → Full Disk Access**.

### Linux

OmniTree builds and runs on Linux using the portable scanner, but it isn't packaged or regularly tested there, and self-update isn't available. See [Building from source](#building-from-source).

## Usage

Pick a drive from the drop-down (or click **Scan folder…** for a single folder) and click **Scan**. You can also pass a folder on the command line, for example `omnitree D:\Projects`, to scan it at startup.

Switch between **Folders**, **Largest files**, **Cleanup**, **System space** and **Shred** with the tabs under the toolbar.

| Action | How |
| --- | --- |
| Expand or collapse a folder | Click the arrow next to it, or <kbd>→</kbd> / <kbd>←</kbd> |
| Move through the table | <kbd>↑</kbd> <kbd>↓</kbd>, <kbd>Page Up</kbd> <kbd>Page Down</kbd>, <kbd>Home</kbd> <kbd>End</kbd> |
| Sort | Click a column header (click again to reverse) |
| Zoom the treemap into a folder | Double-click it in the tree or the treemap, or press <kbd>Enter</kbd> |
| Zoom the treemap out | Right-click the treemap, press <kbd>Backspace</kbd>, use **⬆**, or click a folder in the breadcrumb |
| Find an item in the tree | Click it in the treemap, or double-click it in search results, Largest files or Cleanup |
| Open, reveal, copy path, move to Trash | Right-click an item, or use the buttons under the table |
| Move the selection to the Trash | <kbd>Delete</kbd> (asks for confirmation) |
| Select several rows | Tick the checkboxes, <kbd>Ctrl</kbd>/<kbd>⌘</kbd>+click, or <kbd>Shift</kbd>+click for a range. <kbd>Ctrl</kbd>/<kbd>⌘</kbd>+<kbd>A</kbd> selects everything listed, <kbd>Esc</kbd> clears. Then move all to the Trash, recover all, copy their paths or export them to CSV |
| Switch views | <kbd>Ctrl</kbd>+<kbd>1</kbd> Folders, <kbd>Ctrl</kbd>+<kbd>2</kbd> Largest files, <kbd>Ctrl</kbd>+<kbd>3</kbd> Cleanup, <kbd>Ctrl</kbd>+<kbd>4</kbd> System space, <kbd>Ctrl</kbd>+<kbd>5</kbd> Shred (<kbd>⌘</kbd> on macOS) |
| Search | <kbd>Ctrl</kbd>+<kbd>F</kbd> (<kbd>⌘</kbd>+<kbd>F</kbd> on macOS); <kbd>Esc</kbd> clears it |
| Rescan | <kbd>F5</kbd> or **Rescan** |
| Check for updates | **ℹ** button in the toolbar |

## Privacy

OmniTree has no telemetry, analytics or accounts. Scan results never leave your computer.

The only network traffic is the update check. At startup (and whenever you click *Check for updates*), OmniTree downloads a small `update.json` file from the project's GitHub Releases. It doesn't use the GitHub API, so it isn't affected by the API's hourly limit for anonymous users. If you choose to update, it downloads the release file from `github.com` and checks it against the SHA-256 in `update.json`. To turn off the startup check, set the environment variable `OMNITREE_NO_UPDATE_CHECK=1`.

## How it works

**NTFS.** OmniTree opens the volume (`\\.\C:`), validates the boot sector, and decodes the `$MFT`'s own data runs from record 0 to find where the table lives on disk. It then streams the table in 4 MB chunks. [Rayon](https://github.com/rayon-rs/rayon) parses each chunk's records (usually 1 KB each) in parallel: it applies the update-sequence fixups and reads the `$FILE_NAME` and `$DATA` attributes. Parent references rebuild the directory tree, and anything not reachable from the root directory (record 5) is dropped.

**APFS.** Directories are scanned breadth-first, one level at a time, across a thread pool. Each directory is read with `getattrlistbulk(2)` into a 128 KB buffer, returning name, type, inode, logical size and allocated size together.

**Memory layout.** Every file and folder is a fixed-size record in one contiguous array, with names in a shared string buffer and children stored as slices of a single index array. Folder sizes roll up bottom-up in one pass. Deleting a folder subtracts its size from each ancestor, so the UI never needs a rescan.

## Building from source

You need a stable [Rust toolchain](https://rustup.rs/), **1.95 or newer**.

```sh
git clone https://github.com/chirag-ganguli/omnitree.cgrw.git
cd omnitree.cgrw
cargo build --release
```

The binary is at `target/release/omnitree` (`omnitree.exe` on Windows).

- Release builds on Windows embed a manifest that requests administrator rights. Debug builds (`cargo run`) don't, so they use the portable scanner unless you start them from an elevated terminal.
- Local builds report the `dev` update channel and don't check for updates at startup.

Run the tests with:

```sh
cargo test
```

### Project layout

```
src/
  main.rs            entry point, window setup
  app.rs             UI: toolbar, tree table, treemap panel, dialogs
  arena.rs           flat file tree, size roll-up, search, in-place deletes
  insights.rs        cleanup suggestions and the largest-files list
  widgets.rs         text fitting and number formatting for the UI
  treemap.rs         squarified treemap layout
  volumes.rs         drive list, drive type detection, hot-plug watcher
  updater.rs         GitHub Releases update check, download, verify, install
  scanner/
    mod.rs           picks a scanner for the target
    windows.rs       raw NTFS $MFT reader
    macos.rs         getattrlistbulk scanner
    parallel.rs      portable parallel scanner
    mounts.rs        mount table, one-file-system boundary
assets/icons/        app icons (generated)
installer/windows/   Inno Setup script for the Windows installer
tools/icongen/       generates every icon in assets/icons
```

## Contributing

Bug reports and pull requests are welcome. For a bug, please include your OS version, the drive's file system, and whether OmniTree was running as administrator. Before opening a pull request, run `cargo test` and `cargo clippy --all-targets`.

## License

[Chirag Ganguli](https://chiragganguli.com).

OmniTree is free software, released under the [GNU General Public License v3.0](LICENSE). You may use, study, share and modify it. If you distribute modified versions, they must also be released under the GPL-3.0 with their source code.
