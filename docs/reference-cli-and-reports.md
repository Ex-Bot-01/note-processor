# CLI and report reference

What each command writes, which keys `--json` carries and why they are always present, what every line of the `np embed` report means, and what the exit codes promise. Quoted output is output a real run printed, not an illustration.

> *Moved out of `README.md` on 2026-11-09, when the README became a document you read before installing rather than one you read after something broke. The wording is the same as it was there — including the dates, the measured numbers and the claims about what has not been measured — because those are the parts that carry weight.*

```sh
# Global flags come before the subcommand: -v | -vv | -vvv, --log-spec SPEC, --log-file PATH
np setup <workspace> [--json] [--yes]     # index, fetch the pinned model if missing, embed — one command for a caller that wants vectors
np scan <workspace> [--json]              # index + regenerate the catalog
np embed <workspace> [--json]             # embed what the index says is owed
np search <workspace> <query> [--limit N] [--mode M] [--rerank | --no-rerank] [--rerank-text T] [--json]
                                                                  # --limit defaults to 10, --mode and the rerank flags default to config
np models install|fetch|hash|list …
np embeddings enable <id> [--json]        # turn the embedding model on in config.toml; fetches nothing (#7)
np embeddings enable <model> --provider openai-compatible --dim N [--prefix-doc P] [--prefix-query Q] [--json]
                                          # vectors from a self-hosted server named by NP_EMBED_BASE_URL (F53)
np embeddings disable [--json]            # provider = "none"; the model you chose stays in the file
np items <workspace> [--state S]... [--since D] [--until D] [--prefix P] [--exclude P]... [--anchor A] [--limit N] [--json]
                                          # the tasks the last scan stored, with anchor, nesting and date
```

- **Order matters: scan, then embed.** Embedding works from the index. `scan` is idempotent and cheap on an unchanged tree.
- **What counts as a note.** Only files ending `.md` (any case) are parsed as notes; other files under the root are still tracked
  for changes, which is why a vault of five files can report `added 5` and `notes 3`. Directories whose name begins with `.` and
  `processed/` are not walked at all. Since **issue #12** the gap between those two numbers is in the report itself:
  `attachments` counts the live tracked files that are not notes — hashed, listed, linkable, never searchable — and
  `attachment_examples` names up to five of them, sorted by path. The count is exact whatever the cap prints, and
  `notes + attachments` is every live file the scan tracks.
- **What counts as a link.** `[[Note]]`, `[[Note|alias]]` and `[text](relative.md)` are matched against the corpus case-insensitively
  (by `case_key`, the way a case-insensitive filesystem types). A destination may wear angle brackets —
  `[text](<a note.md>)` finds `a note.md` — which is how a destination holds spaces. An ambiguous or missing target is left
  unresolved and *named* in the report (`unresolved_targets`), never guessed. And a link inside code is an example rather than an
  edge: nothing inside a fenced region yields a link, and neither does an inline code span, so quoting markdown in a note adds no
  unresolved link you do not have.
- **What the catalog leaves on disk.** `np scan` writes `INDEX.md` at the workspace root, and past the entry budget
  (`catalog.max_entries_per_file`) it splits into shards named for the entry range they hold: `INDEX-a-m.md`, and `INDEX-m-m-2.md`
  when a second rendering of one range is needed. `index_files` lists every file that run wrote, and the two header lines are what
  mark a generated file as np's to replace — a same-named file without them is left where it is.
- **Incremental both ways.** A note whose bytes have not moved keeps its vector; a figure's vectors are keyed to its *content
  hash*, so the same image linked from six notes is encoded once, and deleting the last link to it prunes the row and its
  vectors on the next run.
- **`search` writes nothing.** It prepares only `SELECT`s — no vector, no stamp, no note row. The keyword half is the same
  database's FTS5 index, kept current by three triggers on `notes`, so a query costs a read and never a rebuild. (Opening a
  brand-new workspace's database still creates it, like every other command: "read-only" describes what search changes about
  the index.) Which kinds are indexed is never a refusal: a notes-only corpus searches fine, so does an images-only one, and an
  index with no vectors prints `nothing indexed for <id>` and exits **0**.
