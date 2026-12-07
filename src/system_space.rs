//! Space the operating system keeps for itself (restore points, update downloads, snapshots,
//! the Trash...) with a one-click cleanup for each. The user never sees a command line:
//! every task here runs its tools hidden and reports in plain language.

use crate::arena::{DriveArena, NodeId};
use crate::insights::{Category, Insights};
use std::path::{Path, PathBuf};

/// Something OmniTree knows how to clean up on its own. Variants for the other operating
/// system are never built there.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Task {
    EmptyRecycleBin,
    RestorePoints { drive: char },
    UpdateCache,
    DeliveryCache,
    ComponentStore,
    OldWindows(Vec<PathBuf>),
    Hibernation,
    EmptyTrash,
    Snapshots(Vec<String>),
    Simulators,
    Docker,
    MoveToTrash(Vec<PathBuf>),
}

#[derive(Clone, Debug)]
pub struct SystemItem {
    pub task: Task,
    pub title: String,
    pub detail: String,
    /// `None` when the size can't be known in advance.
    pub bytes: Option<u64>,
    /// What the user gives up, shown in the confirmation.
    pub warning: String,
    pub button: &'static str,
    /// Takes more than a few seconds.
    pub slow: bool,
}

#[derive(Clone, Debug, Default)]
pub struct SystemSpace {
    pub items: Vec<SystemItem>,
    /// Used space on the drive that the scan couldn't attribute to any file.
    pub other_bytes: u64,
}

/// Below this, "other system data" is rounding noise and isn't shown.
pub const OTHER_MIN_BYTES: u64 = 256 * 1024 * 1024;

fn size_of(arena: &DriveArena, id: Option<NodeId>) -> u64 {
    id.map(|i| arena.nodes[i as usize].allocated_size).unwrap_or(0)
}

fn size_at(arena: &DriveArena, path: &Path) -> u64 {
    size_of(arena, arena.find_abs(path))
}

pub fn detect(arena: &DriveArena, insights: &Insights) -> SystemSpace {
    let mut items = Vec::new();

    let (bin_bytes, bin_count) = insights.group_total(arena, Category::RecycleBin, true);
    if bin_count > 0 && bin_bytes > 0 {
        items.push(trash_item(bin_bytes));
    }
    platform_items(arena, &mut items);
    items.sort_by_key(|i| std::cmp::Reverse(i.bytes.unwrap_or(0)));

    let mut other_bytes = 0;
    if arena.root_path.parent().is_none() {
        if let Some((total, free)) = crate::scanner::volume_space(&arena.root_path) {
            other_bytes = (total - free.min(total)).saturating_sub(arena.nodes[0].allocated_size);
        }
    }
    SystemSpace { items, other_bytes }
}

#[cfg(windows)]
fn trash_item(bytes: u64) -> SystemItem {
    SystemItem {
        task: Task::EmptyRecycleBin,
        title: "Recycle Bin".into(),
        detail: "Files you deleted but haven't emptied from the Recycle Bin yet.".into(),
        bytes: Some(bytes),
        warning: "Everything in the Recycle Bin will be deleted for good.".into(),
        button: "Empty Recycle Bin",
        slow: false,
    }
}

#[cfg(not(windows))]
fn trash_item(bytes: u64) -> SystemItem {
    SystemItem {
        task: Task::EmptyTrash,
        title: "Trash".into(),
        detail: "Files you moved to the Trash but haven't emptied yet.".into(),
        bytes: Some(bytes),
        warning: "Everything in the Trash will be deleted for good.".into(),
        button: "Empty Trash",
        slow: false,
    }
}

#[cfg(windows)]
fn platform_items(arena: &DriveArena, items: &mut Vec<SystemItem>) {
    let sys_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("C:\\Windows"));
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default();
    windows_items(arena, &sys_root, &home, items);
}

#[cfg(target_os = "macos")]
fn platform_items(arena: &DriveArena, items: &mut Vec<SystemItem>) {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    mac_items(arena, &home, &list_snapshots(), items);
}

#[cfg(not(any(windows, target_os = "macos")))]
fn platform_items(_arena: &DriveArena, _items: &mut Vec<SystemItem>) {}

