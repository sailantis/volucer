//! The walk and the diff, against a real temporary tree.

use super::*;
use std::path::Path;

/// A scratch directory that is removed when the test ends.
struct Tree(PathBuf);

impl Tree {
    fn new(name: &str) -> Tree {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "volucer-reload-{name}-{}-{unique}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create the tree");
        Tree(root)
    }

    fn write(&self, relative: &str, contents: &str) -> PathBuf {
        let path = self.0.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create the parent");
        }
        std::fs::write(&path, contents).expect("write the file");
        path
    }

    fn remove(&self, relative: &str) {
        std::fs::remove_file(self.0.join(relative)).expect("remove the file");
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn plan(root: &Path, patterns: &[&str]) -> Plan {
    Plan {
        dirs: vec![root.to_path_buf()],
        patterns: Extensions::from_config(
            &patterns
                .iter()
                .map(|value| (*value).to_string())
                .collect::<Vec<_>>(),
            "test",
        )
        .expect("valid"),
        recursive: true,
        ignore: Vec::new(),
    }
}

#[test]
fn the_walk_records_matching_files_only() {
    let tree = Tree::new("patterns");
    tree.write("app/Controller.php", "<?php");
    tree.write("app/views/index.twig", "<h1>");
    tree.write("public/app.js", "console.log(1)");

    let snapshot = Snapshot::of(&plan(tree.path(), &["php"]));
    assert_eq!(snapshot.len(), 1, "only the .php file counts: {snapshot:?}");
    let entry = snapshot.files.keys().next().expect("one file");
    assert!(entry.ends_with("Controller.php"), "{entry:?}");
}

#[test]
fn a_tree_that_did_not_change_reports_nothing() {
    // The property that keeps a one-second poller from rolling a pool every second.
    let tree = Tree::new("stable");
    tree.write("app/Controller.php", "<?php");
    let watched = plan(tree.path(), &["php"]);

    let first = Snapshot::of(&watched);
    let second = Snapshot::of(&watched);
    let changes = second.changes_from(&first);
    assert!(!changes.any(), "{changes:?}");
    assert_eq!(changes.describe(), None);
}

#[test]
fn a_new_file_is_reported_as_added() {
    let tree = Tree::new("added");
    tree.write("app/Existing.php", "<?php");
    let watched = plan(tree.path(), &["php"]);
    let before = Snapshot::of(&watched);

    tree.write("app/New.php", "<?php echo 1;");
    let changes = Snapshot::of(&watched).changes_from(&before);

    assert_eq!(changes.added.len(), 1, "{changes:?}");
    assert!(changes.added[0].ends_with("New.php"), "{changes:?}");
    assert!(changes.modified.is_empty() && changes.removed.is_empty());
}

#[test]
fn a_changed_file_is_reported_as_modified() {
    let tree = Tree::new("modified");
    tree.write("app/Controller.php", "<?php");
    let watched = plan(tree.path(), &["php"]);
    let before = Snapshot::of(&watched);

    // A different length, so the comparison does not depend on a filesystem whose timestamp
    // granularity could hide a same-size edit.
    tree.write("app/Controller.php", "<?php echo 'much longer';");
    let changes = Snapshot::of(&watched).changes_from(&before);

    assert_eq!(changes.modified.len(), 1, "{changes:?}");
    assert!(changes.modified[0].ends_with("Controller.php"));
    assert!(changes.added.is_empty() && changes.removed.is_empty());
}

#[test]
fn a_deleted_file_is_reported_as_removed() {
    let tree = Tree::new("removed");
    tree.write("app/Gone.php", "<?php");
    let watched = plan(tree.path(), &["php"]);
    let before = Snapshot::of(&watched);

    tree.remove("app/Gone.php");
    let changes = Snapshot::of(&watched).changes_from(&before);

    assert_eq!(changes.removed.len(), 1, "{changes:?}");
    assert!(changes.removed[0].ends_with("Gone.php"));
    assert!(changes.added.is_empty() && changes.modified.is_empty());
}

#[test]
fn a_batch_of_changes_arrives_as_one_report() {
    // A `git checkout` touching many files must produce one roll rather than one per file: the
    // caller's action is a whole-pool operation, so many of them would be a stampede.
    let tree = Tree::new("batch");
    tree.write("app/A.php", "<?php");
    let watched = plan(tree.path(), &["php"]);
    let before = Snapshot::of(&watched);

    for index in 0..5 {
        tree.write(&format!("app/New{index}.php"), "<?php");
    }
    let changes = Snapshot::of(&watched).changes_from(&before);

    assert_eq!(changes.len(), 5, "{changes:?}");
    assert!(changes
        .describe()
        .is_some_and(|text| text.contains("5 file(s)")));
}

#[test]
fn recursion_can_be_turned_off() {
    let tree = Tree::new("flat");
    tree.write("Top.php", "<?php");
    tree.write("nested/Deep.php", "<?php");

    let mut flat = plan(tree.path(), &["php"]);
    flat.recursive = false;
    let snapshot = Snapshot::of(&flat);
    assert_eq!(snapshot.len(), 1, "only the top level: {snapshot:?}");
    assert!(snapshot
        .files
        .keys()
        .next()
        .expect("one")
        .ends_with("Top.php"));
}

#[test]
fn an_ignored_directory_is_not_descended() {
    let tree = Tree::new("ignore");
    tree.write("app/Controller.php", "<?php");
    tree.write("vendor/composer/Installed.php", "<?php");

    let mut watched = plan(tree.path(), &["php"]);
    watched.ignore = vec!["vendor".to_string()];
    let snapshot = Snapshot::of(&watched);

    assert_eq!(snapshot.len(), 1, "{snapshot:?}");
    assert!(
        snapshot
            .files
            .keys()
            .next()
            .expect("one")
            .ends_with("Controller.php"),
        "the ignored tree must not be walked: {snapshot:?}"
    );
}

#[test]
fn an_ignored_name_matches_a_component_rather_than_a_substring() {
    // The bug a substring match has: `ignore = ["vendor"]` would also hide `vendorised/`, and
    // `["build"]` would hide `rebuild/`. Matched per component instead.
    let tree = Tree::new("ignore-component");
    tree.write("vendor/Inside.php", "<?php");
    tree.write("vendorised/Kept.php", "<?php");
    tree.write("rebuild/AlsoKept.php", "<?php");

    let mut watched = plan(tree.path(), &["php"]);
    watched.ignore = vec!["vendor".to_string(), "build".to_string()];
    let snapshot = Snapshot::of(&watched);

    assert_eq!(snapshot.len(), 2, "{snapshot:?}");
    let names: Vec<String> = snapshot
        .files
        .keys()
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert!(names.contains(&"Kept.php".to_string()), "{names:?}");
    assert!(names.contains(&"AlsoKept.php".to_string()), "{names:?}");
    assert!(!names.contains(&"Inside.php".to_string()), "{names:?}");
}

#[test]
fn a_directory_that_does_not_exist_is_skipped_rather_than_fatal() {
    // A developer deletes a directory; the watcher must not stop, because the alternative is a
    // server that exits when a tree is reorganised. The live directory is a small tree rather than
    // the temp root, so this does not walk the whole filesystem.
    let tree = Tree::new("missing-dir");
    tree.write("Kept.php", "<?php");

    let mut watched = plan(Path::new("this directory does not exist"), &["php"]);
    watched.dirs.push(tree.path().to_path_buf());
    let snapshot = Snapshot::of(&watched);

    assert_eq!(
        snapshot.len(),
        1,
        "the missing directory is skipped and the real one is still walked: {snapshot:?}"
    );
}

#[test]
fn several_directories_are_watched_together() {
    let first = Tree::new("multi-a");
    let second = Tree::new("multi-b");
    first.write("A.php", "<?php");
    second.write("B.php", "<?php");

    let mut watched = plan(first.path(), &["php"]);
    watched.dirs.push(second.path().to_path_buf());
    let snapshot = Snapshot::of(&watched);

    assert_eq!(snapshot.len(), 2, "{snapshot:?}");
}

#[test]
fn describing_a_change_names_the_first_file() {
    // A log line has to say something an operator can act on, not only a count.
    let tree = Tree::new("describe");
    let watched = plan(tree.path(), &["php"]);
    let before = Snapshot::of(&watched);
    tree.write("Only.php", "<?php");

    let changes = Snapshot::of(&watched).changes_from(&before);
    let text = changes.describe().expect("something changed");
    assert!(text.contains("1 file(s)"), "{text}");
    assert!(text.contains("Only.php"), "{text}");
}

#[test]
fn the_poller_stops_when_asked_and_reports_nothing_for_an_unchanged_tree() {
    // The stop path is what makes Ctrl-C responsive: a single `sleep(interval)` would hold the
    // process for up to a full interval.
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    let tree = Tree::new("poller-stop");
    tree.write("app/Controller.php", "<?php");

    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);

    let poller = Poller::new(
        plan(tree.path(), &["php"]),
        std::time::Duration::from_millis(50),
        move || flag.load(Ordering::Relaxed),
        move |_changes| {
            seen.fetch_add(1, Ordering::Relaxed);
        },
    );

    // Stop after 200 ms from another thread, so `run` cannot block the test.
    let stopper = Arc::clone(&stop);
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        stopper.store(true, Ordering::Relaxed);
    });

    let started = std::time::Instant::now();
    poller.run();
    let elapsed = started.elapsed();

    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "the poller must stop promptly, took {elapsed:?}"
    );
    assert_eq!(
        calls.load(Ordering::Relaxed),
        0,
        "an unchanged tree must produce no reports"
    );
}

