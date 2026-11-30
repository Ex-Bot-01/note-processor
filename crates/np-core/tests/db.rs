//! The workspace database: schema bookkeeping, moves that keep a note's identity,
//! deletions that only mark a row stale, and the foreign keys migration 3 added on top of both.
//!
//! Every assertion goes through SQL on the open connection, because what Task 10 relies on
//! is the state of the rows, not the return value of a helper. Rows for `notes`, `links`
//! and `items` are inserted here by hand: filling them in is Tasks 7-9's job, and this
//! module must not grow an API just to make its own tests shorter.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

// The hold times and the writer/holder handoff live in `tests/common/mod.rs`, which `tests/config.rs`
// uses for the registry as well, so a change to `BUSY_TIMEOUT_MS` moves both binaries together.
mod common;

use common::{contended, hold_write_lock, Contention, HOLD_MS, HOLD_PAST_TIMEOUT_MS};
use np_core::chunk::Chunk;
use np_core::config::Config;
use np_core::db::{
    apply_move, chunk_digest, chunk_state, delete_vectors_for_chunk, mark_stale, model_row,
    note_counts, record_artifact_stamp, upsert_file, upsert_vector, write_chunks_for_note,
    ChunkWrite, Db, DbError, Migration, NoteCounts, FK_ORPHANS_KEY, MIGRATIONS, NOTE_MERGE_KEY,
    PATHS_LOSSY_KEY,
};
use np_core::hash::{sha256_file, Snapshot};
use np_core::path_keys::RelPath;
use np_core::scan;
use tempfile::TempDir;

/// A snapshot as `walk` + [`np_core::hash::sha256_file`] would produce it: `case_key` is
/// the lowercased `rel`.
fn snap(rel: &str, hash: &str) -> Snapshot {
    Snapshot {
        rel_bytes: np_core::path_keys::rel_bytes_of_display(rel),
        case_bytes: np_core::path_keys::case_fold(rel.as_bytes()),
        rel: rel.to_string(),
        case_key: rel.to_lowercase(),
        hash: hash.to_string(),
        size: 12,
        mtime: 1_000,
        file_id: None,
    }
}

/// The single value a probe query returns, with the query in the failure message.
fn scalar<T: rusqlite::types::FromSql>(db: &Db, sql: &str) -> T {
    db.0.query_row(sql, [], |row| row.get::<_, T>(0))
        .unwrap_or_else(|err| panic!("query failed: {sql}\n{err}"))
}

/// The names one single-column query returns, in the order it returned them.
fn names(db: &Db, sql: &str) -> Vec<String> {
    db.0.prepare(sql)
        .unwrap_or_else(|err| panic!("query failed: {sql}\n{err}"))
        .query_map([], |row| row.get::<_, String>(0))
        .expect("name rows")
        .collect::<Result<Vec<_>, _>>()
        .expect("name values")
}

/// A table's column names, in declaration order.
fn column_names(db: &Db, table: &str) -> Vec<String> {
    db.0.prepare("SELECT name FROM pragma_table_info(?1) ORDER BY cid")
        .expect("pragma_table_info is readable")
        .query_map(rusqlite::params![table], |row| row.get::<_, String>(0))
        .unwrap_or_else(|err| panic!("{table} columns: {err}"))
        .collect::<Result<Vec<_>, _>>()
        .expect("column names")
}

/// A statement that has to be refused by a CHECK constraint.
///
/// The extended code is what is asserted, not just `ConstraintViolation`: a foreign key reports the
/// same primary code, so matching only that would let an orphan row satisfy the test while proving
/// nothing about the CHECK. Every caller therefore names a parent that exists.
fn rejects(db: &Db, sql: &str, column: &str) {
    let err =
        db.0.execute(sql, [])
            .expect_err("a CHECK constraint has to refuse this value");
    assert!(
        matches!(
            err,
            rusqlite::Error::SqliteFailure(fault, _)
                if fault.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_CHECK
        ),
        "expected a CHECK violation on {column}, got {err}"
    );
}

/// A note row for `rel` with the minimum the schema needs, returning its id.
///
/// The byte key is bound as bytes here exactly because [`a_string_bind_is_refused_from_every_key_column`]
/// shows what happens otherwise: a BLOB column accepts TEXT unless something refuses it, and this fixture
/// would then hand a note a key no reader can see.
/// The pair for a path spelled as text, which is what these fixtures hold.
fn path(rel: &str) -> RelPath {
    RelPath::from_display(rel)
}

fn insert_note(db: &Db, rel: &str, title: &str) -> i64 {
    db.0.execute(
        "INSERT INTO notes (rel_bytes, rel, title, title_source, encoding, word_count, body)
         VALUES (?1, ?2, ?3, 'filename', 'utf-8', 3, 'body text')",
        rusqlite::params![rel.as_bytes(), rel, title],
    )
    .expect("test setup: note row");
    db.0.last_insert_rowid()
}

#[test]
fn migrations_are_idempotent() {
    let tmp = TempDir::new().expect("test setup: tempdir");
    // A nested path so the same call is also shown to create the directories it needs.
    let path = tmp.path().join("workspaces").join("ws.sqlite");

    let first = Db::open(&path).expect("first open migrates");
    upsert_file(&first, &snap("a.md", "h1"), Path::new("/ws/a.md"), 7)
        .expect("test setup: one registry row");
    drop(first);
    let db = Db::open(&path).expect("second open applies nothing new");

    // One row per migration after two opens: the version bookkeeping neither re-applies
    // a migration nor counts the same one twice.
    assert_eq!(
        scalar::<i64>(&db, "SELECT COUNT(*) FROM schema_version"),
        MIGRATIONS.len() as i64
    );
    // The recorded versions are 1..=len with no gaps or duplicates.
    let versions: Vec<i64> =
        db.0.prepare("SELECT version FROM schema_version ORDER BY version")
            .expect("schema_version is readable")
            .query_map([], |row| row.get(0))
            .expect("schema_version rows")
            .collect::<Result<Vec<_>, _>>()
            .expect("schema_version values");
    assert_eq!(versions, (1..=MIGRATIONS.len() as i64).collect::<Vec<_>>());

    // Migration 1 created its tables and the second open neither recreated nor emptied them.
    // Without the written row, a version-bookkeeping bug that dropped and rebuilt a table would
    // look exactly as green as this test did before.
    assert_eq!(
        scalar::<String>(&db, "SELECT hash FROM files WHERE rel = 'a.md'"),
        "h1",
        "the row written before the reopen is still there"
    );
    assert!(path.exists(), "the database file is where it was asked for");
}

#[test]
fn a_schema_newer_than_this_build_is_an_error() {
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");
    {
        let db = Db::open(&path).expect("test setup: migrate");
        // A database written by a later version of this program.
        db.0.execute("INSERT INTO schema_version (version) VALUES (99)", [])
            .expect("test setup: future version row");
    }

    let err = Db::open(&path).expect_err("a newer schema must not be opened silently");
    assert!(
        err.to_string().contains("99"),
        "the error has to name the version it cannot handle: {err}"
    );
}

#[test]
fn an_unusable_database_path_names_itself() {
    let tmp = TempDir::new().expect("test setup: tempdir");
    // A regular file where the database's parent directory should be: `create_dir_all` cannot
    // work, and the failure is worthless to a report unless it says which path broke.
    let blocker = tmp.path().join("blocker");
    fs::write(&blocker, b"not a directory").expect("test setup: blocker file");
    let path = blocker.join("ws.sqlite");

    let err = Db::open(&path).expect_err("a file cannot hold a database directory");
    assert!(
        matches!(err, DbError::Io { .. }),
        "expected the io variant, got {err}"
    );
    assert!(
        err.to_string().contains(&path.display().to_string()),
        "the error names the database path: {err}"
    );
}

#[test]
fn the_schema_is_what_the_plan_mandates() {
    let db = Db::in_memory().expect("in-memory database");

    // The table list is the contract Tasks 8-10 write against, so it is pinned by name —
    // including `schema_version`, which is bookkeeping rather than a migration entry.
    let tables = names(
        &db,
        "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name",
    );
    assert_eq!(
        tables,
        [
            "chunks",
            "embeddings",
            "files",
            "headings",
            "items",
            "links",
            "media",
            "media_embeddings",
            "media_path",
            "meta",
            "model_files",
            "models",
            "notes",
            // Migration 11's keyword index. `notes_fts` is the table a query names; the four under it are FTS5's own shadow
            // tables (index, document store, sizes, config) — implementation of one index rather than four forgotten tables,
            // and pinned by name so nobody adds them to a `SELECT` by accident.
            "notes_fts",
            "notes_fts_config",
            "notes_fts_data",
            "notes_fts_docsize",
            "notes_fts_idx",
            "schema_version",
            "tags"
        ]
    );
    let indexes = names(
        &db,
        "SELECT name FROM sqlite_master WHERE type = 'index' AND sql IS NOT NULL ORDER BY name",
    );
    assert_eq!(
        indexes,
        [
            // Migration 4's pair of byte-key indexes, the display-fold index it kept for link resolution,
            // and `files_rel` — new, and load-bearing: `rel` lost its unique constraint, so without this
            // index round 1's row resolution and `mark_stale` would scan the table once per file.
            "files_case_bytes",
            "files_case_key",
            "files_rel",
            // Migration 12's lookup of one task by its anchor; partial, because most items carry none.
            "items_anchor",
            "links_dst_note_id",
            // Migration 10's lifecycle accessors both ask "does any path still hold this media row", which without an
            // index on `media_id` is a full scan of `media_path` per media row.
            "media_path_media_id",
            "notes_rel",
            "notes_rel_bytes",
            "tags_tag",
        ]
    );

    // Column names in declaration order: Tasks 8-10 address them by name, so a rename here
    // breaks them rather than merely differing.
    for (table, declared) in [
        (
            "files",
            "id rel_bytes case_bytes rel case_key abs hash size mtime state last_seen file_id",
        ),
        // Migration 12 appends the note's date and the item's anchor and nesting, by `ADD COLUMN` like every later step.
        (
            "notes",
            "id rel_bytes rel title title_source encoding word_count body date date_source",
        ),
        ("headings", "note_id level text line"),
        ("tags", "note_id tag"),
        ("links", "src_note_id dst_note_id kind target line origin"),
        (
            "items",
            "note_id text line state marker anchor depth parent_line",
        ),
        ("meta", "key value"),
        // Migration 7's three tables, pinned by the same argument as the rest: the chunker writes them and the
        // provider reads them column by column, so a rename here has to break that code rather than merely differ.
        (
            // Migration 8 appended the two verification-stamp columns at the end, which is where `ALTER TABLE
            // ADD COLUMN` can put them without a rebuild; the six install-time columns keep their order, because
            // `MODEL_COLUMNS` binds readers by position.
            "models",
            "id dim sha256 prefix_doc prefix_query installed_at verified_size verified_mtime",
        ),
        (
            "chunks",
            "id note_id ordinal chunker text byte_start byte_end source_hash",
        ),
        (
            "embeddings",
            "chunk_id model dim vector source_hash embedded_at",
        ),
        // Migration 10's three tables, pinned for the same reason as `embeddings`: `crate::media` writes them row by
        // row and `np search` reads them by name, so a rename has to break that code rather than merely differ.
        // The two stamp columns sit on `media_path`, not on `media`: a stamp that can only be read once the content
        // hash is known skips no read (design §7's D12 rule is about a file). They come last for the same reason
        // `models` and `model_files` carry theirs last.
        ("media", "id hash size mime"),
        (
            "media_path",
            "rel_bytes abs media_id verified_size verified_mtime",
        ),
        (
            "media_embeddings",
            "media_id model dim vector source_hash embedded_at",
        ),
        // Migration 9's two columns keep their order and migration 10 appends the stamp pair, again by `ADD COLUMN`.
        (
            "model_files",
            "model name sha256 size verified_size verified_mtime",
        ),
    ] {
        assert_eq!(
            column_names(&db, table),
            declared.split(' ').collect::<Vec<_>>(),
            "{table} columns"
        );
    }

    // A note the child rows below can name. Migration 3 makes `note_id` a foreign key, so a made-up
    // id would be refused as an orphan and never reach the CHECK this section is about.
    upsert_file(&db, &snap("a.md", "h"), Path::new("/ws/a.md"), 1)
        .expect("test setup: registry row");
    let note = insert_note(&db, "a.md", "A");

    // The CHECK constraints are what keep a later milestone from writing a state this
    // program would read as neither live nor stale.
    rejects(
        &db,
        "INSERT INTO files (rel_bytes, case_bytes, rel, case_key, abs, hash, size, mtime, state, last_seen)
         VALUES (x'612e6d64', x'612e6d64', 'a.md', 'a.md', '/ws/a.md', 'h', 1, 1, 'gone', 1)",
        "files.state",
    );
    rejects(
        &db,
        &format!(
            "INSERT INTO links (src_note_id, dst_note_id, kind, target, line, origin)
             VALUES ({note}, NULL, 'html', 'x.md', 1, 'prose')"
        ),
        "links.kind",
    );
    rejects(
        &db,
        &format!(
            "INSERT INTO links (src_note_id, dst_note_id, kind, target, line, origin)
             VALUES ({note}, NULL, 'md', 'x.md', 1, 'user')"
        ),
        "links.origin",
    );
    rejects(
        &db,
        &format!(
            "INSERT INTO items (note_id, text, line, state, marker)
             VALUES ({note}, 'task', 1, 'wip', NULL)"
        ),
        "items.state",
    );
}

/// The `src_note_id`, `dst_note_id` and `target` of every link row, oldest line first.
fn edges(db: &Db) -> Vec<(i64, Option<i64>, String)> {
    db.0.prepare("SELECT src_note_id, dst_note_id, target FROM links ORDER BY line")
        .expect("links are readable")
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .expect("link rows")
        .collect::<Result<Vec<_>, _>>()
        .expect("link values")
}

/// Whether one statement is refused by a foreign key — the extended code again, so an orphan insert
/// cannot be mistaken for the CHECK or UNIQUE violation that shares its primary code.
fn refuses_orphan(db: &Db, sql: &str) {
    let err =
        db.0.execute(sql, [])
            .expect_err("a row naming no note has to be refused");
    assert!(
        matches!(
            &err,
            rusqlite::Error::SqliteFailure(fault, _)
                if fault.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY
        ),
        "expected a foreign-key violation from `{sql}`, got {err}"
    );
}

/// Whether one statement is refused as a duplicate of a unique key that already exists.
///
/// The extended code once more, and `chunks` is the reason it matters: that table carries both an
/// `INTEGER PRIMARY KEY` and a `UNIQUE (note_id, ordinal)`, and the two classes share the primary code.
/// A test that matched only `ConstraintViolation` would pass on an id collision while the unique pair went
/// unenforced — which is [`one_note_cannot_hold_two_chunks_at_the_same_ordinal`]'s whole subject.
fn refuses_duplicate(db: &Db, sql: &str) {
    let err =
        db.0.execute(sql, [])
            .expect_err("a row duplicating a unique key has to be refused");
    assert!(
        matches!(
            &err,
            rusqlite::Error::SqliteFailure(fault, _)
                if fault.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
        ),
        "expected a unique-constraint violation from `{sql}`, got {err}"
    );
}

#[test]
fn a_child_row_that_names_no_note_is_refused() {
    // The invariant "one note row per file, and its children belong to that note" used to be held by
    // hand in `scan::delete_note_row`. One forgotten delete left a child whose dead `note_id` SQLite
    // would hand to the next INSERT, silently re-adopting it; migration 3 says the invariant in the
    // schema instead, so an orphan is refused where it is written.
    let db = Db::in_memory().expect("in-memory database");
    upsert_file(&db, &snap("a.md", "h1"), Path::new("/ws/a.md"), 1)
        .expect("test setup: registry row");
    let a = insert_note(&db, "a.md", "A");

    // Each shape an orphan takes: the three cascade children, an edge whose source note is gone, and
    // an edge whose destination was never a note. A NULL destination stays legal — that is the
    // unresolved state `note_counts` counts — so only the made-up id is refused.
    for sql in [
        "INSERT INTO headings (note_id, level, text, line) VALUES (999, 2, 'H', 1)".to_string(),
        "INSERT INTO tags (note_id, tag) VALUES (999, 'tag')".to_string(),
        "INSERT INTO items (note_id, text, line, state, marker) VALUES (999, 'task', 1, 'open', NULL)"
            .to_string(),
        "INSERT INTO links (src_note_id, dst_note_id, kind, target, line, origin)
         VALUES (999, NULL, 'wiki', 'Nobody', 1, 'prose')"
            .to_string(),
        format!(
            "INSERT INTO links (src_note_id, dst_note_id, kind, target, line, origin)
             VALUES ({a}, 999, 'wiki', 'Never', 2, 'prose')"
        ),
    ] {
        refuses_orphan(&db, &sql);
    }

    // The same rows against the note that does exist still go in: what is refused is the missing
    // parent, not the child table.
    db.0.execute(
        "INSERT INTO headings (note_id, level, text, line) VALUES (?1, 2, 'H', 1)",
        rusqlite::params![a],
    )
    .expect("a heading of a real note");
}

#[test]
fn deleting_a_note_row_cascades_to_its_children_and_nulls_inbound_edges() {
    // `scan::delete_note_row` writes these five statements by hand. Here only the parent row goes
    // away, which is what shows the schema now does the same thing on its own — and shows the one
    // direction it must not take: an edge pointing *into* the deleted note survives with a NULL
    // destination, because it is another note's prose and `unresolved_links` has to keep counting it.
    let db = Db::in_memory().expect("in-memory database");
    upsert_file(&db, &snap("a.md", "h1"), Path::new("/ws/a.md"), 1)
        .expect("test setup: registry row a");
    upsert_file(&db, &snap("b.md", "h2"), Path::new("/ws/b.md"), 1)
        .expect("test setup: registry row b");
    let a = insert_note(&db, "a.md", "A");
    let b = insert_note(&db, "b.md", "B");

    db.0.execute(
        "INSERT INTO headings (note_id, level, text, line) VALUES (?1, 2, 'H', 1)",
        rusqlite::params![a],
    )
    .expect("test setup: heading");
    db.0.execute(
        "INSERT INTO tags (note_id, tag) VALUES (?1, 'tag')",
        rusqlite::params![a],
    )
    .expect("test setup: tag");
    db.0.execute(
        "INSERT INTO items (note_id, text, line, state, marker) VALUES (?1, 'task', 2, 'open', NULL)",
        rusqlite::params![a],
    )
    .expect("test setup: item");
    // An approved outgoing edge on purpose: a foreign key is not conditional, so `ON DELETE CASCADE`
    // takes an approved edge with its source too. `delete_note_row` documents that consequence.
    db.0.execute(
        "INSERT INTO links (src_note_id, dst_note_id, kind, target, line, origin)
         VALUES (?1, ?2, 'md', 'b.md', 3, 'approved')",
        rusqlite::params![a, b],
    )
    .expect("test setup: approved outgoing edge");
    db.0.execute(
        "INSERT INTO links (src_note_id, dst_note_id, kind, target, line, origin)
         VALUES (?1, ?2, 'wiki', 'A', 4, 'prose')",
        rusqlite::params![b, a],
    )
    .expect("test setup: inbound edge");

    db.0.execute("DELETE FROM notes WHERE id = ?1", rusqlite::params![a])
        .expect("delete the note row itself");

    assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM headings"), 0);
    assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM tags"), 0);
    assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM items"), 0);
    assert_eq!(
        edges(&db),
        [(b, None, "A".to_string())],
        "the source's own edge cascades away; the inbound edge stays and loses only its destination"
    );

    // The NULLed edge is still unresolved rather than forgotten: this is the count a scan reports.
    let counts = note_counts(&db).expect("counts");
    assert_eq!((counts.links, counts.unresolved_links), (1, 1));
}

/// A model row an embedding can name: identity, dimensionality, no weights (`sha256` NULL, which is the arm the
/// default `embeddings.provider = "none"` ships on) and empty prefixes.
fn insert_model(db: &Db, id: &str, dim: i64) {
    db.0.execute(
        "INSERT INTO models (id, dim, sha256, prefix_doc, prefix_query, installed_at)
         VALUES (?1, ?2, NULL, '', '', 1)",
        rusqlite::params![id, dim],
    )
    .expect("test setup: model row");
}

/// One chunk of `note`, cut by chunker 1 from bytes hashing to a fixed `source_hash`, returning its id.
fn insert_chunk(db: &Db, note: i64, ordinal: i64) -> i64 {
    db.0.execute(
        "INSERT INTO chunks (note_id, ordinal, chunker, text, byte_start, byte_end, source_hash)
         VALUES (?1, ?2, 1, x'616263', 0, 3, 'chunk-source-hash')",
        rusqlite::params![note, ordinal],
    )
    .expect("test setup: chunk row");
    db.0.last_insert_rowid()
}

#[test]
fn deleting_a_note_takes_its_chunks_and_their_vectors() {
    // Migration 7's cascade is asserted at **runtime**, on a fresh database with enforcement on — not during the
    // migration, which runs with `PRAGMA foreign_keys = OFF` and would therefore prove nothing about the ordinary
    // write path (design-m2-embeddings §7). The pragma is read back first because the whole test rests on it: an
    // enforcement-off connection makes every cascade below silently stop firing.
    let db = Db::in_memory().expect("fresh database");
    assert_eq!(scalar::<i64>(&db, "PRAGMA foreign_keys"), 1);

    upsert_file(&db, &snap("a.md", "ha"), Path::new("/ws/a.md"), 1)
        .expect("test setup: registry row a");
    upsert_file(&db, &snap("b.md", "hb"), Path::new("/ws/b.md"), 1)
        .expect("test setup: registry row b");
    let a = insert_note(&db, "a.md", "A");
    let b = insert_note(&db, "b.md", "B");
    insert_model(&db, "m@1", 2);
    let chunk_a = insert_chunk(&db, a, 0);
    let chunk_b = insert_chunk(&db, b, 0);
    db.0.execute(
        "INSERT INTO embeddings (chunk_id, model, dim, vector, source_hash, embedded_at)
         VALUES (?1, 'm@1', 2, x'0000000000000000', 'chunk-source-hash', 1)",
        rusqlite::params![chunk_a],
    )
    .expect("test setup: vector for a's chunk");
    db.0.execute(
        "INSERT INTO embeddings (chunk_id, model, dim, vector, source_hash, embedded_at)
         VALUES (?1, 'm@1', 2, x'00000000000000f0', 'chunk-source-hash', 1)",
        rusqlite::params![chunk_b],
    )
    .expect("test setup: vector for b's chunk");

    // Only the note row goes away, which is what shows the schema does the rest on its own.
    db.0.execute("DELETE FROM notes WHERE id = ?1", rusqlite::params![a])
        .expect("delete the note row itself");

    assert_eq!(
        scalar::<i64>(&db, "SELECT COUNT(*) FROM chunks"),
        1,
        "the deleted note's chunk goes with it"
    );
    assert_eq!(
        scalar::<i64>(&db, "SELECT note_id FROM chunks"),
        b,
        "the survivor is the other note's chunk: a delete sweeping the whole table satisfies the count above and fails here"
    );
    assert_eq!(
        scalar::<i64>(&db, "SELECT COUNT(*) FROM embeddings"),
        1,
        "the vector hangs off the chunk, so it goes too — one cascade, not two"
    );
    assert_eq!(
        scalar::<i64>(&db, "SELECT chunk_id FROM embeddings"),
        chunk_b,
        "the surviving vector is the other note's"
    );
    // A model is workspace-wide, not a note's; deleting one note must not empty the registry that tells the next
    // scan what is installed.
    assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM models"), 1);
}

#[test]
fn deleting_a_model_takes_the_vectors_that_named_it() {
    // The other direction of migration 7's second cascade: an uninstalled model must not leave vectors behind that
    // name it. Without `ON DELETE CASCADE` on `embeddings.model` the delete below is *refused* by the foreign key,
    // which fails this test rather than passing it quietly.
    let db = Db::in_memory().expect("fresh database");
    upsert_file(&db, &snap("a.md", "ha"), Path::new("/ws/a.md"), 1)
        .expect("test setup: registry row");
    let a = insert_note(&db, "a.md", "A");
    insert_model(&db, "gone@1", 2);
    insert_model(&db, "kept@1", 2);
    let chunk = insert_chunk(&db, a, 0);
    for model in ["gone@1", "kept@1"] {
        db.0.execute(
            "INSERT INTO embeddings (chunk_id, model, dim, vector, source_hash, embedded_at)
             VALUES (?1, ?2, 2, x'0000000000000000', 'chunk-source-hash', 1)",
            rusqlite::params![chunk, model],
        )
        .expect("test setup: vector under each model");
    }

    db.0.execute("DELETE FROM models WHERE id = 'gone@1'", [])
        .expect("uninstall one model");

    assert_eq!(
        names(&db, "SELECT model FROM embeddings ORDER BY model"),
        ["kept@1".to_string()],
        "the vectors naming the removed model go with it, and only those"
    );
    // Chunks are cut from notes, not from models: dropping a model costs vectors and nothing else, which is what
    // makes §3's "switching providers costs a re-embed and nothing else" true at the schema level.
    assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM chunks"), 1);
}

#[test]
fn a_vector_that_is_not_four_times_dim_bytes_is_refused() {
    // Storing little-endian f32 instead of the spec's q8 is a deliberate deviation, and the `CHECK` is what keeps it
    // honest while the table is empty (design-m2-embeddings §3). Three wrong lengths and the exact fit are
    // asserted: a `>=` mutant, or a `length(vector) = dim` mutant, passes a test that probes one short value only.
    let db = Db::in_memory().expect("fresh database");
    upsert_file(&db, &snap("a.md", "ha"), Path::new("/ws/a.md"), 1)
        .expect("test setup: registry row");
    let a = insert_note(&db, "a.md", "A");
    insert_model(&db, "m@1", 2);
    let chunk = insert_chunk(&db, a, 0);

    for (bytes, shape) in [
        ("00", "one byte, short of 2 * 4"),
        ("000000", "three bytes, not a whole f32"),
        ("000000000000000000", "nine bytes, one over 2 * 4"),
    ] {
        rejects(
            &db,
            &format!(
                "INSERT INTO embeddings (chunk_id, model, dim, vector, source_hash, embedded_at)
                 VALUES ({chunk}, 'm@1', 2, x'{bytes}', 'chunk-source-hash', 1)"
            ),
            &format!("embeddings.vector ({shape})"),
        );
    }

    // The exact fit goes in, which is the half of the assertion that says the CHECK is `= 4 * dim` and not merely
    // "some length".
    db.0.execute(
        "INSERT INTO embeddings (chunk_id, model, dim, vector, source_hash, embedded_at)
         VALUES (?1, 'm@1', 2, x'00000000000000f0', 'chunk-source-hash', 1)",
        rusqlite::params![chunk],
    )
    .expect("eight bytes for dim 2 is exactly right");
    assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM embeddings"), 1);
}

#[test]
fn an_embedding_that_names_no_installed_model_is_refused() {
    // The orphan class migration 3 ended, one milestone later: an embedding naming a model that was never installed
    // is invisible to `PRAGMA foreign_key_check` unless it is *declared* here, and it would be read back as a
    // vector under a model nobody can name.
    let db = Db::in_memory().expect("fresh database");
    upsert_file(&db, &snap("a.md", "ha"), Path::new("/ws/a.md"), 1)
        .expect("test setup: registry row");
    let a = insert_note(&db, "a.md", "A");
    insert_model(&db, "m@1", 2);
    let chunk = insert_chunk(&db, a, 0);

    // The chunk parent exists on purpose, so the only key this row can fail is `model` — the same discipline as
    // [`rejects`], which names a parent that exists for every CHECK it probes.
    refuses_orphan(
        &db,
        &format!(
            "INSERT INTO embeddings (chunk_id, model, dim, vector, source_hash, embedded_at)
             VALUES ({chunk}, 'never-installed@1', 2, x'0000000000000000', 'chunk-source-hash', 1)"
        ),
    );

    // The identical row naming the installed model goes in: what is refused is the missing parent, not the table.
    db.0.execute(
        "INSERT INTO embeddings (chunk_id, model, dim, vector, source_hash, embedded_at)
         VALUES (?1, 'm@1', 2, x'0000000000000000', 'chunk-source-hash', 1)",
        rusqlite::params![chunk],
    )
    .expect("a vector under an installed model");
}

