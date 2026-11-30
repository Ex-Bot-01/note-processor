# ADR 0011 — np stays an indexer; the client writes the daily loop

**Status:** accepted. **Asked:** Does np build M3 itself, or stay an indexer? This is the question in
`docs/decision-memo-m3-or-indexer.md`.
**Recorded here:** 2026-11-30, the day the product owner ruled on it while designing the daily loop
(`docs/design-m3-daily-loop.md`).

## Decision

**Option A.** np remains the search engine and the index, and it never writes inside a note file. The daily loop is
built in the client (Jott). That loop is daily files, the `np:todo` fence, ticking, carry-over, the backlog, the LLM
cleanup into `processed/`, and the review of what the LLM proposes.

np's part is the read side, done completely, so that the client never parses tasks itself:

- items carry an anchor, a depth and their parent's line;
- notes carry a date;
- `items.list` answers questions about them.

The specification is `docs/design-m3a-tasks-as-a-query.md`.

## Consequences

- **ADR 0005 still bounds what may be written into a workspace.** Its daily file, `np:todo` fence and `processed/` are
  now written by the client, under the same rules: note bodies are never touched by an LLM, the fence is replaced only
  as a whole, and cleaned copies go to `processed/` beside the originals. np's own writes stay what they were: `INDEX.md`
  and its shards.
- **ADR 0001's daemon does not own the daily loop.** Login autostart creating today's file is not planned. The client
  creates the file when the user opens it, so no write happens unattended.
- **ADR 0004** keeps governing any endpoint np itself might call. The LLM that the daily loop uses is configured in the
  client, and np does not call it.
- **ADR 0006** is unchanged. The anchor it requires for merging item identity is spelled `^t-` followed by 4–12
  lowercase letters or digits, at the end of an item line. The client mints anchors and np reports them.

## Why

The client is the editor, so its undo and version history cover every byte it writes. A background indexer writing into
a file the user has open is exactly the silent failure the memo's option B warns about. Keeping np read-only removes
that failure entirely and still gives the client everything it needs to know.