#[allow(dead_code)]
fn drive_letter(path: &Path) -> Option<char> {
    let b = path.to_str()?.as_bytes();
    (b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic()).then(|| (b[0] as char).to_ascii_uppercase())
}

/// Windows items. `sys_root` is the Windows folder (normally `C:\Windows`).
#[allow(dead_code)]
fn windows_items(arena: &DriveArena, sys_root: &Path, home: &Path, items: &mut Vec<SystemItem>) {
    let root = arena.root_path.clone();
    if root.parent().is_some() {
        return; // these folders are only meaningful when a whole drive was scanned
    }

    if let Some(drive) = drive_letter(&root) {
        let bytes = size_at(arena, &root.join("System Volume Information"));
        if bytes > 0 {
            items.push(SystemItem {
                task: Task::RestorePoints { drive },
                title: "Windows restore points".into(),
                detail: "Snapshots Windows keeps so it can roll back after a bad update or driver. The size shown is the most it could free.".into(),
                bytes: Some(bytes),
                warning: "You won't be able to roll Windows back to an earlier date. Windows creates new restore points as you go.".into(),
                button: "Remove restore points",
                slow: false,
            });
        }
    }

    let bytes = size_at(arena, &sys_root.join("SoftwareDistribution").join("Download"));
    if bytes > 0 {
        items.push(SystemItem {
            task: Task::UpdateCache,
            title: "Windows Update downloads".into(),
            detail: "Installer files Windows has already downloaded and used.".into(),
            bytes: Some(bytes),
            warning: "Windows downloads them again only if it needs them.".into(),
            button: "Clear downloads",
            slow: false,
        });
    }

    let delivery = ["ServiceProfiles", "NetworkService", "AppData", "Local", "Microsoft", "Windows", "DeliveryOptimization", "Cache"]
        .iter()
        .fold(sys_root.to_path_buf(), |p, s| p.join(s));
    let bytes = size_at(arena, &delivery);
    if bytes > 0 {
        items.push(SystemItem {
            task: Task::DeliveryCache,
            title: "Shared update files".into(),
            detail: "Update files Windows keeps so it can share them with other PCs.".into(),
            bytes: Some(bytes),
            warning: "Windows fetches them again if it needs them.".into(),
            button: "Clear files",
            slow: false,
        });
    }

    if arena.find_abs(&sys_root.join("WinSxS")).is_some() {
        items.push(SystemItem {
            task: Task::ComponentStore,
            title: "Old Windows update leftovers".into(),
            detail: "Older copies of system files that Windows keeps after updates. How much this frees is only known once it finishes.".into(),
            bytes: None,
            warning: "This can take several minutes. You won't be able to uninstall some past Windows updates.".into(),
            button: "Clean up",
            slow: true,
        });
    }

    let old: Vec<PathBuf> = ["Windows.old", "$Windows.~BT", "$Windows.~WS"]
        .iter()
        .map(|n| root.join(n))
        .filter(|p| size_at(arena, p) > 0)
        .collect();
    if !old.is_empty() {
        let bytes = old.iter().map(|p| size_at(arena, p)).sum();
        items.push(SystemItem {
            task: Task::OldWindows(old),
            title: "Previous Windows version".into(),
            detail: "Files Windows keeps so you can go back to the version you had before the last big update.".into(),
            bytes: Some(bytes),
            warning: "You won't be able to go back to the previous version of Windows. This can take a few minutes.".into(),
            button: "Remove",
            slow: true,
        });
    }

    if !home.as_os_str().is_empty() {
        docker_item(arena, &home.join("AppData").join("Local").join("Docker"), items);
    }

    let bytes = size_at(arena, &root.join("hiberfil.sys"));
    if bytes > 0 {
        items.push(SystemItem {
            task: Task::Hibernation,
            title: "Hibernation file".into(),
            detail: "A copy of your memory that Windows saves when the PC hibernates or starts fast.".into(),
            bytes: Some(bytes),
            warning: "Hibernate and Fast Startup will be turned off. You can turn them back on in Windows power settings.".into(),
            button: "Turn off hibernation",
            slow: false,
        });
    }
}

