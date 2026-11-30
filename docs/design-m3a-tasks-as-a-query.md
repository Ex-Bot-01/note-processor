# Design M3a — tasks as a query: structure on items, a date on notes, and `items.list`

Status: **accepted**. It was written 2026-11-30 as np's part of `docs/design-m3-daily-loop.md`, under ADR 0011 (np stays
an indexer). Dated filenames below are **examples**.

## 1. The problem

The daily loop's client has to answer five questions:
1. What is open?
2. Which tasks are subtasks of which?
3. Which task is the one carried from yesterday?
4. Which tasks were written in the last two weeks?
5. Which tasks live in folders the daily view should skip, such as an archive?

The cleaned copies are not one of them: np never walks `processed/`, so a cleaned copy can never list a task twice.

np already finds every checklist item and status marker during a scan (`crates/np-core/src/items.rs`). But it throws
away the indentation, it does not read an anchor, it has no date for a note, and it offers no way to read the rows
back. Without those, a client has to parse markdown itself. The link index Jott once built for itself shows where that
goes: two parsers, drifting apart, with no test able to catch it.

## 2. What changes

### 2.1 Anchors

An item's anchor is `^t-` followed by **4 to 12** characters from `[0-9a-z]`. It sits at the **end** of the item line and
is preceded by whitespace. Trailing whitespace after it is allowed.

- The anchor is cut out of the item's `text` and stored on its own. `- [ ] Call Anna ^t-7f3a` gives the text
  `Call Anna` and the anchor `t-7f3a`. The anchor is stored and reported without the caret, because the caret is
  block-reference syntax and not part of the name.
- Uppercase, a shorter or longer tail, a missing space before the caret, or an anchor in the middle of the line all mean
  **no anchor**. Those lines keep their text exactly as written. A near-miss is never guessed into an identity
  (ADR 0006).
- An anchor on a line that is not an item is ignored. Identity belongs to tasks.
- Two items carrying the same anchor are **both reported**. Deciding which one is current is the client's call, because
  only the client knows which file it wrote last. The listing's order (§2.4) puts the newest-dated one first.

### 2.2 Depth and parent

Each item gets `depth` (0 for top level) and `parent_line`, which is the 1-based line of the item it is nested under, or
null.

- **Indent** is the display width of the leading whitespace. A tab advances to the next multiple of 4.
- The scan keeps a stack of the items that are still open, as pairs of indent and line. For every non-blank body line,
  in order:
  - A heading empties the stack.
  - Any other line first closes every open item that is indented **at least as far** as this line.
  - If the line is an item, its parent is whatever item is left on top of the stack. Its depth is the stack's height.
    Then it is pushed.
- Blank lines close nothing, so a list with blank lines between its items keeps its nesting. An unindented paragraph
  closes the whole list. A plain bullet with no marker closes items at its own level, because indented checkboxes under
  it belong to it and not to the task above it. Lines inside code fences are not seen at all; that is unchanged.
- The parent is a **line**, not a row id, because items have no stable id: every rescan rewrites a note's rows. Within
  one version of a note, a line identifies exactly one item.

### 2.3 A date for each note

- **Frontmatter `date:`** comes first. Its value, quoted or not, must start with `YYYY-MM-DD` and be a real calendar
  date. It may be followed by nothing, or by `T` or a space and anything else, so a datetime counts as its day.
- **Otherwise the filename stem:** it must start with a real `YYYY-MM-DD`, followed by the end of the stem, `-`, `_`,
  `.` or a space. That covers `2026-11-30.md`, `2026-11-30-meeting.md` and `2026-11-30 standup.md`. The folder does not
  matter.
- An invalid frontmatter date (such as `2026-02-30`) is ignored, and the filename is tried next.
- Stored as `notes.date` (`YYYY-MM-DD`) with `notes.date_source`, which is `frontmatter` or `filename`. A note with
  neither gets null in both.

### 2.4 `items.list`, and its CLI twin `np items`

A read-only query over the items of live notes (`files.state = 'ok'`).

