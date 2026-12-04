# note-processor — handoff

**Read this first.** The design is approved by the human (2026-10-23); M1, the M2-hardening line and M2's local-embedding
round are shipped, through `v0.6.0`. Do not re-brainstorm an approved design: execute against the roadmap, or write a
design and get it reviewed before writing code for something new (`AGENTS.md`).

This file holds three things and nothing else: **what is true now**, **what a human owes**, and **the next three actions**.
Everything that was here and is not one of those has a home now, and no fact was dropped on the way:

| Where it went | What lives there |
| --- | --- |
| `release-notes/` | Each shipped release, plus `worklog-2026-10-30-to-2026-11-19.md`: the rulings as they came back, the rounds that merged, the measurements taken while a card was open |
| `docs/adr/` | Every locked decision, one per file, indexed in `docs/adr/README.md` — including ADR 0009, how work is done here |
| `docs/backlog-m2-followups.md` | Deferred engineering cards and their closure conditions |
| `docs/design-*.md`, `docs/measurement-*.md` | Designs as they were argued, measurements as they were taken |
| `AGENTS.md` | The conventions an agent follows opening this tree cold |
| `docs/README.md` | Every document, sorted into reference, designs and decisions, and history |

## What this product is (one paragraph)

A single-user, local-first markdown workspace for ~1,500 messy existing notes plus new **daily files**. The
human writes fast and out of order and cannot find things or tell what is still open. Two jobs: make the pile
navigable (deterministic `INDEX.md` catalog + graph of links/tags/clusters, no API in that path) and make
status visible (open/done/paused **item timelines**, latest written text wins; each new day opens with a fenced
TODO segment generated from the last *n* days by a self-hosted OpenAI-compatible endpoint). A chat panel answers
questions from the index/graph with `file:line` citations and shows **both** sides of any contradiction,
unresolved.

## Where things stand (2026-11-21)

* **Shipped through `v0.7.0`** (2026-11-22): F51, the optional rerank stage — `[search] rerank`, `--rerank` / `--no-rerank` / `--rerank-text`, a pinned reranker that is fetched and listed but never gets a `models` row, and four new diagnostic tokens. Its quality on a real vault is **not yet measured**: the DE/EN fixture, the nDCG rows and docs/measurement-rerank.md are open work.
* **Also shipped through `v0.6.1`** (2026-11-21): scan and index with byte-exact identity, the deterministic catalog and its
  shards, the link graph, hybrid search, local embeddings behind a consent door, image vectors, `np serve` with progress
  notifications, diagnostics that stay off until asked for, and packaged releases. `v0.6.1` adds nothing a client can see:
  it is the build of `main` after the module splits and the comment diet, measured against `v0.6.0`'s own asset and found
  identical down to the cosines. Notes: `release-notes/v0.4.0.md`, `v0.5.0.md`, `v0.5.1.md`, `v0.6.0.md`, `v0.6.1.md`.
* **The second job is split, by ruling (ADR 0011, option A).** np stays the index and never writes a note file; the
  client (Jott) builds the daily loop — daily files, the task fence, carry-over, the LLM cleanup — as designed in
  `docs/design-m3-daily-loop.md`. np's part is tasks as a query (`docs/design-m3a-tasks-as-a-query.md`), built for
  `v0.9.0`: items carry anchor, depth and parent, notes carry a date, and `items.list` / `np items` read them back.
* **Embeddings may come from a self-hosted endpoint** (ADR 0012, `docs/design-f53-embedding-endpoint.md`), built for
  `v0.10.0`: `provider = "openai-compatible"`, with the address and key read only from `NP_EMBED_BASE_URL` /
  `NP_EMBED_API_KEY`. It is tested against a loopback fake only; no real server has been run against it.
* **Grading.** `.github/scripts/gates.sh` is the evidence a claim is made on; hosted CI runs Linux on `main` and the rest
  nightly, per pull request or on dispatch (`docs/developing.md`). Local green is not closure of a CI-graded claim.

## Open decisions — a human's call, not an agent's

