# Design — the daily loop: Jott opens on today's tasks, np keeps them true

Status: **proposal, for the human's review**. It was written 2026-11-30 from a brainstorm with the product owner. No code
exists for it, and none should be written before it is reviewed (`AGENTS.md`). Every dated filename below
(`2026-11-30.md`, …) is an **example**, not a record of anything that happened.

Naming hazard, repeated from `decision-memo-m3-or-indexer.md` §1: `design-m3-hybrid-search.md` is a different "M3" and it
has shipped. This document is about the M3 in `todo.md`: daily files, item timelines and the generated TODO segment.

## 1. The vision, in the product owner's words, condensed

> I open Jott and the start page shows my todos for today as checkboxes, generated from my notes. I can open a new note
> that already has today's date on top. I write down my notes and thoughts. When I am finished, an LLM cleans the notes up
> (always keeping the original) and uses them to generate the todo list for the next day. Old tasks carry over to the
> next day if I neither ticked the box nor said in my notes that I finished it. A task can have subtasks.

This is the "second job" that `todo.md` describes, "make status visible", seen from the window rather than from the
index. It also answers question 5 of the decision memo, "What does Jott need first, in its own words?". The answer is a
start page of today's tasks, and a daily file it can open.

## 2. Rulings already given in the brainstorm

| Question | Answer |
| --- | --- |
| Which LLM | **Configurable.** Any OpenAI-compatible endpoint, local (llama.cpp server, Ollama) or remote. |
| Where tasks come from | **Onboarding:** the whole vault, once, through a triage screen. **Steady state:** a rolling window of recent notes (days to weeks, a setting), plus whatever is carried over. |
| What happens to an open task the window has passed | It moves to a **backlog** the user can pull from. It is never silently forgotten. |
| When the LLM runs | A **"Finish day" button**. If it was skipped, Jott offers it on the next morning's first open. It is never unattended. |
| What a dated note is | **Both:** one `daily/2026-11-30.md` holds the generated task list and notes, plus any number of extra dated notes for the same day (`daily/2026-11-30-meeting.md`, `daily/2026-11-30-2.md`). "Finish day" reads all of them. |

## 3. What already exists, and what is missing

| Need | np | Jott |
| --- | --- | --- |
| Read checkboxes and status markers | ✅ `items` table: text, line, state open/done/paused, marker. German and English defaults (ADR 0006) | — |
| Permission to create a daily file | ✅ ADR 0005, write 1 | — |
| Permission to replace a fenced task region | ✅ ADR 0005, `<!-- np:todo -->` | — |
| Cleaned copy beside the original | ✅ ADR 0005, `processed/`; "note bodies are never touched by an LLM" | — |
| Item identity across files | ✅ ADR 0006: merge only on an anchor; fuzzy matches are suggestions, never assertions | — |
| Endpoint and secret hygiene | ✅ ADR 0004: base URL and key come from the runtime environment and never enter the repo | — |
| Daily-file location | 📝 Memo §4 recommends `daily/` | — |
| Editor, file watch, ingest on save, search | ✅ engine (`np serve`) | ✅ |
| History of every file | — | ✅ git versions (built in the Jott repository, not yet released) |
| Subtasks | ❌ `items` is flat: no parent, no depth | ❌ |
| Task anchors | ❌ not parsed | ❌ |
| An `items` query over `serve` | ❌ no method | ❌ |
| LLM client | ❌ none | ❌ none |
| Start page, triage, review screen | — | ❌ |

np's index, link graph, search and protocol are already paid for (memo §2). The new parts are a small parser extension,
three write paths that ADR 0005 already allows, an LLM client, and Jott's screens.

## 4. The daily file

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
- [ ] Renew certificate · from [[projects/infra]] ^t-90e2
<!-- np:todo:end -->

## Notes