/// macOS items. `snapshots` are the dates of Time Machine's local snapshots.
#[allow(dead_code)]
fn mac_items(arena: &DriveArena, home: &Path, snapshots: &[String], items: &mut Vec<SystemItem>) {
    if !snapshots.is_empty() {
        let n = snapshots.len();
        items.push(SystemItem {
            task: Task::Snapshots(snapshots.to_vec()),
            title: "Temporary Time Machine backups".into(),
            detail: format!(
                "{} short-term backup{} your Mac keeps on its own drive. macOS removes them when it needs room, but you can remove them now.",
                n,
                if n == 1 { "" } else { "s" }
            ),
            bytes: None,
            warning: "You'll be asked for your Mac password. Your regular Time Machine backups on other disks aren't touched.".into(),
            button: "Remove",
            slow: false,
        });
    }

    let sims = home.join("Library/Developer/CoreSimulator");
    let bytes = size_at(arena, &sims);
    if bytes > 0 {
        items.push(SystemItem {
            task: Task::Simulators,
            title: "Old iPhone and iPad simulators".into(),
            detail: "Test devices for developers. Only simulators that no longer work are removed, so this frees up to the size shown.".into(),
            bytes: Some(bytes),
            warning: "Simulators that can't run any more are deleted.".into(),
            button: "Remove old simulators",
            slow: false,
        });
    }

    docker_item(arena, &home.join("Library/Containers/com.docker.docker"), items);

    let archives = home.join("Library/Developer/Xcode/Archives");
    let bytes = size_at(arena, &archives);
    if bytes > 0 {
        items.push(SystemItem {
            task: Task::MoveToTrash(vec![archives]),
            title: "Xcode app archives".into(),
            detail: "Builds of your apps that Xcode saved when you archived them. Empty the Trash afterwards to free the space.".into(),
            bytes: Some(bytes),
            warning: "They move to the Trash. You need an archive to upload that exact build again or to read its crash reports, so keep the ones you still need.".into(),
            button: "Move to Trash",
            slow: false,
        });
    }

    // Mail keeps copies of attachments you opened in one of these two places.
    let mail: Vec<PathBuf> = [
        "Library/Mail Downloads",
        "Library/Containers/com.apple.mail/Data/Library/Mail Downloads",
    ]
    .iter()
    .map(|p| home.join(p))
    .filter(|p| size_at(arena, p) > 0)
    .collect();
    if !mail.is_empty() {
        let bytes = mail.iter().map(|p| size_at(arena, p)).sum();
        items.push(SystemItem {
            task: Task::MoveToTrash(mail),
            title: "Mail attachment copies".into(),
            detail: "Copies of attachments you opened in Mail. The originals stay in your mail. Empty the Trash afterwards to free the space.".into(),
            bytes: Some(bytes),
            warning: "They move to the Trash. Mail downloads them again when you open the attachment.".into(),
            button: "Move to Trash",
            slow: false,
        });
    }

    let messages = home.join("Library/Messages/Attachments");
    let bytes = size_at(arena, &messages);
    if bytes > 0 {
        items.push(SystemItem {
            task: Task::MoveToTrash(vec![messages]),
            title: "Messages photos and files".into(),
            detail: "Photos, videos and files people sent you in Messages. Empty the Trash afterwards to free the space.".into(),
            bytes: Some(bytes),
            warning: "They move to the Trash, and the photos and files will stop showing in your conversations. This is your own data: only continue if you don't need them. Moving the folder back from the Trash undoes it.".into(),
            button: "Move to Trash",
            slow: false,
        });
    }

    let support = home.join("Library/Developer/Xcode/iOS DeviceSupport");
    let bytes = size_at(arena, &support);
    if bytes > 0 {
        items.push(SystemItem {
            task: Task::MoveToTrash(vec![support]),
            title: "iPhone and iPad debugging files".into(),
            detail: "Files Xcode copies from a connected device. Empty the Trash afterwards to free the space.".into(),
            bytes: Some(bytes),
            warning: "They move to the Trash. Xcode downloads them again the next time you connect a device.".into(),
            button: "Move to Trash",
            slow: false,
        });
    }

    let backups = home.join("Library/Application Support/MobileSync/Backup");
    let bytes = size_at(arena, &backups);
    if bytes > 0 {
        items.push(SystemItem {
            task: Task::MoveToTrash(vec![backups]),
            title: "iPhone and iPad backups".into(),
            detail: "Backups of your devices stored on this Mac. Empty the Trash afterwards to free the space.".into(),
            bytes: Some(bytes),
            warning: "They move to the Trash. To restore a device from one of them, put it back first.".into(),
            button: "Move to Trash",
            slow: false,
        });
    }
}

