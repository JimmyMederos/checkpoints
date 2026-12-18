//! Listing one handle more than once, and from several threads at once,
//! always yields the whole directory: the first listing of a handle reads
//! through a dup, every later one through a fresh description.

use checkpoint_fs::PlatformRootedDir;

#[test]
fn repeated_and_concurrent_listings_each_see_every_entry() {
    let dir = std::env::temp_dir().join(format!("ckpt-fs-listing-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _guard = checkpoint_testdir::TestDir::adopt(&dir);
    for i in 0..500 {
        std::fs::write(dir.join(format!("f{i:04}")), b"x").unwrap();
    }
    let root = PlatformRootedDir::open(&dir).unwrap();
    assert_eq!(root.root_entries().unwrap().len(), 500);
    assert_eq!(root.root_entries().unwrap().len(), 500);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                for _ in 0..20 {
                    assert_eq!(root.root_entries().unwrap().len(), 500);
                }
            });
        }
    });
    // A fresh handle's very first listing is complete too.
    let fresh = PlatformRootedDir::open(&dir).unwrap();
    assert_eq!(fresh.root_entries().unwrap().len(), 500);
    std::fs::remove_dir_all(&dir).unwrap();
}