#[test]
fn two_models_hold_vectors_for_one_chunk() {
    // `PRIMARY KEY (chunk_id, model)` is what makes "switching providers costs a re-embed and nothing else" true.
    // A key narrowed to `chunk_id` alone refuses the second INSERT; a key dropped altogether lets a third row in,
    // so both directions are asserted.
    let db = Db::in_memory().expect("fresh database");
    upsert_file(&db, &snap("a.md", "ha"), Path::new("/ws/a.md"), 1)
        .expect("test setup: registry row");
    let a = insert_note(&db, "a.md", "A");
    insert_model(&db, "small@1", 2);
    insert_model(&db, "large@1", 4);
    let chunk = insert_chunk(&db, a, 0);

    // Different dimensionalities on purpose: `dim` is the row's own, so the CHECK must read it per embedding rather
    // than assume one model per database.
    db.0.execute(
        "INSERT INTO embeddings (chunk_id, model, dim, vector, source_hash, embedded_at)
         VALUES (?1, 'small@1', 2, x'0102030405060708', 'chunk-source-hash', 1)",
        rusqlite::params![chunk],
    )
    .expect("the first model's vector");
    db.0.execute(
        "INSERT INTO embeddings (chunk_id, model, dim, vector, source_hash, embedded_at)
         VALUES (?1, 'large@1', 4, x'0102030405060708090a0b0c0d0e0f10', 'chunk-source-hash', 2)",
        rusqlite::params![chunk],
    )
    .expect("the second model's vector, same chunk");

    assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM embeddings"), 2);
    // Each one reads back intact rather than one having overwritten the other.
    for (model, bytes) in [
        ("small@1", vec![1u8, 2, 3, 4, 5, 6, 7, 8]),
        (
            "large@1",
            vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
        ),
    ] {
        assert_eq!(
            scalar::<Vec<u8>>(
                &db,
                &format!("SELECT vector FROM embeddings WHERE model = '{model}'")
            ),
            bytes,
            "{model}'s vector is the bytes that were written"
        );
    }

    // And the pair really is the key: a second row for it is refused by the primary key, not accepted as a new
    // version of the same fact.
    let err =
        db.0.execute(
            "INSERT INTO embeddings (chunk_id, model, dim, vector, source_hash, embedded_at)
         VALUES (?1, 'small@1', 2, x'0000000000000000', 'other-hash', 3)",
            rusqlite::params![chunk],
        )
        .expect_err("the same (chunk_id, model) pair cannot be written twice");
    assert!(
        matches!(
            &err,
            rusqlite::Error::SqliteFailure(fault, _)
                if fault.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY
        ),
        "expected a primary-key violation from the repeated pair, got {err}"
    );
}

#[test]
fn one_note_cannot_hold_two_chunks_at_the_same_ordinal() {
    // `UNIQUE (note_id, ordinal)` is what makes a chunk's ordinal addressable: §5's per-row staleness and
    // the diff that replaces only the moved chunks both look rows up by that pair, so a second row on one
    // pair means the note holds two different texts under one ordinal and every "did this chunk move" answer
    // after it is a coin flip. Migration 7 declared the constraint while nothing wrote to `chunks` often enough
    // to notice if it were missing — this is the probe that says it fires.
    //
    // Killed by: dropping `UNIQUE (note_id, ordinal)` from migration 7's `chunks` declaration (the second
    // `(a, 0)` insert then succeeds and `refuses_duplicate` fails). Narrowing it to `UNIQUE (ordinal)` or
    // `UNIQUE (note_id)` alone is killed by the three accepted inserts below rather than by the refusal.
    let db = Db::in_memory().expect("fresh database");
    upsert_file(&db, &snap("a.md", "ha"), Path::new("/ws/a.md"), 1)
        .expect("test setup: registry row a");
    upsert_file(&db, &snap("b.md", "hb"), Path::new("/ws/b.md"), 1)
        .expect("test setup: registry row b");
    let a = insert_note(&db, "a.md", "A");
    let b = insert_note(&db, "b.md", "B");

    // The positive controls first, so what refuses the last statement is the pair and not one column of it:
    // one note holds several ordinals, and two notes reuse ordinal 0 freely — chunks are per-note.
    insert_chunk(&db, a, 0);
    insert_chunk(&db, a, 1);
    insert_chunk(&db, b, 0);
    assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM chunks"), 3);

    // The same pair again, with different text: an append, not a new fact about the note.
    refuses_duplicate(
        &db,
        &format!(
            "INSERT INTO chunks (note_id, ordinal, chunker, text, byte_start, byte_end, source_hash)
             VALUES ({a}, 0, 1, x'646566', 0, 3, 'other-source-hash')"
        ),
    );

    // Refused means not written: the table still holds exactly the three rows above, and neither of them was
    // replaced by the statement that was turned away.
    assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM chunks"), 3);
    assert_eq!(
        scalar::<Vec<u8>>(
            &db,
            &format!("SELECT text FROM chunks WHERE note_id = {a} AND ordinal = 0")
        ),
        b"abc",
        "the rejected insert left the chunk it collided with alone"
    );
}

#[test]
fn a_string_bind_is_refused_from_chunks_text() {
    // `chunks.text` is BLOB because note bodies are arbitrary bytes (§3), and BLOB is an *affinity* rather
    // than a constraint: without migration 7's `CHECK (typeof(text) = 'blob')` a Rust `String` bind lands as
    // TEXT, conflicts with nothing, and violates nothing beside its own typeof check. The table would then
    // hold one identity in two types that never compare equal — F13 §4's original bug, moved from paths to
    // chunk text, where it reads back as a chunk whose bytes are not the note's.
    //
    // Killed by: deleting `CHECK (typeof(text) = 'blob')` from the `text` column in migration 7. The TEXT
    // bind below is then stored happily and this probe's `expect_err` fails. It is also why the blob arm here
    // has to stay: a mutant that refuses *every* bind into the column fails the accepted row instead.
    let db = Db::in_memory().expect("fresh database");
    upsert_file(&db, &snap("a.md", "ha"), Path::new("/ws/a.md"), 1)
        .expect("test setup: registry row");
    let a = insert_note(&db, "a.md", "A");

    // The blob arm goes in: what is refused below is the type, not the table or the parent.
    insert_chunk(&db, a, 0);

    // `refuses_string_bind` binds the TEXT `'a.md'` into `?1`. The note parent exists and the ordinal is one the
    // accepted row does not use, so neither the foreign key nor the unique pair can be what stops this
    // statement — only the typeof CHECK can.
    refuses_string_bind(
        &db,
        &format!(
            "INSERT INTO chunks (note_id, ordinal, chunker, text, byte_start, byte_end, source_hash)
             VALUES ({a}, 5, 1, ?1, 0, 4, 'chunk-source-hash')"
        ),
        "chunks.text",
    );

    assert_eq!(
        scalar::<i64>(&db, "SELECT COUNT(*) FROM chunks"),
        1,
        "a refused text bind wrote no row at all"
    );
}

/// One [`Chunk`] as [`np_core::chunk::chunk`] would hand it over: text plus the offsets it was sliced from.
///
/// Built by hand rather than cut, because what the four tests below measure is which **row** a write
/// touches. `crates/np-core/tests/chunk.rs` owns the chunker's own contract.
fn chunk_at(ordinal: u32, byte_start: usize, text: &str) -> Chunk {
    Chunk {
        ordinal,
        byte_start,
        byte_end: byte_start + text.len(),
        text: text.to_string(),
    }
}

/// One note's `chunks.id` values, ascending by ordinal.
///
/// Ids rather than a count: the promise around [`write_chunks_for_note`] is that row **identity** survives an
/// edit, and `COUNT(*)` cannot see a delete-and-reinsert that replaced every row with a fresh one.
fn chunk_ids(db: &Db, note: i64) -> Vec<i64> {
    db.0.prepare("SELECT id FROM chunks WHERE note_id = ?1 ORDER BY ordinal")
        .expect("chunks are readable")
        .query_map(rusqlite::params![note], |row| row.get::<_, i64>(0))
        .expect("chunk rows")
        .collect::<Result<Vec<_>, _>>()
        .expect("chunk ids")
}

/// A `chunks` row written by hand, so a test can put the database into a shape no call to
/// [`write_chunks_for_note`] would have produced — an ordinal out of order, another digest, another build's
/// chunker. Returns its id.
fn insert_chunk_stamped(
    db: &Db,
    note: i64,
    ordinal: i64,
    chunker: i64,
    text: &[u8],
    source_hash: &str,
) -> i64 {
    let byte_end = i64::try_from(text.len()).expect("a test chunk is shorter than i64::MAX");
    db.0.execute(
        "INSERT INTO chunks (note_id, ordinal, chunker, text, byte_start, byte_end, source_hash)
         VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)",
        rusqlite::params![note, ordinal, chunker, text, byte_end, source_hash],
    )
    .expect("test setup: stamped chunk row");
    db.0.last_insert_rowid()
}

/// A second note holding one chunk row, created so that its `id` sits at the top of the `chunks` table.
///
/// This makes "the ids are unchanged" a falsifiable claim. An `INTEGER PRIMARY KEY` reuses the highest freed
/// rowid, so when one note owns every row in the table, a blanket delete-and-reinsert hands back exactly the
/// ids it just deleted and an id-survival assertion measures nothing. With another note's row holding the
/// maximum, any re-insert mints ids above it.
fn hold_the_high_water_mark(db: &Db, rel: &str) {
    let abs = Path::new("/ws/").join(rel);
    upsert_file(db, &snap(rel, "h"), &abs, 1).expect("test setup: registry row for the marker");
    let note = insert_note(db, rel, "Marker");
    insert_chunk(db, note, 0);
}