…free writing…
```

- **The date appears three times:** in the filename, in frontmatter, and as a human-readable heading. The filename is the
  key, and the other two are for whoever reads the file. Version history comes from Jott's git versions, not from extra
  files.
- **Each task line carries an anchor, `^t-xxxx`** (block-reference syntax, which other markdown tools render harmlessly).
  ADR 0006 merges item identity only on an anchor. The anchor is what lets a task keep its identity, its "open since"
  date and its subtasks from one day to the next, without matching text by fuzzy comparison every morning.
- **np writes anchors only inside the fence.** A checkbox in an older note never gets an anchor written into it, because
  that would be a write to a note body that ADR 0005 does not allow. When such a task is adopted (§6), np writes a copy
  into the fence with a fresh anchor and a `from [[source]]` link. The link from anchor to source is kept in the database.
- **Subtasks are indented checkboxes**, nested one level or more. The parser records `parent` and `depth`.
- **Carried tasks show their age** ("open since …"), so a task that has been carried for ten days can be seen as such.

### The fence contract, which must be stated rather than discovered

ADR 0005 lets np *replace* the fenced region. When the user ticks a box inside it, that is an edit by the user inside the
fence. So:

1. np writes the fence for a given day **once**, when that day's file is created, or when a day is applied (§5, step 5)
   and the target file does not have its fence yet.
2. After that, the fence belongs to the user. np reads it, and ticks in it are *inputs* to "Finish day". np never
   regenerates it.
3. If a regeneration is ever requested explicitly, np refuses when the bytes inside the fence differ from what it last
   wrote, unless asked to override. Before replacing, it keeps the previous fence content in `processed/`.

## 5. The daily loop

1. **Open Jott.** Jott asks np for today's file through `daily.today`.
   - If the file is absent, np creates it from the template.
   - It fills the fence from the pending list (step 5) and the open, anchored tasks of the **last day that exists**.
     That is "the last day", not "yesterday", so missed days and weekends carry over correctly.
   - Creating the file happens because the user opened Jott. It is never done at boot (memo §3B: no unattended writes
     without an explicit opt-in).
2. **The start page: Today.**
   - It shows the fence's tasks as checkboxes, with subtasks collapsible.
   - Below them is a collapsed "Also open" list: open checkboxes in notes from the rolling window that are not anchored
     yet. One click adopts such a task into today's fence.
   - Ticking writes `- [ ]` → `- [x]` into the source line. **Jott makes this write**, as the editor acting on the user's
     click, exactly as if the user had typed it. Before writing, Jott checks that the line's bytes still match what np
     indexed. If they don't, it refuses and rescans. np rescans after each write.
3. **Write.**
   - "Notes for today" opens the daily file at `## Notes`.
   - "New note" creates `daily/2026-11-30-<n>.md` (or a name the user chooses after the date), with the date heading
     already in place.
4. **"Finish day".** np's `day.close` collects every file for the day, the fence's ticks, and the open tasks. It calls the
   LLM and returns **proposals only**:
   - **a. Cleanup.** A cleaned version of each of the day's files: structure, typos, clearer bullets, a link back to the
     original. The original is never modified.
   - **b. Done detection.** For each open task: is it done according to the notes? Each answer comes with the **quoted
     sentence** as evidence and the file and line it came from.
   - **c. New tasks.** Action items extracted from the prose ("I need to call Anna", "Next: …"), with suggested subtasks.
   - **d. Carry-over.** Every open task that is neither ticked nor proposed as done.
5. **The review screen (Jott).** It shows the proposals in three groups: "Done? ✔ / ✘", "New ✔ / ✘ / edit", and
   "Carry over / pause / drop". **Nothing changes until the user confirms.** On confirm, np's `day.apply`:
   - writes the cleaned copies to `processed/daily/…`;
   - records done tasks, carried tasks, paused tasks and dropped tasks in the item timeline (database);
   - writes tomorrow's fence if tomorrow's file exists. Otherwise it stores a **pending list** that step 1 uses.
6. **The carry-over rule is deterministic and needs no LLM.** An anchored task moves to the next day if it is not ticked
   and was not confirmed done in the review. It keeps its anchor and its "open since" date. Tasks that have been carried
   more than *N* days (a setting) are shown in the review with a "pause or drop?" prompt. `paused` already exists as a
   state.

**Without an LLM the loop still works.** If no endpoint is configured, or it fails, steps 1–3, 5 and 6 still run.
"Finish day" then offers only the deterministic carry-over and manual adding. The LLM improves the loop, but the loop
does not depend on it.

## 6. Onboarding and the backlog

- **Start blank:** np creates `daily/` on the first daily file. Nothing else happens.
- **Bring an existing vault:** this is a normal scan first; np's identity and catalog rules are unchanged. Then a one-time
  **harvest** runs over the whole vault:
  - every open checkbox, deterministically, from `items`;
  - optionally (once the LLM is configured) action items that the LLM pulls from prose, marked as suggestions (ADR 0006).
