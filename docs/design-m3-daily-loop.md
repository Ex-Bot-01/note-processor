# Design — the daily loop: Jott opens on today's tasks, np keeps them readable

Status: **accepted direction**. It was written 2026-11-30 from a brainstorm with the product owner, who also ruled on the
split this design depends on (ADR 0011). Every dated filename below (`2026-11-30.md`, …) is an **example**, not a record of
anything that happened.

Naming hazard, repeated from `decision-memo-m3-or-indexer.md` §1: `design-m3-hybrid-search.md` is a different "M3" and it
has shipped. This document is about the M3 in `todo.md`: daily files, item timelines and the generated TODO segment.

## 1. The vision, in the product owner's words, condensed

> I open Jott and the start page shows my todos for today as checkboxes, generated from my notes. I can open a new note
> that already has today's date on top. I write down my notes and thoughts. When I am finished, an LLM cleans the notes up
> (always keeping the original) and uses them to generate the todo list for the next day. Old tasks carry over to the
> next day if I neither ticked the box nor said in my notes that I finished it. A task can have subtasks.

This is the "second job" that `todo.md` describes, "make status visible", seen from the window rather than from the
index.

## 2. The split: np reads, Jott writes

The decision memo offered three options. The product owner chose **option A** (ADR 0011):

- **np stays the search engine and the index.** It never writes inside a note file. What it adds for this loop is all on
  the read side: it parses tasks completely (subtasks, anchors, the note's date) and answers questions about them.
- **Jott owns every write and the LLM.** That covers daily files, the task fence, ticking, carry-over, the backlog,
  onboarding, the LLM cleanup into `processed/`, and the review screen.
  - Jott is the editor, so its undo and its git versions cover every byte it writes.
  - A background indexer writing into a file the user has open is the risk the memo's §3B warns about. Under this split,
    that never happens.

The one rule that keeps the split honest: **Jott never parses tasks itself.** It asks np. The link index Jott once
duplicated because np did not expose links is the example not to repeat.

## 3. Rulings already given

| Question | Answer |
| --- | --- |
| Who writes and who calls the LLM | **Jott** (option A, ADR 0011). np only reads. |
| Which LLM | **Configurable.** Any OpenAI-compatible endpoint, local (llama.cpp server, Ollama) or remote, set in Jott. |
| Where tasks come from | **Onboarding:** the whole vault, once, through a triage screen. **Steady state:** a rolling window of recent notes, plus whatever is carried over. |
| What happens to an open task the window has passed | It moves to a **backlog** the user can pull from. It is never silently forgotten. |
| When the LLM runs | A **"Finish day" button**. If it was skipped, Jott offers it on the next morning's first open. It is never unattended. |
| What a dated note is | **Both:** one `daily/2026-11-30.md` holds the task fence and notes, plus any number of extra dated notes for the same day (`daily/2026-11-30-meeting.md`). "Finish day" reads all of them. |
| Task identity in the file | A **visible anchor**, `^t-7f3a`, at the end of the task line. |

## 4. The daily file (written by Jott)

```markdown
---
date: 2026-11-30
---
# Sunday, 30 November 2026

## Today
<!-- np:todo:start -->
- [ ] Send offer to customer X ^t-7f3a
  - [ ] Check prices ^t-7f3b
  - [x] Get approval ^t-7f3c
- [ ] Prepare workshop · open since 2026-11-28 ^t-51c0
<!-- np:todo:end -->

## Notes

…free writing…
```

- **The date** is in the filename, in the frontmatter, and in the heading. np reads the frontmatter `date:` first and
  falls back to the filename (§6).
- **The anchor `^t-xxxx`** gives a task its identity across days. ADR 0006 merges item identity only on an anchor. Jott
  mints anchors when it writes a fence, and np reports them. A checkbox without an anchor is still a task. It just has no
  history until Jott adopts it into a fence.
- **Subtasks are indented checkboxes.** np reports each one's depth and the line of its parent.
- **The fence keeps its ADR 0005 name** (`np:todo`) because the format is shared, but Jott writes it. The fence is
  written once, when the day's file is created. After that the user owns it, and ticks inside it are inputs to "Finish day".

## 5. The daily loop (Jott), and what each step asks np

1. **Open Jott.** If today's file is absent, Jott creates it. It fills the fence from:
   - the open, anchored tasks of the **last day that exists**: np `items.list` with `state: open`, sorted by date;
   - the pending list that the last review left.
2. **The start page "Today".** It shows the fence's tasks with their subtasks. A collapsed "Also open" list shows open
   checkboxes from the rolling window: `items.list` with `since` set to today minus the window. Cleaned copies never
   appear, because np does not walk `processed/`.
   Ticking is an editor write into the source line. Jott first checks that the line still matches what np reported.
3. **Write.** "New note" creates a dated note with the date heading already in it.
4. **"Finish day".** Jott collects the day's files, the ticks and the open tasks, and calls the LLM. It gets back
   proposals: cleaned copies, done-with-evidence, new tasks with subtasks, and carry-over.
5. **Review.** Nothing is written until the user confirms. Then Jott writes:
   - cleaned copies into `processed/`; the originals are never touched;
   - the pending list for tomorrow;
   - the backlog.
6. **The carry-over rule** is deterministic and needs no LLM: an anchored task that is neither ticked nor confirmed done
   moves on, keeping its anchor and its "open since" date.

**State lives in the vault, as markdown.** The backlog and the pending list are notes that Jott writes, with anchored
checkboxes. np indexes them like any other note. They sync with git, survive a second machine, and can be read without
either program.

**Without an LLM the loop still works:** manual ticking, deterministic carry-over, manual adding.

## 6. What np provides (the whole np scope of this design)

Specified in `design-m3a-tasks-as-a-query.md`:

- **Items with structure:** each item carries `anchor`, `depth` and `parent_line`, as well as the text, line, state and
  marker it already has.
- **A date for each note:** frontmatter `date: YYYY-MM-DD` first, then a filename stem that begins `YYYY-MM-DD`. When
  neither is present, the query falls back to the file's modification date and says so.
- **`items.list`** over `np serve`, plus its CLI twin `np items`. Filters are state, date window, folder prefix, excluded
  prefixes, anchor and limit.

np adds no write path, no LLM client and no clock-driven behaviour.

## 7. Onboarding and the backlog (Jott)

- **Start blank,** or **bring an existing vault.** In the second case np scans as usual. Jott then calls `items.list`
  with no window (the whole vault) and shows a triage screen grouped by note and age, with **Today / Backlog / Done /
  Drop** per task and in bulk.
- The steady-state window is a Jott setting. Older notes stay searchable in np and simply stop feeding the start page.

## 8. Phases

1. **np:** items with structure, note dates, `items.list` and `np items` (`design-m3a-tasks-as-a-query.md`).
2. **Jott:**
   - move to that np release, and use `links.list` for backlinks;
   - the daily loop without AI: daily file, fence, start page, ticking, carry-over, subtasks;
   - onboarding, triage and the backlog;
   - LLM settings and consent, "Finish day" cleanup into `processed/`;
   - done detection with evidence, task extraction, the review screen, and labelled example days to measure them.
3. **Later:** due dates and recurrence, a weekly digest, "ask my notes" with citations (gated on F31), and related notes.

## 9. Still open

- The default window length (a Jott setting).
- Whether ticking an adopted task should offer to tick the original checkbox too (Jott).
- Whether the LLM may *order* proposals by priority. That would be Jott's ordering, not np's, so ADR 0007 is not touched.