/// One note's `chunks` rows as `(ordinal, id)` pairs, ascending by ordinal.
fn chunk_ordinals_and_ids(db: &Db, note: i64) -> Vec<(i64, i64)> {
    db.0.prepare("SELECT ordinal, id FROM chunks WHERE note_id = ?1 ORDER BY ordinal")
        .expect("chunks are readable")
        .query_map(rusqlite::params![note], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .expect("chunk rows")
        .collect::<Result<Vec<_>, _>>()
        .expect("chunk pairs")
}

#[test]
fn rewriting_the_same_chunks_writes_nothing_and_keeps_every_row_id() {
    // The warm pass (§5's "an unchanged note costs one indexed lookup per scan"), and the half of it that a
    // report has to be able to say out loud: nothing was touched, so nothing may be counted.
    //
    // Killed by: a blanket `DELETE FROM chunks WHERE note_id = ?1` followed by inserts. The marker note's row
    // holds the top rowid, so those inserts come back with new ids and the comparison below fails — without
    // that marker SQLite would hand back the same three rowids and the id assertion would be decoration.
    // What this test does **not** claim to pin is the cheap path itself: removing it is not observable through
    // counts, because a diff over identical rows also writes nothing. Its whole benefit is one indexed `COUNT`
    // instead of reading the note's texts back, which no assertion here can see; what is pinned is that an
    // unchanged rewrite reports no work and touched no row.
    let db = Db::in_memory().expect("fresh database");
    upsert_file(&db, &snap("a.md", "ha"), Path::new("/ws/a.md"), 1)
        .expect("test setup: registry row");
    let a = insert_note(&db, "a.md", "A");

    let chunks = [
        chunk_at(0, 0, "first paragraph"),
        chunk_at(1, 17, "second paragraph"),
        chunk_at(2, 35, "third"),
    ];
    assert_eq!(
        write_chunks_for_note(&db, a, &chunks, "d1").expect("first write"),
        ChunkWrite {
            inserted: 3,
            updated: 0,
            deleted: 0
        },
        "a note with no rows yet inserts every chunk"
    );
    let before = chunk_ids(&db, a);
    assert_eq!(before.len(), 3, "one row per chunk");
    hold_the_high_water_mark(&db, "b.md");

    // Same list, same digest: the cheap path, and nothing written.
    assert_eq!(
        write_chunks_for_note(&db, a, &chunks, "d1").expect("rewrite"),
        ChunkWrite::default(),
        "an unchanged note must report no work"
    );
    assert_eq!(
        chunk_ids(&db, a),
        before,
        "the same three rows, not a set that happens to have the same size"
    );
    assert_eq!(
        scalar::<i64>(
            &db,
            &format!("SELECT COUNT(*) FROM chunks WHERE note_id = {a}")
        ),
        3,
        "nothing was added either"
    );

    // And what was written is readable back through the helper the scan round will use: one digest, texts in
    // ordinal order, bytes rather than a promise about UTF-8.
    let (digest, texts) = chunk_state(&db, a).expect("state of a note that was just written");
    assert_eq!(digest.as_deref(), Some("d1"));
    assert_eq!(
        texts,
        [
            (0, b"first paragraph".to_vec()),
            (1, b"second paragraph".to_vec()),
            (2, b"third".to_vec()),
        ]
    );
}

#[test]
fn an_emptied_note_loses_its_chunks_and_the_vectors_hanging_off_them() {
    // The cheap path's counterexample, made a fixture. A note whose body is cleared to blank lines yields no
    // chunks at all (see `tests/chunk.rs`), so the wanted count is zero while three stamped-from-yesterday rows
    // sit on the table: judged against the stamp alone, `0 == 0`, and the early return leaves the note holding
    // chunks it does not have — with their vectors — on every scan from here to forever. Killed by: dropping
    // the second count from the predicate (this test then reports ChunkWrite::default() and three live rows).
    let db = Db::in_memory().expect("fresh database");
    upsert_file(&db, &snap("a.md", "ha"), Path::new("/ws/a.md"), 1)
        .expect("test setup: registry row");
    let a = insert_note(&db, "a.md", "A");
    insert_model(&db, "model-a", 1);

    let original = [
        chunk_at(0, 0, "alpha"),
        chunk_at(1, 7, "beta"),
        chunk_at(2, 13, "gamma"),
    ];
    write_chunks_for_note(&db, a, &original, "d1").expect("test setup: three chunks");
    let need =
        db.0.query_row(
            &format!("SELECT id FROM chunks WHERE note_id = {a} AND ordinal = 0"),
            [],
            |r| r.get::<_, i64>(0),
        )
        .expect("test setup: ordinal 0 has an id");
    upsert_vector(&db, need, "model-a", 1, &0.5f32.to_le_bytes(), "c0", 5)
        .expect("test setup: a vector hanging off ordinal 0");
    assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM embeddings"), 1);

    let emptied = write_chunks_for_note(&db, a, &[], "d2").expect("the note was cleared");
    assert_eq!(
        emptied,
        ChunkWrite {
            inserted: 0,
            updated: 0,
            deleted: 3
        },
        "clearing a note deletes its chunks; it does not report having done nothing"
    );
    assert_eq!(
        scalar::<i64>(
            &db,
            &format!("SELECT COUNT(*) FROM chunks WHERE note_id = {a}")
        ),
        0,
        "no chunk row survives an emptied note"
    );
    assert_eq!(
        scalar::<i64>(&db, "SELECT COUNT(*) FROM embeddings"),
        0,
        "and the vector went with its chunk by cascade rather than being orphaned"
    );

    // The arm is idempotent afterwards: with nothing wanted and nothing stored, the cheap path may return
    // zeros — that one is honest.
    assert_eq!(
        write_chunks_for_note(&db, a, &[], "d3").expect("still empty"),
        ChunkWrite::default(),
        "a genuinely empty note writes nothing on the second pass too"
    );
}

#[test]
fn editing_a_chunk_updates_that_row_and_a_shorter_list_deletes_the_tail() {
    // §5's per-row diff: an edited note rewrites the rows that moved and deletes the ordinals the note no
    // longer has — it does not replace the set.
    //
    // Killed by: a `DELETE FROM chunks WHERE note_id = ?` blanket delete (the surviving ids change); an
    // off-by-one in the tail predicate (`ordinal > wanted`, which keeps one row too many, or `>=` aimed at the
    // front, which deletes the wrong end) — both are caught by asserting **which** ids remain, not how many.
    let db = Db::in_memory().expect("fresh database");
    upsert_file(&db, &snap("a.md", "ha"), Path::new("/ws/a.md"), 1)
        .expect("test setup: registry row");
    let a = insert_note(&db, "a.md", "A");

    let original = [
        chunk_at(0, 0, "alpha"),
        chunk_at(1, 7, "beta"),
        chunk_at(2, 13, "gamma"),
    ];
    write_chunks_for_note(&db, a, &original, "d1").expect("test setup: three chunks");
    let before = chunk_ids(&db, a);
    hold_the_high_water_mark(&db, "b.md");

    // One chunk's text moves, and the note digest moves with it.
    let edited = [
        chunk_at(0, 0, "alpha"),
        chunk_at(1, 7, "BETA EDITED"),
        chunk_at(2, 20, "gamma"),
    ];
    assert_eq!(
        write_chunks_for_note(&db, a, &edited, "d2").expect("edit"),
        ChunkWrite {
            inserted: 0,
            updated: 3,
            deleted: 0
        },
        "three rows were rewritten: one because its text moved, two because their stamp did"
    );
    // `updated` is 3 and not 1 on purpose. `chunks.source_hash` names the **note** bytes (§3), so every row of
    // an edited note has a stale stamp even where its text sat still, and restamping them is what makes the
    // next scan take the cheap path (§5's one indexed lookup). The rows below are asserted to hold their old
    // text and offsets — the restamp is the only thing that changed, and it touches no vector.
    let after = chunk_ids(&db, a);
    assert_eq!(
        after, before,
        "no row was replaced by an edit — and with another note's row holding the top rowid, a re-insert could
         not have handed these ids back"
    );
    for (ordinal, want) in [(0, "alpha"), (1, "BETA EDITED"), (2, "gamma")] {
        assert_eq!(
            scalar::<Vec<u8>>(
                &db,
                &format!("SELECT text FROM chunks WHERE note_id = {a} AND ordinal = {ordinal}")
            ),
            want.as_bytes(),
            "ordinal {ordinal} holds the text the diff was given"
        );
    }

    // The note loses its last chunk: the tail goes, the rows that stay keep their ids.
    let shorter = [chunk_at(0, 0, "alpha"), chunk_at(1, 7, "BETA EDITED")];
    assert_eq!(
        write_chunks_for_note(&db, a, &shorter, "d3").expect("shrink"),
        ChunkWrite {
            inserted: 0,
            updated: 2,
            deleted: 1
        },
        "one trailing row deleted, the two survivors restamped"
    );
    assert_eq!(
        chunk_ordinals_and_ids(&db, a),
        [(0, before[0]), (1, before[1])],
        "the tail went and nothing else did: which ids survive is the assertion, not how many"
    );

    // Growing again mints rows only for the new ordinals.
    let grown = [
        chunk_at(0, 0, "alpha"),
        chunk_at(1, 7, "BETA EDITED"),
        chunk_at(2, 20, "gamma re-added"),
    ];
    assert_eq!(
        write_chunks_for_note(&db, a, &grown, "d4").expect("grow"),
        ChunkWrite {
            inserted: 1,
            updated: 2,
            deleted: 0
        },
        "ordinal 2 is new; the other two only needed their stamp"
    );
    let grown_rows = chunk_ordinals_and_ids(&db, a);
    assert_eq!(
        (&grown_rows[..2]),
        [(0, before[0]), (1, before[1])],
        "the two survivors are still the same rows"
    );
    assert_ne!(grown_rows[2].1, before[2], "ordinal 2 is a fresh row");
}

#[test]
fn a_moved_chunk_keeps_its_id_and_the_other_chunks_keep_their_vectors() {
    // The test §5 exists for. `embeddings.chunk_id` cascades off `chunks.id`, so the delete-then-insert
    // pattern this module uses for headings, tags and items would take an edited note's vectors with it —
    // silently, correctly, and at exactly the cost §3 calls "the whole difference between a usable and an
    // unusable incremental scan".
    //
    // Killed by: replacing the diff with `DELETE FROM chunks WHERE note_id = ?1` plus inserts. Every chunk id
    // changes, the cascade empties `embeddings`, and both assertions below go red — the ids and, with them,
    // the vectors that were supposed to survive.
    let db = Db::in_memory().expect("fresh database");
    upsert_file(&db, &snap("a.md", "ha"), Path::new("/ws/a.md"), 1)
        .expect("test setup: registry row");
    let a = insert_note(&db, "a.md", "A");
    insert_model(&db, "m@1", 2);

    let original = [
        chunk_at(0, 0, "alpha"),
        chunk_at(1, 7, "beta"),
        chunk_at(2, 13, "gamma"),
    ];
    write_chunks_for_note(&db, a, &original, "d1").expect("test setup: three chunks");
    let before = chunk_ids(&db, a);
    hold_the_high_water_mark(&db, "b.md");
    // One vector per chunk, each payload naming the ordinal it was written for.
    for (ordinal, id) in [(0u8, before[0]), (1, before[1]), (2, before[2])] {
        let payload = vec![ordinal, ordinal + 10, 0, 0, 0, 0, 0, 0];
        upsert_vector(&db, id, "m@1", 2, &payload, "chunk-text-digest", 1)
            .expect("test setup: one vector per chunk");
    }

    // Middle chunk's text moves; the outer two are handed over byte-identical.
    let edited = [
        chunk_at(0, 0, "alpha"),
        chunk_at(1, 7, "beta with an edit"),
        chunk_at(2, 24, "gamma"),
    ];
    write_chunks_for_note(&db, a, &edited, "d2").expect("edit one chunk");

    let after = chunk_ids(&db, a);
    assert_eq!(after, before, "every ordinal kept its row");
    assert_eq!(
        scalar::<i64>(&db, "SELECT COUNT(*) FROM embeddings"),
        3,
        "an edit that moved one chunk cascaded away nothing"
    );
    for (ordinal, id) in [(0u8, after[0]), (1, after[1]), (2, after[2])] {
        assert_eq!(
            scalar::<Vec<u8>>(
                &db,
                &format!("SELECT vector FROM embeddings WHERE chunk_id = {id}")
            ),
            vec![ordinal, ordinal + 10, 0, 0, 0, 0, 0, 0],
            "chunk {ordinal}'s vector is still attached to the row it was written against"
        );
    }
}

#[test]
fn upsert_vector_twice_for_one_chunk_keeps_the_second_write_and_one_row() {
    // §5's third bullet: F15 *expects* its retry, so writing the same vector twice has to be an ordinary
    // event. A plain `INSERT` answers it with `SQLITE_CONSTRAINT_PRIMARYKEY`, and one `?` out of the scan's
    // write pass rolls the whole scan back — provider trouble turned into data loss.
    //
    // Killed by: dropping the `ON CONFLICT … DO UPDATE` arm (the second call errors here). Also killed by
    // trimming the update arm to `vector` only — `dim`, `source_hash` and `embedded_at` are asserted below, so a
    // row that keeps its old facts beside a new vector fails too.
    let db = Db::in_memory().expect("fresh database");
    upsert_file(&db, &snap("a.md", "ha"), Path::new("/ws/a.md"), 1)
        .expect("test setup: registry row");
    let a = insert_note(&db, "a.md", "A");
    insert_model(&db, "m@1", 2);
    let chunk = insert_chunk(&db, a, 0);

    upsert_vector(
        &db,
        chunk,
        "m@1",
        2,
        &[1, 2, 3, 4, 5, 6, 7, 8],
        "digest-1",
        10,
    )
    .expect("first attempt");
    upsert_vector(
        &db,
        chunk,
        "m@1",
        2,
        &[9, 10, 11, 12, 13, 14, 15, 16],
        "digest-2",
        20,
    )
    .expect("retry after a partial failure");

    assert_eq!(
        scalar::<i64>(&db, "SELECT COUNT(*) FROM embeddings"),
        1,
        "a retry is one row rewritten, not a second version of the same fact"
    );
    assert_eq!(
        scalar::<Vec<u8>>(&db, "SELECT vector FROM embeddings"),
        vec![9, 10, 11, 12, 13, 14, 15, 16],
        "the second write is what the row holds"
    );
    assert_eq!(
        scalar::<String>(&db, "SELECT source_hash FROM embeddings"),
        "digest-2",
        "and it states which chunk text that vector came from"
    );
    assert_eq!(scalar::<i64>(&db, "SELECT embedded_at FROM embeddings"), 20);
}

#[test]
fn upsert_vector_keeps_both_models_rows() {
    // Round 1 pinned `PRIMARY KEY (chunk_id, model)` at the schema. This pins the **conflict target**: name
    // anything else and either the statement stops matching a unique index (SQLite refuses it at prepare) or
    // the second model's row becomes the thing a first model's retry overwrites — which would make §3's
    // "switching providers costs a re-embed and nothing else" false in the writer while true in the schema.
    //
    // Killed by: `ON CONFLICT (chunk_id)` (prepare-time error, so the first upsert fails) or
    // `ON CONFLICT (model)` (same). Both leave the pair as the only target that can compile and pass.
    let db = Db::in_memory().expect("fresh database");
    upsert_file(&db, &snap("a.md", "ha"), Path::new("/ws/a.md"), 1)
        .expect("test setup: registry row");
    let a = insert_note(&db, "a.md", "A");
    insert_model(&db, "small@1", 2);
    insert_model(&db, "large@1", 4);
    let chunk = insert_chunk(&db, a, 0);

    upsert_vector(
        &db,
        chunk,
        "small@1",
        2,
        &[1, 2, 3, 4, 5, 6, 7, 8],
        "cd-1",
        1,
    )
    .expect("the first model's vector");
    upsert_vector(
        &db,
        chunk,
        "large@1",
        4,
        &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
        "cd-1",
        2,
    )
    .expect("a second model on the same chunk");
    // A retry under the first model, with a different answer.
    upsert_vector(
        &db,
        chunk,
        "small@1",
        2,
        &[99, 98, 97, 96, 95, 94, 93, 92],
        "cd-2",
        3,
    )
    .expect("retrying one model");

    assert_eq!(
        scalar::<i64>(&db, "SELECT COUNT(*) FROM embeddings"),
        2,
        "two models on one chunk are two rows"
    );
    assert_eq!(
        scalar::<Vec<u8>>(&db, "SELECT vector FROM embeddings WHERE model = 'small@1'"),
        vec![99, 98, 97, 96, 95, 94, 93, 92],
        "the retry landed on its own model's row"
    );
    assert_eq!(
        scalar::<Vec<u8>>(&db, "SELECT vector FROM embeddings WHERE model = 'large@1'"),
        vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
        "and left the other model's vector alone"
    );
}

#[test]
fn a_string_bind_is_refused_from_embeddings_vector() {
    // The P2 item the review named, carried from `todo.md`: `chunks.text` has had this probe since migration 7
    // and `embeddings.vector` did not. BLOB is an affinity rather than a constraint, so without the `typeof`
    // arm a TEXT vector would satisfy `length(vector) = 4 * dim` by character count — F13 §4's split-type bug,
    // arriving as garbage cosines instead of an error.
    //
    // Written with `dim = 1` on purpose: the bound TEXT value `'a.md'` is four characters, so
    // `length(vector) = 4 * dim` **passes** and only the typeof arm can refuse it. A probe at dim 2 with a
    // four-character string would be refused by its length arm and prove nothing.
    //
    // Killed by: deleting `CHECK (typeof(vector) = 'blob' AND …)` down to the length half — the TEXT bind is
    // then stored happily. The blob arm below is the other half: a mutant that refuses every bind fails it.
    let db = Db::in_memory().expect("fresh database");
    upsert_file(&db, &snap("a.md", "ha"), Path::new("/ws/a.md"), 1)
        .expect("test setup: registry row");
    let a = insert_note(&db, "a.md", "A");
    insert_model(&db, "m@1", 1);

    // The positive control, through the writer itself: `upsert_vector` takes `&[u8]`, which is why nothing in
    // this crate can bind text here at all. Four bytes for a one-component model.
    let chunk = insert_chunk(&db, a, 0);
    upsert_vector(&db, chunk, "m@1", 1, &[0, 0, 128, 63], "chunk-digest", 1)
        .expect("four bytes for dim 1 is exactly right");

    // The probe goes through raw SQL on a **different chunk**, so neither the primary key nor the foreign keys
    // can be what stops it — only the typeof CHECK, exactly as [`refuses_string_bind`]'s own doc asks.
    let other = insert_chunk(&db, a, 1);
    refuses_string_bind(
        &db,
        &format!(
            "INSERT INTO embeddings (chunk_id, model, dim, vector, source_hash, embedded_at)
             VALUES ({other}, 'm@1', 1, ?1, 'chunk-digest', 1)"
        ),
        "embeddings.vector",
    );

    assert_eq!(
        scalar::<i64>(&db, "SELECT COUNT(*) FROM embeddings"),
        1,
        "a refused vector bind wrote no row at all"
    );
}

#[test]
fn chunk_state_returns_the_shared_digest_and_texts_in_ordinal_order() {
    // The read helper's ordering promise, pinned the only way that shows it: rows inserted **out of** ordinal
    // order, so a statement without `ORDER BY ordinal` reads them back in rowid order.
    //
    // Killed by: dropping `ORDER BY ordinal` from `stored_chunks` — the vec comes back [(5,…),(0,…),(2,…)].
    let db = Db::in_memory().expect("fresh database");
    upsert_file(&db, &snap("a.md", "ha"), Path::new("/ws/a.md"), 1)
        .expect("test setup: registry row");
    let a = insert_note(&db, "a.md", "A");

    insert_chunk_stamped(&db, a, 5, 1, b"five", "d1");
    insert_chunk_stamped(&db, a, 0, 1, b"zero", "d1");
    insert_chunk_stamped(&db, a, 2, 1, b"two", "d1");

    let (digest, texts) = chunk_state(&db, a).expect("state of a note with rows");
    assert_eq!(
        digest.as_deref(),
        Some("d1"),
        "rows that agree on their stamp state one note digest"
    );
    assert_eq!(
        texts,
        [
            (0, b"zero".to_vec()),
            (2, b"two".to_vec()),
            (5, b"five".to_vec()),
        ],
        "ascending by ordinal, whatever order the rows went in"
    );
}

#[test]
fn chunk_state_has_no_single_answer_when_the_rows_disagree() {
    // `Some(digest)` is a claim a caller acts on — "this note needs no chunk work" — so it is only allowed
    // when every row supports it. Three shapes refuse that claim, each asserted on its own note so each kills
    // its own mutant.
    let db = Db::in_memory().expect("fresh database");
    for rel in ["empty.md", "old-chunker.md", "mixed.md"] {
        let abs = Path::new("/ws/").join(rel);
        upsert_file(&db, &snap(rel, "h"), &abs, 1)
            .unwrap_or_else(|_| panic!("test setup: registry row for {rel}"));
    }
    let empty = insert_note(&db, "empty.md", "Empty");
    let old_chunker = insert_note(&db, "old-chunker.md", "Old");
    let mixed = insert_note(&db, "mixed.md", "Mixed");

    // Nothing has been cut from this note: no digest to be current for.
    let (digest, texts) = chunk_state(&db, empty).expect("state of a note with no rows");
    assert_eq!(digest, None, "no rows state no digest");
    assert!(texts.is_empty());

    // A row behind another build's chunker. §4 stamps per row precisely so a `CHUNKER_VERSION` bump makes old
    // rows identifiable, so those rows must never read as current — and this signature has no third slot to
    // say it with, which is why the digest arm carries the answer.
    insert_chunk_stamped(&db, old_chunker, 0, 99, b"cut elsewhere", "d1");
    let (digest, texts) = chunk_state(&db, old_chunker).expect("state of an old-chunker note");
    assert_eq!(digest, None, "rows from another chunker are not current");
    assert_eq!(texts, [(0, b"cut elsewhere".to_vec())], "and still listed");

    // Two rows, two digests: there is no single note these chunks were cut from.
    insert_chunk_stamped(&db, mixed, 0, 1, b"one", "d1");
    insert_chunk_stamped(&db, mixed, 1, 1, b"two", "d2");
    let (digest, texts) = chunk_state(&db, mixed).expect("state of a mixed note");
    assert_eq!(digest, None, "disagreeing rows state nothing");
    assert_eq!(texts.len(), 2, "both rows are still reported");
}

/// `chunk_digest` answers the scan's question — "do these rows describe this note's bytes?" — from stamps alone.
///
/// Killed by: dropping the `chunker` arm (a bump would leave stale rows labelled current and never re-cut), the
/// disagreement arm, the empty-set arm, or the addressability check that `chunk_state` also applies.
#[test]
fn chunk_digest_reads_stamps_and_ignores_text() {
    use np_core::chunk::CHUNKER_VERSION;

    let db = Db::in_memory().expect("fresh database");
    upsert_file(&db, &snap("a.md", "ha"), Path::new("/ws/a.md"), 1)
        .expect("test setup: registry row");
    let a = insert_note(&db, "a.md", "A");

    // No rows is not "current": the same rule `chunk_state` states, because a scan must re-cut an uncut note.
    assert_eq!(
        chunk_digest(&db, a).expect("state of a note with no rows"),
        None,
        "a note that has never been cut has nothing to call current"
    );

    insert_chunk_stamped(&db, a, 0, CHUNKER_VERSION, b"zero", "d1");
    insert_chunk_stamped(&db, a, 1, CHUNKER_VERSION, b"one", "d1");
    assert_eq!(
        chunk_digest(&db, a).expect("state of a current note"),
        Some("d1".to_string()),
        "rows that agree on the digest and carry this build's chunker are current"
    );

    // The cost decision, stated as a property: text is not consulted. Two chunks of different length under one
    // stamp read current — which is sound only because every production writer stamps text and digest together
    // (`write_chunks_for_note` writes both from the same call), and it is what keeps a warm scan off the BLOBs.
    insert_chunk_stamped(
        &db,
        a,
        2,
        CHUNKER_VERSION,
        b"a much longer piece of chunk text",
        "d1",
    );
    assert_eq!(
        chunk_digest(&db, a).expect("state after a longer row"),
        Some("d1".to_string()),
        "the stamps are the contract; reading text here is what this helper exists to avoid"
    );

    // A row behind another build's chunker decides `None` for the whole note, which is how a bump re-cuts it.
    insert_chunk_stamped(&db, a, 3, CHUNKER_VERSION + 1, b"future", "d1");
    assert_eq!(
        chunk_digest(&db, a).expect("state with a future row"),
        None,
        "a row this build did not cut means the note is not current"
    );
    db.0.execute("DELETE FROM chunks WHERE ordinal = 3", [])
        .expect("test setup: drop the future row");

    insert_chunk_stamped(&db, a, 4, CHUNKER_VERSION, b"yesterday", "d0");
    assert_eq!(
        chunk_digest(&db, a).expect("state with a disagreeing row"),
        None,
        "rows that disagree describe no single set of bytes"
    );
    db.0.execute("DELETE FROM chunks WHERE ordinal = 4", [])
        .expect("test setup: drop the stale row");

    // An ordinal too wide to address is a hand-edited or future row; it reads as not-current rather than as a
    // chunk the scan cannot reach — the same rule `chunk_state` applies.
    db.0.execute(
        "UPDATE chunks SET ordinal = 4294967296 WHERE ordinal = 1",
        [],
    )
    .expect("test setup: widen an ordinal past u32");
    assert_eq!(
        chunk_digest(&db, a).expect("state with an unaddressable ordinal"),
        None,
        "a row the writer could not address is never current"
    );
}

/// The two `source_hash` levels are different facts, and this is the only thing keeping them from being used
/// interchangeably. Both are `String`, both are in scope during a scan, and passing `files.hash` to `upsert_vector`
/// would compile and look plausible — while making every vector claim currency after a `CHUNKER_VERSION` bump,
/// because that bump restamps `chunks.source_hash` to an unchanged note digest.
#[test]
fn a_vector_stamped_with_the_note_digest_is_not_found_by_a_chunk_text_question() {
    let db = Db::in_memory().expect("fresh database");
    upsert_file(&db, &snap("a.md", "ha"), Path::new("/ws/a.md"), 1)
        .expect("test setup: registry row");
    let a = insert_note(&db, "a.md", "A");
    insert_model(&db, "m@1", 2);

    // Two chunks of one note: same note digest (what `chunks.source_hash` holds), different text — the ordinary
    // shape of any real note.
    let note_digest = "note-level-digest";
    let first = insert_chunk_stamped(&db, a, 0, 1, b"alpha", note_digest);
    insert_chunk_stamped(&db, a, 1, 1, b"beta", note_digest);

    let alpha = np_core::hash::sha256_bytes(b"alpha");
    upsert_vector(&db, first, "m@1", 2, &[0u8; 8], &alpha, 5).expect("embed ordinal 0 only");

    // The question the embed round asks — "does a vector describe this chunk's current text?" — is answered by the
    // chunk-text level alone.
    assert_eq!(
        scalar::<i64>(
            &db,
            &format!("SELECT COUNT(*) FROM embeddings WHERE source_hash = '{alpha}'")
        ),
        1,
        "the one vector on the table answers for ordinal 0's bytes"
    );
    assert_eq!(
        scalar::<i64>(
            &db,
            "SELECT COUNT(*) FROM chunks c JOIN embeddings e ON e.chunk_id = c.id
              WHERE e.source_hash = c.source_hash"
        ),
        0,
        "and nothing is found by comparing against the note-level stamp — the levels never coincide by accident"
    );

    // The failure this pins: a caller that passed `files.hash` stores fine (nothing at the schema stops it) and is
    // invisible to the question above while matching every note-level query. Assert the wrong call is detectable,
    // not silently equivalent.
    let other = insert_chunk_stamped(&db, a, 2, 1, b"gamma", note_digest);
    upsert_vector(&db, other, "m@1", 2, &[0u8; 8], note_digest, 5)
        .expect("test setup: the wrong level still stores");
    assert_eq!(
        scalar::<i64>(
            &db,
            "SELECT COUNT(*) FROM chunks c JOIN embeddings e ON e.chunk_id = c.id
              WHERE e.source_hash = c.source_hash"
        ),
        1,
        "a note-digest vector matches its row's note digest: exactly the false currency the doc forbids"
    );
}

#[test]
fn delete_vectors_for_chunk_takes_every_model_and_leaves_the_chunk() {
    // The embeddings-side helper the scan round needs: dropping a chunk's vectors must not drop the chunk, and
    // must not reach into another chunk's vectors — that would be the §5 data loss with the table renamed.
    //
    // Killed by: `DELETE FROM embeddings` (no predicate) or a predicate on `model` instead of `chunk_id` — both
    // fail the surviving-pair list below. Repeating the call is asserted because "already gone" must not be an
    // error for a retry.
    let db = Db::in_memory().expect("fresh database");
    upsert_file(&db, &snap("a.md", "ha"), Path::new("/ws/a.md"), 1)
        .expect("test setup: registry row");
    let a = insert_note(&db, "a.md", "A");
    insert_model(&db, "small@1", 2);
    insert_model(&db, "large@1", 4);
    let first = insert_chunk(&db, a, 0);
    let second = insert_chunk(&db, a, 1);
    // `dim` beside its payload so the length CHECK cannot be what refuses a row this test needs written.
    for (chunk, model, dim, bytes) in [
        (first, "small@1", 2, "0102030405060708"),
        (first, "large@1", 4, "0102030405060708090a0b0c0d0e0f10"),
        (second, "small@1", 2, "0102030405060708"),
    ] {
        db.0.execute(
            &format!(
                "INSERT INTO embeddings (chunk_id, model, dim, vector, source_hash, embedded_at)
                 VALUES ({chunk}, '{model}', {dim}, x'{bytes}', 'chunk-digest', 1)"
            ),
            [],
        )
        .expect("test setup: vector row");
    }

    delete_vectors_for_chunk(&db, first).expect("drop one chunk's vectors");

    let left: Vec<(i64, String)> =
        db.0.prepare("SELECT chunk_id, model FROM embeddings ORDER BY chunk_id, model")
            .expect("embeddings are readable")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .expect("embedding rows")
            .collect::<Result<Vec<_>, _>>()
            .expect("embedding pairs");
    assert_eq!(
        left,
        [(second, "small@1".to_string())],
        "only the named chunk's vectors went, under both models"
    );
    assert_eq!(
        scalar::<i64>(&db, "SELECT COUNT(*) FROM chunks"),
        2,
        "the chunk row itself stays, with its id and ordinal intact"
    );

    // A second call has nothing to do and says so by succeeding.
    delete_vectors_for_chunk(&db, first).expect("deleting nothing is not an error");
    assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM embeddings"), 1);
}

/// The schema as of version 2 — the first two `MIGRATIONS` entries copied out verbatim, and
/// deliberately **not** read from them. This fixture is history: migration 3 has to upgrade the shape an
/// M1 database holds on disk, so it must not move when the code under test does.
///
/// One file rather than one copy per test binary, because `crates/np-cli/tests/cli.rs` seeds the same
/// version-two file to drive the real binary: two verbatim copies of "version 2" are one silent edit away
/// from two different schemas, and a migration test upgrading a shape nobody shipped would still be
/// green. It is a *test* fixture — reading it into the library instead would put a downgrade path in
/// production code to serve a test.
const VERSION_TWO: &str = include_str!("fixtures/schema-v2.sql");

/// Write a version-two database at `path` holding the three kinds of row migration 3 has to tell
/// apart: children of two live notes, the children of one note whose file was reported gone
/// (`state = 'stale'`, spec §2), and five leftovers from the manual-cleanup era whose `note_id` names a
/// note no scan ever wrote.
///
/// The stale note is not decoration. An orphan clean that asked `files` who is still live, rather than
/// asking `notes` who ever existed, would treat it as one of the five and delete exactly the rows spec
/// §2 exists to protect — while passing every test written against a fixture whose parents are all
/// `'ok'`. [`a_stale_note_keeps_its_children_and_the_edge_that_points_at_it`] pins the difference.
fn seed_version_two(path: &Path) {
    let conn = rusqlite::Connection::open(path).expect("test setup: open the old file");
    conn.execute_batch(VERSION_TWO)
        .expect("test setup: version-two schema");
    conn.execute_batch(
        "INSERT INTO files (rel, case_key, abs, hash, size, mtime, state, last_seen) VALUES
            ('a.md', 'a.md', '/ws/a.md', 'ha', 1, 1, 'ok', 1),
            ('b.md', 'b.md', '/ws/b.md', 'hb', 1, 1, 'ok', 1),
            ('c.md', 'c.md', '/ws/c.md', 'hc', 1, 1, 'stale', 1);
         INSERT INTO notes (id, rel, title, title_source, encoding, word_count, body) VALUES
            (1, 'a.md', 'A', 'filename', 'utf-8', 3, 'a'),
            (2, 'b.md', 'B', 'filename', 'utf-8', 3, 'b'),
            (3, 'c.md', 'C', 'filename', 'utf-8', 3, 'c');
         -- Legitimate rows: three notes' own children, and edges between them. Note 3 owns `c.md`,
         -- whose file is gone; its rows are as much a note's as the other two.
         INSERT INTO headings (note_id, level, text, line) VALUES
            (1, 1, 'A heading', 1), (3, 1, 'C heading', 8);
         INSERT INTO tags (note_id, tag) VALUES (1, 'keep'), (2, 'both'), (3, 'old');
         INSERT INTO items (note_id, text, line, state, marker) VALUES
            (2, 'task', 2, 'open', '- [ ]'), (3, 'old task', 8, 'done', '- [x]');
         INSERT INTO links (src_note_id, dst_note_id, kind, target, line, origin) VALUES
            (1, 2, 'md', 'b.md', 3, 'prose'),
            -- Written while `c.md` was there. The stale note is this edge's destination rather than its
            -- source, so no rule about deleting an owner would be the thing that repairs it.
            (2, 3, 'wiki', 'C', 9, 'prose');
         -- Orphans: children of note 77, plus one edge whose destination is note 88. Neither id was
         -- ever a note row.
         INSERT INTO headings (note_id, level, text, line) VALUES (77, 2, 'Gone', 4);
         INSERT INTO tags (note_id, tag) VALUES (77, 'gone');
         INSERT INTO items (note_id, text, line, state, marker) VALUES (77, 'task', 5, 'open', NULL);
         INSERT INTO links (src_note_id, dst_note_id, kind, target, line, origin) VALUES
            (77, NULL, 'wiki', 'Nobody', 6, 'prose'),
            (1, 88, 'wiki', 'AlsoGone', 7, 'prose');",
    )
    .expect("test setup: seed the old rows");
}

/// Write a version-two database whose `tags` rows are written in an order the `tags_tag` index would
/// not return them in, for [`a_version_two_database_keeps_the_tag_rows_in_rowid_order`]: rowid order is
/// zeta, alpha, mid while reading the index hands back alpha, mid, zeta.
fn seed_tag_disorder(path: &Path) {
    let conn = rusqlite::Connection::open(path).expect("test setup: open the old file");
    conn.execute_batch(VERSION_TWO)
        .expect("test setup: version-two schema");
    conn.execute_batch(
        "INSERT INTO files (rel, case_key, abs, hash, size, mtime, state, last_seen) VALUES
            ('a.md', 'a.md', '/ws/a.md', 'ha', 1, 1, 'ok', 1);
         INSERT INTO notes (id, rel, title, title_source, encoding, word_count, body) VALUES
            (1, 'a.md', 'A', 'filename', 'utf-8', 3, 'a');
         INSERT INTO tags (note_id, tag) VALUES (1, 'zeta'), (1, 'alpha'), (1, 'mid');",
    )
    .expect("test setup: seed the tag rows");
}

/// The `meta` value a correct upgrade of [`seed_version_two`] leaves behind: one labelled count for
/// each orphan shape, and no more — the stale note's children must not have raised any of them.
const ONE_OF_EACH: &str = "headings=1,tags=1,items=1,links_src=1,links_dst_null=1";

/// The `meta` value [`FK_ORPHANS_KEY`] documents for a file with nothing to clean, and for one created
/// from scratch. Kept apart from a missing key, which means the file never upgraded.
const NOTHING_REMOVED: &str = "headings=0,tags=0,items=0,links_src=0,links_dst_null=0";

/// The orphan receipt as migration 3 wrote it, read back under the constant it writes under — so a
/// renamed key fails these tests instead of reading `NULL` and comparing equal to nothing.
fn receipt(db: &Db) -> String {
    scalar::<String>(
        db,
        &format!("SELECT value FROM meta WHERE key = '{FK_ORPHANS_KEY}'"),
    )
}

#[test]
fn a_version_two_database_upgrades_and_keeps_every_row_that_has_a_note() {
    // The upgrade path a real M1 workspace takes: an old file opened through the normal code path,
    // which may legitimately hold children left behind before the constraints existed.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");
    seed_version_two(&path);

    let db = Db::open(&path).expect("the normal open migrates an old file");

    assert_eq!(
        scalar::<i64>(&db, "SELECT MAX(version) FROM schema_version"),
        MIGRATIONS.len() as i64,
        "the foreign-key migration is the newest recorded step"
    );
    // Nothing violates a key once the orphans are gone — and had anything been left behind, the
    // migration would have rolled itself back and this open would have failed.
    assert_eq!(
        scalar::<i64>(&db, "SELECT COUNT(*) FROM pragma_foreign_key_check()"),
        0
    );

    // Every legitimate row is there, with its note still attached.
    assert_eq!(
        names(
            &db,
            "SELECT note_id || ':' || text FROM headings ORDER BY line"
        ),
        ["1:A heading", "3:C heading"]
    );
    assert_eq!(
        names(
            &db,
            "SELECT note_id || ':' || tag FROM tags ORDER BY note_id, tag"
        ),
        ["1:keep", "2:both", "3:old"]
    );
    assert_eq!(
        names(
            &db,
            "SELECT note_id || ':' || text FROM items ORDER BY line"
        ),
        ["2:task", "3:old task"]
    );
    // The edge into a note that never existed is NULLed rather than deleted: it is the source's prose,
    // and dropping it would quietly lower `unresolved_links`.
    assert_eq!(
        edges(&db),
        [
            (1, Some(2), "b.md".to_string()),
            (1, None, "AlsoGone".to_string()),
            (2, Some(3), "C".to_string())
        ],
        "the resolved edge keeps its destination and the dangling one loses only that"
    );

    // The orphans are gone, not re-attached to something convenient.
    for sql in [
        "SELECT COUNT(*) FROM headings WHERE note_id = 77",
        "SELECT COUNT(*) FROM tags WHERE note_id = 77",
        "SELECT COUNT(*) FROM items WHERE note_id = 77",
        "SELECT COUNT(*) FROM links WHERE src_note_id = 77",
        "SELECT COUNT(*) FROM links WHERE dst_note_id = 88",
    ] {
        assert_eq!(scalar::<i64>(&db, sql), 0, "{sql}");
    }

    // And what was removed is written down where a human can read it back.
    assert_eq!(
        receipt(&db),
        ONE_OF_EACH,
        "the cleanup reports what it deleted"
    );

    // The same value reaches the process that did the deleting through the handle, not a second read of
    // `meta` — and it has to survive **every** later step: migration 4 runs after this one, and a loop that
    // overwrote the receipt with the later step's nothing would leave the upgrading scan silent while
    // `meta` still held the record (`only_the_scan_that_removed_the_orphans_announces_them` in
    // `crates/np-cli/tests/cli.rs` covers the printed half of the same fact).
    assert_eq!(
        db.upgrade_orphans(),
        Some(ONE_OF_EACH),
        "the open that ran the cleanup still carries its receipt after the steps that followed"
    );

    // The constraint is live on the upgraded file, not merely declared.
    refuses_orphan(
        &db,
        "INSERT INTO headings (note_id, level, text, line) VALUES (77, 2, 'Again', 9)",
    );
}

#[test]
fn the_foreign_key_migration_does_not_run_a_second_time() {
    // Same bookkeeping `migrations_are_idempotent` pins for the SQL entries, for a migration that is
    // code rather than a script. A re-run cannot be caught by a leftover `headings_new` name: the
    // rebuild renames the staged table back into place, so nothing of that name survives to collide
    // with, and a second run would quietly rebuild all four tables again. What detects it is what a
    // re-run leaves behind — an extra `schema_version` row, and a receipt recomputed over an
    // already-clean file, which would read as zeros instead of the counts this upgrade earned.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");
    seed_version_two(&path);
    Db::open(&path)
        .expect("first open upgrades")
        .0
        .close()
        .expect("close");

    let db = Db::open(&path).expect("second open applies nothing new");

    assert_eq!(
        scalar::<i64>(&db, "SELECT COUNT(*) FROM schema_version"),
        MIGRATIONS.len() as i64,
        "no migration is recorded twice"
    );
    let versions: Vec<i64> =
        db.0.prepare("SELECT version FROM schema_version ORDER BY version")
            .expect("schema_version is readable")
            .query_map([], |row| row.get(0))
            .expect("schema_version rows")
            .collect::<Result<Vec<_>, _>>()
            .expect("schema_version values");
    assert_eq!(versions, (1..=MIGRATIONS.len() as i64).collect::<Vec<_>>());

    // A re-run would find no orphans left to remove and rewrite the receipt to zeros; the counts are
    // the ones the upgrade earned.
    assert_eq!(receipt(&db), ONE_OF_EACH);
    assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM links"), 3);
    assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM tags"), 3);
}

#[test]
fn a_stale_note_keeps_its_children_and_the_edge_that_points_at_it() {
    // Spec §2: a file that is gone is marked stale and nothing of its note is destroyed, so the note can
    // come back later as the same note. Migration 3 has to read "orphan" as "no `notes` row answers
    // this", not as "no live file answers this": switch the cleanup to filter on `files.state = 'ok'`
    // and every assertion below fails, which is exactly the history the spec protects.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");
    seed_version_two(&path);

    let db = Db::open(&path).expect("the normal open migrates an old file");

    // The fixture really is the case: a stale registry row, and a note that still answers to it.
    assert_eq!(
        scalar::<String>(&db, "SELECT state FROM files WHERE rel = 'c.md'"),
        "stale",
        "the file is the one a scan reported gone"
    );
    assert_eq!(
        scalar::<i64>(&db, "SELECT COUNT(*) FROM notes WHERE id = 3"),
        1
    );

    // Its children survived the rebuild with their note still named.
    assert_eq!(
        names(
            &db,
            "SELECT note_id || ':' || text FROM headings WHERE note_id = 3"
        ),
        ["3:C heading"]
    );
    assert_eq!(
        names(
            &db,
            "SELECT note_id || ':' || tag FROM tags WHERE note_id = 3"
        ),
        ["3:old"]
    );
    assert_eq!(
        names(
            &db,
            "SELECT note_id || ':' || text || ':' || state FROM items WHERE note_id = 3"
        ),
        ["3:old task:done"]
    );
    // And the edge written to it still points at it. `ON DELETE SET NULL` is for a target that stopped
    // being a note, which a stale one has not.
    assert_eq!(
        scalar::<i64>(&db, "SELECT COUNT(*) FROM links WHERE dst_note_id = 3"),
        1,
        "the inbound edge keeps its destination"
    );

    // Absent from the receipt, which is what the equality asserts: a cleanup that took the stale note
    // for an orphan would report `headings=2,tags=2,items=2,…`, and one that deleted its inbound edge
    // instead of leaving it alone would report `links_src=2` or `links_dst_null=2`.
    assert_eq!(
        receipt(&db),
        ONE_OF_EACH,
        "nothing belonging to the stale note was counted as removed"
    );
}

#[test]
fn a_freshly_created_database_records_an_empty_orphan_receipt() {
    // [`FK_ORPHANS_KEY`] promises the receipt is written even when every count is zero, so that "looked
    // and found none" reads differently from "this file never upgraded". A brand-new workspace is the
    // smallest case of that promise, and the one every fresh database takes.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");

    let db = Db::open(&path).expect("a new file migrates from scratch");

    assert_eq!(receipt(&db), NOTHING_REMOVED);
}

#[test]
fn a_receipt_that_cannot_be_written_rolls_the_cleanup_back() {
    // F21 §4.2: "never delete unannounced" is enforced by the transaction, not by the order the statements
    // happen to be written in — so this case refuses the `meta` write and then asks whether any row went.
    // Reading the code would let a refactor move the receipt past the commit, or soften its failure into a
    // warning, and keep every other test green; this assertion does not.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");
    seed_version_two(&path);
    {
        let conn = rusqlite::Connection::open(&path).expect("test setup: reopen the fixture");
        // A `RAISE(ABORT)` trigger is the smallest way to fail **one** statement: migration 3's deletes, its
        // four table rebuilds and its `PRAGMA foreign_key_check` all still run, so a passing assertion below
        // cannot be the accident of some earlier refusal. A trigger rather than a read-only file because
        // `Db::open` opens its own connection, which no test gets to configure.
        conn.execute_batch(
            "CREATE TRIGGER refuse_receipts BEFORE INSERT ON meta
             BEGIN SELECT RAISE(ABORT, 'no receipts here'); END;",
        )
        .expect("test setup: refuse writes to `meta`");
    }

    let err =
        Db::open(&path).expect_err("a cleanup that cannot record its receipt must not commit");
    // Reaching the next line is the proof that this left as an error rather than a panic — which is what it
    // was before F21, where the only failing statement in this path was the stderr write's `.expect`.
    assert!(
        matches!(
            &err,
            DbError::Sqlite(rusqlite::Error::SqliteFailure(fault, _))
                if fault.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER
        ),
        "expected the receipt write itself to be refused, got {err}"
    );
    assert!(
        err.to_string().contains("no receipts here"),
        "the error has to name the refusal whoever would have to undo: {err}"
    );

    // Nothing was deleted. Read through a plain connection, because `Db::open` still refuses this file.
    let conn = rusqlite::Connection::open(&path).expect("the refused file is still readable");
    let one = |sql: &str| -> i64 {
        conn.query_row(sql, [], |row| row.get(0))
            .expect("fixture query reads a number")
    };
    for sql in [
        "SELECT COUNT(*) FROM headings WHERE note_id = 77",
        "SELECT COUNT(*) FROM tags WHERE note_id = 77",
        "SELECT COUNT(*) FROM items WHERE note_id = 77",
        "SELECT COUNT(*) FROM links WHERE src_note_id = 77",
        "SELECT COUNT(*) FROM links WHERE dst_note_id = 88",
    ] {
        assert_eq!(
            one(sql),
            1,
            "{sql}: the cleanup rolled back with its receipt"
        );
    }
    // And it rolled back completely: no receipt row, and a file still at version two — so the next run of a
    // real binary retries the upgrade rather than trusting a half-done one.
    assert_eq!(
        one(&format!(
            "SELECT COUNT(*) FROM meta WHERE key = '{FK_ORPHANS_KEY}'"
        )),
        0,
        "a refused receipt wrote nothing"
    );
    assert_eq!(
        one("SELECT MAX(version) FROM schema_version"),
        2,
        "the step recorded nothing, so the cleanup can be retried"
    );
}

#[test]
fn a_version_two_database_keeps_the_tag_rows_in_rowid_order() {
    // What this test *pins* is migration 3's `ORDER BY rowid` copy (see `rebuild_with_keys` in
    // `src/db.rs`), not a regression that could be happening today: while the copy is sorted, any
    // plan — even one reading `tags_tag` and fetching behind it — must emit the rows in rowid order,
    // so these assertions cannot fail on the current build. They exist for the future change that
    // drops the sort and meets a planner that then answers in another order (a new index, statistics
    // from `ANALYZE`); without them that would surface as every tagged entry line of `INDEX.md`
    // rewriting itself on someone's first scan after an upgrade, with no real change behind it
    // (see the byte-stability promise at `crate::catalog`'s top). The fixture is deliberately spelled
    // out-of-order (`zeta`, `alpha`, `mid`) so the pinned order is distinguishable from a sorted one.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");
    seed_tag_disorder(&path);

    let db = Db::open(&path).expect("the normal open migrates an old file");

    assert_eq!(
        names(&db, "SELECT tag FROM tags ORDER BY rowid"),
        ["zeta", "alpha", "mid"],
        "the rebuilt table handed out its rowids in the order the rows were written"
    );
    // The exact read `note_tags` performs, so what is pinned is the catalog's order rather than a
    // query's.
    assert_eq!(
        names(&db, "SELECT tag FROM tags ORDER BY note_id, rowid"),
        ["zeta", "alpha", "mid"]
    );
}

#[test]
fn a_file_whose_data_cannot_satisfy_the_keys_refuses_to_upgrade() {
    // The check at the end of migration 3 is not decoration for the keys it adds: it reads the whole
    // database, so a row that broke migration 1's `notes.rel REFERENCES files(rel)` refuses the upgrade.
    // Such a note may not be deleted here — its file can come back, which is what marking a row stale is
    // for — and no parent may be invented for it, so the only honest answer is to say no.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");
    seed_version_two(&path);
    {
        let conn = rusqlite::Connection::open(&path).expect("test setup: reopen the old file");
        // Enforcement has to be switched off to plant this row at all: the bundled SQLite is built with
        // `SQLITE_DEFAULT_FOREIGN_KEYS=1`, so even a bare connection refuses it. That is the point of the
        // case — only a file that arrived from outside this program can hold such a row.
        conn.execute_batch("PRAGMA foreign_keys = OFF;")
            .expect("test setup: relax keys for the fixture");
        conn.execute(
            "INSERT INTO notes (id, rel, title, title_source, encoding, word_count, body)
             VALUES (77, 'never-was.md', 'Gone', 'filename', 'utf-8', 1, 'body')",
            [],
        )
        .expect("test setup: a note row with no files row");
    }

    let err = Db::open(&path).expect_err("a row the keys refuse has to be reported");
    assert!(
        matches!(
            &err,
            DbError::ForeignKeys { count, table, parent, .. } if *count == 1 && table == "notes" && parent == "files"
        ),
        "expected the orphan note to be named, got {err}"
    );

    // And refusing means refusing: the version stays where it was and every row is as it was written,
    // because the rebuild and the orphan removals happened inside the rolled-back transaction.
    // Read through a plain connection rather than `Db::open`, which would refuse the file again.
    let conn = rusqlite::Connection::open(&path).expect("the refused file is still readable");
    let one = |sql: &str| -> i64 {
        conn.query_row(sql, [], |row| row.get(0))
            .expect("fixture query reads a number")
    };
    assert_eq!(
        one("SELECT MAX(version) FROM schema_version"),
        2,
        "a migration that was refused records nothing"
    );
    assert_eq!(
        one("SELECT COUNT(*) FROM notes WHERE id = 77"),
        1,
        "and it removed nothing either"
    );
}

// ---------------------------------------------------------------------------------------------
// Migration 4 — the byte keys (F13 round 1). The fixture below is the shape a database holds *before*
// that step runs, so it is written out here rather than produced by the code under test.
// ---------------------------------------------------------------------------------------------

/// The schema as of version 3: migration 1's two registry tables exactly as they still stand at that
/// version, plus the four child tables in the shape migration 3 rebuilds them into (its own `DROP` and
/// `RENAME` leave nothing behind to read, so the rebuilt definitions are copied here). Copied verbatim and
/// deliberately **not** read from [`MIGRATIONS`] — like [`VERSION_TWO`] this fixture is history, and
/// migration 4 has to upgrade the shape a database on disk already holds.
const VERSION_THREE: &str = r#"
CREATE TABLE schema_version (version INTEGER PRIMARY KEY);

CREATE TABLE files (
    rel       TEXT    PRIMARY KEY,
    case_key  TEXT    NOT NULL UNIQUE,
    abs       TEXT    NOT NULL,
    hash      TEXT    NOT NULL,
    size      INTEGER NOT NULL,
    mtime     INTEGER NOT NULL,
    state     TEXT    NOT NULL CHECK (state IN ('ok','stale')),
    last_seen INTEGER NOT NULL
);
CREATE INDEX files_case_key ON files(case_key);

CREATE TABLE notes (
    id           INTEGER PRIMARY KEY,
    rel          TEXT REFERENCES files(rel) ON UPDATE CASCADE,
    title        TEXT,
    title_source TEXT,
    encoding     TEXT,
    word_count   INTEGER,
    body         TEXT
);
CREATE INDEX notes_rel ON notes(rel);

CREATE TABLE headings (
    note_id INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
    level   INTEGER NOT NULL,
    text    TEXT    NOT NULL,
    line    INTEGER NOT NULL
);

CREATE TABLE tags (
    note_id INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
    tag     TEXT NOT NULL
);
CREATE INDEX tags_tag ON tags(tag);

CREATE TABLE links (
    src_note_id INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
    dst_note_id INTEGER REFERENCES notes(id) ON DELETE SET NULL,
    kind        TEXT    NOT NULL CHECK (kind IN ('wiki','md','attachment')),
    target      TEXT    NOT NULL,
    line        INTEGER NOT NULL,
    origin      TEXT    NOT NULL CHECK (origin IN ('prose','approved'))
);
CREATE INDEX links_dst_note_id ON links(dst_note_id);

CREATE TABLE items (
    note_id INTEGER NOT NULL REFERENCES notes(id) ON DELETE CASCADE,
    text    TEXT NOT NULL,
    line    INTEGER NOT NULL,
    state   TEXT NOT NULL CHECK (state IN ('open','done','paused')),
    marker  TEXT
);

CREATE TABLE meta (
    key   TEXT PRIMARY KEY,
    value TEXT
);

INSERT INTO schema_version (version) VALUES (1), (2), (3);
"#;

/// Write a version-three database for [`a_version_three_database_upgrades_without_moving_anything`],
/// [`the_byte_key_migration_refuses_to_run_while_enforcement_is_on`] and
/// [`the_byte_key_gate_refuses_a_note_whose_file_row_is_gone`] (which adds its own orphan note row),
/// holding every shape migration 4 has to carry across without moving a byte:
///
/// - six `files` rows with different names — plain ASCII, a name that is valid UTF-8 but not ASCII, and a
///   name whose display fold needs Unicode (`ẞ`) — so one `case_bytes` value bound for the whole copy,
///   which passes a one-row fixture, cannot pass this one;
/// - an **attachment** row (`img/logo.png`) with no note at all. It has no child, so nothing cascades if
///   the copy loses it and `PRAGMA foreign_key_check` stays clean while the `DROP` destroys it: only the
///   old-versus-new `COUNT(*)` of `files` can see that row (F13 §4);
/// - one `state = 'stale'` row and a note whose children survive anyway, with **gaps in the note ids**
///   (`1, 2, 5, 7`) so a re-mint hands out `1, 2, 3, 4` and fails;
/// - **gaps in the `files` rowids** (`2, 3, 4, 9, 11, 13`) for the same reason: migration 4's copy carries
///   each rowid into the new `id` column, and consecutive rowids are exactly what letting SQLite re-mint
///   `1..=n` would produce, so a gapless fixture cannot tell the two apart;
/// - note 1 and the stale note 5 each have child rows in all four derived tables, which are the four
///   cascades `DROP TABLE notes` would ride with enforcement on.
fn seed_version_three(path: &Path) {
    let conn = rusqlite::Connection::open(path).expect("test setup: open the old file");
    conn.execute_batch(VERSION_THREE)
        .expect("test setup: version-three schema");
    conn.execute_batch(
        "-- The rowids are named and gapped on purpose: `files.id` is what round 2 resolves rows by, so a
         -- copy that dropped the explicit id and let SQLite mint 1..=n has to be caught here.
         INSERT INTO files (rowid, rel, case_key, abs, hash, size, mtime, state, last_seen) VALUES
            (2, 'a.md', 'a.md', '/ws/a.md', 'ha', 11, 101, 'ok', 901),
            (3, 'b.md', 'b.md', '/ws/b.md', 'hb', 12, 102, 'ok', 902),
            (4, 'c.md', 'c.md', '/ws/c.md', 'hc', 13, 103, 'stale', 903),
            (9, 'img/logo.png', 'img/logo.png', '/ws/img/logo.png', 'hp', 14, 104, 'ok', 904),
            (11, 'Straße/Ärger.md', 'straße/ärger.md', '/ws/Straße/Ärger.md', 'hs', 15, 105, 'ok', 905),
            (13, 'STRASSE-ẞ.md', 'strasse-ß.md', '/ws/STRASSE-ẞ.md', 'ht', 16, 106, 'ok', 906);
         INSERT INTO notes (id, rel, title, title_source, encoding, word_count, body) VALUES
            (1, 'a.md', 'A', 'filename', 'utf-8', 3, 'a'),
            (2, 'b.md', 'B', 'filename', 'utf-8', 3, 'b'),
            -- Note 5 belongs to the stale file and note 7 to the non-ASCII name. The ids are not
            -- consecutive on purpose: copying `id` rather than re-minting it is what keeps every derived
            -- row attached (F13 §4), and a fresh 1..=4 would otherwise look identical.
            (5, 'c.md', 'C', 'filename', 'utf-8', 3, 'c'),
            (7, 'Straße/Ärger.md', 'Ärger', 'filename', 'utf-8', 3, 's');
         -- Child rows: notes 1 and 5 each own a row in all four tables, note 7 has a heading, a tag and an
         -- inbound edge, and one edge is unresolved so a NULL destination crosses the migration too.
         INSERT INTO headings (note_id, level, text, line) VALUES
            (1, 2, 'A heading', 1), (7, 1, 'Überschrift', 3), (5, 2, 'C heading', 8);
         INSERT INTO tags (note_id, tag) VALUES (1, 'keep'), (2, 'both'), (5, 'old'), (7, 'straße');
         INSERT INTO items (note_id, text, line, state, marker) VALUES
            (1, 'task', 2, 'open', '- [ ]'), (5, 'old task', 8, 'done', '- [x]');
         INSERT INTO links (src_note_id, dst_note_id, kind, target, line, origin) VALUES
            (1, 2, 'md', 'b.md', 3, 'prose'),
            (1, NULL, 'wiki', 'Missing', 4, 'prose'),
            (2, 7, 'wiki', 'Ärger', 9, 'prose'),
            (5, 1, 'wiki', 'A', 10, 'prose');",
    )
    .expect("test setup: seed the old rows");
}

/// Write a version-three database holding one path whose display text carries U+FFFD — what a lossy read
/// leaves behind (F13 §1) — beside an ordinary one, with the lossy file's note row present. The pair for
/// [`the_lossy_receipt_counts_files_and_notes_in_both_shapes`]: this is the shape the receipt exists to name.
fn seed_lossy_version_three(path: &Path) {
    let conn = rusqlite::Connection::open(path).expect("test setup: open the old file");
    conn.execute_batch(VERSION_THREE)
        .expect("test setup: version-three schema");
    conn.execute_batch(
        "INSERT INTO files (rel, case_key, abs, hash, size, mtime, state, last_seen) VALUES
            ('caf\u{FFFD}.md', 'caf\u{FFFD}.md', '/ws/caf\u{FFFD}.md', 'hl', 9, 90, 'ok', 909),
            ('plain.md', 'plain.md', '/ws/plain.md', 'hq', 8, 80, 'ok', 908);
         INSERT INTO notes (id, rel, title, title_source, encoding, word_count, body) VALUES
            (4, 'caf\u{FFFD}.md', 'Cafe', 'filename', 'utf-8', 1, 'body');",
    )
    .expect("test setup: seed the lossy row");
}

/// Write a version-three database holding one row for `rel` whose `hash` and `size` are the ones really on
/// disk, plus that file's note row.
///
/// [`seed_lossy_version_three`] cannot be reused here: its digests are placeholders (`'hl'`), which a scan
/// would read as modified content. `mtime` stays an impossible `1` on purpose — the cheap trigger has to
/// *fail*, so the silence this fixture buys comes from the content hash matching, not from a size-and-mtime
/// shortcut.
/// Unix-only for the same reason as its two callers: a name whose bytes are not valid UTF-8 is built
/// with `OsStrExt::from_bytes`, so on Windows this fixture has no user — and an un-gated helper would be
/// dead code there, which `-D warnings` refuses. That is how eight CI runs came to fail on a green Linux
/// suite (F13 §5).
#[cfg(unix)]
fn seed_scanned_lossy_version_three(path: &Path, rel: &str, hash: &str, size: i64) {
    let conn = rusqlite::Connection::open(path).expect("test setup: open the old file");
    conn.execute_batch(VERSION_THREE)
        .expect("test setup: version-three schema");
    conn.execute(
        "INSERT INTO files (rel, case_key, abs, hash, size, mtime, state, last_seen)
         VALUES (?1, ?2, ?3, ?4, ?5, 1, 'ok', 90)",
        rusqlite::params![rel, rel.to_lowercase(), format!("/ws/{rel}"), hash, size],
    )
    .expect("test setup: seed the scanned lossy row");
    conn.execute(
        "INSERT INTO notes (id, rel, title, title_source, encoding, word_count, body)
         VALUES (4, ?1, 'Cafe', 'filename', 'utf-8', 1, 'body')",
        rusqlite::params![rel],
    )
    .expect("test setup: seed the scanned lossy note");
    // One derived row, so a test can tell "the note was carried" apart from "the note was re-minted and
    // re-parsed": children hang off `notes.id`, which a move must not touch.
    conn.execute(
        "INSERT INTO headings (note_id, level, text, line) VALUES (4, 1, 'Cafe', 1)",
        [],
    )
    .expect("test setup: seed the note's child row");
}

/// The tables whose rows migration 4 must neither lose nor duplicate — the two it rebuilds and the four
/// whose cascades [`np_core::db::MIGRATIONS`]' fourth step could otherwise ride.
const COUNTED_TABLES: &[&str] = &["files", "notes", "headings", "tags", "items", "links"];

/// `COUNT(*)` of each [`COUNTED_TABLES`] table, read from a bare connection so the number is what the
/// fixture wrote rather than something this program recomputed on the way in.
fn file_table_counts(path: &Path) -> Vec<i64> {
    let conn = rusqlite::Connection::open(path).expect("read the fixture's row counts");
    COUNTED_TABLES
        .iter()
        .map(|table| {
            conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap_or_else(|err| panic!("{table} count: {err}"))
        })
        .collect()
}

/// The `files` rows' identity pairs — display path beside the rowid that addressed the row — read from a
/// bare connection before the upgrade.
///
/// Migration 4's copy loop names the id it inserts, so this is the pair every row has to still answer with
/// afterwards (`rel || ':' || id`). No other assertion in the upgrade test can see it: a step that dropped
/// the id column and let SQLite hand out `1..=n` keeps every count, key, child row and column value intact.
fn file_row_ids(path: &Path) -> Vec<String> {
    let conn = rusqlite::Connection::open(path).expect("read the fixture's file ids");
    let mut statement = conn
        .prepare("SELECT rel || ':' || rowid FROM files ORDER BY rowid")
        .expect("test setup: read the fixture's file ids");
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .expect("file id rows")
        .collect::<Result<Vec<_>, _>>()
        .expect("file id values")
}

/// What each fixture row of `files` has to hold after the upgrade: its display fold and its byte key.
///
/// Both are spelled out instead of computed, because they *are* the assertion. `case_bytes` is the
/// ASCII-only fold of that row's own `rel` bytes (F13 §3): `Ä` keeps its capital, and `ẞ` keeps its own
/// bytes even though the copied `case_key` beside it folds onto `ß` — the two facts of §3 in one row, and
/// the row that fails a fold which reached for `str::to_lowercase`. Repeating them per row is what catches
/// one `case_bytes` bind shared by the whole copy: every name here differs from every other under the
/// ASCII fold, so a stamped-identical key collides or reads wrong.
const MIGRATED_KEYS: &[(&str, &str, &[u8])] = &[
    ("a.md", "a.md", b"a.md"),
    ("b.md", "b.md", b"b.md"),
    ("c.md", "c.md", b"c.md"),
    ("img/logo.png", "img/logo.png", b"img/logo.png"),
    // The ASCII `S` folds while the non-ASCII `Ä` does not, which is what `case_key` beside it — where
    // both folded — shows is a different fact.
    (
        "Straße/Ärger.md",
        "straße/ärger.md",
        "straße/Ärger.md".as_bytes(),
    ),
    // And here the ASCII letters folded while `ẞ` did not — even though `case_key` shows the Unicode fold
    // of the very same name.
    ("STRASSE-ẞ.md", "strasse-ß.md", b"strasse-\xe1\xba\x9e.md"),
];

/// What each fixture row of `files` has to still hold, column by column: `rel, state, hash, size, mtime,
/// last_seen, abs`. Migration 4 copies these verbatim (F13 §4's "carry `hash`, `size`, `mtime`, `state`
/// verbatim"), and any value that moves here is a value the next scan reads as a change.
const MIGRATED_COLUMNS: &[(&str, &str, &str, i64, i64, i64, &str)] = &[
    ("a.md", "ok", "ha", 11, 101, 901, "/ws/a.md"),
    ("b.md", "ok", "hb", 12, 102, 902, "/ws/b.md"),
    ("c.md", "stale", "hc", 13, 103, 903, "/ws/c.md"),
    ("img/logo.png", "ok", "hp", 14, 104, 904, "/ws/img/logo.png"),
    (
        "Straße/Ärger.md",
        "ok",
        "hs",
        15,
        105,
        905,
        "/ws/Straße/Ärger.md",
    ),
    ("STRASSE-ẞ.md", "ok", "ht", 16, 106, 906, "/ws/STRASSE-ẞ.md"),
];

/// The `paths_lossy` receipt migration 4 wrote, read back under the constant it writes under — a renamed
/// key fails here rather than reading `NULL` and comparing equal to nothing.
fn lossy_receipt(db: &Db) -> String {
    scalar::<String>(
        db,
        &format!("SELECT value FROM meta WHERE key = '{PATHS_LOSSY_KEY}'"),
    )
}

#[test]
fn a_version_three_database_upgrades_without_moving_anything() {
    // Migration 4's promise is that it changes the *shape* and nothing else (F13 §4): every key comes from
    // its own row, no id is re-minted, no derived row cascades away, and no column value moves — because
    // `classify` still compares display text, so a value rewritten here would be a scan that reports files
    // it never saw change.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");
    seed_version_three(&path);

    let before = file_table_counts(&path);
    let ids_before = file_row_ids(&path);
    assert_eq!(
        before,
        vec![6, 4, 3, 4, 2, 4],
        "files, notes, headings, tags, items, links: the fixture is what this test claims to have written"
    );
    assert_eq!(
        ids_before,
        [
            "a.md:2",
            "b.md:3",
            "c.md:4",
            "img/logo.png:9",
            "Straße/Ärger.md:11",
            "STRASSE-ẞ.md:13",
        ],
        "the fixture's rowids are gapped, so a re-minted 1..=6 cannot read as a preserved id"
    );

    let db = Db::open(&path).expect("the normal open runs migration 4");

    assert_eq!(
        scalar::<i64>(&db, "SELECT MAX(version) FROM schema_version"),
        MIGRATIONS.len() as i64,
        "the byte-key migration is the newest recorded step"
    );
    // The gate at the end of the step passed on a file that really did have rows in every table — and had
    // it not, this open would have failed rather than returned.
    assert_eq!(
        scalar::<i64>(&db, "SELECT COUNT(*) FROM pragma_foreign_key_check()"),
        0
    );

    // Every key was derived from its own row. `rel_bytes` is the UTF-8 bytes of *that* row's display text
    // (round 1 writes a faithful copy, not the OS bytes — F13 §7), `case_bytes` that row's ASCII-only fold,
    // and `case_key` the value the fixture wrote rather than one recomputed by SQL's ASCII `LOWER()`.
    for (rel, case_key, case_bytes) in MIGRATED_KEYS {
        let (rel_bytes, stored_case_key, stored_case_bytes): (Vec<u8>, String, Vec<u8>) =
            db.0.query_row(
                "SELECT rel_bytes, case_key, case_bytes FROM files WHERE rel = ?1",
                rusqlite::params![*rel],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap_or_else(|err| panic!("{rel} has no byte key after the upgrade: {err}"));
        assert_eq!(
            rel_bytes,
            rel.as_bytes(),
            "{rel}: rel_bytes has to be the bytes of that row's own rel"
        );
        assert_eq!(
            stored_case_bytes, *case_bytes,
            "{rel}: case_bytes has to be the ASCII-only fold of those bytes"
        );
        assert_eq!(
            stored_case_key, *case_key,
            "{rel}: case_key is copied, not re-derived by an ASCII-only fold"
        );
    }

    // The ids the fixture wrote, each still naming its own path. `1, 2, 5, 7` rather than `1, 2, 3, 4`
    // because every derived row hangs off `notes.id`, and a re-mint silently re-parents them.
    assert_eq!(
        names(&db, "SELECT id || ':' || rel FROM notes ORDER BY id"),
        ["1:a.md", "2:b.md", "5:c.md", "7:Straße/Ärger.md",],
        "no note was re-minted and none changed its display path"
    );

    // The same claim for `files.id`, which the copy loop also names explicitly. Round 1 reads nothing by that
    // id, so a step that let SQLite re-mint `1..=n` would keep this whole test green — while round 2 resolves
    // every row through it (F13 §4). The gapped fixture rowids are what makes the pair discriminating.
    assert_eq!(
        names(&db, "SELECT rel || ':' || id FROM files ORDER BY id"),
        ids_before,
        "every `files` row keeps the id that addressed it before the upgrade"
    );

    // The four cascading children, still attached to the same notes. Counts alone would pass a migration
    // that lost one row and duplicated another.
    assert_eq!(
        names(
            &db,
            "SELECT note_id || ':' || text FROM headings ORDER BY line"
        ),
        ["1:A heading", "7:Überschrift", "5:C heading"]
    );
    assert_eq!(
        names(
            &db,
            "SELECT note_id || ':' || tag FROM tags ORDER BY note_id, rowid"
        ),
        ["1:keep", "2:both", "5:old", "7:straße"],
        "`tags` is not rebuilt, so its rowids — and the catalog's tag order — cannot move"
    );
    assert_eq!(
        names(
            &db,
            "SELECT note_id || ':' || text || ':' || state FROM items ORDER BY line"
        ),
        ["1:task:open", "5:old task:done"]
    );
    assert_eq!(
        edges(&db),
        [
            (1, Some(2), "b.md".to_string()),
            (1, None, "Missing".to_string()),
            (2, Some(7), "Ärger".to_string()),
            (5, Some(1), "A".to_string()),
        ],
        "no edge cascaded away and the unresolved one kept its NULL destination"
    );

    // The columns a scan compares, verbatim — including the stale row's `state`, which is what keeps that
    // note in the database at all.
    for (rel, state, hash, size, mtime, last_seen, abs) in MIGRATED_COLUMNS {
        let row: (String, String, i64, i64, i64, String) =
            db.0.query_row(
                "SELECT state, hash, size, mtime, last_seen, abs FROM files WHERE rel = ?1",
                rusqlite::params![*rel],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .unwrap_or_else(|err| panic!("{rel} is gone after the upgrade: {err}"));
        assert_eq!(
            row,
            (
                state.to_string(),
                hash.to_string(),
                *size,
                *mtime,
                *last_seen,
                abs.to_string()
            ),
            "{rel}: nothing in this row may move"
        );
    }

    // Nothing was lost or duplicated anywhere — the count that can see the attachment go, which no foreign
    // key can report because it has no children.
    let after: Vec<i64> = COUNTED_TABLES
        .iter()
        .map(|table| scalar::<i64>(&db, &format!("SELECT COUNT(*) FROM {table}")))
        .collect();
    assert_eq!(after, before, "every table holds what it held before");

    // And the receipt is there afterwards (its two shapes are [`the_lossy_receipt_counts_files_and_notes_in_both_shapes`]).
    assert_eq!(
        scalar::<i64>(
            &db,
            &format!("SELECT COUNT(*) FROM meta WHERE key = '{PATHS_LOSSY_KEY}'")
        ),
        1,
        "an upgraded file always carries its lossy-path receipt"
    );
}

#[test]
fn the_byte_key_migration_refuses_to_run_while_enforcement_is_on() {
    // `DROP TABLE notes` under enforcement performs an implicit `DELETE FROM`, and four child tables are
    // `ON DELETE CASCADE` — the whole workspace's headings, tags, items and prose edges would go with it
    // and nothing downstream would report a thing (F13 §4). The step cannot switch enforcement off for
    // itself, because the pragma has no effect inside a transaction, so it reads the pragma and refuses.
    //
    // `MIGRATIONS` is public and its `Code` variant carries the step function, which is the named seam §5
    // asks for: nothing reachable through `Db::open` can observe this guard, since `migrate` forces the
    // pragma off before the loop.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");
    seed_version_three(&path);
    let bytes_before = fs::read(&path).expect("test setup: read the fixture");
    let counts_before = file_table_counts(&path);

    let Migration::Code(step) = MIGRATIONS[3] else {
        panic!("migration 4 is a code step, like migration 3");
    };
    let conn = rusqlite::Connection::open(&path).expect("reopen the version-three file");
    // Outside any transaction, which is the only place the pragma means anything — and therefore the
    // state a refactor of `migrate`, or another caller, could hand the step.
    conn.execute_batch("PRAGMA foreign_keys = ON")
        .expect("test setup: switch enforcement on");
    assert_eq!(
        conn.query_row::<i64, _, _>("PRAGMA foreign_keys", [], |row| row.get(0))
            .expect("read the pragma back"),
        1,
        "the fixture really is the case this guard refuses"
    );

    let err = step(&conn).expect_err("a step that can drop a workspace has to refuse enforcement");
    assert!(
        matches!(&err, DbError::EnforcementOn { value } if *value == 1),
        "expected the step's own error naming the pragma, got {err}"
    );
    assert!(
        err.to_string().contains("foreign_keys"),
        "the message has to say what was wrong: {err}"
    );

    // Refusing means refusing: not one byte of the file changed, so the version stayed at 3 and every row
    // is where the fixture left it.
    drop(conn);
    assert_eq!(
        fs::read(&path).expect("re-read the refused file"),
        bytes_before,
        "a refused migration writes nothing at all"
    );
    let conn = rusqlite::Connection::open(&path).expect("the refused file is still readable");
    assert_eq!(
        conn.query_row::<i64, _, _>("SELECT MAX(version) FROM schema_version", [], |row| row
            .get(0))
            .expect("schema_version is readable"),
        3,
        "the refused step recorded nothing"
    );
    drop(conn);
    assert_eq!(
        file_table_counts(&path),
        counts_before,
        "and cascaded nothing away either"
    );
}

#[test]
fn the_byte_key_gate_refuses_a_note_whose_file_row_is_gone() {
    // A gate is only a defence if something can be turned away by it (F13 §5), and every fixture that has
    // ever reached migration 4's `PRAGMA foreign_key_check` gave its notes parents — so the suite had never
    // seen it fire. An orphan note row is the case the step cannot repair: it may not delete the note (its
    // file may come back, which is what `state = 'stale'` is for) and may not invent a parent for it, so
    // refusing the upgrade is the only honest answer left.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");
    seed_version_three(&path);
    {
        let conn = rusqlite::Connection::open(&path).expect("test setup: reopen the old file");
        // Enforcement has to be off to plant this at all — the bundled SQLite is built with
        // `SQLITE_DEFAULT_FOREIGN_KEYS=1`, so even a bare connection refuses it. That is the point of the
        // case: only a file that arrived from outside this program can hold such a row, which is how
        // migration 3 came to be counting orphans under [`FK_ORPHANS_KEY`] in the first place.
        conn.execute_batch("PRAGMA foreign_keys = OFF;")
            .expect("test setup: relax keys for the fixture");
        conn.execute(
            "INSERT INTO notes (id, rel, title, title_source, encoding, word_count, body)
             VALUES (77, 'never-was.md', 'Gone', 'filename', 'utf-8', 1, 'body')",
            [],
        )
        .expect("test setup: a note row whose `rel` names no files row");
    }

    // The fixture is what this test claims to have written: six files, five notes — the fifth answered by
    // nothing — beside the child rows `seed_version_three` wrote. A file sitting at version 3 means only
    // migration 4 can run, so the error below cannot belong to an earlier step.
    let counts = file_table_counts(&path);
    assert_eq!(
        counts,
        vec![6, 5, 3, 4, 2, 4],
        "files, notes, headings, tags, items, links: the orphan is the fifth note"
    );

    let err =
        Db::open(&path).expect_err("a key the rebuilt table cannot resolve has to be refused");
    assert!(
        matches!(
            &err,
            DbError::ForeignKeys { count, table, parent, rowid }
                if *count == 1
                    && table == "notes"
                    && parent == "files"
                    && *rowid == 77
        ),
        "expected the gate to name the planted orphan (note id 77) and the parent it misses, got {err}"
    );

    // And refusing means refusing: the version stays at 3, `files` keeps its version-3 shape rather than
    // half a rebuild, and every table holds exactly what the fixture wrote. Read through a plain connection,
    // because `Db::open` refuses this file again.
    let conn = rusqlite::Connection::open(&path).expect("the refused file is still readable");
    let one = |sql: &str| -> i64 {
        conn.query_row(sql, [], |row| row.get(0))
            .expect("fixture query reads a number")
    };
    assert_eq!(
        one("SELECT MAX(version) FROM schema_version"),
        3,
        "a migration the gate refuses records nothing"
    );
    assert_eq!(
        one("SELECT COUNT(*) FROM pragma_table_info('files') WHERE name = 'rel_bytes'"),
        0,
        "and it leaves no half-applied rebuild behind"
    );
    drop(conn);
    assert_eq!(
        file_table_counts(&path),
        counts,
        "no row was deleted, moved or duplicated by the step that failed"
    );
}

/// A single `?1` bind of `'a.md'` — a Rust `&str`, which rusqlite hands to SQLite as TEXT — into one key
/// column, and the CHECK that has to refuse it.
///
/// This is the exact accident F13 cannot survive: BLOB is an affinity rather than a constraint, a TEXT key
/// conflicts with nothing and violates nothing beside its own `typeof` check, and two rows holding one
/// identity in two types that never compare equal is the original bug with better furniture (F13 §4).
fn refuses_string_bind(db: &Db, sql: &str, column: &str) {
    let err =
        db.0.execute(sql, rusqlite::params!["a.md"])
            .expect_err("a string bind into a byte key has to be refused at the write");
    assert!(
        matches!(
            &err,
            rusqlite::Error::SqliteFailure(fault, _)
                if fault.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_CHECK
        ),
        "expected the `typeof(…) = 'blob'` CHECK on {column}, got {err}"
    );
}

#[test]
fn a_string_bind_is_refused_from_every_key_column() {
    // One case per key column. `insert_note` and `upsert_file` bind bytes, so nothing else in the suite
    // would notice a CHECK quietly dropped from one of these three declarations — and the API shape is the
    // design's first defence, which makes this the backstop that has to be tested directly.
    let db = Db::in_memory().expect("in-memory database");
    upsert_file(&db, &snap("a.md", "h1"), Path::new("/ws/a.md"), 1)
        .expect("test setup: a registry row for the note's key to name");

    // `files.rel_bytes`: the TEXT `'a.md'` beside it is a *different* row's display text, and SQLite stores
    // no conflict — which is precisely how a string key would hide.
    refuses_string_bind(
        &db,
        "INSERT INTO files (rel_bytes, case_bytes, rel, case_key, abs, hash, size, mtime, state, last_seen)
         VALUES (?1, x'622e6d64', 'b.md', 'b.md', '/ws/b.md', 'h2', 1, 1, 'ok', 1)",
        "files.rel_bytes",
    );
    // `files.case_bytes`, with a perfectly good BLOB in its sibling column.
    refuses_string_bind(
        &db,
        "INSERT INTO files (rel_bytes, case_bytes, rel, case_key, abs, hash, size, mtime, state, last_seen)
         VALUES (x'622e6d64', ?1, 'b.md', 'b.md', '/ws/b.md', 'h2', 1, 1, 'ok', 1)",
        "files.case_bytes",
    );
    // `notes.rel_bytes`, naming the file row above so what refuses it is the CHECK and not the key.
    refuses_string_bind(
        &db,
        "INSERT INTO notes (rel_bytes, rel, title, title_source, encoding, word_count, body)
         VALUES (?1, 'a.md', 'A', 'filename', 'utf-8', 1, 'body')",
        "notes.rel_bytes",
    );

    // Refused means not written: neither a key nor a row was left half-typed.
    assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM files"), 1);
    assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM notes"), 0);
}

#[test]
fn the_lossy_receipt_counts_files_and_notes_in_both_shapes() {
    // `paths_lossy` is the only way a person can tell the first byte-keyed scan's expected churn from a
    // regression (F13 §4.2), so both shapes have to be readable apart: a workspace with nothing flagged,
    // and one whose display text carries U+FFFD. The format is `files=<n>,notes=<n>`, the same shape as
    // migration 3's receipt — labels, in a fixed order, comma-separated.
    let tmp = TempDir::new().expect("test setup: tempdir");

    let clean = tmp.path().join("clean.sqlite");
    seed_version_three(&clean);
    let db = Db::open(&clean).expect("upgrade a workspace with nothing lossy");
    assert_eq!(
        lossy_receipt(&db),
        "files=0,notes=0",
        "zero is written down; its absence would mean the file never upgraded"
    );

    let lossy = tmp.path().join("lossy.sqlite");
    seed_lossy_version_three(&lossy);
    let db = Db::open(&lossy).expect("upgrade a workspace holding one lossy path");
    // One `files` row and its own note row, both displayed as `caf\u{FFFD}.md`; the plain file beside them
    // is not counted.
    assert_eq!(
        lossy_receipt(&db),
        "files=1,notes=1",
        "the count names both tables, so a flagged path is never read as an unflagged one"
    );
}

/// §4.2's churn, which is round 2's to own: the first **byte-keyed** scan of a workspace whose stored key
/// came from lossy display text.
///
/// The fixture is a version-3 database holding one row displayed as `caf\u{FFFD}.md` over a workspace whose
/// real file is `caf\xe9.md`, driven straight into this build with no scan in between — the only route by
/// which a migrated key is ever compared. Migration 4 could only copy what the row held, so it wrote
/// `63 61 66 EF BF BD 2E 6D 64`; the walk computes `63 61 66 E9 2E 6D 64`. Two byte keys, one file on disk,
/// identical display text.
///
/// Because `classify` pairs unmatched snapshots **by hash**, unchanged content means one `Moved` — not a
/// `Removed` + `Added` pair — and it is the *quiet* shape only because §4.1's change list carries bytes: a
/// pass that expressed the rename in display text would rename the row onto itself and pair the same two
/// keys again forever, which is §1's never-converges symptom manufactured by the fix. So the assertions are:
/// one `Moved` and nothing else, the real bytes in the key, the note carried with its id and its child rows,
/// and a following scan with nothing to report.
#[cfg(unix)]
#[test]
fn a_migrated_lossy_key_is_rewritten_by_the_first_byte_keyed_scan() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let tmp = TempDir::new().expect("test setup: tempdir");
    let root = tmp.path().join("ws");
    fs::create_dir_all(&root).expect("test setup: workspace directory");
    let on_disk = root.join(OsString::from_vec(b"caf\xe9.md".to_vec()));
    fs::write(&on_disk, "# Cafe\n").expect("test setup: write the non-UTF-8 named note");

    // The lossy spelling of that name — what a version-3 `rel` could hold, and what the row still displays.
    let display = "caf\u{fffd}.md";
    let cfg = Config {
        data_dir: tmp.path().join("data"),
        ..Config::default()
    };
    let db_path = cfg.workspace_db(&root);
    fs::create_dir_all(
        db_path
            .parent()
            .expect("test setup: the workspace database sits in a directory"),
    )
    .expect("test setup: database directory");
    let hash = sha256_file(&on_disk).expect("test setup: hash the note the way a scan does");
    let size = fs::metadata(&on_disk)
        .expect("test setup: read the note's size")
        .len() as i64;
    seed_scanned_lossy_version_three(&db_path, display, &hash, size);
    assert_eq!(
        rusqlite::Connection::open(&db_path)
            .expect("test: read the fixture's version")
            .query_row("SELECT MAX(version) FROM schema_version", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect("test: the fixture records its versions"),
        3,
        "premise: a version-three file, so the scan below runs migration 4 on its way in"
    );

    let report = scan(&root, &cfg).expect("the first byte-keyed scan of a lossy workspace");
    assert!(report.skipped.is_empty(), "{report:?}");
    assert_eq!(
        (report.added, report.modified, report.moved, report.removed),
        (0, 0, 1, 0),
        "unchanged content under a second byte key is one `Moved`, and nothing else: {report:?}"
    );
    assert_eq!(
        report.unchanged, 0,
        "the row did change — its key moved: {report:?}"
    );

    let db = Db::open(&db_path).expect("test: reopen the migrated database");
    // The receipt named this workspace before any comparison ran (migration 4 writes it on the way in), which
    // is how a person tells this `Moved` from a regression: `files=1` predicts about one such path.
    assert_eq!(
        lossy_receipt(&db),
        "files=1,notes=1",
        "the flagged row is what the churn belongs to"
    );
    let key: Vec<u8> =
        db.0.query_row(
            "SELECT rel_bytes FROM files WHERE rel = ?1",
            rusqlite::params![display],
            |row| row.get(0),
        )
        .expect("the lossy row carries a byte key");
    assert_eq!(
        key,
        vec![0x63, 0x61, 0x66, 0xE9, 0x2E, 0x6D, 0x64],
        "the walk's real bytes replaced the bytes of the display spelling"
    );

    // Identity survived the rewrite rather than being re-minted: same `notes.id`, its child row still hung
    // off it, and the note now displays the path the catalog renders.
    assert_eq!(
        scalar::<i64>(&db, "SELECT COUNT(*) FROM headings WHERE note_id = 4"),
        1,
        "the move carried the note and everything derived from it"
    );
    assert_eq!(
        scalar::<String>(&db, "SELECT title FROM notes WHERE id = 4"),
        "Cafe",
        "one note row, moved rather than replaced"
    );
    drop(db);

    // Convergence — the assertion that the key was actually **rewritten** rather than re-derived every pass.
    let again = scan(&root, &cfg).expect("test: second scan");
    assert_eq!(
        (
            again.added,
            again.modified,
            again.moved,
            again.removed,
            again.unchanged
        ),
        (0, 0, 0, 0, 1),
        "the churn is one-time: {again:?}"
    );
    assert!(again.skipped.is_empty(), "{again:?}");
}

/// §4.2's third shape, which is §1's actual workspace: one migrated row carrying `caf\xe9.md`'s digest with
/// **both** twins on disk. The row can only answer for one of them — the other was never written at all, its
/// title and tags and links simply lost — so the first byte-keyed scan reports one `Moved` (the path whose
/// hash survives) plus one `Added` (the twin nobody ever wrote). That is the swallowed path coming back, and
/// §2 says only a rescan can bring it.
#[cfg(unix)]
#[test]
fn a_migrated_row_over_two_twins_reports_one_move_and_brings_the_lost_note_back() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let tmp = TempDir::new().expect("test setup: tempdir");
    let root = tmp.path().join("ws");
    fs::create_dir_all(&root).expect("test setup: workspace directory");
    let e9 = root.join(OsString::from_vec(b"caf\xe9.md".to_vec()));
    let e8 = root.join(OsString::from_vec(b"caf\xe8.md".to_vec()));
    fs::write(&e9, "# Cafe nine\n").expect("test setup: write the twin the row knows");
    fs::write(&e8, "# Cafe eight\n").expect("test setup: write the twin that was never indexed");

    let cfg = Config {
        data_dir: tmp.path().join("data"),
        ..Config::default()
    };
    let db_path = cfg.workspace_db(&root);
    fs::create_dir_all(db_path.parent().expect("test setup: database directory"))
        .expect("test setup: database directory");
    // The row holds the byte-largest path's digest, which is what F13 §1 observed on the real workspace.
    let hash = sha256_file(&e9).expect("test setup: hash the surviving twin");
    let size = fs::metadata(&e9)
        .expect("test setup: read the surviving twin")
        .len() as i64;
    seed_scanned_lossy_version_three(&db_path, "caf\u{fffd}.md", &hash, size);

    let report = scan(&root, &cfg).expect("the first byte-keyed scan over a twin pair");
    assert!(report.skipped.is_empty(), "{report:?}");
    assert_eq!(
        (report.added, report.modified, report.moved, report.removed),
        (1, 0, 1, 0),
        "one path travels onto its real key, the other is indexed for the first time: {report:?}"
    );
    assert_eq!(
        report.notes, 2,
        "both notes are live by this scan: {report:?}"
    );

    let db = Db::open(&db_path).expect("test: reopen the workspace");
    assert_eq!(
        names(
            &db,
            "SELECT hex(rel_bytes) || '=' || title FROM files f JOIN notes n USING (rel_bytes) ORDER BY f.rel_bytes"
        ),
        [
            // The lower key is the twin that was never written: fresh row, fresh note, re-derived content.
            "636166E82E6D64=Cafe eight".to_string(),
            // The higher key is the migrated row, renamed onto its real bytes with its note carried — and
            // re-parsed, because a version-3 database holds no parse-rules label (F15), so this scan
            // refreshes every note it touches. Same `notes.id`, which is what "carried" means here.
            "636166E92E6D64=Cafe nine".to_string(),
        ],
        "two live rows by the first scan, each with its own note"
    );
    drop(db);

    let again = scan(&root, &cfg).expect("test: second scan");
    assert_eq!(
        (again.added, again.moved, again.removed, again.unchanged),
        (0, 0, 0, 2),
        "the churn is one-time and the pair converges: {again:?}"
    );
}

/// Extra rows for [`changed_content_under_a_migrated_lossy_key_mints_a_fresh_note_id`]: every child shape that
/// can hang off the lossy note (the helper's heading, plus a tag and an item here), and one edge pointing
/// **into** it.
///
/// The edge's source is a note whose `files` row is already `stale`, and that is the whole trick: a live source
/// would be re-parsed by this very scan — a version-3 database holds no parse-rules label, so F15 refreshes the
/// whole corpus — and its prose edges would be deleted and re-derived from its text, which is a different
/// mechanism than the one under test. A stale source is never re-parsed, so its row survives with
/// `dst_note_id` still set: exactly the shape `db::LIVE_EDGE` exists for, an edge that reports unresolved
/// **without** holding a NULL.
#[cfg(unix)]
fn seed_children_and_an_inbound_edge(path: &Path) {
    let conn = rusqlite::Connection::open(path).expect("test setup: open the seeded file");
    conn.execute_batch(
        "-- Note 4 is the lossy note `seed_scanned_lossy_version_three` wrote.
         INSERT INTO tags (note_id, tag) VALUES (4, 'carried');
         INSERT INTO items (note_id, text, line, state, marker)
              VALUES (4, 'a carried item', 2, 'open', '- [ ]');
         -- A path the row knows about that no longer exists: stale already, so this scan neither re-parses
         -- it nor rewrites its prose edges, and `known_rows` leaves it out of the comparison entirely.
         INSERT INTO files (rel, case_key, abs, hash, size, mtime, state, last_seen)
              VALUES ('gone.md', 'gone.md', '/ws/gone.md', 'hg', 7, 1, 'stale', 80);
         INSERT INTO notes (id, rel, title, title_source, encoding, word_count, body)
              VALUES (6, 'gone.md', 'Gone', 'filename', 'utf-8', 1, 'body');
         INSERT INTO links (src_note_id, dst_note_id, kind, target, line, origin)
              VALUES (6, 4, 'wiki', 'Cafe', 3, 'prose');",
    )
    .expect("test setup: seed the note's children and its inbound edge");
}

/// §4.2's churn shape that re-mints a note id — the one place in round 2 where churn can silently orphan
/// derived rows.
///
/// Same fixture as [`a_migrated_lossy_key_is_rewritten_by_the_first_byte_keyed_scan`] (a version-3 row displayed
/// as `caf\u{fffd}.md` over a real file named `caf\xe9.md`, driven straight into this build), with one addition:
/// the file's **content** is rewritten before the scan. Now the two byte keys hold two different hashes, so no
/// move claim exists and the shape is `Removed` + `Added` rather than `Moved`. That difference is what §4.2 names
/// as costly: the re-added note is a **fresh `notes.id`**, so edges into the old row now name a stale file and
/// land in `unresolved_links`, while the stale row itself keeps every derived row and simply leaves the catalog.
#[cfg(unix)]
#[test]
fn changed_content_under_a_migrated_lossy_key_mints_a_fresh_note_id() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let tmp = TempDir::new().expect("test setup: tempdir");
    let root = tmp.path().join("ws");
    fs::create_dir_all(&root).expect("test setup: workspace directory");
    let on_disk = root.join(OsString::from_vec(b"caf\xe9.md".to_vec()));
    fs::write(&on_disk, "# Cafe\n").expect("test setup: write the non-UTF-8 named note");

    let display = "caf\u{fffd}.md";
    let cfg = Config {
        data_dir: tmp.path().join("data"),
        ..Config::default()
    };
    let db_path = cfg.workspace_db(&root);
    fs::create_dir_all(
        db_path
            .parent()
            .expect("test setup: the workspace database sits in a directory"),
    )
    .expect("test setup: database directory");
    // The row holds the digest of the content as it was *before* the edit, which is what makes this the loud
    // shape: `classify` pairs unmatched snapshots by hash and has nothing to pair here.
    let hash = sha256_file(&on_disk).expect("test setup: hash the note as the migration left it");
    let size = fs::metadata(&on_disk)
        .expect("test setup: read the note's size")
        .len() as i64;
    seed_scanned_lossy_version_three(&db_path, display, &hash, size);
    seed_children_and_an_inbound_edge(&db_path);

    fs::write(&on_disk, "the same note, rewritten after the migration\n")
        .expect("test setup: change the note's content");

    let report = scan(&root, &cfg).expect("the first byte-keyed scan of edited, migrated content");
    assert!(report.skipped.is_empty(), "{report:?}");
    assert_eq!(
        (
            report.added,
            report.modified,
            report.moved,
            report.removed,
            report.unchanged
        ),
        (1, 0, 0, 1, 0),
        "two hashes under two keys is one `Removed` and one `Added`, never a move: {report:?}"
    );
    // One live note row — the fresh one. The stale row and the already-stale source of the inbound edge are
    // both out of the catalog, which counts exactly what this number counts.
    assert_eq!(report.notes, 1, "{report:?}");
    // §4.2's cost, stated as a number and a name: the edge into the old note is unresolved again.
    assert_eq!(report.unresolved_links, 1, "{report:?}");
    assert_eq!(report.unresolved_targets, vec!["Cafe".to_string()]);

    let db = Db::open(&db_path).expect("test: reopen the migrated database");
    // Which row is which: the migrated key survives as the stale one, still holding the bytes of the display
    // spelling; the walk's real bytes are the live row.
    assert_eq!(
        names(
            &db,
            "SELECT hex(rel_bytes) || '=' || state FROM files ORDER BY rel_bytes"
        ),
        [
            // 63 61 66 E9 2E 6D 64 — the real name, live from this scan on.
            "636166E92E6D64=ok".to_string(),
            "636166EFBFBD2E6D64=stale".to_string(),
            "676F6E652E6D64=stale".to_string(),
        ],
        "one file, two keys: the old one marked stale rather than deleted"
    );

    // Nothing detached when the row went stale: `mark_stale` writes `state` and no child row is touched.
    assert_eq!(
        names(
            &db,
            "SELECT 'headings=' || (SELECT COUNT(*) FROM headings WHERE note_id = 4)
                     || ' tags=' || (SELECT COUNT(*) FROM tags WHERE note_id = 4)
                     || ' items=' || (SELECT COUNT(*) FROM items WHERE note_id = 4)
                     || ' links=' || (SELECT COUNT(*) FROM links WHERE dst_note_id = 4)"
        ),
        ["headings=1 tags=1 items=1 links=1".to_string()],
        "the stale row keeps its children — they are history, not garbage"
    );
    // And the unresolved edge is unresolved because of `LIVE_EDGE`, not because anything NULLed it out: the
    // destination is still note 4, which is now behind a stale file.
    assert_eq!(
        names(
            &db,
            "SELECT src_note_id || '->' || COALESCE(CAST(dst_note_id AS TEXT), 'NULL')
                     || '/' || target FROM links"
        ),
        ["6->4/Cafe".to_string()],
        "the edge stands with its destination attached"
    );

    // The id is what changed. Read structurally rather than as a literal, because the number is SQLite's to hand
    // out; what matters is that it is not 4, and that this note's derived rows came from re-parsing the new
    // content (no heading in it) instead of riding over from the old row.
    let fresh_id = scalar::<i64>(
        &db,
        "SELECT n.id FROM notes n JOIN files f ON f.rel_bytes = n.rel_bytes WHERE f.state = 'ok'",
    );
    assert_ne!(
        fresh_id, 4,
        "the re-added note is a new row: §4.2's id re-mint"
    );
    assert_eq!(
        scalar::<i64>(&db, "SELECT COUNT(*) FROM notes"),
        3,
        "old note, fresh note, and the stale source of the edge"
    );
    assert_eq!(
        names(
            &db,
            "SELECT n.title || '/' || n.title_source || '/h' || \
                    (SELECT COUNT(*) FROM headings h WHERE h.note_id = n.id) \
             FROM notes n JOIN files f ON f.rel_bytes = n.rel_bytes \
             WHERE f.state = 'ok'"
        ),
        // The stem is the whole display name minus the extension, replacement character included — the
        // display spelling of a name SQLite has no honest bytes for.
        ["caf\u{fffd}/filename/h0".to_string()],
        "re-derived, not carried: title from the file name, no heading rows"
    );

    // The catalog is what a person reads, so the detachment has to show there as well: the fresh note is
    // published under its re-derived title and the stale row's old title is gone from the page.
    let index = fs::read_to_string(root.join("INDEX.md")).expect("the scan publishes INDEX.md");
    assert!(
        index.contains("[[caf\u{fffd}]]"),
        "the re-added note: {index}"
    );
    assert!(
        !index.contains("[[Cafe]]"),
        "the stale row left the catalog: {index}"
    );
}

#[test]
fn upsert_file_keys_come_from_rel_and_never_from_abs() {
    // The key travels on the snapshot; the byte-exact `abs` this writer is still handed is display material
    // only (`abs.to_string_lossy()` into the `abs` column). Re-deriving a key from it would silently disagree
    // with the walk for any name that does not round-trip. This test hands `upsert_file` an `abs` sharing no
    // bytes with the snapshot's path, so it can fail for exactly one reason — and every other fixture here
    // spells its `abs` as `/ws/` + `rel`, where the two routes look identical.
    let db = Db::in_memory().expect("in-memory database");
    upsert_file(
        &db,
        &snap("a.md", "h1"),
        // Not `/ws/a.md`: an abs-derived key would read as a different path, not as the same one prefixed.
        Path::new("/ws/OTHER-name.md"),
        1,
    )
    .expect("upsert a row whose abs names some other file entirely");

    // Hex rather than bytes: a failure then reads `612E6D64` against `2F77732F4F544845522D6E616D652E6D64`,
    // which names the mistake without needing a decode table beside it.
    assert_eq!(
        scalar::<String>(&db, "SELECT hex(rel_bytes) FROM files"),
        "612E6D64",
        "rel_bytes is `a.md`'s own bytes; the writer may not take the key from the abs it is handed"
    );
    assert_eq!(
        scalar::<String>(&db, "SELECT hex(case_bytes) FROM files"),
        "612E6D64",
        "and the ASCII-case fold is that key's fold, not the abs's"
    );
}

/// Plant **two `notes` rows for one path** on a database whose migrations have already run.
///
/// This used to be a version-three fixture. Migration 5 (F19) merges any pair it can see at open time, so the
/// only way to meet a pair *as a pair* is to write one after the migrations ran — which is exactly the
/// population `docs/design-f19-note-merge.md` §3 says the reader exists for: a database another tool wrote.
///
/// The values are the ones the old fixture used, so the assertions below read as they always did: ids 4 and 9
/// (non-consecutive, because that is what a legacy file looks like) beside one `files` row whose `hash` matches
/// the note on disk and whose `mtime` is an impossible `1`. That mtime makes the cheap size-and-mtime trigger
/// fail so the digest is compared and `classify` calls the file unchanged: a note that is *not* rewritten is
/// what keeps property (1) below a statement about the reader rather than about `store_note`.
fn plant_duplicate_notes_after_migration(db: &Db, rel: &str, hash: &str, size: i64) {
    // A hex literal, not a bind: `rel_bytes` is a BLOB under a `typeof(rel_bytes) = 'blob'` CHECK, and a TEXT
    // bind is refused rather than quietly matching (F13 §4). `dup.md` is ASCII, so its case fold is itself.
    let key = "X'6475702E6D64'";
    db.0.execute(
        &format!(
            "INSERT INTO files (rel_bytes, case_bytes, rel, case_key, abs, hash, size, mtime, state,
                                last_seen)
             VALUES ({key}, {key}, ?1, ?2, ?3, ?4, ?5, 1, 'ok', 90)"
        ),
        rusqlite::params![rel, rel.to_lowercase(), format!("/ws/{rel}"), hash, size],
    )
    .expect("test setup: seed the duplicated-note file row");
    for (id, title, body) in [(4, "Dup first", "first"), (9, "Dup second", "second")] {
        db.0.execute(
            &format!(
                "INSERT INTO notes (id, rel_bytes, rel, title, title_source, encoding, word_count, body)
                 VALUES (?1, {key}, ?2, ?3, 'filename', 'utf-8', 1, ?4)"
            ),
            rusqlite::params![id, rel, title, body],
        )
        .expect("test setup: two note rows for one path");
    }
}