- **`np search` answers before any model exists.** That is what hybrid as the default bought (**F36**,
  `docs/design-m3-hybrid-search.md`): a workspace with no artifact and no vectors returns its keyword hits, prints one line on
  stderr naming the half that was missing, and exits **0**. Nothing dials out to fetch a model because a config key named one —
  the download stays an explicit `np models fetch`. Ask for `--mode semantic` in that same workspace and you get the F32 refusal
  at exit 1 instead, because a request for one list that cannot run is not answerable by the other.
- **The keyword half is an `AND` of quoted words** (`search::match_expression`). Every word in the query becomes an FTS5 phrase
  and the phrases are joined with `AND`, so a note appears only when **one** note contains every word — measured on a two-note
  vault where `retro` is in one file and `kafka` in the other: `"lag broker"` (both words in one note) answers, `"retro kafka"`
  answers *nothing* at exit **0**. A sentence-shaped query is therefore likely to be void: one word that no note contains — an
  `are`, a `how` — fails the conjunction on its own, and the answer is indistinguishable from "this vault has nothing of the
  sort" except by `indexed` (see below) and by trying fewer words. This is deliberate rather than unfinished: treating the query
  as FTS5 syntax instead would hand the parser every `"`, `*`, `-`, `(` and `:` a person can type, with SQLite's parse errors
  surfacing out of a library call, and quoting each token is also what keeps an identifier like `GGML_DEFAULT_N_THREADS` from
  being read as syntax. Two consequences worth knowing: the operators above are **ordinary characters**, not search operators,
  and a query longer than `MAX_QUERY_TERMS` (32) searches its first 32 words. Softer matching — dropping the rarest term, or
  falling back to `OR` when `AND` answers nothing — is a decision of its own, not a default to be quietly relaxed.
- **A schema upgrade's record outlives the run that made it.** The scan whose open cleaned up orphan rows says so on stdout, once — a permanent
  one-line warning would train everyone to ignore it. The record itself lives in the workspace database and reaches every later report as
  `recorded_upgrade_orphans` and `recorded_merged_notes`, so "what did an upgrade delete here last month?" is a question `np scan --json` answers instead of
  one that needs a database shell (**F21**). A `null` means the file holds no such record; the all-zero string means the check ran and removed nothing, and
  those two states are never collapsed into an empty string.
- **Diagnostics never enter stdout.** `-v`, `NP_LOG` or `[log] level` puts human text on stderr; `--log-file` / `[log] file` writes
  JSONL; both are off unless asked, and every report and exit code above is byte-identical with them on or off. The levels, the ten
  targets, the twenty-one rule tokens and both caps are in [`docs/reference-diagnostics.md`](reference-diagnostics.md).
