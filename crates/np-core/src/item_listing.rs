//! Reading the stored items back: the query behind `items.list` and `np items`.
//!
//! The scan already finds every task and records its anchor, nesting and note date. A client building a daily
//! view could re-parse the notes with its own markdown rules, or read np's internal schema, which migrations reshape
//! without notice. This module is the third option, and the only one with a test behind it
//! (`docs/design-m3a-tasks-as-a-query.md`).
//!
//! It is a reader: one `SELECT`, no lock, nothing written.

use rusqlite::params;

use crate::date::{day_of_epoch_secs, parse_day};
use crate::db::{Db, DbError};
use crate::items::ItemState;

/// Which items one [`listing`] call returns. `Default` is "every item of every live note".
#[derive(Debug, Clone, Default)]
pub struct ItemQuery {
    /// Only these states; empty means all three.
    pub states: Vec<ItemState>,
    /// Inclusive lower bound on the item's effective date, `YYYY-MM-DD` (check it with [`valid_day`]).
    pub since: Option<String>,
    /// Inclusive upper bound on the effective date.
    pub until: Option<String>,
    /// Only paths that start with these characters.
    pub prefix: Option<String>,
    /// Drop paths that start with any of these.
    pub exclude: Vec<String>,
    /// Only items carrying exactly this anchor, written without the caret (`t-7f3a`).
    pub anchor: Option<String>,
    /// Stop after this many rows. [`ItemListing::truncated`] says when it cut.
    pub limit: Option<usize>,
}

/// Where an item's effective date came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateSource {
    /// The note's frontmatter `date:`.
    Frontmatter,
    /// The note's filename.
    Filename,
    /// The file's modification time, as a UTC day: the note names no date, and a client has to be able to tell a
    /// written date from this one.
    Mtime,
}

impl DateSource {
    /// The `date_source` spelling a client reads.
    pub fn as_str(self) -> &'static str {
        match self {
            DateSource::Frontmatter => "frontmatter",
            DateSource::Filename => "filename",
            DateSource::Mtime => "mtime",
        }
    }
}

/// One item as a client sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedItem {
    /// The note's display path, the one a client opens.
    pub path: String,
    /// The note's title as the catalog shows it.
    pub title: Option<String>,
    /// 1-based line in the note.
    pub line: i64,
    /// The item's text, with its marker and anchor cut out.
    pub text: String,
    /// `open`, `done` or `paused`.
    pub state: String,
    /// The marker that decided the state, as config spelled it, or `[ ]` / `[x]`.
    pub marker: Option<String>,
    /// The anchor without its caret.
    pub anchor: Option<String>,
    /// How deep the item is nested: 0 at the top of a list.
    pub depth: i64,
    /// The line of the item this one is nested under. It describes the note, not this listing, so a filter that
    /// dropped the parent leaves this pointing at a line the listing does not hold.
    pub parent_line: Option<i64>,
    /// The effective date, `YYYY-MM-DD`.
    pub date: String,
    /// Where [`ListedItem::date`] came from.
    pub date_source: DateSource,
}

/// What [`listing`] returns.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ItemListing {
    /// The items, newest effective date first, then path in byte order, then line.
    pub items: Vec<ListedItem>,
    /// How many items matched before any [`ItemQuery::limit`] cut.
    pub total: usize,
    /// Whether the limit cut the list.
    pub truncated: bool,
}

/// Whether `text` is a `YYYY-MM-DD` the calendar has: the check a caller runs on `since` and `until` before calling
/// [`listing`], so a typo is refused instead of filtering by a day that does not exist.
pub fn valid_day(text: &str) -> bool {
    parse_day(text).is_some()
}

/// The items of live notes that match `query`.
///
/// Only notes whose file is live (`files.state = 'ok'`) are read, the rule `links.list` uses: a list a person clicks
/// must not name a file they cannot open.
///
/// The filters other than the anchor run here rather than in SQL. A vault's items fit in memory many times over, the
/// effective date needs the mtime fallback that SQL would have to repeat, and one place deciding what matches is
/// easier to keep honest than a statement assembled from optional clauses.
pub fn listing(db: &Db, query: &ItemQuery) -> Result<ItemListing, DbError> {
    let mut statement = db.0.prepare(
        "SELECT n.rel, n.title, i.line, i.text, i.state, i.marker, i.anchor, i.depth, i.parent_line,
                n.date, n.date_source, f.mtime, n.rel_bytes
           FROM items i
           JOIN notes n ON n.id = i.note_id
           JOIN files f ON f.rel_bytes = n.rel_bytes AND f.state = 'ok'
          WHERE ?1 IS NULL OR i.anchor = ?1",
    )?;
    let rows = statement
        .query_map(params![query.anchor], |row| {
            let date: Option<String> = row.get(9)?;
            let source: Option<String> = row.get(10)?;
            let mtime: i64 = row.get(11)?;
            let (date, date_source) = match (date, source.as_deref()) {
                (Some(day), Some("frontmatter")) => (day, DateSource::Frontmatter),
                (Some(day), Some("filename")) => (day, DateSource::Filename),
                _ => (day_of_epoch_secs(mtime), DateSource::Mtime),
            };
            let item = ListedItem {
                path: row.get(0)?,
                title: row.get(1)?,
                line: row.get(2)?,
                text: row.get(3)?,
                state: row.get(4)?,
                marker: row.get(5)?,
                anchor: row.get(6)?,
                depth: row.get(7)?,
                parent_line: row.get(8)?,
                date,
                date_source,
            };
            Ok((item, row.get::<_, Vec<u8>>(12)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut matched: Vec<(ListedItem, Vec<u8>)> = rows
        .into_iter()
        .filter(|(item, _)| matches(item, query))
        .collect();
    // Newest day first, because "what was open most recently" is the question a daily view asks first; then the
    // order a reader walks a corpus in, so a parent always precedes its children and two identical scans list
    // identically.
    matched.sort_by(|(a, a_key), (b, b_key)| {
        b.date
            .cmp(&a.date)
            .then_with(|| a_key.cmp(b_key))
            .then_with(|| a.line.cmp(&b.line))
    });
    let total = matched.len();
    let keep = query.limit.unwrap_or(total).min(total);
    Ok(ItemListing {
        items: matched
            .into_iter()
            .take(keep)
            .map(|(item, _)| item)
            .collect(),
        total,
        truncated: keep < total,
    })
}

/// Whether one item passes every filter of `query` except the anchor, which the statement applied.
fn matches(item: &ListedItem, query: &ItemQuery) -> bool {
    // `YYYY-MM-DD` compares as text in calendar order, which is why the bounds are strings.
    let state_ok = query.states.is_empty()
        || query
            .states
            .iter()
            .any(|state| state.as_str() == item.state);
    let since_ok = query
        .since
        .as_deref()
        .is_none_or(|since| item.date.as_str() >= since);
    let until_ok = query
        .until
        .as_deref()
        .is_none_or(|until| item.date.as_str() <= until);
    let prefix_ok = query
        .prefix
        .as_deref()
        .is_none_or(|prefix| item.path.starts_with(prefix));
    let kept = !query
        .exclude
        .iter()
        .any(|prefix| item.path.starts_with(prefix.as_str()));
    state_ok && since_ok && until_ok && prefix_ok && kept
}