1. **Should a `.txt` be a searchable note** (`[index] note_suffixes`, left open by issue #12)? Design:
   `docs/design-i12-note-suffixes.md`. No code exists and none should be written before the ruling.
2. **F25, filed and unadjudicated**: an over-wide token renders a physical line holding only `-`; re-measured 2026-11-06
   at `2c65525`, the shape still renders and R2 still refuses it. Two ways out, both costing a decision: move the bullet
   onto the over-wide token (golden-affecting), or keep the renderer and amend R2 plus a deliberate golden.
3. **CI's shape is money, so it stays a human decision.** Either raise the hosted-minute limit, or keep Windows and both
   C++ feature rows off every merge and cache the vendor build. Until then: count a job's `steps` before believing a red
   main (`docs/developing.md`).
4. **Is the comment-ratio target (0.35) still the goal, and on what basis?** Re-measured 2026-11-20 by *what a paragraph is
   about*, not by whether it carries a ticket marker (that first cut was wrong: only two whole lines are deletable history):

   * pure product/spec/ruling/date rationale — **934 lines (7%)**, and these leave the source under any reading;
   * rationale braided into code-shape explanation — **7,434 (55%)**, which must be rewritten rather than deleted;
   * pure code-shape explanation — **2,966 (22%)**: slice identity, `typeof(text)='blob'`, why a byte bound cannot be a token
     bound, why the cut looks only backwards from the limit.

   Rationale out and the mixed half compressed gives **≈0.47** from today's 0.72 — most of the diet, honestly earned. Reaching
   **0.35** additionally means gutting shape comments: `llama_ffi.rs` by 78%, `config.rs` by 62%. Two things follow, and both are
   rulings rather than tasks: (a) whether shape comments may be sacrificed to a number, and (b) that "the code should be its own
   documentation" is a *code* change — gap-filling comments exist here because names carry no meaning (`chunk_state` answers a
   bare `i64`; `source_hash` is a `String` at two levels, backlog **D4**) — so it belongs to tasks 7/8, where tokens may change,
   not to task 6, which forbids it.
5. **F31 still owes ~20 labelled retrieval queries** from the real vault (`query<TAB>path` per line), or a recorded
   decline with the reason. Without them, recall can be measured and precision cannot — which is also the blocker on any
   chat-panel claim.

## Owed measurements — nothing may be claimed until one is run

* The **"chunks owed but unembedded" count** in the scan report — `ScanReport` carries no chunk counters at all today
  (`scan.rs:162-193`), so this starts with a short design, not a field.
* Backlog **D1–D10**, triaged against the tree on 2026-11-20 (`docs/backlog-m2-followups.md`): one closed (D9), seven open
  with a next action each, and two whose next move is a ruling rather than an hour of code — **D2** (is frontmatter part of the
  embedded text?) and **D5** (does the embed round delete stale vectors or compare them?). **D10** was restated: it names the
  wrong protection, and may be an orphaning write rather than a latent one. No test covers duplicate-healing next to chunks.
* **A4's A/B/A benchmark** and its whole-branch review, both skipped on instruction at merge time.
* **F18 residue:** Windows file identity (`VolumeSerialNumber` + `FileId`) needs real Windows hardware and a recorded run;
  CI proves only that the path is inert. No behaviour claim about a platform until it was run there.

## Next three actions

1. Rule on the `.txt` design named above (it gates code), and tag `v0.10.0` (`release-notes/v0.10.0.md`) so the client can
   pin the release that carries the endpoint provider.
2. Pay the chunks-owed count in the scan report: it is the one number in `np embed`'s story that a person cannot ask for
   today. The definition is in the M2a backlog; the field, and what "owed" means once a chunker bump retires vectors, are not.
3. Settle F25 one way or the other, since both fixes touch goldens and neither should be chosen by whoever happens to be
   editing the renderer.

## Ask at the milestone that needs it

* `np` on a second machine: nothing here is machine-specific any more, but the release assets' visibility depends on the
  repository's, which is read from the host rather than remembered here.
* The front end (M5, ADR 0008) has never been started; its stack decision predates `np serve` (ruled 2026-11-09), so it
  should be re-read before any UI work, not assumed.