- **The triage screen** groups the results by source note and by age. For each task, or in bulk ("everything older than
  six months → backlog"), the user picks **Today / Backlog / Done / Drop**.
  - "Done" and "Drop" are recorded in the database only. The old note is not touched. If the user also wants the
    checkbox ticked, that is an edit Jott makes on request.
  - The harvest is expected to be messy, which is why it happens once and on the user's terms.
- **The rolling window** (`[daily] window_days`, default to be decided):
  - In steady state, only notes modified or dated within the window feed "Also open" and the LLM's task extraction.
  - Older notes remain fully indexed and searchable.
- **The backlog** is a database list of tasks the user deferred, plus open tasks the window has moved past. Jott shows it
  as a separate view. Pulling a task from it adopts the task into today's fence.

## 7. Who does what

**np** (headless, testable from the CLI, ADR 0001: the engine owns logic and the window is a client):

| Surface | Method (`serve`) | CLI twin |
| --- | --- | --- |
| Create or locate today's file from a template | `daily.today` | `np daily today` |
| Open tasks with file, line, anchor, parent, depth, age, origin | `items.list` (filters: window, state, backlog) | `np items --json` |
| One-time harvest for triage | `items.harvest` | `np items harvest` |
| Adopt, defer, drop or mark done (database only, plus a fence write where allowed) | `items.set` | `np items set` |
| Collect the day and return LLM proposals | `day.close` | `np day close --dry-run` |
| Apply confirmed proposals | `day.apply` | `np day apply` |

The parser change is: items gain `anchor`, `parent` and `depth`. There is a new `item_events` table (timeline: created,
carried, done, paused, dropped, adopted-from), plus `pending` and `backlog` tables. Each is a migration step under the
same write lock as today's steps.

**Jott:** the start page, ticking, the "New note" action, the "Finish day" button, the review screen, the triage screen,
the backlog view, and LLM settings and consent.

**Why the LLM lives in np and not in Jott:**
- ADR 0001 puts logic in the engine.
- ADR 0004 already reserves the endpoint and its secret rules there.
- `np day close --dry-run` makes prompts and proposals testable and diffable without a window.

The cost is that Jott has to depend on a newer np. Jott's rule "Jott never changes np" becomes "Jott asks np for
methods, by issue and design", which is how issues #11–#15 already worked.

## 8. The LLM

- **Configuration:** `[llm] base_url`, `model`, `timeout`. The key and base URL come from the runtime environment or the OS
  credential store and never enter the repo (ADR 0004). An endpoint can be local or remote. A one-time consent prompt,
  in the shape of F50's door, names where the note text goes before the first call.
- **Three prompts**, each returning structured JSON that np validates. Invalid output means no proposal; it is never
  guessed:
  1. cleanup(day files) → markdown per file;
  2. done-detection(open tasks, day text) → `{anchor, done: bool, evidence: {file, line, quote}}`;
  3. extract(day text) → `{text, subtasks[], evidence}`.
- **Grounding check:** np verifies that each quoted piece of evidence actually occurs at the cited line. If it doesn't,
  the proposal is discarded and the discard is reported.
- **Quality is unmeasured until measured.** This is the same argument as F31: before any claim about done detection, a
  small labelled set of example days (input text, open tasks, the expected done/new answers) is needed. It lives beside
  F31's harness.

## 9. Write discipline (memo §3B, made concrete)

- Every np write to a note file is write-to-temp, then rename. CRLF files keep their line endings.
- np refuses rather than guesses when anything is unexpected at the byte level (encoding, fence markers missing or
  duplicated, file changed since it was read).
- An unchanged day rewrites nothing, and that is a test.
- Every write is listed in the method's report (`changed`), in the shape F50 established.
- Jott's git versions give the user an undo for every write, whether np or Jott made it.

## 10. Phases, each useful on its own

1. **Groundwork.** Jott moves to np 0.8.1 (it is pinned to 0.7.0) and uses `links.list` for backlinks instead of its own
   link index. In np: items gain anchor, parent and depth; `items.list` is added.
2. **The daily loop without AI.** `daily.today`, the fence, the Today start page, ticking, deterministic carry-over,
   subtasks, the "New note" action. *Most of the daily value arrives here.*
3. **Onboarding without AI.** Harvest checkboxes, the triage screen, the backlog and the rolling window.
4. **LLM plumbing and cleanup.** `[llm]` config, consent, `day.close` cleanup into `processed/`, `--dry-run`.
5. **LLM tasks.** Done detection with evidence, extraction from prose, the review screen, the labelled example days.
6. **Later.** Due dates and recurrence (`📅`, `🔁`), a weekly review digest, "ask my notes" with citations (the memo's
   chat panel, gated on F31), and a related-notes panel from existing embeddings.

Each phase gets its own design file and branch (`AGENTS.md`).

## 11. Open questions for the human

1. **Memo ruling.** This design assumes **option C without the chat panel**: np creates daily files, owns the task
   timeline and runs the LLM. The alternative is option A (Jott writes and calls the LLM, and np stays read-only). Which
   is it?
2. **Checkboxes outside `daily/`**, such as in project notes: should they show up automatically on the start page when
   they fall in the window, or only after explicit adoption? (This design: "Also open", collapsed, adopt on click.)
3. **Window length default**: 7, 14 or 30 days?
4. **Ticking an adopted task**: should Jott also offer to tick the original checkbox in the source note?
5. **ADR 0007 (no importance filter)**: should the LLM be allowed to *order* proposals by priority? Ordering is not
   filtering, but it is worth a sentence in the ADR.
6. **The anchor syntax** `^t-xxxx`: acceptable as something visible in the file, or should it be hidden (for example as an
   HTML comment)? A comment is invisible in other tools, but it is also easier to delete by accident.
