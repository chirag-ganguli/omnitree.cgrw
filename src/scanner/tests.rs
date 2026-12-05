use super::*;
use std::fs;
use std::path::PathBuf;

fn temp_tree(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("omnitree_test_{}_{}", tag, std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("sub/deeper")).unwrap();
    fs::write(root.join("a.txt"), vec![0u8; 1000]).unwrap();
    fs::write(root.join("sub/b.bin"), vec![0u8; 5000]).unwrap();
    fs::write(root.join("sub/deeper/c.bin"), vec![0u8; 20]).unwrap();
    root
}

#[test]
fn scans_directory_tree_with_correct_totals() {
    let root = temp_tree("scan");
    let arena = scan_path(&root, ScanProgress::new()).expect("scan ok");
    assert_eq!(arena.nodes[0].logical_size, 6020);
    assert_eq!(arena.nodes[0].file_count, 3);
    let bin = arena.ext_stats.iter().find(|e| e.ext == ".bin").unwrap();
    assert_eq!(bin.count, 2);
    let hit = arena.search("c.bin", 5);
    assert_eq!(hit.len(), 1);
    assert_eq!(arena.full_path(hit[0]), root.join("sub").join("deeper").join("c.bin"));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cancelled_scan_reports_cancellation() {
    let root = temp_tree("cancel");
    let progress = ScanProgress::new();
    progress.cancel_flag.store(true, Ordering::Relaxed);
    assert_eq!(scan_path(&root, progress).err().as_deref(), Some(CANCELLED));
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn missing_or_file_targets_are_errors() {
    let root = temp_tree("missing");
    assert!(scan_path(&root.join("nope"), ScanProgress::new()).is_err());
    assert!(scan_path(&root.join("a.txt"), ScanProgress::new()).is_err());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn volume_space_reports_capacity() {
    let (total, free) = volume_space(&std::env::temp_dir()).expect("volume info");
    assert!(total > 0 && free <= total);
}
