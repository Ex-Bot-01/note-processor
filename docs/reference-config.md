# Configuration reference

Every key, its default, and what it refuses. The file is optional and read once per command; a partial file is fine.

> *Moved out of `README.md` on 2026-11-09, when the README became a document you read before installing rather than one you read after something broke. The wording is the same as it was there — including the dates, the measured numbers and the claims about what has not been measured — because those are the parts that carry weight.*


Optional, and read once per command from:

```text
$XDG_CONFIG_HOME/note-processor/config.toml     else ~/.config/note-processor/config.toml
                                                (Windows: %APPDATA%\note-processor\)
```

A partial file is fine — every key has a default. Two environment variables exist, and they **fill keys the file leaves out**;
a value in the file always wins, and an empty environment value counts as unset rather than as a choice.

The table below was checked against the structs on 2026-11-09 rather than copied from the README: every container carries
`deny_unknown_fields` (**F35**), so `Config`, `CatalogConfig`, `MarkerConfig`, `EmbeddingsConfig`, `ModelsConfig`, `SearchConfig` and `LogConfig` in
`crates/np-core/src/config.rs` *are* the key list — a key not in them cannot be written at all. That audit added two rows this table had
lost: top-level `data_dir`, and `models.auto_fetch`, which is one of the three kill switches the README names while omitting the key that
holds it. The count moves whenever a feature adds a key, so it is read off those structs rather than remembered: **24** leaf keys in total,
beside the six section headers.

