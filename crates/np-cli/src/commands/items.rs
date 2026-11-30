//! `np items`: the stored tasks of one workspace, filtered, as sentences or as the document `items.list` answers.
//!
//! The query and its rules live in [`np_core::item_listing`]. This module turns flags into an
//! [`ItemQuery`], builds the one JSON document both channels print, and renders the human form.

use std::error::Error;
use std::path::Path;

use np_core::item_listing::{self, ItemListing, ItemQuery};
use np_core::items::ItemState;
use serde_json::{json, Value};

use crate::commands::common::{emit, emit_json, load_config, workspace_db};

/// A query from already-split values, refusing what [`item_listing::listing`] must never see: an unknown state, a day
/// the calendar does not have, or a limit of zero. The error is the whole sentence a person reads; `np serve` passes it
/// through as an invalid-params fault.
pub(crate) fn build_query(
    states: &[String],
    since: Option<String>,
    until: Option<String>,
    prefix: Option<String>,
    exclude: Vec<String>,
    anchor: Option<String>,
    limit: Option<usize>,
) -> Result<ItemQuery, String> {
    let states = states
        .iter()
        .map(|text| {
            ItemState::parse(text)
                .ok_or_else(|| format!("unknown state {text:?}: name `open`, `done` or `paused`"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    for (name, day) in [("since", &since), ("until", &until)] {
        if let Some(day) = day {
            if !item_listing::valid_day(day) {
                return Err(format!(
                    "`{name}` = {day:?} is not a calendar day: write `YYYY-MM-DD`"
                ));
            }
        }
    }
    if limit == Some(0) {
        return Err("`limit` must be at least 1".to_string());
    }
    if let Some(bare) = anchor.as_deref().and_then(|text| text.strip_prefix('^')) {
        return Err(format!(
            "anchor \"^{bare}\" carries its caret: write it as np reports it, `{bare}`"
        ));
    }
    Ok(ItemQuery {
        states,
        since,
        until,
        prefix,
        exclude,
        anchor,
        limit,
    })
}

/// The document for `workspace`: read without creating anything, like `links.list`.
///
/// A workspace with no database answers `indexed: false` and no items rather than minting an empty index, because
/// "nobody has scanned this" and "nothing is open here" are different sentences, and a start page that confuses them
/// tells someone their week is clear.
pub(crate) fn items_document(workspace: &Path, query: &ItemQuery) -> Result<Value, Box<dyn Error>> {
    let config = load_config()?;
    np_core::models::require_workspace_dir(workspace)?;
    if !config.workspace_db(workspace).is_file() {
        return Ok(items_json(&ItemListing::default(), false));
    }
    let db = workspace_db(&config, workspace)?;
    let indexed = np_core::scan::indexed(&db)?;
    let listing = item_listing::listing(&db, query)?;
    Ok(items_json(&listing, indexed))
}

/// The one shape both channels print. Every key is present on every row, null included, so a client never has to ask
/// whether a missing key means "none" or "this build does not know".
pub(crate) fn items_json(listing: &ItemListing, indexed: bool) -> Value {
    json!({
        "indexed": indexed,
        "total": listing.total,
        "truncated": listing.truncated,
        "items": listing
            .items
            .iter()
            .map(|item| {
                json!({
                    "path": item.path,
                    "title": item.title,
                    "line": item.line,
                    "text": item.text,
                    "state": item.state,
                    "marker": item.marker,
                    "anchor": item.anchor,
                    "depth": item.depth,
                    "parent_line": item.parent_line,
                    "date": item.date,
                    "date_source": item.date_source.as_str(),
                })
            })
            .collect::<Vec<Value>>(),
    })
}

/// `np items`: print the document, or one block per note with its tasks indented by depth.
pub(crate) fn items_run(
    workspace: &Path,
    query: &ItemQuery,
    json: bool,
) -> Result<(), Box<dyn Error>> {
    let document = items_document(workspace, query)?;
    if json {
        emit_json(&document);
        return Ok(());
    }
    if document["indexed"] == Value::Bool(false) {
        emit(&format!(
            "{} is not indexed yet: run `np scan {}` first.",
            workspace.display(),
            workspace.display()
        ));
        return Ok(());
    }
    let items = document["items"].as_array().cloned().unwrap_or_default();
    let mut current: Option<String> = None;
    for item in &items {
        let path = item["path"].as_str().unwrap_or_default();
        if current.as_deref() != Some(path) {
            if current.is_some() {
                emit("");
            }
            emit(&format!(
                "{path}  ({}, {})",
                item["date"].as_str().unwrap_or_default(),
                item["date_source"].as_str().unwrap_or_default()
            ));
            current = Some(path.to_string());
        }
        emit(&item_line(item));
    }
    let total = document["total"].as_u64().unwrap_or(0);
    if !items.is_empty() {
        emit("");
    }
    if document["truncated"] == Value::Bool(true) {
        emit(&format!("{} of {total} items shown.", items.len()));
    } else {
        emit(&format!(
            "{total} {}.",
            if total == 1 { "item" } else { "items" }
        ));
    }
    Ok(())
}

/// One task as a line: indented two spaces per level under the note heading, its box, its text, then its line number
/// and anchor, which are what a person types to find it again.
fn item_line(item: &Value) -> String {
    let depth = item["depth"].as_u64().unwrap_or(0) as usize;
    let mark = match item["state"].as_str() {
        Some("done") => "[x]",
        Some("paused") => "[~]",
        _ => "[ ]",
    };
    let mut line = format!(
        "{}{mark} {}  :{}",
        "  ".repeat(depth + 1),
        item["text"].as_str().unwrap_or_default(),
        item["line"]
    );
    if let Some(anchor) = item["anchor"].as_str() {
        line.push_str(&format!("  ^{anchor}"));
    }
    line
}