#[test]
fn two_note_rows_on_one_path_share_one_rel_bytes_so_a_note_id_lookup_cannot_be_a_bare_query_row() {
    // `notes.rel` was never UNIQUE, so one path can hold two note rows and `rel_bytes` carries no UNIQUE to
    // refuse it (F13 §7). This is the population every identity lookup now plans for: a bare `query_row` on
    // such a key is **not a wrong answer but a scan error** (`ExecuteMultipleValues`), and `LIMIT 1` is a
    // silent pick that rewrites one note's title, tags, items and links with the other file's. So
    // [`np_core::db::note_ids`] reads every id and the scan acts on the count.
    //
    // F19 amended *how the pair gets here*, not what is pinned about reading it. It used to arrive through
    // migration 4's mechanical key copy, and the test then pinned that no migration made an unannounced
    // identity call. Migration 5 is a different act: it merges such a pair onto `MIN(id)`, re-points incoming
    // edges instead of nulling them, and writes its receipt in the same transaction — an announced repair,
    // not the silent pick F13 refused (`docs/design-f19-note-merge.md` §2 and §4; the F19 section below
    // this test pins that merge). Three things stay pinned, and (1) and (3) are unchanged in substance:
    // (1) a pair that exists when a scan runs neither fails the scan nor gets a silent winner — the file is
    //     named in `skipped` and **no note is rewritten**;
    // (2) migration 5 does not chase a pair that appears after it ran, and nothing else folds one either: both
    //     rows survive on one key. That reachability is deliberate — §7 keeps `notes(rel_bytes)` free of a
    //     UNIQUE index so this defensive arm stays a state the reader can be shown rather than dead code
    //     maintained by hand;
    // (3) after a write pass no note row carries a NULL `rel_bytes`, so none can hide from the re-keyed join.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let root = tmp.path().join("ws");
    fs::create_dir_all(&root).expect("test setup: workspace directory");
    fs::write(root.join("dup.md"), "# Dup\n").expect("test setup: write the duplicated note");
    // No row of its own: this is the file whose note [`np_core::db::insert_note`] mints during the scan.
    fs::write(root.join("fresh.md"), "# Fresh\n").expect("test setup: write the unregistered note");

    let cfg = Config {
        data_dir: tmp.path().join("data"),
        ..Config::default()
    };
    let db_path = cfg.workspace_db(&root);
    // Migrated to completion *before* the pair exists, so what follows is a database another tool wrote into.
    let db = Db::open(&db_path).expect("test setup: migrate the database, then plant beside it");
    let dup = root.join("dup.md");
    let hash = sha256_file(&dup).expect("test setup: hash the note the way a scan does");
    let size = fs::metadata(&dup)
        .expect("test setup: read the note's size")
        .len() as i64;
    plant_duplicate_notes_after_migration(&db, "dup.md", &hash, size);
    drop(db);
    assert_eq!(
        rusqlite::Connection::open(&db_path)
            .expect("test: read the fixture's note rows")
            .query_row(
                "SELECT COUNT(*) FROM notes WHERE rel = 'dup.md'",
                [],
                |row| { row.get::<_, i64>(0) }
            )
            .expect("test: the fixture records its notes"),
        2,
        "premise: the current schema really does accept two rows for one path"
    );

    let report = scan(&root, &cfg).expect("a duplicate pair must not fail the scan");
    // (1) The duplicate is named, by the spelling a person can match against their workspace, and the scan
    // carried on to `fresh.md`. Nothing about `dup.md` was counted: it was refused, not indexed.
    assert_eq!(
        report.skipped,
        vec!["dup.md".to_string()],
        "the file holding two note rows is the thing this scan could not index: {report:?}"
    );
    assert_eq!(
        (report.added, report.modified, report.moved, report.removed),
        (1, 0, 0, 0),
        "premise: `fresh.md` has to reach the new-note insert for this to measure that writer too: {report:?}"
    );

    let db = Db::open(&db_path).expect("test: reopen the migrated database");
    // ... and neither of the two rows was rewritten. Had one been picked, its title would now be `Dup` —
    // what this file's own text says — because the scan parses the file, not the row it refused to touch.
    assert_eq!(
        names(
            &db,
            "SELECT id || ':' || title || ':' || body FROM notes ORDER BY id"
        ),
        [
            "4:Dup first:first".to_string(),
            "9:Dup second:second".to_string(),
            "10:Fresh:# Fresh\n".to_string(),
        ],
        "no note was rewritten, and the untouched pair still reads as it was planted"
    );
    // (1) Both rows, both ids, one key — and `fresh.md`'s brand-new note keyed the same way.
    assert_eq!(
        names(
            &db,
            "SELECT rel || ':' || id || ':' || hex(rel_bytes) FROM notes ORDER BY rel, id"
        ),
        [
            "dup.md:4:6475702E6D64",
            "dup.md:9:6475702E6D64",
            "fresh.md:10:66726573682E6D64",
        ],
        "both rows survive onto the one byte key, and the note this scan minted carries a key as well"
    );
    assert_eq!(
        scalar::<String>(&db, "SELECT hex(rel_bytes) FROM files WHERE rel = 'dup.md'"),
        "6475702E6D64",
        "the two notes hang off one `files` row's key, which is what makes the key non-unique by design"
    );
    // (2) The new half of the contract. Migration 5 ran on this file — and recorded that it merged nothing,
    // because the pair did not exist yet. It does not run again, so a pair written afterwards is never folded
    // quietly: it is named by every scan until whoever wrote it is dealt with (F19 §3).
    assert_eq!(
        scalar::<String>(
            &db,
            &format!("SELECT value FROM meta WHERE key = '{NOTE_MERGE_KEY}'")
        ),
        "merged=0;paths=".to_string(),
        "the merge is recorded as done and empty while a pair still stands: no second pass, no silent winner"
    );

    // (3) §5's weaker, more important half: no keyless note after a write pass. A NULL key matches nothing
    // the re-keyed join, cascade and lookup compare on bytes.
    assert_eq!(
        scalar::<i64>(&db, "SELECT COUNT(*) FROM notes WHERE rel_bytes IS NULL"),
        0,
        "a note row with no byte key is F13 reproduced by the fix"
    );
}