| Key | Default | What it does |
| --- | --- | --- |
| `data_dir` (top level) | the OS data directory | Where indexes and artifacts live: `$XDG_DATA_HOME` else `$HOME/.local/share`; Windows `%LOCALAPPDATA%\note-processor`. An explicit value is an instruction, not a location the program moved, so F37's read-fallback never second-guesses it. `legacy_data_dir` sits beside it in the struct but is `#[serde(skip)]`: a diagnostic for stderr, never a key you write |
| `catalog.max_entries_per_file` | `600` | Entry budget for one catalog file before it shards |
| `catalog.continuation_indent` | `2` | Indent for wrapped continuation lines |
| `embeddings.provider` | `"none"` | `"none"`; `"local-model"` to embed in-process; or `"openai-compatible"` to take vectors from a self-hosted server (ADR 0012, [F53](design-f53-embedding-endpoint.md)). The server's address and key are **not keys**: they come only from `NP_EMBED_BASE_URL` and `NP_EMBED_API_KEY` in the environment np runs in |
| `embeddings.model` | unset — required by `local-model` and `openai-compatible` | For `local-model`, the id from `np models install`; there is no guessing, because an id nobody installed cannot own a vector. For `openai-compatible`, the name the server knows its model by (sent as `"model"`); vectors are stored under an id derived from it, the width and both prefixes, so changing any of them re-embeds rather than mixing vector spaces |
| `embeddings.dim` | the installed row's width — required by `openai-compatible` | A declared width that disagrees with the row is refused before any write. For the endpoint it is the width the server must answer with; a vector of any other width is refused |
| `embeddings.prefix_doc` | `""` | Read only by `openai-compatible`: text prepended to every passage sent to the server. A local model's prefixes come from its `models` row |
| `embeddings.prefix_query` | `""` | Read only by `openai-compatible`: text prepended to every search query sent to the server |
| `embeddings.max_tokens` | `1024` | Token budget per sequence. Over-budget chunks are **reported**, never silently truncated |
| `embeddings.threads` | `"auto"` | Worker count for llama.cpp: `min(cpus, max(min(cpus, 4), 80%))`, so 16 CPUs → 12 and a 2-core laptop → 2. An integer pins it; `0`, negatives and non-integers are refused. The reranker's scoring passes use the same count — a pair is batch work of the same shape |
| `embeddings.query_threads` | `"auto"` | Worker count for encoding a **search query**: `auto` is `min(embeddings.threads, 2)`. A query is one short sequence — on an idle machine two workers encode it nearly as fast as twelve, and on a busy one (an `embed` running beside a person typing) every extra worker waits for a core, which cost one measured search 8× its wall time and ~35× its CPU. An integer pins it; refused like `embeddings.threads`, naming this key |
| `embeddings.log_level` | unset, which means `warn` | How loud llama.cpp may be on stderr: `off`, `error`, `warn`, `info`, `debug`. Anything else is refused naming the key and all five. `NP_LLAMA_LOG_LEVEL` fills it when the file leaves it unset — it does **not** override a file that named one, the same precedence every other environment value here follows. It governs **every** load in the process, embedding model and reranker alike (`embeddings.*` is where the runtime's knobs live, and two switches for one stderr would let one load be quiet while the other was chatty for reasons nobody configured) |
| `models.base_url` | the compiled-in origin | Where `models fetch` may go. Mirrors are one line away; refusals never name a host |
| `models.auto_fetch` | `true` | Whether a command that needs the pinned artifact may fetch it when it is absent (**F38**). `--no-auto-fetch` refuses for one run and `NP_NO_AUTO_FETCH=1` outranks this file; only ids this build **pins** are ever fetchable, whatever the key says. Default-on is a product decision, not a serde convenience: the consumer of `np` is increasingly another program, and "call one command, get vectors" beats "call three and interpret three refusals" |
| `models.sha256` | unset | Read into config (`NP_MODELS_SHA256` fills it when the file omits the key). Nothing in the fetch path consults it today, so it does **not** replace a pin — see `docs/design-m2-local-embeddings.md` §12 rule 7's note |
| `markers.done`, `markers.paused` | built-in lists | Strings that classify checklist items when the catalog renders them |
| `search.mode` | `hybrid` | Which lists `np search` ranks by: `hybrid`, `semantic` or `keyword`. `--mode` overrides it for one run; a fourth spelling is refused, naming the three (**F35**'s rule) |
| `search.rerank` | `false` | Whether to reorder the top of the result list with a cross-encoder (**F51**). Off means off in both senses: nothing reorders, and nothing downloads — `[models] auto_fetch = true` fetches the embedding model a scan needs and will not fetch a reranker behind this key's back. Turning it on without the artifact warns and answers in retrieval order; asking for it with `--rerank` refuses instead |
| `search.rerank_top_n` | `5` | How many of the top hits to score. `1` to `64`; anything else is refused naming the key and the range, because a stage that scores every candidate stops being a stage and becomes a batch job — and because `0` would load a 635 MB model to reorder nothing. Retrieval depth rises to cover it, so `rerank_top_n = 25` with `--limit 5` scores 25 candidates and still prints 5 |
| `search.rerank_text` | `title-body` | Which text of a note the reranker reads: `title-body` scores the title, a newline and the body; `body` scores the body alone. Both exclude front matter, and both leave a titleless note starting at its first real line rather than at a blank one — the switch is about whether a title helps, not about padding. Independent of `[embeddings] provider`: the stage reads strings out of the index |
| `search.rerank_max_tokens` | `2048` | The most tokens one scored pair may hold — query, note and the separators between them. A longer note is cut to fit, never refused. `2048` is the whole scoring window and keeps every reranked order exactly as before; a smaller budget trades how much of each note the reranker reads for speed, since a pass costs more than linearly in its length (measured on long notes: 2048 → ~34 s, 1024 → ~16 s, 512 → ~7.5 s for five pairs). `64` to `2048`; anything else is refused naming the key |
| `log.level` | unset, which means `warn` — and nothing on stderr | How loud diagnostics may be: `off`, `error`, `warn`, `info`, `debug`, `trace`, or the same comma grammar `NP_LOG` takes (`warn,np_core::scan=off`) with whole target names as filters. A bad level is refused naming the key. **A flag outranks this key and this key outranks `NP_LOG`**, which is the precedence every environment value here follows; whatever won says so once on stderr (`log level info from config.toml`). Levels, targets and every rule token: [`docs/reference-diagnostics.md`](reference-diagnostics.md) |
| `log.file` | unset, so no file | Path for the JSONL log — one object per line, machine-readable, every record that passed the filter. Created if absent, appended if present, and its parent directory is created the way the data dir is. An unopenable path warns once and the command runs on: a sink that fails is not a reason for work to stop |
| `log.max_bytes` | `8388608` (8 MiB) | The budget for **the file**, not the run, counted from the bytes already on the path — so a log that filled in an earlier run stays full instead of gaining one record per invocation. Spending it writes one final `log full` record with the size and the remedy (`delete the file to continue`) and then stops; there is no rotation, because a half-finished rename is a worse story than a log that stops honestly. Several processes writing to one path share that budget: each re-reads the file's size every 16 records, so the file ends about fifteen records per writer past the limit rather than one budget per writer. A non-integer is refused at load; `0` creates the file and writes nothing to it |

```toml
[embeddings]
provider = "local-model"
model = "embeddinggemma-2"
# max_tokens = 1024        # per-sequence budget; over-budget is reported, not truncated
# threads = "auto"         # or an integer
# query_threads = "auto"   # workers for one search query: auto = min(threads, 2)
# log_level = "warn"       # off | error | warn | info | debug — llama.cpp's stderr volume

# …or vectors from a self-hosted OpenAI-compatible server. Its address and key live in the environment,
# never here: NP_EMBED_BASE_URL (with or without /v1) and, if it wants one, NP_EMBED_API_KEY.
# [embeddings]
# provider = "openai-compatible"
# model = "my-embedding-model"   # the name the server knows
# dim = 1024                     # required: the width it answers with
# prefix_doc = ""                # optional, prepended to every passage
# prefix_query = ""              # optional, prepended to every query

[catalog]
max_entries_per_file = 600

# [search]
# mode = "hybrid"          # hybrid | semantic | keyword — `np search --mode` overrides it per run
# rerank = false           # cross-encoder second pass (`np search --rerank`); needs the pinned reranker installed
# rerank_top_n = 5         # how many top hits to score: 1 to 64
# rerank_text = "title-body"  # title-body | body — which text of a note the model reads
# rerank_max_tokens = 2048 # tokens per scored pair: 64 to 2048; smaller is faster and reads less of a long note

# [log]
# level = "warn"           # off|error|warn|info|debug|trace, or 'warn,np_core::scan=off'
# file = "/var/log/np.jsonl"   # JSONL; unset means no file. No `~` expansion: an absolute path is a path
# max_bytes = 8388608      # budget for that file; when spent, one `log full` line and stop
```