- **`--json` is the machine interface.** stdout carries exactly one JSON document (`scan`, `embed`, `search`, `models list`).
  Search's document is `{hits, mode, keyword_used, semantic_used, vectors, indexed, note, reason, fetched, offline}`: the list,
  the mode that was **asked for**, which halves actually ran, whether this workspace holds vectors at all, whether anyone has
  ever scanned it, a sentence and a token about a half that could not run (`null` when nothing was missing), and what auto-fetch
  did — so "no semantic hits", "no model installed" and "this folder is not indexed" stay three different reports. Each key's
  question is tabulated under [the search document](#the-search-document-keys-three-kinds-of-no-answer). Every hit carries the same **fifteen** keys whatever the kind and whatever the mode —
  `score`, `cosine`, `bm25`, `semantic_rank`, `keyword_rank`, `rerank_score`, `rerank_rank_before`, `rerank_rank_after`, `kind`,
  `path`, `snippet`, `linked_from`, `source_note`, `linked_notes` and `matched_exactly` — because an absent key and a null are two
  different claims. The five evidence keys are F36's, and they exist so
  a fused score can be argued with: in `keyword` mode `cosine` and `semantic_rank` are `null`, in `semantic` mode the reverse.
  `matched_exactly` is **#6**'s and its third value is load-bearing: `true` whole words, `false` reached only because a widened word
  *begins* with one of them, `null` not from the keyword list at all. The linker trio — `source_note`, `linked_notes`, `linked_from` — is F28's: **every** live note linking a figure, byte-ordered, where the other two were its head and its length.
  A note hit and an orphaned figure both get `[]`, never `null` — "this hit has no live linker" is one true statement about
  either, and telling them apart is what `kind` is for.

```sh
np search ~/Notes "vision projector" --limit 2 --json
```

A two-note vault with no model installed — the whole document one real run printed, `--mode keyword` so the numbers are the
keyword half's alone:

```sh
np search ./notes retro --mode keyword --json
```

```json
{
  "fetched": null,
  "hits": [
    {
      "bm25": -1.0620689655172414e-6,
      "cosine": null,
      "keyword_rank": 1,
      "kind": "note",
      "linked_from": 0,
      "linked_notes": [],
      "matched_exactly": true,
      "path": "retro.md",
      "score": 1.0620689655172414e-6,
      "semantic_rank": null,
      "snippet": "# Weekly\n\n[Retro]: the demo went well, migration postponed.\n",
      "source_note": null
    }
  ],
  "indexed": true,
  "keyword_used": true,
  "mode": "keyword",
  "note": null,
  "offline": false,
  "prefix_terms": [],
  "prefix_used": false,
  "query_threads": null,
  "reason": null,
  "semantic_used": false,
  "vectors": false
}
```

`query_threads` is how many workers encoded the query (`[embeddings] query_threads`), or `null` when no query was embedded —
keyword mode, or a hybrid search over a workspace with no vectors. It is the first number to read when a semantic search is slow.

`bm25` is SQLite's own number, unremapped (better is more negative, so `score` carries its negation to keep "higher first"
true across modes), and the text channel prints small magnitudes in scientific notation rather than `-0.0000`. With a hybrid
list whose semantic half could not run, `note` holds the sentence that stderr got and `cosine`/`semantic_rank` hold nulls.

**How to read `cosine`, and how not to.** It is the similarity between two unit-length rows — this query's vector and that
chunk's — under the prefixes the installed row declares. It is not a probability, not a percentage of the query answered, and
not comparable across model ids: width and prefixes are part of an id's identity, so `0.72` under one id is a different claim
than `0.72` under another. A query does take the query side of that pair — `TextKind::Query` reads `models.prefix_query`, and
the two halves are stored and refused separately for exactly that reason — but for the pinned `embeddinggemma-2` both prefixes
are empty strings, because no instruction convention has been measured for it here; a later round that measures one ships a
**new id**, since editing those strings would silently change what every stored vector means. What np does not yet report is
whether its own top hits are within noise of each other: it knows the spread and a caller cannot see it, which is
**issue #19**. Until that exists, a short gap between the first rows of a
semantic list is ordering detail, not confidence.