/// Docker Desktop's disk image lives in `data_dir`. The cleanup removes only what Docker
/// itself reports as unused (stopped containers, unused images and build cache), never volumes.
#[allow(dead_code)]
fn docker_item(arena: &DriveArena, data_dir: &Path, items: &mut Vec<SystemItem>) {
    let bytes = size_at(arena, data_dir);
    if bytes == 0 {
        return;
    }
    items.push(SystemItem {
        task: Task::Docker,
        title: "Docker images and containers".into(),
        detail: "The disk Docker Desktop uses for its images, containers and build cache. Cleaning frees space inside Docker; the drive gets it back as Docker compacts its disk, which can take a while. Docker must be running.".into(),
        bytes: Some(bytes),
        warning: "Stopped containers, images no container uses, and build cache are deleted. Docker downloads or rebuilds them when needed. Your volumes (databases and other saved data) are not touched.".into(),
        button: "Clean up Docker",
        slow: true,
    });
}

/// Dates (`2024-05-01-120000`) from `tmutil listlocalsnapshots` output.
#[allow(dead_code)]
fn parse_snapshots(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|l| {
            let l = l.trim().strip_prefix("com.apple.TimeMachine.")?;
            let date = l.strip_suffix(".local").unwrap_or(l);
            valid_snapshot_date(date).then(|| date.to_string())
        })
        .collect()
}

/// Snapshot dates are put into a command line, so only the exact expected shape is accepted.
fn valid_snapshot_date(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 17
        && b.iter().enumerate().all(|(i, c)| match i {
            4 | 7 | 10 => *c == b'-',
            _ => c.is_ascii_digit(),
        })
}