// ---------------------------------------------------------------------------
// F19 — migration 5 merges the duplicate note rows version 3 allowed. No production API makes a pair
// any more (`insert_note` mints one row per path and `note_ids` reads them all), so every fixture below
// builds one with raw SQL, on a schema that is otherwise current.
// ---------------------------------------------------------------------------

/// The byte key of `dup.md`, as the hex literal SQLite needs for a `BLOB` column (F13 §4: a TEXT bind
/// would fail the `typeof(rel_bytes) = 'blob'` check rather than quietly match).
const DUP_BYTES: &str = "X'6475702E6D64'";
/// The byte key of `third.md`, the note that links to the loser.
const THIRD_BYTES: &str = "X'74686972642E6D64'";
/// The byte keys of the two paths in [`seed_two_duplicate_groups_at_version_four`]. `a.md` sorts first as a
/// key while being planted second, which is what makes its position in the receipt a statement about ordering.
const A_MD_BYTES: &str = "X'612E6D64'";
/// The byte key of `b.md` — later as a key, earlier everywhere else.
const B_MD_BYTES: &str = "X'622E6D64'";
/// The byte key of `solo.md` — a path holding exactly one note row, used where a fixture must have **no pair**.
const SOLO_BYTES: &str = "X'736F6C6F2E6D64'";
/// A byte key with no exact display spelling: `a\xE4b.md`, where `\xE4` is not valid UTF-8 on its own. Its
/// lossy spelling — the one this program stores in a display column for such a name — is `a\u{FFFD}b.md`, and
/// that is the string [`seed_keyless_display_pair_at_version_four`]'s receipt has to produce.
const LOSSY_BYTES: &str = "X'61E4622E6D64'";
/// The lossy spelling of [`LOSSY_BYTES`], spelled by hand rather than computed, so the assertion that reads it
/// is an expectation and not a second call to the code under test.
const LOSSY_DISPLAY: &str = "a\u{FFFD}b.md";