Remember the `AND` rule when a list comes back empty on a vault you know holds the words: they have to be in **one** note, and
each has to be a **whole** word — which is what [a word can match at its beginning](#a-word-can-match-at-its-beginning) is about.

### The search document keys three kinds of no answer

An empty `hits` has three causes — nothing matched (the `AND` rule above), a half that could not run, and a folder nobody ever
indexed — and a client has to be able to tell them apart, because each asks for a different next action. **Issue #5** is why the
document carries keys for all three rather than one; **issue #11** is why the second of them is now named in every mode that can
hit it, not only in `hybrid`:


| Key | Question it answers |
|---|---|
| `mode` | what the caller **asked for** — the flag, or `[search] mode`. It is not a report of what ran: hybrid answers from keywords alone whenever no vector list exists (**F45**) and still calls itself `hybrid` here |
| `keyword_used`, `semantic_used` | which halves **actually ran**, so a client that shows "searched by keyword" instead of "hybrid" is showing what `np` did rather than what it was told to do |
| `vectors` | whether this workspace **holds vectors at all** — deliberately the truth about the index, and still `true` on a run that could not use them (F45's ruling: a reader that sees `false` goes and re-fetches 309 MB it does not need) |
| `indexed` | whether anyone has ever **scanned** this workspace. `false` with an empty `hits` means "this folder is not indexed", which is a different sentence from "nothing here matches" — and until #5 the two were indistinguishable, because every other key describes the answer rather than the vault |
| `reason`, `note` | why a half was missing: the token to branch on, and the prose for a human. One token, one fact per run, so it cannot also carry "not indexed" — that is what `indexed` is for. **Issue #11**: `mode:"semantic"` on a workspace with no vectors gets `semantic-without-vectors` rather than `null`, because an empty meanings-only list with no reason attached reads as "nothing matched" to anyone reading it |
| `fetched`, `offline` | what auto-fetch downloaded (**F38**), and whether it was tried and failed. `offline` is also `true` when an `openai-compatible` endpoint was down, beside `reason: "endpoint-unreachable"`: the answer then came from keywords (**F53**) |

And with vectors present, `hybrid` fuses both lists. The same two-note vault after `np embed`, queried `"broker lag"` — one
real run, both channels, on a `--features local-model` build:

```text
0.0328 note   kafka.md  [cos 0.8143 bm25 -1.97e-6]   … # Kafka  Consumer [lag] and the migration plan for the [broker] fleet.
0.0161 note   retro.md  [cos 0.7090]
```

`kafka.md` is first because **both lists put it first** (fused `1/61 + 1/61`); `retro.md` appears on its cosine alone, with no
`bm25` and no keyword rank to show. That is the whole argument for fusion in two lines: a note that agrees in both lists beats a
note that leads one, and you can see why from the bracket rather than taking the score on faith — which matters because a fused
rank sum is not a similarity and must never be read as one.

A figure linked from two notes, from a `--features local-model,vision` build whose projector was installed offline
(`np models install --member mmproj`) — the whole output of one real run, including what the text channel makes of it:

```json
{
  "kind": "image",
  "linked_from": 2,
  "linked_notes": ["notes/a.md", "notes/b.md"],
  "path": "img/fig.png",
  "score": 0.5161576999208495,
  "source_note": "notes/a.md"
}
```

```text
0.8208 note   notes/a.md
0.7350 note   notes/b.md
0.5162 image  img/fig.png   (from notes/a.md +1 more)
```

Before F28 that image line was `(from notes/a.md)` and `notes/b.md` existed only as the number 2 in a JSON key nobody read.
The note printed is still `source_note`, because it is `linked_notes[0]` — one list, assembled once, and a test that fails
if head-or-count ever stops matching it.

### A word can match at its beginning, and the answer says when it did

Keyword search matches **whole words**, by design: `runner` does not match `runners`, because a personal vault holds file names,
commands and identifiers as well as prose (README, "no stemming"). That rule is why `"grand"` used to find nothing in a vault
holding two `grandma`s — and why the fix was a door rather than a moved wall (**issue #6**).

Two ways to ask, one default that did not change:

- **Mark one word** with a trailing asterisk. `grand*` matches word beginnings for `grand` alone; every other word in the query
  still has to appear whole. No flag involved, so a person typing into an ordinary search box can use it today.
- **`--prefix`** widens *every* word: `np search ./notes --prefix grand` reaches `grandma` and `grandmother`. This is the shape of
  a front end's "match word beginnings" toggle, which is one switch for the whole query.

## Reordering the top hits with a cross-encoder (**F51**)

Retrieval — vectors, keywords, or both fused — proposes candidates. `--rerank` adds an optional second pass that reads the query
against each of the **top N** candidates and reorders just that window; the tail keeps retrieval order, and figures are never
candidates (a cross-encoder scores pairs of prose, and moving an image because a neighbouring note's score moved would be a claim
about pixels nobody looked at).

```sh
np search ~/Notes "wie entkalkt man eine Kaffeemühle" --limit 5 --rerank
```

It costs a model: the pinned `bge-reranker-v2-m3` is 635,674,432 bytes, brought in by
[`np models fetch`](reference-models.md) or placed by hand with [`np models install`](reference-models.md) — and by neither
from inside a search. Before it scores anything its bytes are checked against the pin — length first (a
`stat`, free), then the digest, because wrong bytes producing a plausible order is the one failure this command could not detect
afterwards. The verdict is remembered for the process and re-validated against size and mtime, so `np serve` pays one pass while
every `np search` pays its own: measured here at roughly 15 s on a laptop CPU, which is why an un-reranked search never touches
this path at all. Because that pause would otherwise read as a hang, the human channel gets one line before it —
`loading reranker bge-reranker-v2-m3 (verifying 635674432 bytes, once per process)` — and `--json` and `np serve` stay silent on
stderr, since those readers get `rerank.reason` instead of prose. llama.cpp's own volume during that load is governed by
[`[embeddings] log_level`](reference-config.md), the same knob the embedding model uses: one runtime, one stderr, one switch. **`np search` never fetches it** — not when `[models] auto_fetch = true`, not ever.
A ranking preference is not permission to download half a gigabyte, and one test runs with auto-fetch on to keep that sentence
true.

Two flags, both overriding `[search] rerank`:

| Flag | Meaning | What happens when the artifact is missing |
| --- | --- | --- |
| `--rerank` | rerank this run | **refuses, exit 1**, nothing on stdout — you asked for a reranked answer and got neither that nor a guess |
| `--no-rerank` | do not rerank this run, even if config enables it | nothing to decline; stays silent |
| `--rerank-text title-body\|body` | which text of a note the model reads (default `title-body`: title, newline, body) | same as above; an unknown spelling is refused naming both words |

With `[search] rerank = true` in config and no flag, the same missing artifact is **not** an error: the answer arrives in
retrieval order, exit 0, with one line on stderr naming the cause and `np models install` as the fix. That asymmetry is the whole
point of `RerankAsk` — a standing preference should degrade, an expectation stated for this run should not lie about itself.

Depth: `[search] rerank_top_n` says how many candidates to score (1–64). Retrieval reads to `max(--limit, rerank_top_n)` and the
report is truncated afterwards, so `--rerank-top-n 25 --limit 5` scores 25 and prints 5. `--json` says which of the two passes
ordered each line: `score` stays the retrieval number, while `rerank_score`, `rerank_rank_before` and `rerank_rank_after` (all
three `null` when nothing was scored) carry the second pass beside it. Beside the hits, `"rerank"` reports the stage itself:

```json
"rerank": { "ran": false, "reason": "disabled", "note": null, "candidates": 0, "model": null, "text": "title-body",
            "reused": null, "load_ms": null, "score_ms": null, "threads": null }
```

The last four say where the stage's time went, so "the reranker is slow" can be read as loading or as scoring: `load_ms` is the
time spent loading the ranker for this run (`0` with `reused: true` when a long-lived `np serve` already held it), `score_ms` the
wall time of scoring every pair, `threads` the workers the ranking context ran with. All four are `null` when no ranker was opened.
Scoring dominates on long notes; `[search] rerank_max_tokens` bounds how much of each note a pair holds.

`reason` is one key for both kinds of "did not run": the non-faults (`disabled`, `no-candidates`) and the causes
(`rerank-artifact-missing`, `rerank-runtime-not-built`, `rerank-artifact-unverified`, `rerank-cannot-score`), each of which also
appears as a diagnostic rule token ([reference-diagnostics.md](reference-diagnostics.md)). A build without the `local-model`
feature declines with `rerank-runtime-not-built` and its sentence says to rebuild rather than pointing at your disk.

The document then admits what it did. One real run on a two-note vault — one note holds `grand` as a word, the other only
`grandma`:

```sh
np search ./pfx "grand*" --json
```

```json
{
  "fetched": null,
  "hits": [
    {
      "bm25": -1.0538922155688623e-6,
      "cosine": null,
      "keyword_rank": 1,
      "kind": "note",
      "linked_from": 0,
      "linked_notes": [],
      "matched_exactly": true,
      "path": "size.md",
      "score": 0.01639344262295082,
      "semantic_rank": null,
      "snippet": "# Totals\n\nA [grand] total of nine.\n",
      "source_note": null
    },
    {
      "bm25": -9.513513513513513e-7,
      "cosine": null,
      "keyword_rank": 2,
      "kind": "note",
      "linked_from": 0,
      "linked_notes": [],
      "matched_exactly": false,
      "path": "cake.md",
      "score": 0.016129032258064516,
      "semantic_rank": null,
      "snippet": "# Family\n\nMy [grandma] made a cake on Sunday.\n",
      "source_note": null
    }
  ],
  "indexed": true,
  "keyword_used": true,
  "mode": "hybrid",
  "note": "embeddings are switched off (`embeddings.provider = \"none\"`): ranked by keyword only — set it to `\"local-model\"` with an `embeddings.model` to add the semantic half",
  "offline": false,
  "prefix_terms": [
    "grand"
  ],
  "prefix_used": true,
  "reason": "provider-disabled",
  "semantic_used": false,
  "vectors": false
}
```

The rules behind this, and the two refusals that shaped the SQL, are in [**F49**](design-f49-word-beginnings.md).

Three things to read off it. **`prefix_used` is the answer's own report**, not an echo of the flag: a query with no word in it
widens nothing and says so, whatever was asked for. **`prefix_terms` names the words** that were widened, with the asterisk
removed — what np searched for, which is why the text channel can print it verbatim:

```text
word beginnings matched: grand
0.0164 note   size.md  [bm25 -1.05e-6]   … # Totals  A [grand] total of nine. 
0.0161 note   cake.md  [bm25 -9.51e-7]   … # Family  My [grandma] made a cake on Sunday. 
```

and **`matched_exactly` is per hit**, computed in the same statement that found the row, so `true` cannot be a claim about a
version of the vault nobody read. It is what lets an app label a hit *prefix match* instead of leaving a person to conclude that
a note about their grandmother says *grand*. A hit from the vector list alone carries `null`, which is not `false`: it was never
in a whole-word test.

What this does **not** do, each for a reason rather than by omission:

- No stemming, no synonyms, no fuzzy matching. `grandm` reaches `grandma`; `grandmas` does not reach `grandma`, and `colour`
  does not reach `color`. Stemming is the thing #6 declined to become, because it would silently rewrite every identifier query.
- A trailing asterisk cannot be searched for as text. There is no escape spelling, so a note holding a literal `grand*` is found
  by searching the words around it — and an asterisk anywhere else in a word (leading, doubled, mid-word) is still just the
  separator it always was.
- Widening does not make a hit score higher or reorder the list: `bm25()` scores the documents the index matched, and prefix hits
  are ranked by the same number as whole-word ones.

### The tasks a vault carries: `np items`

Every checkbox and status marker a scan finds is stored with its anchor, nesting and the date of its note
([**M3a**](design-m3a-tasks-as-a-query.md)). `np items` prints them, grouped by note and indented by depth:

```console
$ np items vault --state open --since 2026-11-16
projects/infra.md  (2026-11-30, mtime)
  [ ] Renew certificate  :1

daily/2026-11-28.md  (2026-11-28, frontmatter)
  [ ] Send offer  :6  ^t-7f3a
    [ ] Check prices  :7  ^t-7f3b

3 items.
```

- **Each line** shows the box (`[ ]` open, `[x]` done, `[~]` paused), the text with marker and anchor cut out, the line number
  after `:`, and the anchor when there is one.
- **The date beside each note** is where the effective date came from: `frontmatter` (`date:`), `filename` (a stem starting with
  `YYYY-MM-DD`), or `mtime` (the file's modification day in UTC, when the note names no date).
- **`--json`** prints exactly what `items.list` answers over `np serve`; the keys are in the
  [serve reference](reference-serve.md#reading-the-tasks).
- **A workspace nobody has scanned** prints one sentence and exits 0, without creating an index.
- **Exit 1** for an unknown `--state`, a `--since`/`--until` that is not a real `YYYY-MM-DD`, an anchor written with its caret,
  or `--limit 0`.

### A consent answer has a door: `np embeddings enable|disable`

An application that asked *"may np download the embedding model?"* and was told yes had nothing to do with the answer except
editing np's `config.toml` from outside (**issue #7**). These two commands are that action taken by np, so its own validation runs
on the way in. One real run on a machine with no config file at all:

```console
$ np embeddings enable embeddinggemma-2
wrote embeddings.provider, embeddings.model to /tmp/f50cap/cfg/note-processor/config.toml
embeddings on: provider = "local-model", model = "embeddinggemma-2"
nothing has been downloaded yet: the first `np embed` fetches 295.5 MB (main) and checks its digest
```

and the file it created, verbatim — comments, quoting style and unrelated keys elsewhere in a real config survive the same edit. The
version inside that comment is the version that *wrote* the line, so a file touched by a later release says `(np 0.5.0)`; it is provenance,
not a version check, and nothing refuses to load a file an older np wrote. The command named there is also only true of **this** door: the same
decision made over `np serve` writes `the `embeddings.enable` method over `np serve`` instead (**#10**), because a file that credited a shell
command nobody ran would be a record of an event that did not happen:

```toml
# note-processor set by `np embeddings enable embeddinggemma-2` (np 0.4.0) at 2026-11-14T17:22:41Z
[embeddings]
provider = "local-model"
model = "embeddinggemma-2"
```

`--json` answers the document serve's `embeddings.enable` answers, so a terminal and a GUI read one shape:

| Key | Meaning |
|---|---|
| `changed` | **the keys np wrote**, in file order — `[]` when nothing moved. Not "keys involved in the request": switching one model for another lists only `embeddings.model`, and disabling on an installation that has no config lists nothing and creates no file |
| `provider`, `model` | what the config says **after** the call, read back through the loader every run uses |
| `fetch` | `{bytes_total, members}` for a first `embed`, from the same pin table as `models list`'s `pinned` and the terminal consent prompt (**#3**), or `null` when an `embed` would download nothing |
| `persisted_to` | which file now carries the decision — `null` only when nothing resolved a config path *and* there was nothing to write |
| `endpoint` | only for `--provider openai-compatible`: `{model_id, dim, base_url_set, api_key_set}` — the id vectors are stored under, the width, and whether `NP_EMBED_BASE_URL` and `NP_EMBED_API_KEY` are set in this shell, as booleans and never as values ([F53](design-f53-embedding-endpoint.md)) |

```console
$ np embeddings disable
wrote embeddings.provider to /tmp/f50cap/cfg/note-processor/config.toml
embeddings off: provider = "none"
model = "embeddinggemma-2" is still in the file; remove that key yourself if you want it gone
```

Three things to know. **Nothing is fetched by either command** — the bytes move at an `embed`, announced and digest-checked as
always. **The config file is global while artifacts are per workspace**, so enabling is once-per-machine and each vault gets its
artifact on its first `np embed`; that is also why neither command takes a workspace operand. And **it refuses rather than
half-configuring**: an id this build does not pin (the refusal lists the ones it does), a build with no inference runtime
(`local-model-not-built`), or a config that does not load today (its own error comes back and np's edit never happens) all leave
the file byte-identical. The reasoning, including how the write is validated by loading it before publishing, is in
[**F50**](design-f50-consent-has-a-door.md).

- **Exit codes.** `0` success (including "nothing to do" and "nothing indexed"), `1` anything the runtime refused — disabled
  provider, missing artifact, a model mismatch — and `2` for argv errors, which is clap's doing. No command invents a code.

### A measured run of the vector half

One real `--features local-model` build against a three-note vault: the whole `np embed` report, then the search list it makes possible. Quoted because every line is a claim about what happened, and the table below says what each one means.

```text
model      embeddinggemma-2
outcome    nothing owed
seen       3
current    2
embedded   1
refused    0
busy-gap   0
errors     0
images     links 1 · embedded 0 · refused 1 (vision-unavailable 1)
verify     self-consistent, not verified
digest     not re-read: same size and mtime as the last check (295.5 MB); detects changed bytes, not a crafted mtime
threads    12 of 16 available (auto)
```

```text
0.7140 note   projects/timeline.md
0.6566 note   projects/brief.md
0.5703 note   index-notes.md
```

`np embed` prints one line per fact, in this order (measured output above):

| Line | Meaning |
| --- | --- |
| `model` | The id whose vectors this run read and wrote |
| `outcome` | What was left when the pass ended — `nothing owed`, or the arm that stopped it |
| `seen` / `current` / `embedded` | Notes considered, notes already vectorised for this model, notes encoded now |
| `refused` | Chunks over `max_tokens`: counted and named, never truncated |
| `busy-gap` | Work that appeared between the plan and the write; the next run picks it up |
| `errors` | Failures that did not stop the run — each is a finding, not noise |
| `images` | `links N · embedded N · refused N (class N …)` plus `unchecked` / `pruned` when they are non-zero. See below |
| `verify` | Whether this run re-hashed the artifact or took its stamp at face value |
| `digest` | The same claim in words, with the size it saw and what that check can and cannot detect |
| `threads` | Workers llama.cpp used, and whether `"auto"` or you chose it |