#[cfg(all(target_os = "macos", not(test)))]
fn list_snapshots() -> Vec<String> {
    std::process::Command::new("tmutil")
        .args(["listlocalsnapshots", "/"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| parse_snapshots(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default()
}

#[cfg(all(target_os = "macos", test))]
fn list_snapshots() -> Vec<String> {
    Vec::new()
}

// ----------------------------------------------------------------------------------
// Running a task
// ----------------------------------------------------------------------------------

const GENERIC_FAILURE: &str = "It couldn't be completed. Make sure OmniTree is running as administrator and try again.";

/// Runs `task` to completion. Blocking: call from a worker thread.
pub fn run(task: &Task) -> Result<(), String> {
    match task {
        Task::MoveToTrash(paths) => {
            if paths.is_empty() {
                return Ok(());
            }
            trash::delete_all(paths).map_err(|_| "Some items couldn't be moved to the Trash.".to_string())
        }
        Task::Docker => docker_prune(),
        other => run_platform(other),
    }
}

/// `docker system prune -a -f`: no `--volumes`, so saved data is never removed.
fn docker_prune() -> Result<(), String> {
    use std::process::{Command, Stdio};
    #[cfg(windows)]
    use std::os::windows::process::CommandExt;

    // A GUI app doesn't inherit the shell's PATH, so also try the usual install locations.
    #[allow(unused_mut)]
    let mut candidates: Vec<&str> = vec!["docker"];
    #[cfg(target_os = "macos")]
    candidates.extend([
        "/usr/local/bin/docker",
        "/opt/homebrew/bin/docker",
        "/Applications/Docker.app/Contents/Resources/bin/docker",
    ]);
    #[cfg(windows)]
    candidates.push("C:\\Program Files\\Docker\\Docker\\resources\\bin\\docker.exe");

    let mut found = false;
    for c in candidates {
        let mut cmd = Command::new(c);
        cmd.args(["system", "prune", "-a", "-f"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        match cmd.status() {
            Ok(s) if s.success() => return Ok(()),
            Ok(_) => found = true,
            Err(_) => {}
        }
    }
    Err(if found {
        "Docker didn't respond. Open Docker Desktop, wait until it says it's running, and try again.".into()
    } else {
        "Docker couldn't be found on this computer.".into()
    })
}

#[cfg(windows)]
fn run_platform(task: &Task) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    /// Runs a tool with no console window and returns its exit code.
    fn tool(program: &str, args: &[&str]) -> Option<i32> {
        Command::new(program)
            .args(args)
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()
            .and_then(|s| s.code())
    }
    fn tool_ok(program: &str, args: &[&str], ok_codes: &[i32]) -> Result<(), String> {
        match tool(program, args) {
            Some(c) if ok_codes.contains(&c) => Ok(()),
            _ => Err(GENERIC_FAILURE.to_string()),
        }
    }

    match task {
        Task::EmptyRecycleBin => {
            use windows_sys::Win32::UI::Shell::SHEmptyRecycleBinW;
            // No confirmation, progress window or sound. E_UNEXPECTED means it was already empty.
            let hr = unsafe { SHEmptyRecycleBinW(std::ptr::null_mut(), std::ptr::null(), 0x7) };
            if hr >= 0 || hr as u32 == 0x8000_FFFF {
                Ok(())
            } else {
                Err("The Recycle Bin couldn't be emptied.".into())
            }
        }
        Task::RestorePoints { drive } => {
            let target = format!("/for={}:", drive);
            // vssadmin exits with 2 when there is nothing to delete.
            tool_ok("vssadmin", &["delete", "shadows", &target, "/all", "/quiet"], &[0, 2])
        }
        Task::UpdateCache => {
            let dir = windows_dir().join("SoftwareDistribution").join("Download");
            // Windows Update holds these files open while it runs.
            for svc in ["wuauserv", "bits"] {
                let _ = tool("net", &["stop", svc]);
            }
            let result = clear_dir_contents(&dir);
            for svc in ["bits", "wuauserv"] {
                let _ = tool("net", &["start", svc]);
            }
            result
        }
        Task::DeliveryCache => tool_ok(
            "powershell",
            &["-NoProfile", "-NonInteractive", "-Command", "Delete-DeliveryOptimizationCache -Force"],
            &[0],
        ),
        Task::ComponentStore => tool_ok(
            "dism",
            &["/Online", "/Cleanup-Image", "/StartComponentCleanup"],
            &[0, 3010],
        ),
        Task::OldWindows(paths) => {
            for p in paths {
                if !is_old_windows_path(p) {
                    return Err("That folder isn't a previous Windows installation.".into());
                }
                if !p.exists() {
                    continue;
                }
                let ps = p.to_string_lossy();
                // These folders are owned by the system; take ownership so they can be deleted.
                let _ = tool("takeown", &["/f", &ps, "/r", "/d", "y"]);
                let _ = tool("icacls", &[&ps, "/grant", "*S-1-5-32-544:(OI)(CI)F", "/t", "/c", "/q"]);
                std::fs::remove_dir_all(p).map_err(|_| GENERIC_FAILURE.to_string())?;
            }
            Ok(())
        }
        Task::Hibernation => tool_ok("powercfg", &["/hibernate", "off"], &[0]),
        _ => Err("This cleanup isn't available on Windows.".into()),
    }
}

#[cfg(windows)]
fn windows_dir() -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("C:\\Windows"))
}

/// Only the three folders Windows leaves behind after an upgrade, directly under a drive root.
#[allow(dead_code)]
fn is_old_windows_path(p: &Path) -> bool {
    let at_root = p.parent().is_some_and(|d| d.parent().is_none());
    at_root
        && p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| ["windows.old", "$windows.~bt", "$windows.~ws"].contains(&n.to_ascii_lowercase().as_str()))
}

/// Deletes everything inside `dir`, keeping `dir`. Fails only if nothing at all could be removed.
#[allow(dead_code)]
fn clear_dir_contents(dir: &Path) -> Result<(), String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(()); // nothing there
    };
    let (mut removed, mut failed) = (0usize, 0usize);
    for e in entries.flatten() {
        let p = e.path();
        let r = if e.file_type().is_ok_and(|t| t.is_dir()) {
            std::fs::remove_dir_all(&p)
        } else {
            std::fs::remove_file(&p)
        };
        if r.is_ok() {
            removed += 1;
        } else {
            failed += 1;
        }
    }
    if removed == 0 && failed > 0 {
        Err(GENERIC_FAILURE.to_string())
    } else {
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn run_platform(task: &Task) -> Result<(), String> {
    use std::process::{Command, Stdio};

    fn osascript(script: &str) -> Result<(), String> {
        let out = Command::new("osascript")
            .args(["-e", script])
            .stdin(Stdio::null())
            .output()
            .map_err(|_| "macOS couldn't start the cleanup.".to_string())?;
        if out.status.success() {
            return Ok(());
        }
        // -128 is "User canceled" in the password prompt.
        if String::from_utf8_lossy(&out.stderr).contains("-128") {
            Err("Cancelled.".into())
        } else {
            Err("It couldn't be completed. If macOS asked for permission, allow it and try again.".into())
        }
    }

    match task {
        Task::EmptyTrash => osascript("tell application \"Finder\" to empty the trash"),
        Task::Snapshots(dates) => {
            if dates.is_empty() || !dates.iter().all(|d| valid_snapshot_date(d)) {
                return Err("The list of backups was not valid.".into());
            }
            let cmds: Vec<String> = dates.iter().map(|d| format!("tmutil deletelocalsnapshots {}", d)).collect();
            osascript(&format!(
                "do shell script \"{}\" with administrator privileges",
                cmds.join("; ")
            ))
        }
        Task::Simulators => {
            let ok = Command::new("xcrun")
                .args(["simctl", "delete", "unavailable"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if ok {
                Ok(())
            } else {
                Err("The simulators couldn't be removed.".into())
            }
        }
        _ => Err("This cleanup isn't available on macOS.".into()),
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn run_platform(_task: &Task) -> Result<(), String> {
    Err("This cleanup isn't available on this system.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::FLAG_DIR;

    fn dir(a: &mut DriveArena, p: NodeId, n: &str) -> NodeId {
        a.push_node(p, n, 0, 0, FLAG_DIR)
    }

    fn root() -> PathBuf {
        PathBuf::from(if cfg!(windows) { "C:\\" } else { "/" })
    }

    #[test]
    fn parses_only_well_formed_snapshot_names() {
        let out = "Snapshots for volume group containing disk /:\ncom.apple.TimeMachine.2024-05-01-120000.local\ncom.apple.TimeMachine.2024-05-02-010203\ncom.apple.TimeMachine.bad; rm -rf /.local\n";
        assert_eq!(parse_snapshots(out), vec!["2024-05-01-120000", "2024-05-02-010203"]);
        assert!(valid_snapshot_date("2024-05-01-120000"));
        assert!(!valid_snapshot_date("2024-05-01-12000;"));
        assert!(!valid_snapshot_date(""));
    }

    #[test]
    fn only_upgrade_leftovers_at_a_drive_root_may_be_removed() {
        let r = |s: &str| is_old_windows_path(Path::new(s));
        if cfg!(windows) {
            assert!(r("C:\\Windows.old"));
            assert!(r("D:\\$WINDOWS.~BT"));
            assert!(!r("C:\\Windows"));
            assert!(!r("C:\\Users\\Windows.old"));
            assert!(!r("C:\\"));
        } else {
            assert!(r("/Windows.old"));
            assert!(!r("/home/Windows.old"));
        }
    }

    #[test]
    fn finds_paths_case_insensitively_and_not_by_prefix() {
        let mut a = DriveArena::with_capacity(root(), 8);
        let w = dir(&mut a, 0, "Windows");
        let sd = dir(&mut a, w, "SoftwareDistribution");
        a.finalize_hierarchy();
        assert_eq!(a.find_abs(&root().join("windows").join("softwaredistribution")), Some(sd));
        assert_eq!(a.find_abs(&root()), Some(0));
        assert_eq!(a.find_abs(&root().join("Windows2")), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_items_come_from_scanned_sizes() {
        let mut a = DriveArena::with_capacity(PathBuf::from("C:\\"), 16);
        let w = dir(&mut a, 0, "Windows");
        let sd = dir(&mut a, w, "SoftwareDistribution");
        let dl = dir(&mut a, sd, "Download");
        a.push_node(dl, "x.cab", 500, 4096, 0);
        dir(&mut a, w, "WinSxS");
        let old = dir(&mut a, 0, "Windows.old");
        a.push_node(old, "big.dll", 9000, 12288, 0);
        a.push_node(0, "hiberfil.sys", 100, 8192, 0);
        a.finalize_hierarchy();
        let mut items = Vec::new();
        windows_items(&a, Path::new("C:\\WINDOWS"), Path::new("C:\\Users\\me"), &mut items);
        let kinds: Vec<_> = items.iter().map(|i| i.task.clone()).collect();
        assert_eq!(
            kinds,
            vec![
                Task::UpdateCache,
                Task::ComponentStore,
                Task::OldWindows(vec![PathBuf::from("C:\\Windows.old")]),
                Task::Hibernation
            ]
        );
        assert_eq!(items[0].bytes, Some(4096));
        assert_eq!(items[2].bytes, Some(12288));
        assert!(items.iter().all(|i| !i.warning.is_empty() && !i.title.is_empty()));
    }

    #[cfg(windows)]
    #[test]
    fn windows_items_need_a_whole_drive_scan() {
        let mut a = DriveArena::with_capacity(PathBuf::from("C:\\Users\\me"), 4);
        a.push_node(0, "hiberfil.sys", 100, 8192, 0);
        a.finalize_hierarchy();
        let mut items = Vec::new();
        windows_items(&a, Path::new("C:\\Windows"), Path::new("C:\\Users\\me"), &mut items);
        assert!(items.is_empty());
    }

    #[test]
    fn mac_items_list_snapshots_and_sized_folders() {
        let mut a = DriveArena::with_capacity(PathBuf::from("/"), 16);
        let users = dir(&mut a, 0, "Users");
        let me = dir(&mut a, users, "me");
        let lib = dir(&mut a, me, "Library");
        let dev = dir(&mut a, lib, "Developer");
        let sim = dir(&mut a, dev, "CoreSimulator");
        a.push_node(sim, "d.img", 10, 8192, 0);
        let containers = dir(&mut a, lib, "Containers");
        let docker = dir(&mut a, containers, "com.docker.docker");
        a.push_node(docker, "Docker.raw", 10, 4096, 0);
        let messages = dir(&mut a, lib, "Messages");
        let att = dir(&mut a, messages, "Attachments");
        a.push_node(att, "pic.jpg", 10, 12288, 0);
        a.finalize_hierarchy();
        let mut items = Vec::new();
        mac_items(&a, Path::new("/Users/me"), &["2024-05-01-120000".to_string()], &mut items);
        let kinds: Vec<_> = items.iter().map(|i| i.task.clone()).collect();
        assert_eq!(
            kinds,
            vec![
                Task::Snapshots(vec!["2024-05-01-120000".into()]),
                Task::Simulators,
                Task::Docker,
                Task::MoveToTrash(vec![PathBuf::from("/Users/me").join("Library/Messages/Attachments")]),
            ]
        );
        assert_eq!(items[1].bytes, Some(8192));
        assert!(items[3].warning.contains("your own data"), "Messages cleanup must warn about personal data");
    }

    #[test]
    fn clearing_a_folder_keeps_the_folder() {
        let d = std::env::temp_dir().join(format!("omnitree-clear-{}", std::process::id()));
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("a.txt"), b"x").unwrap();
        std::fs::write(d.join("sub").join("b.txt"), b"y").unwrap();
        clear_dir_contents(&d).unwrap();
        assert!(d.exists() && std::fs::read_dir(&d).unwrap().next().is_none());
        std::fs::remove_dir(&d).unwrap();
        assert!(clear_dir_contents(&d).is_ok(), "a missing folder is fine");
    }
}