/// What rewinding past **migration 12** has to undo: the item and note columns it added, and the index on one of them.
/// The index first, because SQLite refuses to drop a column an index still names.
const REWIND_MIGRATION_12: &str = "DROP INDEX items_anchor;      ALTER TABLE items DROP COLUMN anchor; ALTER TABLE items DROP COLUMN depth;      ALTER TABLE items DROP COLUMN parent_line;      ALTER TABLE notes DROP COLUMN date; ALTER TABLE notes DROP COLUMN date_source;";

/// Plant F19 §5's shape and leave the file claiming version four, so the next open runs migration 5:
/// one `rel_bytes` holding two note rows (ids 4 and 9 — the winner is 4 by `MIN(id)`, and the ids are
/// non-consecutive because that is what a legacy file looks like), derived rows hanging off **both**, and
/// an incoming edge from a third note to each of them.
///
/// Planted on a current schema rather than copied from a version-three script: migration 5 writes no DDL,
/// only row moves, so "version four plus a pair" is exactly the file that step meets in the wild, and
/// deleting its recorded `schema_version` row reproduces that without a third hand-copied schema to keep
/// in step (this file already carries two of those, which is one too many to grow).
/// What rewinding past **migration 11** has to undo, spelled once because five fixtures rewind and each one that forgets it
/// fails on `table notes_fts already exists` — the rule this file already follows for migrations 6, 7 and 9 (a rewind deletes
/// a version number, so it must also delete what the later entries created). Triggers first: they hang off `notes`, not off
/// the FTS table. FTS5's four shadow tables go with their parent, so naming only `notes_fts` is enough.
const REWIND_MIGRATION_11: &str =
    "DROP TRIGGER notes_fts_ai; DROP TRIGGER notes_fts_ad; DROP TRIGGER notes_fts_au; \
                                   DROP TABLE notes_fts;";

fn seed_duplicate_pair_at_version_four(path: &Path) {
    let db = Db::open(path).expect("test setup: create the current schema");
    db.0.execute_batch(
        &format!(
            "INSERT INTO files (rel_bytes, case_bytes, rel, case_key, abs, hash, size, mtime, state, last_seen)
             VALUES ({DUP_BYTES}, {DUP_BYTES}, 'dup.md', 'dup.md', '/ws/dup.md', 'h1', 5, 1, 'ok', 9),
                    ({THIRD_BYTES}, {THIRD_BYTES}, 'third.md', 'third.md', '/ws/third.md', 'h2', 5, 1, 'ok', 9);
             INSERT INTO notes (id, rel_bytes, rel, title, title_source, encoding, word_count, body) VALUES
                (4,  {DUP_BYTES}, 'dup.md', 'Dup first',  'filename', 'utf-8', 1, 'first'),
                (9,  {DUP_BYTES}, 'dup.md', 'Dup second', 'filename', 'utf-8', 1, 'second'),
                (12, {THIRD_BYTES}, 'third.md', 'Third',  'filename', 'utf-8', 1, 'third');
             INSERT INTO headings (note_id, level, text, line) VALUES
                (4, 1, 'First heading', 1), (9, 2, 'Second heading', 3), (12, 1, 'Third heading', 1);
             INSERT INTO tags (note_id, tag) VALUES (4, 'first-tag'), (9, 'second-tag');
             INSERT INTO items (note_id, text, line, state, marker) VALUES
                (4, 'first task', 2, 'open', '- [ ]'), (9, 'second task', 4, 'done', '- [x]');
             INSERT INTO links (src_note_id, dst_note_id, kind, target, line, origin) VALUES
                (4, 12, 'wiki', 'Third', 3, 'prose'),
                (9, 12, 'wiki', 'Third', 5, 'prose'),
                (12, 4, 'wiki', 'Dup first', 2, 'prose'),
                (12, 9, 'wiki', 'Dup second', 3, 'prose');"
        ),
    )
    .expect("test setup: plant two note rows on one key, their derived rows and the edges around them");
    // Rewind past migration 5 — and past the receipt its step wrote while this file was still empty. A
    //
    // The rewind deletes a version number, so it has to undo what every later entry **created** as well: the
    // `file_id` column (migration 6), migration 7's three tables and migration 9's `model_files`. Leave those
    // standing and the next open
    // re-applies migration 7 onto a schema that already has them — `table models already exists`, and an upgrade
    // path nobody tested. Child table first, which matters once rows exist (with empty tables either order works) — with rows present an implicit DELETE would be
    // refused by `embeddings`' two foreign keys; here the tables are still empty, so it is defence, not necessity.
    // genuine version-four file has no `note_merges` row at all, and leaving a `merged=0` one behind would
    // let that step take its upsert's update arm instead of recording itself, which is the difference
    // between "never checked" and "checked and found none" (F21 §2).
    db.0.execute_batch(&format!(
        "DELETE FROM meta WHERE key = '{NOTE_MERGE_KEY}';
         DELETE FROM schema_version WHERE version > 4;
         ALTER TABLE files DROP COLUMN file_id;
         DROP TABLE embeddings;
         DROP TABLE chunks;
         DROP TABLE media_embeddings; DROP TABLE media_path; DROP TABLE media;
         DROP TABLE model_files;
         DROP TABLE models;
         {REWIND_MIGRATION_12} {REWIND_MIGRATION_11}"
    ))
    .expect("test setup: rewind the file to version four");
    assert_eq!(
        scalar::<i64>(&db, "SELECT MAX(version) FROM schema_version"),
        4,
        "test setup: migration 5 has not run here"
    );
    // The population itself, asserted rather than remembered (F24 §3).
    assert_planted_pair(&db.0);
}

/// Plant the population real legacy workspaces actually arrive with — **version three**, holding two `notes`
/// rows for one `rel`, which was legal there because `notes.rel` carried no `UNIQUE` (F13 §7) — and leave the
/// file claiming version three so the next open runs migration 4 *and* migration 5 in one pass.
///
/// [`seed_duplicate_pair_at_version_four`] cannot stand in for this. It plants its pair on a schema migration 4
/// has already rebuilt, so nothing in it says that migration 4's `CAST(rel AS BLOB)` copy is what folds the two
/// rows onto one `rel_bytes`, nor that migration 5 then merges them in the same open. That order is
/// load-bearing rather than incidental: run the merge first and the pair is copied afterwards, into a file
/// already recorded as merged, with nothing left to heal it — which is how a reordered [`MIGRATIONS`] list
/// would lose somebody's note rows.
fn seed_duplicate_notes_at_version_three(path: &Path) {
    let conn = rusqlite::Connection::open(path).expect("test setup: open the old file");
    conn.execute_batch(VERSION_THREE)
        .expect("test setup: version-three schema");
    conn.execute_batch(
        "-- One `files` row per path (version three keyed those by `rel TEXT PRIMARY KEY`) and two note rows
         -- for `dup.md`, ids non-consecutive because that is what a legacy file looks like. Winner 4, loser 9.
         INSERT INTO files (rowid, rel, case_key, abs, hash, size, mtime, state, last_seen) VALUES
            (2, 'dup.md', 'dup.md', '/ws/dup.md', 'h1', 5, 1, 'ok', 9),
            (7, 'third.md', 'third.md', '/ws/third.md', 'h2', 5, 1, 'ok', 9);
         INSERT INTO notes (id, rel, title, title_source, encoding, word_count, body) VALUES
            (4, 'dup.md', 'Dup first',  'filename', 'utf-8', 1, 'first'),
            (9, 'dup.md', 'Dup second', 'filename', 'utf-8', 1, 'second'),
            (12, 'third.md', 'Third',   'filename', 'utf-8', 1, 'third');
         -- Derived rows on both halves of the pair, so 'the winner kept its corpus' is an assertion rather
         -- than a hope: one edge into each of them from the third note, and one edge **out of the loser** (9 ->
         -- 12), which mirrors the version-four fixture and is what makes the merge's outgoing-edge delete visible
         -- here too. Without that row the loop asking `links WHERE src_note_id = 9` can never fail.
         INSERT INTO headings (note_id, level, text, line) VALUES
            (4, 1, 'First heading', 1), (9, 2, 'Second heading', 3), (12, 1, 'Third heading', 1);
         INSERT INTO tags (note_id, tag) VALUES (4, 'first-tag'), (9, 'second-tag');
         INSERT INTO items (note_id, text, line, state, marker) VALUES
            (4, 'first task', 2, 'open', '- [ ]'), (9, 'second task', 4, 'done', '- [x]');
         INSERT INTO links (src_note_id, dst_note_id, kind, target, line, origin) VALUES
            (12, 4, 'wiki', 'Dup first', 2, 'prose'),
            (12, 9, 'wiki', 'Dup second', 3, 'prose'),
            (9, 12, 'wiki', 'Third', 5, 'prose');",
    )
    .expect("test setup: plant a version-three pair on one path");
    assert_eq!(
        conn.query_row("SELECT MAX(version) FROM schema_version", [], |row| row
            .get::<_, i64>(0))
            .expect("test setup: read the fixture's version"),
        3,
        "test setup: migrations 4 and 5 both have to run on the open below"
    );
    assert_planted_pair(&conn);
}

/// Plant a database holding **more than one** duplicate group and leave it claiming version four: `b.md` with
/// two note rows (ids 3 and 5) and `a.md` with **three** (ids 7, 9 and 11).
///
/// The shape is chosen so the receipt's two degrees of freedom cannot both be satisfied by an accident:
///
/// - **the count is rows folded, not paths** — three losers across two keys, so `merged` has to read 3 while
///   `paths` names 2. A group of three is the only way to tell those apart, and every other fixture here holds
///   exactly one pair, where both numbers would be 1;
/// - **the names are not in arrival order and not in winner-id order** — `b.md` is planted first and carries the
///   *lower* ids, so a receipt built from either of those reads `b.md,a.md`. That is all this fixture excludes: it
///   does **not** pin the explicit `ORDER BY rel_bytes` in [`duplicate_groups`], because `GROUP BY` over that
///   indexed column already yields ascending key order and deleting the clause keeps every test green (run, then
///   restored). The clause is the statement of intent — one database, one receipt, whatever the planner chooses —
///   and it stays for that reason, not because anything here would notice.
fn seed_two_duplicate_groups_at_version_four(path: &Path) {
    let db = Db::open(path).expect("test setup: create the current schema");
    db.0.execute_batch(
        &format!(
            "INSERT INTO files (rel_bytes, case_bytes, rel, case_key, abs, hash, size, mtime, state, last_seen)
             VALUES ({B_MD_BYTES}, {B_MD_BYTES}, 'b.md', 'b.md', '/ws/b.md', 'h1', 5, 1, 'ok', 9),
                    ({A_MD_BYTES}, {A_MD_BYTES}, 'a.md', 'a.md', '/ws/a.md', 'h2', 5, 1, 'ok', 9);
             -- `b.md` first, and on the lower ids: see [`seed_two_duplicate_groups_at_version_four`]'s second
             -- bullet — the receipt must not be able to come out in this order.
             INSERT INTO notes (id, rel_bytes, rel, title, title_source, encoding, word_count, body) VALUES
                (3,  {B_MD_BYTES}, 'b.md', 'B first',  'filename', 'utf-8', 1, 'b1'),
                (5,  {B_MD_BYTES}, 'b.md', 'B second', 'filename', 'utf-8', 1, 'b2'),
                (7,  {A_MD_BYTES}, 'a.md', 'A first',  'filename', 'utf-8', 1, 'a1'),
                (9,  {A_MD_BYTES}, 'a.md', 'A second', 'filename', 'utf-8', 1, 'a2'),
                (11, {A_MD_BYTES}, 'a.md', 'A third',  'filename', 'utf-8', 1, 'a3');"
        ),
    )
    .expect("test setup: plant two duplicate groups, one of them a triple");
    // Undo everything migrations 5+ wrote, migration 7's tables included — see
    // [`seed_duplicate_pair_at_version_four`] for why the drops are child-first.
    db.0.execute_batch(&format!(
        "DELETE FROM meta WHERE key = '{NOTE_MERGE_KEY}';
         DELETE FROM schema_version WHERE version > 4;
         ALTER TABLE files DROP COLUMN file_id;
         DROP TABLE embeddings;
         DROP TABLE chunks;
         DROP TABLE media_embeddings; DROP TABLE media_path; DROP TABLE media;
         DROP TABLE model_files;
         DROP TABLE models;
         {REWIND_MIGRATION_12} {REWIND_MIGRATION_11}"
    ))
    .expect("test setup: rewind the file to version four");
}

/// Plant **nine** duplicate groups — nine paths, two note rows each — and leave the file claiming version four.
///
/// One degree of freedom more than [`seed_two_duplicate_groups_at_version_four`] exercises: the receipt names at
/// most `MERGE_NAME_CAP` (eight) spellings, and no other fixture here holds enough groups for that list to be
/// truncated — so the cap could be changed to any number today and nothing would notice. The keys are planted `g9.md` first and `g1.md` last, so a receipt assembled from arrival order would
/// have to name `g9.md` — the one path this fixture expects truncated away.
fn seed_nine_duplicate_groups_at_version_four(path: &Path) {
    let db = Db::open(path).expect("test setup: create the current schema");
    let mut file_rows = String::new();
    let mut note_rows = String::new();
    for index in (1..=9).rev() {
        let rel = format!("g{index}.md");
        let hex = rel
            .bytes()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        file_rows.push_str(&format!(
            "(x'{hex}', x'{hex}', '{rel}', '{rel}', '/ws/{rel}', 'h{index}', 5, 1, 'ok', 9),"
        ));
        note_rows.push_str(&format!(
            "({}, x'{hex}', '{rel}', 'first',  'filename', 'utf-8', 1, 'a'),\
             ({}, x'{hex}', '{rel}', 'second', 'filename', 'utf-8', 1, 'b'),",
            index * 10,
            index * 10 + 1
        ));
    }
    file_rows.pop(); // the trailing comma of the last VALUES row
    note_rows.pop();
    db.0.execute_batch(&format!(
        "INSERT INTO files (rel_bytes, case_bytes, rel, case_key, abs, hash, size, mtime, state, last_seen)
         VALUES {file_rows};
         INSERT INTO notes (id, rel_bytes, rel, title, title_source, encoding, word_count, body)
         VALUES {note_rows};"
    ))
    .expect("test setup: plant nine duplicate groups");
    // Migration 7's tables go too, child first: [`seed_duplicate_pair_at_version_four`] says why.
    db.0.execute_batch(&format!(
        "DELETE FROM meta WHERE key = '{NOTE_MERGE_KEY}';
         DELETE FROM schema_version WHERE version > 4;
         ALTER TABLE files DROP COLUMN file_id;
         DROP TABLE embeddings;
         DROP TABLE chunks;
         DROP TABLE media_embeddings; DROP TABLE media_path; DROP TABLE media;
         DROP TABLE model_files;
         DROP TABLE models;
         {REWIND_MIGRATION_12} {REWIND_MIGRATION_11}"
    ))
    .expect("test setup: rewind the file to version four");
}

/// Plant a duplicate pair whose survivor carries **no display text at all** and leave the file claiming
/// version four: two note rows on one byte key that is not valid UTF-8, both with `rel` NULL.
///
/// `notes.rel` is nullable (F13 §4), so this half of F19's receipt shape *is* plantable — unlike a row with a
/// NULL `rel_bytes`, which migration 4 forbids: the rebuilt column carries
/// `CHECK (typeof(rel_bytes) = 'blob')` and `typeof(NULL)` is `'null'`, so no writer — this program or a tool
/// holding nothing but SQL — can leave a note row keyless. The pair here is the reachable case: the key names
/// the path, only the human-readable spelling is missing.
fn seed_keyless_display_pair_at_version_four(path: &Path) {
    let db = Db::open(path).expect("test setup: create the current schema");
    db.0.execute_batch(
        &format!(
            "INSERT INTO files (rel_bytes, case_bytes, rel, case_key, abs, hash, size, mtime, state, last_seen)
             VALUES ({LOSSY_BYTES}, {LOSSY_BYTES}, '{LOSSY_DISPLAY}', '{LOSSY_DISPLAY}',
                     '/ws/{LOSSY_DISPLAY}', 'h1', 5, 1, 'ok', 9);
             -- Both rows lack `rel`, so the fallback is reached whichever of them survives; ids are 6 and 8
             -- because which row is the winner must not decide whether the receipt can name the path at all.
             INSERT INTO notes (id, rel_bytes, rel, title, title_source, encoding, word_count, body) VALUES
                (6, {LOSSY_BYTES}, NULL, 'first',  'filename', 'utf-8', 1, 'one'),
                (8, {LOSSY_BYTES}, NULL, 'second', 'filename', 'utf-8', 1, 'two');"
        ),
    )
    .expect("test setup: plant a keyless-display pair on one byte key");
    // Migration 7's tables go too, child first: [`seed_duplicate_pair_at_version_four`] says why.
    db.0.execute_batch(&format!(
        "DELETE FROM meta WHERE key = '{NOTE_MERGE_KEY}';
         DELETE FROM schema_version WHERE version > 4;
         ALTER TABLE files DROP COLUMN file_id;
         DROP TABLE embeddings;
         DROP TABLE chunks;
         DROP TABLE media_embeddings; DROP TABLE media_path; DROP TABLE media;
         DROP TABLE model_files;
         DROP TABLE models;
         {REWIND_MIGRATION_12} {REWIND_MIGRATION_11}"
    ))
    .expect("test setup: rewind the file to version four");
}

/// The [`NOTE_MERGE_KEY`] receipt as the file holds it.
fn merge_receipt_of(db: &Db) -> String {
    scalar(
        db,
        &format!("SELECT value FROM meta WHERE key = '{NOTE_MERGE_KEY}'"),
    )
}

/// A workspace holding `dup.md` and `third.md` over a database [`seed_duplicate_pair_at_version_four`]
/// planted — the shape one `np scan` run therefore repairs as it opens.
fn merged_pair_workspace(tmp: &TempDir) -> (PathBuf, Config) {
    let root = tmp.path().join("ws");
    fs::create_dir_all(&root).expect("test setup: workspace directory");
    fs::write(root.join("dup.md"), "# Dup\n").expect("test setup: write dup.md");
    fs::write(root.join("third.md"), "# Third\n").expect("test setup: write third.md");
    let cfg = Config {
        data_dir: tmp.path().join("data"),
        ..Config::default()
    };
    seed_duplicate_pair_at_version_four(&cfg.workspace_db(&root));
    (root, cfg)
}

/// The four shapes the loser of a merge owned, named so a failure says **which** shape still has rows rather than
/// reporting one bare zero. `merged_pair_facts` measures them in this order.
const LOSER_HEADINGS: &str = "SELECT COUNT(*) FROM headings WHERE note_id = 9";
const LOSER_TAGS: &str = "SELECT COUNT(*) FROM tags WHERE note_id = 9";
const LOSER_ITEMS: &str = "SELECT COUNT(*) FROM items WHERE note_id = 9";
const LOSER_OUTGOING_LINKS: &str = "SELECT COUNT(*) FROM links WHERE src_note_id = 9";
const LOSER_SHAPES: [&str; 4] = [
    LOSER_HEADINGS,
    LOSER_TAGS,
    LOSER_ITEMS,
    LOSER_OUTGOING_LINKS,
];

/// The three shapes the **winner** owns, named for the same reason and shared with [`assert_planted_pair`] so the
/// premise and the verdict cannot drift apart by editing one literal and not the other.
const WINNER_HEADINGS: &str = "SELECT text FROM headings WHERE note_id = 4";
const WINNER_TAGS: &str = "SELECT tag FROM tags WHERE note_id = 4";
const WINNER_ITEMS: &str = "SELECT COUNT(*) FROM items WHERE note_id = 4";

/// The same two shapes **counted** rather than read, for [`assert_planted_pair`]: a premise asks "did the fixture plant
/// one", a verdict asks "which text survived". One query cannot serve both — a `COUNT(*)` does not belong in the
/// fixture's expected heading list.
const WINNER_HEADING_ROWS: &str = "SELECT COUNT(*) FROM headings WHERE note_id = 4";
const WINNER_TAG_ROWS: &str = "SELECT COUNT(*) FROM tags WHERE note_id = 4";

/// [`LOSER_SHAPES`] without the outgoing-edge query: the derived rows a planted loser has to own for the merge's
/// residue zeros to mean anything.
const LOSER_DERIVED: [&str; 3] = [LOSER_HEADINGS, LOSER_TAGS, LOSER_ITEMS];