| Parameter | Type | Meaning |
| --- | --- | --- |
| `workspace` | string, required | as for every other method |
| `state` | array of `open`/`done`/`paused` | default: all three |
| `since`, `until` | `YYYY-MM-DD` | inclusive bounds on the item's **effective date** |
| `prefix` | string | only paths starting with these characters, for example `daily/` |
| `exclude` | array of strings | drop paths starting with any of these, for example `archive/` |
| `anchor` | string | only items with exactly this anchor, written without the caret |
| `limit` | integer ≥ 1 | cut the list after this many rows; `truncated` says it happened |

- **The effective date** is the note's date (§2.3). Failing that, it is the UTC calendar day of the file's modification
  time, reported with `date_source: "mtime"`, so a client can tell a written date from a guessed one.
- **Order:** effective date newest first, then path in byte order, then line. Within one note, a parent always comes
  before its children.
- **Paths:** `prefix` and `exclude` match the display path character for character, case-sensitively. They are filters,
  not path resolution.

The result, which is also exactly what `np items --json` prints:

```json
{"indexed": true, "total": 2, "truncated": false, "items": [{"path": "daily/2026-11-28.md", "title": "Friday", "line": 7, "text": "Send offer", "state": "open", "marker": "[ ]", "anchor": "t-7f3a", "depth": 0, "parent_line": null, "date": "2026-11-28", "date_source": "frontmatter"}, {"path": "daily/2026-11-28.md", "title": "Friday", "line": 8, "text": "Check prices", "state": "open", "marker": "[ ]", "anchor": "t-7f3b", "depth": 1, "parent_line": 7, "date": "2026-11-28", "date_source": "frontmatter"}]}
```

- **No database yet:** `{"indexed": false, "total": 0, "truncated": false, "items": []}`. A reader never creates a
  database, which is `links.list`'s rule.
- **`parent_line` describes the note, not the result.** When a filter drops a done parent, its open child still names
  the parent's line. A client can show that as "subtask of a finished task" rather than guessing a new parent.
- **Faults:** a parameter of the wrong type, an unknown state, or a date that is not a real `YYYY-MM-DD` is `-32602`. On
  the CLI it is an error and exit 1.
- **Channels:** the method runs on the worker queue like `links.list`. It takes no lock, because WAL never blocks a
  reader. `protocol` stays 1, because adding a method is a compatible change, and clients detect it in `initialize`'s
  `methods`.

**The CLI:** `np items <WORKSPACE> [--state S]... [--since D] [--until D] [--prefix P] [--exclude P]... [--anchor A]
[--limit N] [--json]`. Its human output groups items by note, indents subtasks by depth, shows `[ ]`, `[x]` or `[~]`
(paused), and ends each line with its anchor.

## 3. Schema and re-parse

**Migration 12** adds:
- `items.anchor TEXT`
- `items.depth INTEGER NOT NULL DEFAULT 0`
- `items.parent_line INTEGER`
- `notes.date TEXT`
- `notes.date_source TEXT`
- a partial index `items_anchor ON items(anchor) WHERE anchor IS NOT NULL`

`PARSE_VERSION` moves to 2. The next scan re-parses every note and fills the new columns, so no migration has to compute
them from stored bodies.

## 4. What does not change

- np writes nothing new. The catalog's bytes do not change, so the goldens stay untouched.
- Item states, marker rules and "at most one item per line" are unchanged (ADR 0006).
- Search is unchanged. An anchor stays in the note body and therefore in the full-text index. `t-7f3a` is searchable,
  which is how someone finds every day a task appeared.

## 5. Tests that prove it

- **Parser:**
  - anchors: valid, too short, uppercase, mid-line, on a non-item;
  - nesting with spaces, tabs, blank lines between items, a plain bullet between levels, a heading reset, an unindented
    paragraph;
  - CRLF;
  - fences.
- **Dates:**
  - frontmatter wins over the filename;
  - a datetime counts;
  - an invalid date falls back to the filename;
  - the separators after a filename date;
  - a note with no date.
- **Database:** the schema test names the new columns and index. The rewind fixtures roll them back.
- **Listing:** each filter on its own, the date fallback to mtime, the order, `limit` and `truncated`, stale notes
  excluded, duplicate anchors both reported.
- **Serve:** shape, `indexed: false`, bad parameters, and the same document as `np items --json`.
- **CLI:** the human output and the exit code on a bad date.
