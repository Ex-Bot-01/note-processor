//! The item listing: what `items.list` and `np items` read back after a scan.
//!
//! Filters, order and the date fallback are asserted against a real scan of a small vault, because the listing's whole
//! promise is that it agrees with what the scan stored.

use std::fs;
use std::path::Path;

use np_core::config::Config;
use np_core::db::Db;
use np_core::item_listing::{listing, valid_day, DateSource, ItemQuery};
use np_core::items::ItemState;
use np_core::scan;
use tempfile::TempDir;

/// A scanned vault holding `files`, and its open database.
fn scanned(files: &[(&str, &str)]) -> (TempDir, Db) {
    let tmp = TempDir::new().expect("test setup: tempdir");
    let root = tmp.path().join("ws");
    for (rel, contents) in files {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap_or(Path::new(&root))).expect("test setup: dir");
        fs::write(&path, contents).expect("test setup: note");
    }
    let cfg = Config {
        data_dir: tmp.path().join("data"),
        ..Config::default()
    };
    scan(&root, &cfg).expect("scan");
    let db = Db::open(&cfg.workspace_db(&root)).expect("open workspace db");
    (tmp, db)
}

fn paths_and_lines(query: &ItemQuery, db: &Db) -> Vec<(String, i64)> {
    listing(db, query)
        .expect("listing")
        .items
        .into_iter()
        .map(|item| (item.path, item.line))
        .collect()
}

#[test]
fn newest_date_first_then_path_then_line() {
    let (_tmp, db) = scanned(&[
        ("daily/2026-11-27.md", "- [ ] older\n"),
        ("daily/2026-11-28.md", "- [ ] b\n  - [ ] b child\n"),
        ("a/2026-11-28.md", "- [ ] a\n"),
    ]);
    assert_eq!(
        paths_and_lines(&ItemQuery::default(), &db),
        [
            ("a/2026-11-28.md".to_string(), 1),
            ("daily/2026-11-28.md".to_string(), 1),
            ("daily/2026-11-28.md".to_string(), 2),
            ("daily/2026-11-27.md".to_string(), 1),
        ]
    );
}

#[test]
fn an_undated_note_falls_back_to_its_modification_day_and_says_so() {
    let (_tmp, db) = scanned(&[("projects/infra.md", "- [ ] Renew certificate\n")]);
    let found = listing(&db, &ItemQuery::default()).expect("listing");
    assert_eq!(found.items.len(), 1);
    let item = &found.items[0];
    assert_eq!(item.date_source, DateSource::Mtime);
    assert!(
        valid_day(&item.date),
        "an mtime day is a real day: {}",
        item.date
    );
    assert_eq!(item.title.as_deref(), Some("infra"));
}

#[test]
fn filters_combine_and_a_limit_keeps_the_total() {
    let (_tmp, db) = scanned(&[
        (
            "daily/2026-11-28.md",
            "- [ ] open one ^t-aaaa\n- [x] done one\nwork paused\n",
        ),
        ("daily/2026-11-10.md", "- [ ] open old\n"),
        ("archive/2026-11-28.md", "- [ ] archived ^t-aaaa\n"),
    ]);
    let open_recent = ItemQuery {
        states: vec![ItemState::Open],
        since: Some("2026-11-16".to_string()),
        exclude: vec!["archive/".to_string()],
        ..ItemQuery::default()
    };
    assert_eq!(
        paths_and_lines(&open_recent, &db),
        [("daily/2026-11-28.md".to_string(), 1)]
    );
    let paused = ItemQuery {
        states: vec![ItemState::Paused],
        ..ItemQuery::default()
    };
    assert_eq!(
        paths_and_lines(&paused, &db),
        [("daily/2026-11-28.md".to_string(), 3)]
    );
    // One anchor in two notes: both are listed, and which is current is the client's call.
    let anchor = ItemQuery {
        anchor: Some("t-aaaa".to_string()),
        ..ItemQuery::default()
    };
    assert_eq!(
        paths_and_lines(&anchor, &db),
        [
            ("archive/2026-11-28.md".to_string(), 1),
            ("daily/2026-11-28.md".to_string(), 1),
        ]
    );
    let window = ItemQuery {
        prefix: Some("daily/".to_string()),
        until: Some("2026-11-27".to_string()),
        ..ItemQuery::default()
    };
    assert_eq!(
        paths_and_lines(&window, &db),
        [("daily/2026-11-10.md".to_string(), 1)]
    );
    let cut = listing(
        &db,
        &ItemQuery {
            limit: Some(2),
            ..ItemQuery::default()
        },
    )
    .expect("listing");
    assert_eq!((cut.items.len(), cut.total, cut.truncated), (2, 5, true));
}

#[test]
fn a_note_whose_file_is_gone_lists_nothing() {
    let tmp = TempDir::new().expect("test setup: tempdir");
    let root = tmp.path().join("ws");
    fs::create_dir_all(&root).expect("test setup: dir");
    fs::write(root.join("keep.md"), "- [ ] stays\n").expect("test setup: note");
    fs::write(root.join("gone.md"), "- [ ] goes\n").expect("test setup: note");
    let cfg = Config {
        data_dir: tmp.path().join("data"),
        ..Config::default()
    };
    scan(&root, &cfg).expect("first scan");
    fs::remove_file(root.join("gone.md")).expect("test setup: delete note");
    scan(&root, &cfg).expect("second scan");
    let db = Db::open(&cfg.workspace_db(&root)).expect("open workspace db");
    assert_eq!(
        paths_and_lines(&ItemQuery::default(), &db),
        [("keep.md".to_string(), 1)]
    );
}