/// What a merged pair leaves on disk, **measured once** so the two fixtures that plant this shape ask the same
/// questions the same way (F24 §3). The struct holds no verdicts: every field is a reading, and each fixture compares it
/// with its own message, because "the survivor is `MIN(id)`, not a silent pick" and "the merge ran on the pair migration 4
/// had just copied" are different claims about the same number. Folding them into one shared assertion — or into a
/// `check_merged_pair(db, is_v3: bool)` — is what this design note rejects, and why the fixtures stay separate functions.
struct MergedPairFacts {
    survivor_ids: Vec<String>,
    winner_headings: Vec<String>,
    winner_tags: Vec<String>,
    winner_items: i64,
    /// One entry per shape in [`LOSER_SHAPES`], as (the query that measured it, rows left).
    loser_residue: Vec<(&'static str, i64)>,
    /// `COALESCE`d so a nulled edge reads `"NULL"` here instead of vanishing from the comparison.
    incoming_edge_target: String,
    receipt: String,
}

fn merged_pair_facts(db: &Db) -> MergedPairFacts {
    MergedPairFacts {
        survivor_ids: names(
            db,
            &format!(
                "SELECT CAST(id AS TEXT) FROM notes WHERE rel_bytes = {DUP_BYTES} ORDER BY id"
            ),
        ),
        winner_headings: names(db, WINNER_HEADINGS),
        winner_tags: names(db, WINNER_TAGS),
        winner_items: scalar(db, WINNER_ITEMS),
        loser_residue: LOSER_SHAPES
            .iter()
            .map(|sql| (*sql, scalar::<i64>(db, sql)))
            .collect(),
        incoming_edge_target: scalar::<String>(
            db,
            "SELECT COALESCE(CAST(dst_note_id AS TEXT), 'NULL') FROM links
              WHERE src_note_id = 12 AND target = 'Dup second'",
        ),
        receipt: merge_receipt_of(db),
    }
}

/// Prove the pair is really planted before anything merges it. Version three and version four seeders both end here,
/// and the queries stay inside what **both** schemas have — `notes.rel`, never `rel_bytes`, which version three does not
/// own (`db.rs`'s `VERSION_THREE`). This is the half of F24 the backlog's incident was about: the recorded hole was an
/// unasserted precondition, and both seeders plant the loser's outgoing edge today only because someone remembered to.
/// Delete that one `INSERT` from either fixture and this fails at the edit; before it, the merge assertions went on
/// reading as coverage while asking a question the data could not answer.
fn assert_planted_pair(conn: &rusqlite::Connection) {
    let count = |sql: &str| -> i64 {
        conn.query_row(sql, [], |row| row.get::<_, i64>(0))
            .unwrap_or_else(|e| panic!("test setup: {sql} — {e}"))
    };
    assert_eq!(
        count("SELECT COUNT(*) FROM notes WHERE rel = 'dup.md'"),
        2,
        "test setup: two note rows on one path is the population migration 5 exists to fold"
    );
    let ids: Vec<String> = conn
        .prepare("SELECT CAST(id AS TEXT) FROM notes WHERE rel = 'dup.md' ORDER BY id")
        .expect("test setup: read the planted ids")
        .query_map([], |row| row.get::<_, String>(0))
        .expect("test setup: iterate the planted ids")
        .map(|row| row.expect("test setup: one planted id"))
        .collect();
    assert_eq!(
        ids,
        ["4".to_string(), "9".to_string()],
        "test setup: winner 4 and loser 9, so `MIN(id)` has a rule to follow rather than a coincidence to match"
    );
    assert_eq!(
        count(LOSER_OUTGOING_LINKS),
        1,
        "test setup: the loser owns an outgoing edge — without this row the merge's outgoing-edge delete is \
         unobservable and every assertion about it is a tautology"
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM links WHERE src_note_id = 12 AND dst_note_id = 9"),
        1,
        "test setup: another note points **at** the loser, which is what makes re-pointing rather than nulling a claim"
    );
    // Both halves of the pair have to own derived rows, asserted **per shape**. A summed total would let one
    // fixture lose its winner heading and gain a loser item and still read as three; and skipping the loser's
    // side entirely — which is what this used to do — leaves three of the four residue zeros that both fixtures
    // assert satisfiable by a pair that was never planted. Same class as the hole in §2, one row away.
    let winner_corpus: Vec<(&str, i64)> = [WINNER_HEADING_ROWS, WINNER_TAG_ROWS, WINNER_ITEMS]
        .iter()
        .map(|sql| (*sql, count(sql)))
        .collect();
    assert_eq!(
        winner_corpus,
        [
            (WINNER_HEADING_ROWS, 1),
            (WINNER_TAG_ROWS, 1),
            (WINNER_ITEMS, 1),
        ],
        "test setup: the winner owns one heading, one tag and one item, so 'the survivor kept its corpus' is a \
         comparison and not a hope"
    );
    let loser_corpus: Vec<(&str, i64)> =
        LOSER_DERIVED.iter().map(|sql| (*sql, count(sql))).collect();
    assert_eq!(
        loser_corpus,
        [
            (LOSER_HEADINGS, 1),
            (LOSER_TAGS, 1),
            (LOSER_ITEMS, 1),
        ],
        "test setup: the loser owns derived rows of its own — plant none and the merge's four residue zeros become \
         a description of an empty fixture"
    );
}

#[test]
fn merging_a_duplicate_pair_keeps_the_oldest_id_and_moves_every_incoming_edge() {
    // F19 §4.2: row identity survives and link resolution survives, both asserted against the rows rather
    // than inferred from a report count.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");
    seed_duplicate_pair_at_version_four(&path);

    let db = Db::open(&path).expect("the open runs migration 5");

    let facts = merged_pair_facts(&db);

    // One row remains, and it is the oldest: `MIN(id)`, the one derived rows already hang off.
    assert_eq!(
        facts.survivor_ids,
        ["4".to_string()],
        "the survivor is MIN(id), not a silent pick or the newest row"
    );

    // The loser's derived rows are gone, and only the loser's — one entry per shape rather than one summed zero, so a
    // merge that deleted the *winner*'s children cannot hide behind arithmetic.
    assert_eq!(
        facts.loser_residue,
        [
            (LOSER_HEADINGS, 0),
            (LOSER_TAGS, 0),
            (LOSER_ITEMS, 0),
            (LOSER_OUTGOING_LINKS, 0),
        ],
        "every shape the loser owned, each named by the query that measured it"
    );
    assert_eq!(
        facts.winner_headings,
        ["First heading".to_string()],
        "the winner keeps the rows that were already hanging off it"
    );
    assert_eq!(
        facts.winner_tags,
        ["first-tag".to_string()],
        "and its tags, which is what a `MAX(id)` survivor would lose"
    );
    assert_eq!(facts.winner_items, 1);

    // The edge that mattered: another note's prose pointed at the loser. Its target still exists, under
    // the winner's id, so it is re-pointed — never nulled (F19 §2).
    assert_eq!(
        facts.incoming_edge_target, "4",
        "the incoming edge names the winner; a NULL here is a resolved link lost permanently"
    );

    // Two claims this fixture alone makes: nothing still points at the id that is gone, and the edge count says the
    // loser's *outgoing* edge is the only one that disappeared (four went in).
    assert_eq!(
        scalar::<i64>(
            &db,
            "SELECT COUNT(*) FROM links WHERE dst_note_id IS NOT NULL AND dst_note_id = 9"
        ),
        0,
        "no edge still claims a row that is gone"
    );
    assert_eq!(
        scalar::<i64>(&db, "SELECT COUNT(*) FROM links"),
        3,
        "only the loser's own outgoing edge disappeared"
    );

    // The receipt, read under the constant it is written under so a renamed key fails here.
    assert_eq!(facts.receipt, "merged=1;paths=dup.md");
}

#[test]
fn the_receipt_counts_folded_rows_across_groups_and_names_paths_in_key_order() {
    // The receipt shape at more than its smallest point. Every other merge fixture holds one pair, where
    // `merged` and the name list are both a single 1 and cannot be told apart; here three rows fold out of two
    // keys, and the keys are planted in the opposite order to the one the receipt has to print.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");
    seed_two_duplicate_groups_at_version_four(&path);

    let db = Db::open(&path).expect("the open runs migration 5 over both groups");

    assert_eq!(
        merge_receipt_of(&db),
        "merged=3;paths=a.md,b.md",
        "three rows folded, two paths named, names in byte-key order — not arrival order"
    );

    // The receipt's arithmetic checked against the rows it describes: one survivor per key, each the oldest on
    // that key, and nothing else left behind.
    assert_eq!(
        names(
            &db,
            &format!(
                "SELECT CAST(id AS TEXT) FROM notes WHERE rel_bytes = {A_MD_BYTES} ORDER BY id"
            )
        ),
        ["7".to_string()],
        "the triple left its MIN(id) standing"
    );
    assert_eq!(
        names(
            &db,
            &format!(
                "SELECT CAST(id AS TEXT) FROM notes WHERE rel_bytes = {B_MD_BYTES} ORDER BY id"
            )
        ),
        ["3".to_string()],
        "and the pair left its own"
    );
    assert_eq!(
        scalar::<i64>(&db, "SELECT COUNT(*) FROM notes"),
        2,
        "five rows in, two out: `merged=3` is the difference, not a path count"
    );
}

#[test]
fn the_receipt_names_eight_paths_and_counts_every_fold_beyond_them() {
    // The cap, which every other fixture leaves unexercised because none of them holds eight names: nine keys
    // fold nine rows, and the receipt has to carry `merged=9` beside a name list that stops at eight. That split
    // is the product (`merge_receipt`'s own rule, inherited from F22's loss record): the count is the fact and
    // the names are only where to look, so truncation must never shave the number — and `merge_total`, which the
    // report field and the stderr echo both parse out of this same string, would then be reading a lie.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");
    seed_nine_duplicate_groups_at_version_four(&path);

    let db = Db::open(&path).expect("the open runs migration 5 over nine groups");

    assert_eq!(
        merge_receipt_of(&db),
        "merged=9;paths=g1.md,g2.md,g3.md,g4.md,g5.md,g6.md,g7.md,g8.md",
        "nine rows folded, eight names in key order — `g9.md` is the path the cap drops"
    );

    // The unnamed ninth path was merged all the same: a name list that stops short must not be read as work that
    // did not happen, and its survivor is still `MIN(id)` like every other group's.
    assert_eq!(
        names(
            &db,
            "SELECT CAST(id AS TEXT) FROM notes WHERE rel = 'g9.md' ORDER BY id"
        ),
        ["90".to_string()],
        "the path the receipt does not name still kept its oldest row"
    );
    assert_eq!(
        scalar::<i64>(&db, "SELECT COUNT(*) FROM notes"),
        9,
        "eighteen rows in, nine out: `merged=9` counts folds, not names"
    );
}

#[test]
fn a_merged_pair_with_no_display_text_is_named_by_the_lossy_spelling_of_its_key() {
    // `survivor_display`'s fallback, the half of F19's receipt that is reachable: `notes.rel` is nullable, so a
    // merged path can arrive with no display text of its own. An empty name here is a merge that folded rows
    // nobody can point at — `merged=1;paths=` reads as one unnamed path, and the count would be the only fact
    // left. The expected spelling is written out (`LOSSY_DISPLAY`), not derived from the key.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");
    seed_keyless_display_pair_at_version_four(&path);

    let db = Db::open(&path).expect("the open runs migration 5");

    // The precondition, so the fallback below cannot be credited to a stored `rel` that was there all along.
    assert_eq!(
        scalar::<String>(
            &db,
            "SELECT COALESCE(rel, '<none>') FROM notes WHERE id = 6"
        ),
        "<none>",
        "test setup: the survivor has no display text of its own"
    );

    assert_eq!(
        merge_receipt_of(&db),
        format!("merged=1;paths={LOSSY_DISPLAY}"),
        "the byte key's lossy spelling names the path when the row cannot"
    );

    // And the fallback changes only the name: the fold itself still keeps `MIN(id)` and drops the other row.
    assert_eq!(
        names(
            &db,
            &format!(
                "SELECT CAST(id AS TEXT) FROM notes WHERE rel_bytes = {LOSSY_BYTES} ORDER BY id"
            )
        ),
        ["6".to_string()],
        "the unnamed survivor is still the oldest row on the key"
    );
}

#[test]
fn a_version_three_file_jumps_four_to_five_in_one_open_and_its_pair_merges() {
    // The jump real legacy workspaces make. Every other F19 fixture plants its pair on a finished schema and
    // rewinds one version row, so none of them says that migration 4's copy is what puts two rows on one
    // `rel_bytes` **and** migration 5 folds them, in the same open (see
    // [`seed_duplicate_notes_at_version_three`]). Reorder those two steps and this test is what fails: the pair
    // arrives after the merge has run, into a file already recorded as merged, and nothing heals it.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");
    seed_duplicate_notes_at_version_three(&path);

    let db = Db::open(&path).expect("one open runs migration 4 and then migration 5");

    // Both steps landed: the file is current, and the pair sits on one byte key — which is migration 4's doing
    // (`CAST(rel AS BLOB)` per row), and the precondition migration 5 merges on. Current means **the whole
    // list**, so this reads `MIGRATIONS` rather than a literal: when step 6 arrived, the assertion that used to
    // say `5` here was the fixture quietly going stale on the day a column was added — the point of an upgrade
    // test is that the open runs *everything*, whatever "everything" is this release.
    assert_eq!(
        scalar::<i64>(&db, "SELECT MAX(version) FROM schema_version"),
        crate::MIGRATIONS.len() as i64,
        "one open ran every step, not just the two this fixture was written for"
    );
    assert_eq!(
        scalar::<String>(&db, "SELECT hex(rel_bytes) FROM files WHERE rel = 'dup.md'"),
        "6475702E6D64",
        "migration 4 keyed the path, and both note rows copied onto that one key"
    );

    let facts = merged_pair_facts(&db);

    // One row remains at the lower id: `MIN(id)`, the row migration 4 carried across untouched.
    assert_eq!(
        facts.survivor_ids,
        ["4".to_string()],
        "the merge ran on the pair migration 4 had just copied, keeping the oldest row"
    );

    // The winner's derived rows survived both steps — its heading, tag and item are the ones the fixture wrote
    // — and the loser's are gone rather than orphaned into the rebuilt tables.
    assert_eq!(facts.winner_headings, ["First heading".to_string()]);
    assert_eq!(facts.winner_tags, ["first-tag".to_string()]);
    assert_eq!(facts.winner_items, 1);
    assert_eq!(
        facts.loser_residue,
        [
            (LOSER_HEADINGS, 0),
            (LOSER_TAGS, 0),
            (LOSER_ITEMS, 0),
            (LOSER_OUTGOING_LINKS, 0),
        ],
        "the loser left nothing behind across a schema rebuild **and** a merge"
    );

    // And the third note's edge into the loser came through both steps and names the winner — a NULL here is a
    // resolved link lost permanently (F19 §2), and one naming 9 is an id that no longer exists.
    assert_eq!(
        facts.incoming_edge_target, "4",
        "the edge crossed the rebuild and the merge together"
    );

    assert_eq!(facts.receipt, "merged=1;paths=dup.md");
}

#[test]
fn the_scan_that_merges_reports_the_string_it_stored() {
    // The report field and `meta` are one value, not two recomputations of it (F21 §3's rule, applied to
    // F19's deletion): whatever a person is told, they can compare against the record.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let (root, cfg) = merged_pair_workspace(&tmp);

    let report = scan(&root, &cfg).expect("a legacy pair must not fail the scan");

    let stored = merge_receipt_of(&Db::open(&cfg.workspace_db(&root)).expect("reopen"));
    assert_eq!(stored, "merged=1;paths=dup.md");
    assert_eq!(
        report.merged_notes.as_deref(),
        Some(stored.as_str()),
        "{report:?}"
    );
    // And the pair is gone by the time the report is written, so nothing about `dup.md` was refused.
    assert!(report.skipped.is_empty(), "{report:?}");

    let db = Db::open(&cfg.workspace_db(&root)).expect("reopen");
    assert_eq!(
        scalar::<i64>(&db, "SELECT COUNT(*) FROM notes WHERE rel = 'dup.md'"),
        1,
        "one row per path once the merge has run"
    );
}

#[test]
fn a_second_open_announces_the_merge_nowhere_and_keeps_the_receipt() {
    // F21's once-per-process rule, so this cannot become a permanent one-line warning: the announcement is
    // this open's memory, while `meta` stays the record — and clearing it would make the line load-bearing.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");
    seed_duplicate_pair_at_version_four(&path);

    let first = Db::open(&path).expect("the first open merges");
    assert_eq!(first.merged_notes(), Some("merged=1;paths=dup.md"));
    drop(first);

    let second = Db::open(&path).expect("the second open runs nothing new");
    assert_eq!(
        second.merged_notes(),
        None,
        "a merge announced on every open is a warning nobody can act on"
    );
    assert_eq!(merge_receipt_of(&second), "merged=1;paths=dup.md");
}

#[test]
fn a_merge_that_cannot_record_its_receipt_leaves_both_note_rows() {
    // F19 §4.1, pinned the way F21 §4.2 pins migration 3: refuse the `meta` write and ask whether any row
    // went. Statement order would let a refactor move the receipt past the deletes' commit, or soften its
    // failure into a warning, and keep every other test green.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");
    seed_duplicate_pair_at_version_four(&path);
    {
        let conn = rusqlite::Connection::open(&path).expect("test setup: reopen the fixture");
        // Nothing has claimed `NOTE_MERGE_KEY` yet, so this is an ordinary `INSERT` and the trigger fires
        // — while migration 5's selects, re-points and deletes all still run.
        conn.execute_batch(
            "CREATE TRIGGER refuse_merge_receipt BEFORE INSERT ON meta
             BEGIN SELECT RAISE(ABORT, 'no merge receipt here'); END;",
        )
        .expect("test setup: refuse writes to `meta`");
    }

    let err = Db::open(&path).expect_err("a merge that cannot record its receipt must not commit");
    // Reaching this line is half the assertion: an error, not a panic.
    assert!(
        matches!(
            &err,
            DbError::Sqlite(rusqlite::Error::SqliteFailure(fault, _))
                if fault.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER
        ),
        "expected the receipt write itself to be refused, got {err}"
    );
    assert!(
        err.to_string().contains("no merge receipt here"),
        "the error has to name the refusal: {err}"
    );

    // Read through a plain connection: `Db::open` still refuses this file.
    let conn = rusqlite::Connection::open(&path).expect("the refused file is still readable");
    let one = |sql: &str| -> i64 {
        conn.query_row(sql, [], |row| row.get(0))
            .expect("fixture query reads a number")
    };
    assert_eq!(
        one("SELECT COUNT(*) FROM notes WHERE hex(rel_bytes) = '6475702E6D64'"),
        2,
        "both note rows survived a merge whose receipt was refused"
    );
    assert_eq!(
        one("SELECT COUNT(*) FROM headings WHERE note_id = 9"),
        1,
        "the loser's derived rows are still there: nothing was deleted unannounced"
    );
    assert_eq!(
        one("SELECT dst_note_id FROM links WHERE src_note_id = 12 AND target = 'Dup second'"),
        9,
        "and the incoming edge still names the row it was written against"
    );
    assert_eq!(
        one(&format!(
            "SELECT COUNT(*) FROM meta WHERE key = '{NOTE_MERGE_KEY}'"
        )),
        0,
        "a refused receipt wrote nothing"
    );
    assert_eq!(
        one("SELECT MAX(version) FROM schema_version"),
        4,
        "the step recorded nothing, so a later run can retry the merge"
    );
}

#[test]
fn a_database_with_nothing_to_merge_records_that_the_check_ran() {
    // `merged=0` is the record that migration 5 looked (F21 §2's lesson), while the report field reports
    // work done and therefore stays `None` — so "this file was never checked" and "nothing was found" stay
    // tellable apart from either channel alone.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let root = tmp.path().join("ws");
    fs::create_dir_all(&root).expect("test setup: workspace directory");
    fs::write(root.join("a.md"), "# A\n").expect("test setup: write a note");
    let cfg = Config {
        data_dir: tmp.path().join("data"),
        ..Config::default()
    };

    let report = scan(&root, &cfg).expect("a clean workspace scans");

    let db = Db::open(&cfg.workspace_db(&root)).expect("reopen");
    assert_eq!(merge_receipt_of(&db), "merged=0;paths=");
    assert!(
        report.merged_notes.is_none(),
        "`merged=0` states no work done: {report:?}"
    );
}

#[test]
fn the_merge_gate_refuses_a_child_row_whose_note_is_gone() {
    // Migration 5's `PRAGMA foreign_key_check`, seen from the only side that can reach it. Its deletes are
    // explicit rather than cascading — enforcement is off inside a code step (see `merge_duplicate_notes`) —
    // so this pragma is what turns "one of those deletes was softened" into a refused open instead of a
    // committed orphan idling until the next `INSERT` re-adopts its id. No later scan re-checks those keys.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");
    seed_duplicate_pair_at_version_four(&path);
    {
        let conn = rusqlite::Connection::open(&path).expect("test setup: reopen the fixture");
        // Enforcement off to plant this at all, exactly as in
        // `the_byte_key_gate_refuses_a_note_whose_file_row_is_gone`: only a writer outside this program leaves
        // a child row whose note is gone. The rowid is named so the error below can be pinned to *this* row.
        conn.execute_batch("PRAGMA foreign_keys = OFF;")
            .expect("test setup: relax keys for the fixture");
        conn.execute(
            "INSERT INTO headings (rowid, note_id, level, text, line)
             VALUES (777, 999, 1, 'Dangling', 2)",
            [],
        )
        .expect("test setup: a heading row whose note never existed");
        assert_eq!(
            conn.query_row("SELECT MAX(version) FROM schema_version", [], |row| row
                .get::<_, i64>(0))
                .expect("fixture query reads a number"),
            4,
            "test setup: only migration 5 can run on the open below, so the refusal cannot belong to an earlier step"
        );
    }

    let err = Db::open(&path).expect_err("a child row outside its parent has to refuse the merge");
    assert!(
        matches!(
            &err,
            DbError::ForeignKeys { count, table, parent, rowid }
                if *count == 1
                    && table == "headings"
                    && parent == "notes"
                    && *rowid == 777
        ),
        "expected the check to name the dangling heading (rowid 777) and the parent it misses, got {err}"
    );

    // And refusing means refusing: the deletes roll back with the refusal, so the file keeps its pair and
    // records nothing — §4.1's "nothing is merged unannounced" from this side of the transaction.
    let conn = rusqlite::Connection::open(&path).expect("the refused file is still readable");
    let one = |sql: &str| -> i64 {
        conn.query_row(sql, [], |row| row.get(0))
            .expect("fixture query reads a number")
    };
    assert_eq!(
        one("SELECT COUNT(*) FROM notes WHERE hex(rel_bytes) = '6475702E6D64'"),
        2,
        "both note rows survived a step that refused its own work"
    );
    assert_eq!(
        one(&format!(
            "SELECT COUNT(*) FROM meta WHERE key = '{NOTE_MERGE_KEY}'"
        )),
        0,
        "a refused step wrote no receipt"
    );
    assert_eq!(
        one("SELECT MAX(version) FROM schema_version"),
        4,
        "the step recorded nothing, so a later run can retry the merge"
    );
}

#[test]
fn the_merge_gate_refuses_damage_that_no_merge_could_have_caused() {
    // The word this step's comment and design §3 step 2 both commit to: the whole-file `PRAGMA foreign_key_check`
    // runs **unconditionally**, "whether or not it merged anything". Every other gate case seeds a pair, so each
    // of them stays green with the check wrapped in `if merged > 0`. This file holds one note row for one path —
    // nothing to merge, no delete statement runs, and the dangling row below cannot be this step's doing.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");
    {
        let db = Db::open(&path).expect("test setup: create the current schema");
        db.0.execute_batch(
            &format!(
                "INSERT INTO files (rel_bytes, case_bytes, rel, case_key, abs, hash, size, mtime, state, last_seen)
                 VALUES ({SOLO_BYTES}, {SOLO_BYTES}, 'solo.md', 'solo.md', '/ws/solo.md', 'h1', 5, 1, 'ok', 9);
                 INSERT INTO notes (id, rel_bytes, rel, title, title_source, encoding, word_count, body)
                    VALUES (4, {SOLO_BYTES}, 'solo.md', 'Solo', 'filename', 'utf-8', 1, 'one');"
            ),
        )
        .expect("test setup: one path holding one note row");
        // Enforcement off to plant the damage at all, exactly as in the case above: only a writer outside this
        // program leaves a child row whose note is gone. The rowid is named so the error can be pinned to it.
        db.0.execute_batch("PRAGMA foreign_keys = OFF;")
            .expect("test setup: relax keys for the fixture");
        db.0.execute(
            "INSERT INTO headings (rowid, note_id, level, text, line)
             VALUES (888, 999, 1, 'Dangling', 2)",
            [],
        )
        .expect("test setup: a heading row whose note never existed");
        // Migration 7's tables go too, child first: [`seed_duplicate_pair_at_version_four`] says why.
        db.0.execute_batch(&format!(
            "DELETE FROM meta WHERE key = '{NOTE_MERGE_KEY}';
             DELETE FROM schema_version WHERE version > 4;
         ALTER TABLE files DROP COLUMN file_id;
         DROP TABLE embeddings;
         DROP TABLE chunks;
         DROP TABLE media_embeddings; DROP TABLE media_path; DROP TABLE media;
         DROP TABLE model_files;
         DROP TABLE models;
         {REWIND_MIGRATION_12} {REWIND_MIGRATION_11}"
        ))
        .expect("test setup: rewind the file to version four");

        // The precondition that gives this test its teeth, in the shape `duplicate_groups` asks: no group at all,
        // so `merged` is 0 and every delete in the step is skipped.
        assert_eq!(
            scalar::<i64>(
                &db,
                "SELECT COUNT(*) FROM (SELECT rel_bytes FROM notes
                  WHERE rel_bytes IS NOT NULL GROUP BY rel_bytes HAVING COUNT(*) > 1)"
            ),
            0,
            "test setup: nothing for migration 5 to merge, which is the whole point of this fixture"
        );
        assert_eq!(
            scalar::<i64>(&db, "SELECT MAX(version) FROM schema_version"),
            4,
            "test setup: only migration 5 can run on the open below"
        );
    }

    let err = Db::open(&path).expect_err("damage survives no merge yet still refuses the open");
    assert!(
        matches!(
            &err,
            DbError::ForeignKeys { count, table, parent, rowid }
                if *count == 1
                    && table == "headings"
                    && parent == "notes"
                    && *rowid == 888
        ),
        "the check has to run and name the dangling heading (rowid 888) even though this step merged nothing, got {err}"
    );

    // And a refusal that did no work still records nothing: version four, no receipt, so a repaired file can retry.
    let conn = rusqlite::Connection::open(&path).expect("the refused file is still readable");
    let one = |sql: &str| -> i64 {
        conn.query_row(sql, [], |row| row.get(0))
            .expect("fixture query reads a number")
    };
    assert_eq!(
        one(&format!(
            "SELECT COUNT(*) FROM meta WHERE key = '{NOTE_MERGE_KEY}'"
        )),
        0,
        "a refused step wrote no receipt"
    );
    assert_eq!(
        one("SELECT MAX(version) FROM schema_version"),
        4,
        "the step recorded nothing, so a later run can retry the merge"
    );
}