#[test]
fn the_poller_reports_a_change_and_then_goes_quiet() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    let tree = Tree::new("poller-change");
    tree.write("app/Controller.php", "<?php");

    let reports = Arc::new(Mutex::new(Vec::new()));
    let collected = Arc::clone(&reports);
    let stop = Arc::new(AtomicBool::new(false));
    let writes = AtomicUsize::new(0);

    let plan = plan(tree.path(), &["php"]);
    let prime_path = tree.path().to_path_buf();

    let stopper = Arc::clone(&stop);
    let flag = Arc::clone(&stop);
    let poller = Poller::new(
        plan,
        std::time::Duration::from_millis(20),
        move || flag.load(Ordering::Relaxed),
        move |changes| {
            collected
                .lock()
                .expect("the reports mutex")
                .push(changes.len());
            writes.fetch_add(1, Ordering::Relaxed);
        },
    );

    // Change the tree shortly after the poller primes, then stop it.
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(60));
        // Written beside the target and renamed into place: an in-place `write` truncates the file
        // before writing it, so a poll landing in that gap sees an intermediate zero-length file
        // and the next tick reports a second change. The rename is one transition however the
        // poller's timing falls.
        let target = prime_path.join("app/Controller.php");
        let staged = prime_path.join("app/Controller.php.tmp");
        std::fs::write(&staged, "<?php echo 1;").expect("stage the new contents");
        std::fs::rename(&staged, &target).expect("rename into place");
        std::thread::sleep(std::time::Duration::from_millis(120));
        stopper.store(true, Ordering::Relaxed);
    });

    poller.run();

    let reports = reports.lock().expect("the reports mutex");
    assert_eq!(
        reports.len(),
        1,
        "one change must produce exactly one report, not one per tick: {reports:?}"
    );
    assert_eq!(reports[0], 1, "one file changed: {reports:?}");
}