#[test]
fn move_keeps_note_identity() {
    let db = Db::in_memory().expect("in-memory database");
    // An umlaut in the path is deliberate: `case_key` has to follow `walk`'s Rust
    // lowercasing, not SQLite's ASCII-only `LOWER()`, or a renamed umlaut filename would
    // get a case key no snapshot ever produces.
    let from = "Nötes/Ä.md";
    let to = "Nötes/Übersetzt.md";
    upsert_file(
        &db,
        &snap(from, "h1"),
        Path::new("/ws/Nötes/Ä.md"),
        1_700_000_000,
    )
    .expect("upsert a new file");
    let note_id = insert_note(&db, from, "Ä");

    db.0.execute(
        "INSERT INTO links (src_note_id, dst_note_id, kind, target, line, origin)
         VALUES (?1, NULL, 'wiki', 'Ü', 4, 'prose')",
        rusqlite::params![note_id],
    )
    .expect("test setup: outgoing link");
    db.0.execute(
        "INSERT INTO headings (note_id, level, text, line) VALUES (?1, 2, 'Zwischen', 3)",
        rusqlite::params![note_id],
    )
    .expect("test setup: heading row");
    let link_before = link_row(&db);

    // An earlier scan reported this path gone. `classify` can only emit `Moved` for a path that
    // is there now, so the move has to bring the row back into the live set.
    mark_stale(&db, from.as_bytes()).expect("mark the file stale first");
    assert_eq!(
        scalar::<String>(
            &db,
            &format!("SELECT state FROM files WHERE rel = '{from}'")
        ),
        "stale"
    );

    apply_move(
        &db,
        &path(from),
        &path(to),
        // A move is also a sighting, so `last_seen` moves with it.
        1_700_000_600,
    )
    .expect("move a known file");

    // Identity survives: the same `notes.id`, now readable under the new path.
    assert_eq!(
        scalar::<i64>(&db, &format!("SELECT id FROM notes WHERE rel = '{to}'")),
        note_id,
        "the note keeps its id and follows its file"
    );
    assert_eq!(
        scalar::<i64>(
            &db,
            &format!("SELECT COUNT(*) FROM notes WHERE rel = '{from}'")
        ),
        0,
        "no note row is left behind on the old path"
    );
    // The link row is untouched in every column, including its own rowid.
    assert_eq!(link_row(&db), link_before, "the link survives the rename");
    // Derived rows key on `note_id`, so they never needed rewriting.
    assert_eq!(
        scalar::<i64>(
            &db,
            &format!("SELECT COUNT(*) FROM headings WHERE note_id = {note_id}")
        ),
        1
    );

    // The registry row itself moved, and its derived columns moved with it.
    assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM files"), 1);
    assert_eq!(
        scalar::<String>(&db, &format!("SELECT state FROM files WHERE rel = '{to}'")),
        "ok",
        "a moved file is present, so it stops being stale"
    );
    assert_eq!(
        scalar::<String>(
            &db,
            &format!("SELECT case_key FROM files WHERE rel = '{to}'")
        ),
        to.to_lowercase(),
        "case_key is lowercased the same way walk.rs lowercases it"
    );
    // The two byte keys moved with the display pair (F13 §5: `case_bytes = case_fold(rel_bytes)`, both
    // written by the same statement). They are asserted on this row precisely because its name carries a
    // non-ASCII capital: a fold that reached for `str::to_lowercase` would rewrite `Ü` to `ü` here while
    // leaving every assertion above — including `case_key`, which *is* the Unicode fold — untouched.
    assert_eq!(
        scalar::<Vec<u8>>(
            &db,
            &format!("SELECT rel_bytes FROM files WHERE rel = '{to}'")
        ),
        to.as_bytes().to_vec(),
        "rel_bytes is the bytes of the new rel"
    );
    assert_eq!(
        scalar::<Vec<u8>>(
            &db,
            &format!("SELECT case_bytes FROM files WHERE rel = '{to}'")
        ),
        // The ASCII `N` folds; the `Ü` (\xc3\x9c) keeps its bytes. That is the whole difference between this
        // column and the `case_key` above, spelled out rather than recomputed.
        b"n\xc3\xb6tes/\xc3\x9cbersetzt.md".to_vec(),
        "case_bytes is the ASCII-only fold of those bytes"
    );
    assert_eq!(
        scalar::<String>(&db, &format!("SELECT abs FROM files WHERE rel = '{to}'")),
        "/ws/Nötes/Übersetzt.md",
        "abs is rebased onto the new rel"
    );
    assert_eq!(
        scalar::<i64>(
            &db,
            &format!("SELECT last_seen FROM files WHERE rel = '{to}'")
        ),
        1_700_000_600
    );
}

#[test]
fn apply_move_reports_rows_it_cannot_rewrite() {
    let db = Db::in_memory().expect("in-memory database");

    // A path the registry never saw: failing loudly beats a move that silently did nothing.
    let missing =
        apply_move(&db, &path("gone.md"), &path("here.md"), 1).expect_err("unknown rel is a bug");
    assert!(
        missing.to_string().contains("gone.md"),
        "the error names the path: {missing}"
    );

    // A row whose `abs` does not end in its own `rel` cannot be rebased, and guessing an
    // absolute path would put Task 10's reads at the wrong place.
    upsert_file(&db, &snap("a.md", "h1"), Path::new("/ws/a.md"), 1).expect("upsert");
    db.0.execute(
        "UPDATE files SET abs = '/somewhere/else/totally-different.md'",
        [],
    )
    .expect("test setup: unrelated abs");
    let err =
        apply_move(&db, &path("a.md"), &path("b.md"), 2).expect_err("an unrebasable abs is a bug");
    assert!(
        matches!(err, DbError::BadAbs { .. }),
        "expected BadAbs, got {err}"
    );
    assert_eq!(
        scalar::<String>(&db, "SELECT rel FROM files"),
        "a.md",
        "the failed move changed nothing"
    );
}

#[test]
fn stale_then_reappear_rejoins() {
    let db = Db::in_memory().expect("in-memory database");
    upsert_file(&db, &snap("a.md", "h1"), Path::new("/ws/a.md"), 10).expect("upsert");
    insert_note(&db, "a.md", "A");
    let rowid = scalar::<i64>(&db, "SELECT rowid FROM files WHERE rel = 'a.md'");

    mark_stale(&db, b"a.md").expect("mark stale");
    assert_eq!(
        scalar::<String>(&db, "SELECT state FROM files WHERE rel = 'a.md'"),
        "stale"
    );
    // Nothing is destroyed: the note row and its file row are both still there.
    assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM notes"), 1);
    assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM files"), 1);

    // The same content at the same path re-joins the live set on the row that already
    // exists — a second row would give the note a second identity.
    upsert_file(&db, &snap("a.md", "h1"), Path::new("/ws/a.md"), 20).expect("re-upsert");
    assert_eq!(
        scalar::<String>(&db, "SELECT state FROM files WHERE rel = 'a.md'"),
        "ok"
    );
    assert_eq!(
        scalar::<i64>(&db, "SELECT rowid FROM files WHERE rel = 'a.md'"),
        rowid,
        "the reappearing file is the same row"
    );
    assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM files"), 1);
    assert_eq!(
        scalar::<i64>(&db, "SELECT last_seen FROM files WHERE rel = 'a.md'"),
        20
    );
}

#[test]
fn case_key_is_unique() {
    let db = Db::in_memory().expect("in-memory database");
    upsert_file(
        &db,
        &snap("Notes/A.md", "h1"),
        Path::new("/ws/Notes/A.md"),
        1,
    )
    .expect("upsert");

    // Two case-variant paths are two files on Linux but share a `case_key`. The collision
    // has to surface (Task 10 reports that path under `skipped`); overwriting the stored
    // row would hand one note's identity to the other.
    let err = upsert_file(
        &db,
        &snap("notes/a.md", "h2"),
        Path::new("/ws/notes/a.md"),
        2,
    )
    .expect_err("a colliding case_key must fail");
    assert!(
        matches!(
            &err,
            DbError::Sqlite(rusqlite::Error::SqliteFailure(fault, _))
                if fault.code == rusqlite::ErrorCode::ConstraintViolation
        ),
        "expected a constraint violation, got {err}"
    );

    assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM files"), 1);
    assert_eq!(
        scalar::<String>(&db, "SELECT hash FROM files WHERE rel = 'Notes/A.md'"),
        "h1",
        "the stored row is not overwritten"
    );
}

#[test]
fn note_counts_tallies_rows_without_loading_them() {
    let db = Db::in_memory().expect("in-memory database");
    upsert_file(&db, &snap("a.md", "h1"), Path::new("/ws/a.md"), 1).expect("upsert a");
    upsert_file(&db, &snap("b.md", "h2"), Path::new("/ws/b.md"), 1).expect("upsert b");
    let a = insert_note(&db, "a.md", "A");
    let b = insert_note(&db, "b.md", "B");

    // One resolved link and one that points at nothing yet.
    db.0.execute(
        "INSERT INTO links (src_note_id, dst_note_id, kind, target, line, origin)
         VALUES (?1, ?2, 'md', 'b.md', 1, 'approved')",
        rusqlite::params![a, b],
    )
    .expect("test setup: resolved link");
    db.0.execute(
        "INSERT INTO links (src_note_id, dst_note_id, kind, target, line, origin)
         VALUES (?1, NULL, 'wiki', 'Fehlend', 2, 'prose')",
        rusqlite::params![a],
    )
    .expect("test setup: unresolved link");
    for (state, marker) in [("open", "- [ ]"), ("done", "- [x]"), ("paused", "paused")] {
        db.0.execute(
            "INSERT INTO items (note_id, text, line, state, marker) VALUES (?1, 'task', 3, ?2, ?3)",
            rusqlite::params![a, state, marker],
        )
        .expect("test setup: item row");
    }

    assert_eq!(
        note_counts(&db).expect("counts"),
        NoteCounts {
            notes: 2,
            links: 2,
            unresolved_links: 1,
            items_open: 1,
            items_done: 1,
            items_paused: 1,
        }
    );

    // A stale file is hidden from the catalog, not deleted, so its rows keep counting.
    mark_stale(&db, b"b.md").expect("mark stale");
    assert_eq!(note_counts(&db).expect("counts after a delete").notes, 2);
}

#[test]
fn wal_and_foreign_keys_are_set_where_they_are_legal() {
    let tmp = TempDir::new().expect("test setup: tempdir");
    let db = Db::open(&tmp.path().join("ws.sqlite")).expect("open a file database");
    assert_eq!(
        scalar::<String>(&db, "PRAGMA journal_mode").to_lowercase(),
        "wal",
        "a file database runs in WAL"
    );
    // Caveat for whoever reads a green run as proof: the bundled SQLite is compiled with
    // `-DSQLITE_DEFAULT_FOREIGN_KEYS=1` (libsqlite3-sys build.rs), so `foreign_keys` already
    // reads 1 on a connection this program never configured — deleting the pragma line from
    // `Db::open`/`Db::in_memory` would not fail a single test here. The pragma stays because a
    // non-bundled SQLite defaults it to OFF, and then a move would quietly leave its notes on
    // the old path.
    assert_eq!(
        scalar::<i64>(&db, "PRAGMA foreign_keys"),
        1,
        "foreign keys are enforced, or a move would orphan its notes"
    );

    // `:memory:` rejects WAL; asking for it there would fail every in-memory test.
    let db = Db::in_memory().expect("open an in-memory database");
    assert_eq!(
        scalar::<String>(&db, "PRAGMA journal_mode").to_lowercase(),
        "memory"
    );
    assert_eq!(scalar::<i64>(&db, "PRAGMA foreign_keys"), 1);
}

/// A `files` row insert needing no child table — these cases measure locks, not the schema.
///
/// Both byte keys are spelled as `x'…'` literals because migration 4 made them `NOT NULL`, and this statement
/// runs on a raw connection where no Rust writer is in front of it. The hex is the ASCII spelling of `rel`,
/// which is all these fixtures name.
fn insert_file(rel: &str) -> String {
    let bytes = rel
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!(
        "INSERT INTO files (rel_bytes, case_bytes, rel, case_key, abs, hash, size, mtime, state, last_seen)
         VALUES (x'{bytes}', x'{bytes}', '{rel}', '{rel}', '/ws/{rel}', 'hash', 1, 1, 'ok', 1)"
    )
}

/// Run `sql` on `blocked` while `holder` still holds a write transaction, then commit the holder.
///
/// The waiting statement cannot run on this thread: only this thread can hand over the lock it is
/// waiting for, so the connection travels to the writer and its outcome comes back. See
/// [`common::contended`] for why the two timings it reports are split.
fn write_while_locked(
    holder: &Db,
    blocked: Db,
    sql: String,
    hold: Duration,
) -> Contention<rusqlite::Result<usize>> {
    contended(
        hold,
        move || blocked.0.execute(&sql, []),
        || {
            holder
                .0
                .execute("COMMIT", [])
                .expect("test: release the write lock");
        },
    )
}

/// The setup both contention tests share: two open connections, then a write transaction on one of
/// them. Opening both first means nothing below races on a schema write — only on the row.
fn locked_pair(path: &Path) -> Db {
    let holder = Db::open(path).expect("open the first connection");
    hold_write_lock(
        |sql| holder.0.execute(sql, []).map(|_| ()),
        &insert_file("a.md"),
    );
    holder
}

#[test]
fn a_second_writer_waits_for_the_held_transaction_instead_of_failing_busy() {
    // `journal_mode = WAL` is justified by two np runs overlapping one workspace (see `Db::open`), and
    // WAL lets one writer in at a time. Without `busy_timeout` the later write is refused the instant it
    // asks, so an ordinary command fails on a lock that clears a moment later.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");
    let holder = locked_pair(&path);
    let blocked = Db::open(&path).expect("open a second connection while the file is unlocked");

    let contention = write_while_locked(
        &holder,
        blocked,
        insert_file("b.md"),
        Duration::from_millis(HOLD_MS),
    );

    contention
        .outcome
        .expect("the second write has to wait for the lock, not fail with SQLITE_BUSY");
    // A diagnostic, not a discriminator: `contended` sleeps the whole `HOLD_MS` before handing the lock
    // back and `waited` starts before that sleep (`common::contended`), so any write that got past the
    // lock is over half the hold by construction. Nothing here goes red because `busy_timeout` went
    // missing — that is what `a_connection_with_no_busy_timeout_is_refused_the_same_write_at_once` and
    // the bounds in `the_busy_timeout_in_force_is_this_crates_and_not_the_drivers_default` are for. The
    // figure stays printed because one near zero would mean the harness stopped measuring at all.
    assert!(
        contention.waited >= Duration::from_millis(HOLD_MS / 2),
        "the statement returned after {:?}, so it never waited for the held lock",
        contention.waited
    );
    assert_eq!(
        names(&holder, "SELECT rel FROM files ORDER BY rel"),
        ["a.md", "b.md"],
        "both writes land once the first transaction commits"
    );
}

#[test]
fn a_connection_with_no_busy_timeout_is_refused_the_same_write_at_once() {
    // The control for the test above. Without it, a green run would prove nothing: this is the same
    // contention with the timeout switched off on the waiting connection, and it has to come back
    // `SQLITE_BUSY` immediately — which is exactly what `BUSY_TIMEOUT_MS` exists to prevent.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");
    let holder = locked_pair(&path);
    let blocked = Db::open(&path).expect("open a second connection while the file is unlocked");
    blocked
        .0
        .execute_batch("PRAGMA busy_timeout = 0;")
        .expect("test: switch the timeout off");

    let contention = write_while_locked(
        &holder,
        blocked,
        insert_file("b.md"),
        Duration::from_millis(HOLD_MS),
    );

    let err = contention
        .outcome
        .expect_err("with no timeout set, a locked write must be refused");
    assert!(
        matches!(
            &err,
            rusqlite::Error::SqliteFailure(fault, _)
                if fault.code == rusqlite::ErrorCode::DatabaseBusy
        ),
        "expected SQLITE_BUSY, got {err}"
    );
    // `inside_call`, not `waited`: this is the one bound that asks how long SQLite itself hesitated,
    // and `waited` deliberately includes the handoff to the holder plus its whole hold.
    assert!(
        contention.inside_call < Duration::from_millis(HOLD_MS),
        "the refusal is immediate, not a wait: {:?}",
        contention.inside_call
    );
}

#[test]
fn the_busy_timeout_in_force_is_this_crates_and_not_the_drivers_default() {
    // "A write that waits and wins" alone would prove nothing about `BUSY_TIMEOUT_MS`: rusqlite calls
    // `sqlite3_busy_timeout(db, 5000)` on every connection it opens, so deleting the pragma would leave
    // the patient test above green. The hold sits between the two values — `HOLD_PAST_TIMEOUT_MS` is
    // 3000 ms, past this crate's 1800 ms and well inside those five seconds — which keeps the case a
    // discriminator rather than a tautology: our connection gives up with `SQLITE_BUSY` while the holder
    // still has the transaction, and a connection left on the driver default would have waited it out
    // and succeeded. Were the hold ever raised past 5000 ms, or our timeout lowered to where any hold
    // refuses, this test would prove nothing and should be moved rather than loosened.
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");
    let holder = locked_pair(&path);
    let blocked = Db::open(&path).expect("open a second connection while the file is unlocked");

    let contention = write_while_locked(
        &holder,
        blocked,
        insert_file("b.md"),
        Duration::from_millis(HOLD_PAST_TIMEOUT_MS),
    );

    let err = contention
        .outcome
        .expect_err("a lock held past the configured timeout has to be refused eventually");
    assert!(
        matches!(
            &err,
            rusqlite::Error::SqliteFailure(fault, _)
                if fault.code == rusqlite::ErrorCode::DatabaseBusy
        ),
        "expected SQLITE_BUSY, got {err}"
    );
    // Half our timeout below, the driver's default above: the refusal has to land near 1800 ms, which
    // is neither "refused at once" (the control case) nor "waited out a 5 s timeout".
    assert!(
        contention.inside_call >= Duration::from_millis(900),
        "the write gave up after {:?}, which is not the ~1800 ms this crate asks for",
        contention.inside_call
    );
    assert!(
        contention.inside_call < Duration::from_millis(4500),
        "the write waited {:?}, i.e. something nearer to rusqlite's own 5 s default than to ours",
        contention.inside_call
    );
}

#[test]
fn a_note_row_has_to_name_a_known_file() {
    let db = Db::in_memory().expect("in-memory database");

    // `notes.rel_bytes REFERENCES files(rel_bytes)` is what makes an orphan note impossible now that migration 4
    // moved the key off display text; it is also the key `apply_move`'s cascade rides. Like the
    // `PRAGMA foreign_keys` readings in
    // `wal_and_foreign_keys_are_set_where_they_are_legal`, this fires on the bundled build's
    // default too, so it does not prove the pragma — only that the constraint is declared.
    let err = insert_note_err(&db, "never-seen.md");
    // The extended code, as [`refuses_orphan`] does it: `ConstraintViolation` alone is also what the
    // `typeof(rel_bytes) = 'blob'` CHECK answers with, so a bind that drifted back to TEXT would keep this
    // test green while it measured the CHECK instead of the key.
    assert!(
        matches!(
            &err,
            rusqlite::Error::SqliteFailure(fault, _)
                if fault.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY
        ),
        "expected the foreign key to fire, got {err}"
    );
}

/// The id of the one `links` row, every column of it plus its rowid.
fn link_row(db: &Db) -> (i64, i64, Option<i64>, String, String, i64, String) {
    db.0.query_row(
        "SELECT rowid, src_note_id, dst_note_id, kind, target, line, origin FROM links",
        [],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        },
    )
    .expect("exactly one link row")
}

/// A note insert that is expected to fail, so the test can assert on the driver error.
fn insert_note_err(db: &Db, rel: &str) -> rusqlite::Error {
    // The byte key is supplied so this still measures the **foreign key**: without it the insert would die on
    // `typeof(rel_bytes) = 'blob'` and the test would pass for the wrong reason.
    db.0.execute(
        "INSERT INTO notes (rel_bytes, rel, title, title_source, encoding, word_count, body)
         VALUES (?1, ?2, 'x', 'filename', 'utf-8', 1, 'body')",
        rusqlite::params![rel.as_bytes(), rel],
    )
    .expect_err("an orphan note must fail")
}

/// A version-seven database — the schema as it stood before migration 8 — written by **replaying** the first seven
/// [`MIGRATIONS`] entries rather than copying their SQL out. That is a deliberate departure from [`VERSION_TWO`],
/// which is history and must not move: migrations 3, 4 and 5 are `Code` steps whose work (a table rebuild, a merge
/// with a receipt) has no SQL spelling to copy, so the only faithful way to reach "the file an older build left
/// behind" is to run the same steps that did. What this fixture cannot catch is a reordering of `MIGRATIONS` — and
/// the version-two fixtures above are what pin that history.
fn seed_version_seven(path: &Path) -> Result<(), DbError> {
    let conn = rusqlite::Connection::open(path).expect("test setup: open the new file");
    // The `Code` steps refuse to run with enforcement on, which is exactly how `migrate` hands them over.
    conn.execute_batch("PRAGMA foreign_keys = OFF")
        .expect("test setup: enforcement off");
    conn.execute_batch("CREATE TABLE schema_version (version INTEGER PRIMARY KEY);")
        .expect("test setup: version table");
    for (index, step) in MIGRATIONS.iter().enumerate() {
        match step {
            Migration::Sql(script) => conn
                .execute_batch(script)
                .unwrap_or_else(|e| panic!("migration {} failed: {e}", index + 1)),
            Migration::Code(func) => func(&conn)?,
        }
        conn.execute(
            "INSERT INTO schema_version (version) VALUES (?1)",
            rusqlite::params![index as i64 + 1],
        )
        .expect("test setup: record the version");
    }
    // One installed model row and one note, so the upgrade has something to leave alone.
    conn.execute_batch(
        "INSERT INTO files (rel_bytes, case_bytes, rel, case_key, abs, hash, size, mtime, state, last_seen)
            VALUES (x'612e6d64', x'612e6d64', 'a.md', 'a.md', '/ws/a.md', 'ha', 1, 1, 'ok', 1);
         INSERT INTO notes (rel_bytes, rel, title) VALUES (x'612e6d64', 'a.md', 'A');
         INSERT INTO models (id, dim, sha256, prefix_doc, prefix_query, installed_at)
            VALUES ('embeddinggemma-2', 768, 'ab', 'doc|', 'query|', 1730000000);",
    )
    .expect("test setup: seed a model row");
    conn.close().expect("test setup: close the fixture");
    Ok(())
}

/// Migration 8 upgrades a version-seven file without touching what it finds, and the stamp columns arrive empty.
///
/// The NULL is the point: an installed-but-never-reverified row must read as "not yet verified by this build", which
/// costs its next embed one full digest pass. An upgrade that silently claimed a stamp would let old databases skip a
/// check they never performed.
#[test]
fn a_version_seven_database_upgrades_with_its_model_row_unverified() {
    let tmp = TempDir::new().expect("test setup: tempdir");
    let path = tmp.path().join("ws.sqlite");
    seed_version_seven(&path).expect("test setup: version-seven file");

    let db = Db::open(&path).expect("opening a version-seven file applies migration 8");
    assert_eq!(
        scalar::<i64>(&db, "SELECT COUNT(*) FROM schema_version"),
        MIGRATIONS.len() as i64,
        "no migration is recorded twice"
    );

    let row = model_row(&db, "embeddinggemma-2")
        .expect("read the seeded model")
        .expect("the seeded model survived the upgrade");
    assert_eq!(row.dim, 768);
    assert_eq!(row.sha256.as_deref(), Some("ab"));
    assert_eq!(row.prefix_doc, "doc|");
    assert_eq!(row.installed_at, 1_730_000_000);
    assert_eq!(
        (row.verified_size, row.verified_mtime),
        (None, None),
        "an upgrade may not invent a verification stamp"
    );
    // And the rest of the file is still there: the migration is two `ADD COLUMN`s, not a rebuild.
    assert_eq!(scalar::<i64>(&db, "SELECT COUNT(*) FROM notes"), 1);
}

/// The stamp round-trips through the reader, and a half-written pair reads as the two halves it is.
///
/// `local_model` treats only a *complete* pair as a reason to skip hashing; that rule lives there and is tested
/// there. What this pins is the narrower thing the writer promises: both columns move together, an absent row is a
/// no-op rather than an error, and re-stamping replaces rather than appends.
#[test]
fn an_artifact_stamp_round_trips_and_a_half_stamp_stays_a_half_stamp() {
    // Written out rather than through this file's `insert_model` helper, which stamps a row with `sha256` NULL:
    // the pair only ever gets recorded for a row that has a digest to be a stamp about.
    let db = Db::in_memory().expect("in-memory database");
    db.0.execute(
        "INSERT INTO models (id, dim, sha256, prefix_doc, prefix_query, installed_at)
         VALUES ('m', 4, 'aa', 'd|', 'q|', 1)",
        rusqlite::params![],
    )
    .expect("test setup: install a model");

    // Nothing stamped yet.
    let fresh = model_row(&db, "m").expect("read").expect("present");
    assert_eq!((fresh.verified_size, fresh.verified_mtime), (None, None));

    record_artifact_stamp(&db, "m", 309_855_456, 1_730_000_500).expect("record the stamp");
    let stamped = model_row(&db, "m").expect("read").expect("present");
    assert_eq!(stamped.verified_size, Some(309_855_456));
    assert_eq!(stamped.verified_mtime, Some(1_730_000_500));

    // Re-verifying replaces the pair; it does not accumulate history nobody reads.
    record_artifact_stamp(&db, "m", 309_855_456, 1_730_000_900).expect("re-stamp");
    let restamped = model_row(&db, "m").expect("read").expect("present");
    assert_eq!(restamped.verified_mtime, Some(1_730_000_900));

    // A half pair is reachable only by someone editing the file by hand; the reader must report what is there
    // rather than coerce it into a stamp or an error.
    db.0.prepare("UPDATE models SET verified_mtime = NULL WHERE id = 'm'")
        .expect("half-stamp the row")
        .execute(rusqlite::params![])
        .expect("half-stamp the row");
    let half = model_row(&db, "m").expect("read").expect("present");
    assert_eq!(half.verified_size, Some(309_855_456));
    assert_eq!(half.verified_mtime, None);

    // A stamp for a row that is gone is a no-op: the digest was already checked in this process, and the row
    // disappearing under us is `np models remove` racing, not a corrupt database.
    record_artifact_stamp(&db, "absent-model", 1, 1)
        .expect("stamping an absent row is not an error");
}

#[test]
fn model_files_records_each_member_once_and_an_upsert_replaces_the_fact() {
    // Migration 9's contract in one case: a model can hold more than one named digest, the pair `(model, name)` is
    // the key, and re-recording the same name **corrects** rather than duplicates. The upsert matters because both
    // `install` and a fetch can legitimately re-record `main` after re-publishing the same bytes; an insert that
    // failed on conflict would surface as a database error the caller cannot tell from a real clash.
    let db = Db::in_memory().expect("in-memory database");
    np_core::db::insert_model(&db, "alpha", 4, Some(&"a".repeat(64)), "", "", 1).expect("row");

    np_core::db::record_model_file(&db, "alpha", "main", &"b".repeat(64), 10)
        .expect("main recorded");
    np_core::db::record_model_file(&db, "alpha", "mmproj", &"c".repeat(64), 20)
        .expect("second member recorded");
    np_core::db::record_model_file(&db, "alpha", "main", &"d".repeat(64), 30).expect("re-recorded");

    let files = np_core::db::model_files(&db, "alpha").expect("read back");
    assert_eq!(
        files,
        [
            np_core::db::ModelFile {
                name: "main".into(),
                sha256: "d".repeat(64),
                size: 30,
            },
            np_core::db::ModelFile {
                name: "mmproj".into(),
                sha256: "c".repeat(64),
                size: 20,
            },
        ],
        "members come back ordered by name, with the later fact winning"
    );

    // **No rows means unknown, not "no files"** — a model installed before migration 9 carries its primary digest in
    // `models.sha256` alone, and a reader that treated an empty list as "this model has no artifact" would report a
    // perfectly good installation as missing.
    np_core::db::insert_model(&db, "beta", 4, Some(&"e".repeat(64)), "", "", 1).expect("row");
    assert_eq!(
        np_core::db::model_files(&db, "beta").expect("read back"),
        []
    );
}

#[test]
fn a_model_file_digest_that_is_not_64_characters_is_refused_by_the_schema() {
    // The CHECK is the last line of defence for a column whose whole job is identity: a truncated paste stored as a
    // digest would later refuse a good artifact forever, with no record of when it went wrong.
    let db = Db::in_memory().expect("in-memory database");
    np_core::db::insert_model(&db, "alpha", 4, Some(&"a".repeat(64)), "", "", 1).expect("row");
    let err = np_core::db::record_model_file(&db, "alpha", "main", &"b".repeat(63), 10)
        .expect_err("63 characters is not a sha256");
    assert!(err.to_string().contains("CHECK"), "{err}");
}
