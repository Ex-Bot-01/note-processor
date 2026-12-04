# M2 local embeddings: running EmbeddingGemma-2 inside `np`

Status: **draft v2, revised after design review** (2026-10-29). The review verdict was *build-with-corrections*: seven
P1s, all of them corrections to this document rather than to the plan's shape. They are folded in below; §11 lists what
changed and which of the reviewer's claims I verified myself, because two of them — one about a locked decision, one
about a runtime claim — were load-bearing and one of mine was wrong.

Supersedes the "transport + benchmark" round planned in `docs/design-m2-embeddings.md` §9; that plan assumed an
OpenAI-compatible `/v1/embeddings` endpoint, and the human answered that it does not exist and is not wanted (§10 there).

Model facts below were read from Hugging Face's public API and GGUF metadata on 2026-10-29, unauthenticated; runtime
facts were read from a shallow clone of `ggml-org/llama.cpp` at `0ac1a7f` (2026-10-29) and the crates.io sparse index.
Cost figures are questions for §8's benchmark, never promises.

## 1. What changed, and what round this is

Embeddings are **local**. The application loads the model, runs it on CPU, and writes vectors — with no network at all.
The LLM API is for phase 2 (chatting with notes) and indexing must work fully without it. Network appears once: setup,
to obtain the artifact.

So round 4b is not "HTTP transport + benchmark". It is **a local inference provider + the benchmark that says whether
this machine can carry it**. Same discipline as every other round: a seam with tests, a refusal path, and a measured
number before any claim.

**Non-goals for this round:** semantic search UI, `cluster` columns, hybrid keyword+vector ranking, GPU, a resident
model server/daemon, incremental embedding during `np scan`, and anything at all in phase 2. This round ends with
`np embed <ws>` producing vectors — **verified against a reference only if one can be obtained (§7); otherwise reported
as self-consistent, not verified** — plus a throughput number judged against the threshold in §8.

## 2. The decision that matters: what actually runs the model

Three ways to execute EmbeddingGemma-2 in Rust. What is now *evidence* rather than recollection is marked ✓; what is
still a claim to check at pin time is marked ⚠.

| Option | Evidence-backed advantage | Real cost |
| --- | --- | --- |
| **(a) llama.cpp over GGUF**, via FFI bindings | ✓ the artifact declares `general.architecture = gemma-embedding2` (read from the first KB of `embeddinggemma-2-Q8_0.gguf`, which also reports `general.size_label = 271M`, `license = apache-2.0`); ✓ llama.cpp at `0ac1a7f` knows that architecture — `LLM_ARCH_GEMMA_EMBEDDING2` in `src/llama-arch.cpp`, build cases in `src/llama-model.cpp`, and the artifact pair is named in `tests/test-model-resolution.cpp`; ✓ pooling is *declared by the file* (`gemma-embedding2.pooling_type`) and read from metadata (`LLM_KV_POOLING_TYPE`), not guessed; ✓ a maintained Rust binding exists (`llama-cpp-2`, latest `0.1.160`, non-yanked, static build by default with `dynamic-link` available); ✓ tokenizer ships inside the artifact — no second implementation to keep in byte-agreement | A C/C++ build enters the dependency graph on three platforms under `--locked`. ⚠ support must exist **at the llama.cpp revision the chosen crate vendors**, not at upstream HEAD — checked in R6b0 by grepping the vendored source, not by trusting a changelog. FFI safety boundary we own. Upstream revision churn |
| **(b) ONNX Runtime** via `ort` | Prebuilt runtime, no model-code compile | Not "free": `ort` fetches prebuilt runtime binaries at build time — network plus reproducibility questions on three release OSes instead of a compiler. The published ONNX repo's `.onnx` files are 0.2–0.5 MB stubs with weights in external-data shards, and **`install` has no multi-file path today** (`Install { source, sha256 }` is one file, one digest, stored as `<dir>/<id>`). Tokenizer re-implemented in Rust; pooling and normalisation ours to get right |
| **(c) candle (pure Rust)** | No foreign toolchain, everything inspectable | ✓ `candle-transformers/src/models/mod.rs` on `main` lists `gemma`, `gemma2`, `gemma3`, `gemma4`, `paligemma`, `quantized_gemma3`, `recurrent_gemma` — **no `embedding_gemma2`**. We would write a 24-layer GQA decoder (`hidden_size = 512`, 4 heads / 2 KV, `head_dim = 256`), the sliding-window pattern and the projection to the stored width ourselves, with no reference implementation to check against |

**Recommendation: (a), behind a cargo feature.** The model's publisher ships the exact artifact, llama.cpp implements
that architecture today, and both alternatives move correctness risk into code we own — and this project's whole posture
is that derived data must be *provably* derived from the bytes.

Feature-gating (`np-core/local-model`) keeps default `cargo test --workspace` free of a C++ build, which protects every
gate in the standing list. A feature nothing compiles rots, and what rots silently is specific: clippy lints inside
`cfg(feature)`, rustdoc warnings in gated docs, and artifact-gated tests whose early return is indistinguishable from a
pass forever.

**Status, 2026-10-30.** R6b0 shipped steps 1–4 as the `feature-local-model` job — `ci.yml:84`, `:86`, `:95`, `:117` — on
**`ubuntu-latest` only**. The Windows row this paragraph promised ("one CI step per OS row") is **still owed**, and
deliberately so: `build.rs` refuses to build the feature off Linux (§14), so a Windows step today would record a written refusal
rather than a compile. What used to be true here — "`.github/workflows/ci.yml` has no `--features local-model` row at all" — is
history now, kept because §9's round table points at it (Scope B review P1-1 caught this paragraph still asserting it in the
present tense, four lines above the job that disproves it).

1. `cargo check --locked -p np-core --features local-model` — compile-only, **ubuntu today** (the Windows row is the owed half
   named above);
2. `cargo clippy --locked -p np-core --features local-model --all-targets -- -D warnings`;
3. `RUSTDOCFLAGS="--deny warnings" cargo doc --locked -p np-core --features local-model --no-deps`;
4. `cargo test --locked -p np-core --features local-model` where anything needing a real artifact prints a named
   `NOT COVERAGE: <test> — no artifact` line and returns (the F18 precedent), and the job greps that line into its log so
   "compiled, never ran" is written on the record instead of implied. **The first version of that step did not achieve it**
   (Scope B review P1-3): libtest captures a passing test's stdout and discards it, so measured under the exact CI command with no
   artifact the count was **0**, and 12 only with `-- --nocapture`. The step now passes `-- --nocapture` and prints the count.

**Release builds keep the feature OFF** until R6d lands and a Windows build of it has been recorded once in CI. Shipping
release binaries whose heavy path was compiled on one OS only would be F18's mistake with a different noun.

The benchmark can falsify this choice; if resident cost or throughput is unacceptable, (b) is the fallback and §3's seam
is what makes that a swap rather than a rewrite.

## 3. The seam, and what stays true either way

`np_core::embed::Embedder` already exists (`model_id`, `dim`, `embed(&[&str]) -> Vec<Vector>`). The local provider
implements it and nothing else in the tree learns that inference happened:

- **Constructed from the installed `models` row — not from a bare path.** `(id, dim, prefix_doc)` plus the artifact path.
  It prepends `prefix_doc` itself, and its `model_id()` *is* that row's `id`, so no second source of identity exists.
  This is forced by the shape of the trait: `embed(&self, texts: &[&str])` takes no prefix argument, so if the
  constructor does not carry the row, either the prefix is never applied or every caller re-implements it — and the
  parent design §3 already rules "a provider that ignores prefixes is a bug".
- **Loading is explicit and bounded.** One load per process, never per note; the provider holds the model and releases it
  on drop. A per-note load is the mistake this bullet exists to prevent.
- **`embed` takes a batch, returns one vector per text, in order**, each L2-normalised *as our asserted property* (§7's
  unit-norm test), not as a library default we hope was switched on.
- **Errors typed, secret-free, input-free**: artifact missing/unreadable (existing `ModelError`), artifact not loadable,
  token budget exceeded (§5), runtime error with a bounded message, dim mismatch (§6). None formats note text into the
  message — a vault is private and an error log outlives the run.
- **The `none` provider stays what it is**: default, refuses, holds nothing, contacts nothing.

## 4. Model identity: a vector must say which artifact made it

`models.id` is already the key `embeddings.model` quotes, and `install` already takes `--dim --sha256
--prefix-doc --prefix-query`. Two rules follow, both cheap now and expensive later:

1. **Quantisation is part of identity.** A Q8_0 artifact does not produce bit-identical vectors to BF16 — same meaning,
   different bytes. So the id carries it: `embeddinggemma-2-text-q8_0@1` (28 chars; `validate_id` accepts `[a-z0-9._@-]`,
   so it installs). Re-installing a different quantisation is a *different model row*, and its vectors coexist instead of
   masquerading as an update.
2. **Prefixes are part of identity, not tuning** — and `install` already enforces the shape of that rule: it refuses an
   existing id whose whole declared tuple differs (`dim`, `sha256`, and both prefixes), writing nothing. A prefix change
   therefore cannot drift under a live id; it forces a new id, which is what this rule wants.

**What `@n` means, stated completely** (vectors have no per-row analogue of `chunks.chunker`, so the version has to carry
it): `@n` changes whenever anything on our side would change vector bytes — **prefix, pooling mode, normalisation, and the
truncation in §5**. The current number lives in one constant in `np-core`, named in the design and asserted by a test that
installs two ids differing only in `@n`. Otherwise a later pooling fix is undetectable against 18k existing rows — the
F15/D1 class of defect.

`[embeddings] model = "…"` must name an installed row before anything embeds; naming something absent is a refusal with
the id in it, never a silent no-op (that is `provider = "none"`'s behaviour and must not become the local one).

## 5. Width, tokens, prompts: what a vector actually is

**Stored width is 768 — amended by the human on 2026-10-29.** The decision this section was written to protect was "512-d
via MRL truncation" (spec `:84`/`:234`/`:346`, `todo.md`), and draft v2 recorded it as locked while noting that the model's own
`1_Pooling/config.json` says `embedding_dimension = 768`. The human has chosen native width. Precise about what carries that
amendment, because a design doc claiming agreement it has not verified is the defect this document has now committed twice:
**`todo.md`'s locked list and this section carry it; the spec keeps its 512 text as history**, deliberately unedited (it records
what was decided on 2026-10-23), and every other site that said 512 — §9's gate, §10's question to the human, `crates/np-core/tests/embed.rs`'s
`LOCAL_DIM`, the parent design's pricing lines — is corrected or annotated rather than left to argue. What changed underneath is
worth keeping in plain sight, because it is why the number was ever contested:

- **Cost, restated honestly:** a row is 768 `f32` = **3072 bytes**, so ~18k chunks is ≈**55 MB** rather than the 37 MB the
  parent design priced. That is still small; it changes no architectural choice here.
- **Truncation stays available, and cheaper than a re-embed — with three preconditions that make it its own design.** Google's model card for `embeddinggemma-2` states MRL support
  natively — "truncated embeddings across 128d, 256d, 512d, and 768d … up to a 6x reduction in vector storage costs with
  minimal impact on quality" — which *closes the open question draft v2 left for R6d*: the sub-vectors are trained, not an
  accident of slicing. So if 55 MB becomes a problem, narrowing is a **re-store of vectors already in the table** (slice to
  N, re-normalise) rather than a re-embed — no model run at all. It is not free: it changes model identity (§4), so it means
  a new `@n` and a migration over stored rows, and cosine comparisons must never mix widths. Order still matters if it ever
  happens: mean-pool → L2-normalise → slice → **re-normalise** (slicing first leaves a non-unit vector). The preconditions,
  because "just re-store it" understates the work and R6c should not discover them under pressure:
  - it writes **new rows under a new id** (`PRIMARY KEY (chunk_id, model)` plus §4's identity rule leave no other option), so
    peak cost during the migration is wide *plus* narrow — ≈92 MB for 18k chunks — and the saving only lands when something
    deletes the old id's vectors, which §6 currently forbids ("no command deletes a `models` row today"). The migration and the
    bulk-delete rule have to be designed together.
  - the new row has **no artifact**, i.e. `sha256 IS NULL`, and today only `install` creates rows and it always writes a digest.
    So narrowing needs a row-creating path that is not `install`.
  - **No round between R6a and R6d performs this.** It gets its own design section when a real storage problem exists.
- **Window, now cited rather than reasoned about.** The card gives **8,192 tokens** of context for this model. Draft v2 said
  "nothing here reads a trained window"; it does now. Consequences then: `embeddings.max_tokens`'s default of 2048 sits comfortably
  inside it, and `MAX_EMBEDDING_TOKENS = 32_768` **exceeds what the model can attend to** — recorded as a bound to tighten to
  8,192 in R6b2 alongside the enforcement test, not silently left generous. (Both numbers have moved since, and neither moved the way this
  sentence predicted: decision B below sets the ceiling from the context we build rather than from the card.) (`max_position_embeddings = 262144` in
  `config.json` is a RoPE/train-length property, not a usable embedding window; §5's refusal posture does not depend on which
  of the two numbers you read.)
  **Annotated by R6b1 (2026-10-30), because this sentence is stale and I would rather mark it than let the next round re-derive
  it:** the tightening already landed — `crates/np-core/src/config.rs` declares `MAX_EMBEDDING_TOKENS: usize = 8_192`, which is
  *(annotated again the same day by decision B: that line now reads `4_096`, and the number stopped being a card fact at all — it is
  the width of the context we build, paired with `REQUESTED_CTX` by a compile-time assert. Read the sentence above as R6b1 wrote it,
  not as the current state: Scope B review P1-2 found this exact line convincing a merge reviewer that decision B had not landed.)*
  §9's pre-round row, not R6b2's. What R6b2 still owes is the enforcement test over prefix + text + specials, not the constant.
  The R6b1 brief repeated this document's 32 768-era framing as "conflicts with `MAX_EMBEDDING_TOKENS = 8_192`"; the code half of
  that was already true and the prose half was not.
- **Whole model = two files, and they do carry both encoders — measured, not assumed.** The card describes 740M parameters:
  a 270M text backbone plus selectively loadable vision (170M) and audio (300M) encoders into one 768-d space. In GGUF that is
  `embeddinggemma-2-Q8_0.gguf` (309.9 MB) **plus** `mmproj-embeddinggemma-2-Q8_0.gguf` (554.8 MB) = **864.7 MB**. A design
  review reasonably suspected the pair of being vision-only — an `mmproj` is usually a vision projector, and no file in that
  repo is named for audio. The mmproj's own header settles it: it declares **both** `clip.has_vision_encoder` and
  `clip.has_audio_encoder`, with `clip.audio.*` geometry alongside the vision keys (read from the served bytes, 2026-10-29).
  So the pair satisfies "the whole model"; no third download exists or is needed.
- **And a claim of mine was too strong — corrected the same way.** §12's first draft said there was "no image→embedding path
  in llama.cpp's multimodal layer" at `0ac1a7f`. What I had actually checked was one tool's headers. Checked properly:
  `mtmd_encode_chunk()` exists and returns embedding vectors (`mtmd.cpp`: `mtmd_encode_chunk_impl(..., std::vector<float> & out_embd)`),
  and the pinned binding exposes the surface — `llama-cpp-2 0.1.160` ships `src/mtmd.rs` with `MtmdContext::{support_vision,
  support_audio, encode_chunk}` and `MtmdBitmap::from_audio_data`. **What is still unproven** is the thing that actually matters
  to us: a *pooled 768-d embedding over mixed text-and-image tokens* for `LLM_ARCH_GEMMA_EMBEDDING2`, rather than image features
  injected into a generative run. That is a spike with a name (R7c below), not a doc assertion either way — and it is the honest
  reason to build the two-file plumbing before promising image search.

Pooling itself comes from the artifact: `pooling_mode = "mean"`, `include_prompt = true`, output `last_hidden_state`,
then a normalise module — and the GGUF declares `gemma-embedding2.pooling_type` for the runtime to read. The mean must be
over real tokens, not padding; that is what an attention mask is for, and it is invisible until recall is bad, which is
why §7 tests batch invariance rather than trusting it.

**Token budget.** `max_position_embeddings = 262144` is not a licence to embed a 200k-token file. (That framing is draft-v2
reasoning: the parenthetical here used to say "nothing here reads a trained window", and it does now — `ModelFacts::n_ctx_train`,
measured in the table below. Scope B review P2-4 flagged the old and new claims sitting four lines apart.) The posture stays
refuse-loudly:

- `embeddings.max_tokens` (**default 1,024** since §5's decision B; 2,048 when R6a added it, together with its default-when-absent; note `EmbeddingsConfig`
  is `#[serde(deny_unknown_fields)]`, so before R6a writing that key was refused naming key and file, and R6a is the round that
  changed it — past tense now, because "today" outlived its round: Scope B review P2-3) applies to **what the model actually sees**: `prefix_doc` + chunk text + special tokens, since
  `include_prompt = true` means the counted sequence is not just our bytes.
- An over-budget chunk is a **reported** condition, never a silent truncation: truncation stamps
  `source_hash = <the whole chunk's digest>` on a vector that read a prefix — a row claiming currency for bytes it never
  saw, which is this milestone's recurring failure.
- The chunker's `MAX_CHUNK_BYTES = 1800` makes overflow *unlikely* for prose (a token is at least one byte of the text it
  came from), but that is an observation with holes, not a theorem: SentencePiece/NMT normalisation can expand bytes, so
  the bound is on normalised bytes rather than stored ones; and prefix plus specials cost tokens that come from no chunk
  bytes at all. Keep the fence because it is cheap — **not** because the case is unreachable. R6d measures real
  bytes-per-token on this corpus and says which world we live in; moving the cap into the chunker instead would cost a
  `CHUNKER_VERSION` bump (re-cut ~18k rows *and* re-embed them) for a budget no measurement has yet shown to bite.

Query-time prefixes belong to phase 2; `install`'s `--prefix-doc/--prefix-query` are stored now so the row is complete
when that round needs them.

### The artifact's own header, measured (R6b1, 2026-10-30)

Until R6b1 every number above was a citation from a model card or a `config.json`. `crates/np-core/src/local_model.rs` now reads
the shipped GGUF through the pinned runtime's own accessors, and both readings — parsing the file's KV section directly, and
loading it through llama.cpp v0.8.0 — agree. Artifact: `$HOME/models/embeddinggemma-2-Q8_0.gguf`, **309,855,456 bytes**,
`sha256 = 2188ac1deca4b77dffefd603c2776a9d76d9d74ec01841392982ebb840b09135`, GGUF v3, 413 tensors, `general.file_type = 7` (Q8_0),
46 KV pairs.

| Header key | Measured value | What it decides here |
| --- | --- | --- |
| `general.architecture` | `gemma-embedding2` | the reason v0.8.0 is the pin; the tree really does resolve it — the load succeeds |
| `gemma-embedding2.embedding_length` | 512 | internal width, and what `llama_model_n_embd_inp` answers. **Not** the stored width |
| `gemma-embedding2.embedding_length_out` | **768** | what `llama_model_n_embd_out` answers, and therefore what a declared width is compared against (§6's refusal) |
| `gemma-embedding2.context_length` | **262,144** | `llama_model_n_ctx_train`. Was an open question; closed by decision B below — it is *not* our ceiling |
| `gemma-embedding2.pooling_type` | 1 (MEAN) | the context resolves `UNSPECIFIED` to this, so we read it and never override it; a context answering `NONE` is refused as "cannot produce a sentence vector" |
| `gemma-embedding2.attention.causal` | `false` (BOOL) | bidirectional, as an embedding model needs |
| `tokenizer.ggml.model` | `gemma4` | v0.8.0 knows the pre-tokenizer type; R6b2 gets tokens out of this vocabulary |
| `tokenizer.ggml.add_bos_token` / `add_eos_token` | **true / true** | R6b2's token count must budget **two** specials, not one — the case §5's "prefix + chunk + special tokens" line keeps threatening to get wrong |
| `tokenizer.ggml.tokens` | 262,144 entries | `llama_vocab_n_tokens`; valid ids are `0..262_144` |
| `gemma-embedding2.block_count` | 24 | sanity only (`n_layer`) |
| `general.size_label` | `271M` | the "300M" of older prose is the family, not this file (§13's price list) |

**Was an open question; closed below.** The artifact declares a trained window of **262,144 tokens** while the ceiling we refuse at
was **8,192** (taken from the model card's attention window). Three readings were possible: the card is right and `context_length` is a
RoPE train-length nobody can spend on one embedding; or the window really is usable and 8,192 leaves recall on the table for long notes;
or the number is aspirational and llama.cpp refuses or degrades long before it. R6b1 could not distinguish them — it loads the file and
never submits a token — so `ModelFacts::n_ctx_train` reports the artifact's number next to (not instead of) our own bound, which is still
true and still worth doing: a refusal that names the wrong limit wastes the reader's time.

### R6b2 measured what a token costs (2026-10-30) — the ceiling is now priced, not cited

R6b2 submits tokens, so the question above finally has evidence attached. On this host, `GGML_OPENMP = OFF`, one loaded model:

| Input | Tokens | Decode |
| --- | --- | --- |
| ~500-token note | 543 | **3.85 s** (141 tok/s) |
| ~2,000-token note | 2,163 | **18.0 s** (120 tok/s) |
| over the context window | > 8,192 (4,096 until decision C below) | refused before decoding — see below |

Three things follow, and they are separate decisions:

1. **The runtime's usable window is the window we ask for, not 262,144** — 4,096 when this was written, **8,192 since decision C**.
   `load` sets `n_ctx = n_batch = n_ubatch = REQUESTED_CTX`, because this
   artifact is an encoder — `create_memory` returns null for `LLM_ARCH_GEMMA_EMBEDDING2` (`src/llama-model.cpp:2825`; measured through our
   FFI, `llama_get_memory(ctx)` is `(nil)`) — so `llama_decode` diverts to the encoder path (`src/llama-context.cpp:1845-1847`) and *that*
   path asserts `n_ubatch >= n_tokens` at `src/llama-context.cpp:1631`. `GGML_ASSERT` is `GGML_ABORT` even under `NDEBUG`, so with llama.cpp's
   default 512 a 600-token sequence exits 134 rather than returning anything. (An earlier draft of this subsection blamed the decoder's
   asserts at `:1918`/`:1920`, which never run here — R6b2 review P1-1.) So today the honest ceiling is the window, and `embed_text` refuses
   between the two numbers — `TokenBudgetExceeded` over `embeddings.max_tokens`, "the sequence is longer than this context can hold"
   above the window. **Since decision B that band is empty for a validated config** — both numbers are 4,096 as of B and 8,192 as of C,
   and the compile-time assertion is what keeps them equal through a retune. The window refusal
   still earns its place twice over: an artifact trained narrower than `REQUESTED_CTX` makes `window()` the smaller bound, and a direct
   `embed_text` caller may pass any budget it likes — which is how `tests/local_embed.rs` reaches this arm. R6c should not design a report
   state for a config-reachable case (Scope B review P2-6). Raising `MAX_EMBEDDING_TOKENS` toward 262,144 means raising `REQUESTED_CTX` in
   the same change, and §14's curve says what that costs: **+458 MiB** of peak RSS at 4,085 tokens, **+1,058 MiB at 7,999** (measured
   2026-10-30 with `nctx=8192`), growing from there.
2. **Cost rises with length, and it is slow enough to matter.** Measured points: **543 tokens in 3.85 s (141 tok/s)** and **2,163 tokens in
   18.0 s (120 tok/s)**. Everything beyond them is **extrapolation on a falling rate**, not measurement — including the headline that
   `max_tokens = 8,192` would cost roughly a minute per chunk (~63 s at 130 tok/s, more if the decline continues). **That extrapolation has
   since been measured**: decision C's re-pin ran 7,999 tokens through an 8,192-wide context in **101 s (≈79 tok/s)** at peak RSS 1,478 MiB —
   the decline was steeper than interpolated, so quote the measurement and not the estimate. The two original points also price the
   default: 2,048 interpolates to a ~16-second worst case between them (it is not itself a measured length).
3. **Throughput, not the window, is what a corpus feels.** 5,000 notes × 500 tokens ≈ 2.5 M tokens ≈ **5.3 hours** at this rate,
   single-process. That is R6d's problem (OpenMP A/B, batching across texts in one decode — `embed_text` is deliberately one decode per
   text today), and it is the number worth optimising, because no ceiling choice changes it by more than a factor of a few.

### Decision C, later on 2026-10-30 — back to 8,192, with the window moved up to meet it

The human asked for the 8,192 ceiling back after the whole-branch review landed. Honouring that *coherently* meant moving two constants,
not one: a ceiling of 8,192 over a 4,096-wide context is exactly the config-that-lies decision B existed to remove (a `max_tokens = 6000`
would parse, validate, and then be refused by the window sentence). So `REQUESTED_CTX` went to 8,192 beside it, and the compile-time
assertion that pairs them stayed exactly as written — it is what makes "raise one" impossible without "raise the other".

| Key | Decision B | Decision C | Why |
| --- | --- | --- | --- |
| `MAX_EMBEDDING_TOKENS` | 4,096 | **8,192** | the human's call, and now a number the runtime can actually spend |
| `local_model::REQUESTED_CTX` | 4,096 | **8,192** | moves with the ceiling; measured before asking for it (below) |
| `DEFAULT_EMBEDDING_TOKENS` | 1,024 | **1,024** — unchanged | the ordinary chunk is still ~500 tokens (`MAX_CHUNK_BYTES = 1800`); raising the default would pay the tail cost on every note |

What was measured first, on this host, with `crates/np-core/tests/probes/decode_probe.c nctx=8192` (the argument and the built-width readback
printed in its output were added for this decision):

* **an 8,192-wide context costs nothing at rest**: a 133-token sequence peaks at 429,248 kB against a 429,528 kB model-open baseline — +0 MiB.
  §14's rule held: the compute buffer is touched per forward pass, not reserved per window;
* **a near-ceiling chunk is expensive**: 7,999 tokens, rc 0, `‖v‖` finite, peak **1,513,380 kB (1,478 MiB)**, **+1,058 MiB** over baseline
  (R6d re-measured this through the Rust API rather than a C probe: 7,992 tokens at **1,525,500 KiB**, and exactly 8,192 at
  **1,558,172 KiB** — same shape, +3 % for the wider sequence, which is what makes the number trustworthy across both paths),
  **101 s** wall. On an 8 GB machine that is the difference between indexing and swapping *while* a long chunk runs, which is why the default
  stayed at 1,024;
* **the built context matches the request**: `llama_n_ctx` = 8192 and `llama_n_ubatch` = 8192, the A1 review P1-1 readback — so the refusal
  added in that round stays silent here and fires only if a future build shrinks under us.

### Decision B, taken 2026-10-30 — the ceiling follows the build, not the card *(superseded the same day by decision C above; kept because the reasoning about drift is what C preserved)*

The human chose **option B** from the three priced above, with those numbers in front of them and "we can change it later if it is not
sufficient" attached. Concretely:

| Key | Before | After | Why this value |
| --- | --- | --- | --- |
| `MAX_EMBEDDING_TOKENS` (config ceiling) | 8,192 — the model card's attention window | **4,096** | equal to the context this build creates (`local_model::REQUESTED_CTX`). A ceiling above the window is a config that parses happily and is then refused at run time by a different sentence, so it is not generous but misleading. Length also costs RAM super-linearly here (**+458 MiB** over the C baseline at 4,085 tokens) on the class of machine this tool targets |
| `DEFAULT_EMBEDDING_TOKENS` | 2,048 — justified by chunk-byte arithmetic | **1,024** | ≈**8 s** of CPU per worst-case chunk at ~120–141 tok/s (interpolated between the two measured points; say so when quoting it), and a real corpus sits nearer the fast end. **Superseded for this shape on 2026-10-31 by a measurement of the shape itself** (`crates/np-core/tests/local_window.rs`): a `MAX_CHUNK_BYTES` chunk counts **403 tokens** and decodes in **2.61 s** — **155 tok/s**, about three times the interpolated figure, because that line was drawn between probe points at far longer sequences where attention cost dominates It still leaves room for `prefix_doc` + two specials over a 1,800-byte chunk, so the old justification becomes slack rather than headroom |

**Why this is revisitable rather than provisional.** Both are config-level numbers with no stored data behind them yet: raising the default is
one key per workspace, and raising the ceiling is a constant plus a re-measurement. What must not happen is drift between the ceiling and the
window, so `local_model` carries a compile-time assertion that `MAX_EMBEDDING_TOKENS <= REQUESTED_CTX` — outside `#[cfg(test)]`, like the FFI
layout pins, because a test-only check lets two constants in two files drift apart in a build that still compiles. Raising the ceiling means
raising `REQUESTED_CTX` in the same change and re-reading §14's RSS curve; that friction is the point.

**What it does not settle.** Whether 262,144-token embeddings would improve retrieval on long notes stays unmeasured, and the honest statement
is that we refuse above the window (8,192 today) because that is what one decode can hold here — not that the model cannot represent more. The
follow-up named
above also survives: this is a **global** constant doing a **per-model** job, and a second configured model (the spec's MiniLM, ~512 tokens)
needs the check moved beside the provider. And recall on long notes is bounded by *chunking*, not by this number: a 3,000-token note becomes
several embeddings whatever the ceiling says, so if long-note retrieval is the worry, the lever is chunk overlap and ranking, not `max_tokens`.

## 6. `np embed <workspace>`: what it writes, and what it must never do

A new command, deliberately **not** part of `np scan`: the scan wraps its whole write pass in one transaction
(`unchecked_transaction()` … `tx.commit()`), so unbounded model work inside it would leave a concurrent `np` waiting out
`busy_timeout` — which is what the parent design §5 forbids.

> **Shipped as (R6c1, 2026-10-31, `crates/np-core/src/embed_run.rs`).** Three things differ from the plan text above, and
> each is a decision rather than an oversight:
>
> * arm (iii) says **`np models install …`, not `np models fetch`**. §14's division of labour stands — fetching is R7b's
>   job and still does not exist — so naming the fetcher would send a reader to a command this build has never had. The
>   sentence names the one path that works (`models install` with its real flags) and says plainly that fetching is not
>   implemented here. When R7b lands, it renames nothing; it adds the missing option.
> * arm (iii) is evaluated **after** the currency read, so a workspace with nothing owed exits 0 whether or not the
>   artifact exists. That is exit state (i) as written above ("nothing owed → success") taking precedence over a complaint
>   about a file no work was waiting on; `np scan`'s warnings are unaffected either way.
> * **the token budget is enforced in §4's runtime, not here.** Nothing in `embed_run` counts tokens: pricing a sequence
>   needs the model's tokenizer, which lives behind `local-model`. The writer relays
>   [`EmbedError::TokenBudgetExceeded`](../crates/np-core/src/embed.rs), retries an over-budget batch member by member so
>   its batchmates still land, and counts what it refused. §5's "reported, never truncated" is unchanged; the check moved.
>
> **Amended 2026-10-31 (R6c2, A′) — who dresses a chunk.** The bullet above about the stamp covering "the exact bytes the
> provider receives" was written while `embed_run` applied `prefix_doc` itself. Wiring the real runtime made that wrong:
> [`LocalEmbedder`] applies the row's prefix too, so documents reached llama.cpp with the instruction **twice** and the
> stamp covered one copy (R6c2's P1). The seam now asks the provider: [`Embedder::model_inputs`] is a required trait
> method, `embed_run` stamps what it returns and hands [`Embedder::embed`] the raw chunk text. Consequences worth
> recording: a provider that changes its dressing invalidates its own stored vectors by construction rather than by
> convention; `prefix_query` stays out of it, because a query vector is not comparable with a stored one (§3) and is
> reachable only through `embed_as(TextKind::Query)`; and the two provider shapes in `local_model` declare their inputs
> through one private function, asserted equal against a real artifact so the rule cannot be spelled twice again.

- **It reads chunking; it never writes it.** No `chunks` rows, no `EMBED_VERSION_KEY`. It is one reader of the scan's
  output, not a second path through it (the F19 ruling's shape).
- **Owed = per-row currency, liveness-fenced.** A chunk is owed when its text digest has no matching vector for the
  configured model id — and the query joins `files.state = 'ok'`, so **a stale note's chunks are never owed (backlog D3)**.
  Without that join this command is the first production reader to compute vectors for a deleted file's text and report
  them current; `db.rs`'s own doc says a gone file keeps `state = 'stale'` with every child row intact, so the rows are
  right there looking embeddable. R6c ships a fixture with one stale note.
- **Model work never runs inside a transaction.** Infer the batch, *then* open one to write it. Bounded transactions —
  one per batch, not one per corpus — so an interrupted run leaves a consistent database and the next resumes; idempotent
  through `upsert_vector`'s `ON CONFLICT`.
- **`SQLITE_BUSY` is a reported gap, never a silent skip**: non-zero exit, nothing stamped for that batch. With
  `BUSY_TIMEOUT_MS = 1800` and the scan holding its write lock across its pass, an embed running beside a scan will hit
  this; the test is that a scan still succeeds while an embed sits between batches.
- **Stamp rule (backlog D4 applied to the writer):** `embeddings.source_hash` is the digest of the bytes handed to the
  model — never `chunks.source_hash` re-read at write time, and never `files.hash`. That is what makes a concurrent
  re-cut produce *stale* rows rather than falsely current ones.
- **Read rule carried forward:** every read filters on an explicit model id (a `vectors_for(model)` helper; no such
  reader exists yet), because `PRIMARY KEY (chunk_id, model)` is the only thing preventing two models' vectors from being
  compared as if interchangeable.
- **Wrong-dim provider is refused before any write**, naming both numbers — today a mismatch surfaces as a raw `DbError`
  from a CHECK constraint mid-run.
- **Three exit states, not two.** (i) nothing owed → exit 0; (ii) configuration disabled — `provider = "none"`, or a
  `model` naming no installed row — refuses **before any write**, naming key and id, exit 1 labelled *configuration
  disabled*, because `EmbedError::Disabled` is documented as "the default state of a fresh install, reported as a count
  rather than as a fault" and must not become a fake failure; (iii) owed and not produced → non-zero, the only code path
  that means "gave up".
- **Report:** chunks seen / current / embedded / refused-for-budget / busy-gap / errors, plus the verification status line
  from §7. It does *not* replace the still-unimplemented "chunks owed with no vector" count in `ScanReport` (`todo.md`).

**Backlog D5, answered: vectors are deleted only with their chunk row.** Verified against the schema rather than asserted:
migration 7 declares `chunk_id INTEGER NOT NULL REFERENCES chunks(id) ON DELETE CASCADE`, every connection sets
`PRAGMA foreign_keys = ON`, and `deleting_a_note_takes_its_chunks_and_their_vectors` asserts the cascade at runtime on a
fresh database; `write_chunks_for_note`'s tail delete already calls that "the correct loss". So removal needs no explicit
caller. A changed chunk keeps its row id and is re-embedded into the same `(chunk_id, model)` slot via upsert. Two caveats
stated rather than glossed: `embeddings.model` also cascades from `models(id)` — pinned by
`deleting_a_model_takes_the_vectors_that_named_it` — so "nothing bulk-deletes vectors" means **no command deletes a
`models` row today**, and if some future `np models remove` appears, that is the bulk delete this rule forbids; and
migrations run with `PRAGMA foreign_keys = OFF`, so any future migration deleting parent rows must delete children by hand
(backlog D10).

> **Amendment, 2026-11-08 (F40): a fifth arm, for a build that cannot embed at all.** §6 grew from three exit states to four as
> F32 and R6c1 landed; the fifth became necessary when the first Windows run holding a real artifact printed
> `outcome owed and not produced` with `errors 1` — arm (iv), §6's *report-integrity* state, quoting a per-batch error about a
> compile-time fact. That operator had installed `embeddinggemma-2` correctly (295.5 MB, digest verified) and was told their
> vectors had not arrived; reproduced on Linux the same evening with the same binary shape, so it was never platform behaviour.
>
> The arm is **`runtime not built`, decided before the currency read**, which is why `chunks_seen` stays 0: an honest refusal
> should not cost a pass over live chunks, and a report that says it saw nothing is one nobody has to reconcile with an empty
> write. It names both remedies — `--features local-model` for whoever can install a different binary, `np search --mode keyword`
> (**F36**) for whoever cannot — because the useful question after "no" is "then what", and this file learned that lesson once
> already when arm (iii) named `np models fetch` a release before it existed.
>
> **Arm (iv) keeps its meaning, unchanged.** Handing [`embed_run`](../crates/np-core/src/embed_run.rs) a provider that refuses
> every batch still produces it, and in a `local-model` build bytes that will not load genuinely *are* "owed and not produced",
> after real work. Which is why the two cases now sit in two `#[cfg]`-separated tests instead of one test choosing its assertion
> with `cfg!` — a shared assertion set is how the wrong answer started looking acceptable in the first place.



## 7. Verification: what we can prove here, and what we must not imply

Determinism is not correctness — a wrong pooling implementation is perfectly deterministic. The primary checks are ones
that need no reference at all:

1. **Batch invariance:** `embed(&[t])` equals `embed(&[t₁ … t_k])` elementwise within tolerance for any member of the
   batch. This catches padding / attention-mask / sequence-id contamination — *the* failure mode of batched llama.cpp
   embedding. Against the fake provider this proves nothing; it only counts once a real model is loaded.
2. **Unit norm:** ‖v‖ = 1 ± ε for every produced vector — catches a missing normalise step that cosine-only tests cannot
   see, and makes §3's promise ours rather than the library's.
3. **Cross-quantisation agreement:** cosine between Q8_0 and BF16 vectors over a small fixture corpus (both artifacts
   ungated). A wrong pooling/tokenizer/architecture collapses that cosine long before it shows up in nearest neighbours a
   human eyeballs. Cost is real — BF16 is 558 MB of weights against ~2 GB free RAM here — so it runs as its own invocation
   and feasibility is a measurement, not an assumption.

**Optional reference path, honestly scoped:** expected vectors from an independent Python path are *possible* — the HF repo
is tagged `transformers`/`sentence-transformers` with `architectures = ["EmbeddingGemma2Model"]` — but Transformers does
not read GGUF, so it needs the **other** artifact (`model.safetensors`, 1488.9 MB bf16), on a host this design itself
calls memory-bound. It therefore starts with a free-RAM check and degrades to "skipped, and here is why" rather than
pretending to be the verification story. Pinned expectations, when obtained, are compared by cosine tolerance sized to
the quantisation gap measured in check 3.

**And the caveat must not live in a design doc:** when no reference golden exists, `np embed`'s own report prints
`self-consistent, not verified`. A caveat nobody reads at 2 a.m. is not a caveat.

Testing otherwise stays as before: fake-provider tests for determinism, ordering, budget refusal, dim mismatch, resume,
and "unchanged chunk → provider called zero times" run everywhere; the feature-gated runtime gets §2's four-step CI job
with no artifact and no network; real-model work is gated on a runtime env var with a clean early return (**`NP_TEST_MODEL_PATH`**,
the name the tests and `ci.yml:104` actually read — this section said `NP_MODELS_DIR`, which nothing reads, so a human exporting the
named variable would have bought a green run and no coverage: Scope B review P2-10),
**never `#[ignore]`**. No credentials anywhere: `ggml-org/embeddinggemma-2-GGUF` is ungated, so setup is one file
downloaded by a human and installed by path.

### Verify-on-change: checking the artifact without paying for it twice (D12, closed 2026-10-31)

§7's checks all assume the weights are the weights. D12 named the hole underneath them: `np models install` verifies a
digest once, and after that the row is trusted blindly — replace the file with a same-width artifact and every later
vector is stamped as though the installed model produced it. R6c2's review wrote it as an open decision because closing
it looked expensive, and R6d measured the two prices that decide it: hashing this artifact costs **11.32 s** (§9),
while llama.cpp reading every byte of it on first use costs about **0.09 s** (§14). So "re-hash before every embed" was
not free, and "never re-hash" was not honest.

**The rule `local_model::verify_artifact` implements.** `np embed` checks the artifact after resolving the row and
before `embed_run` reads a note:

- `models.sha256` is NULL → **nothing to verify**, said out loud rather than folded into a pass;
- the file's size and whole-second mtime equal the stamp the last verification left → **no hash is read at all**
  (`UnchangedSinceStamp`);
- otherwise (no stamp, either half moved, a row written before this build) → hash the file. A match rewrites the stamp
  (`VerifiedNow`) — or says plainly that it could not (`VerifiedUnstampable`: no readable mtime, or the index refused
  the write), because a run that recorded nothing must not hand the next run a reason to skip hashing, and a stamp
  write that failed is not a claim that the file "could not be read". Neither fails an embed whose bytes just matched;
  if the index really is unwritable, `embed_run` reports that at the write it could not do. A digest mismatch is
  `EmbedError::ArtifactDigestMismatch`, naming both digests and writing nothing.

The stamp lives in two nullable columns on `models` (migration 8), **not backfilled**: an existing row pays one full
hash on its next embed rather than being credited with a check it never ran. A filesystem that will not answer
`metadata::modified()` never gets a stamp, so it verifies every run — slower, never weaker. Digest comparison ignores hex
case, because `sha256` is a plain TEXT column a human can edit and refusing `2A88…` against `2a88…` would be a refusal
about typography.

**What that proves, and what it does not.** The skip is a *corruption detector*: an interrupted copy, a partial restore,
a disk returning different bytes, a file swapped by someone who did not think about timestamps. It is **not** a security
control — whoever can rewrite the artifact can set its mtime, and an equal-size swap inside the same second passes. The
report says so rather than printing "verified": `np embed` now prints a `digest` line reading *"not re-read: same size
and mtime as the last check (295.5 MiB); detects changed bytes, not a crafted mtime"*, and on a run that did hash,
*"re-checked against models.sha256: ok (295.5 MiB)"*. `--json` carries the same fact as `artifact_check`, which is
**present and null** when no artifact was involved (arm (iii), `provider = "none"`) so a reader can ask the question on
every run instead of inferring from a key that appears only sometimes.

**Why `np models install` does not stamp.** The `AlreadyInstalled` path is the one install path that hashes the file on
disk, so it *could* leave a stamp and save the next embed one hash. It does not: §7 case 5 promises that repeating a
declaration rewrites nothing, tested by comparing the whole row before and after. Trading that contract for 11 s saved
once is a bad trade, and verification at use time is where the bytes are about to be trusted anyway.

**Where it is pinned.** `crates/np-core/tests/artifact_verify.rs` — ten cases on a few hundred fixture bytes, no
artifact needed, so all ten run for real on a CI runner with no model file and print no `NOT COVERAGE`; the set includes
the two that keep the prose honest (a same-size same-mtime rewrite **passing**, an uppercase row digest still matching)
and the two unstampable arms (dropped table, pre-epoch mtime). Through the binary,
`a_swapped_artifact_is_refused_before_anything_is_embedded` checks exit status, both digests in the sentence, no vectors
written and no stamp left behind (mutation-checked: neutering the digest comparison fails it), and the real-model case
asserts the first run says *re-checked*, the second says *not re-read*, and `--json` carries the skip as a populated
`unchanged-since-stamp` object with the file's size.

**What CI can and cannot show for those two binary cases.** Both need `NP_TEST_MODEL_PATH` and GitHub has no artifact,
so on a runner each prints its `NOT COVERAGE` line and passes having done nothing — the same honest gap §7 has always
had about real-model work, recorded here rather than left to be discovered. What CI *does* run for D12 is all ten
`artifact_verify` cases, which is why they were written against fixture bytes instead of the 309.9 MB artifact.

## 8. The benchmark, which is the point of the round

≥2 runs, report the spread, never a single lucky number. Measured on this host (16 cores, 8.9 GB free disk, ~2 GB of 7 GB
RAM free at writing — the binding constraint, and possibly why R6d wants a quieter machine):

- **load cost**: wall time to a usable provider; peak RSS during load;
- **steady throughput**: tokens/s and chunks/min over a batched pass, thread count recorded;
- **the curve that changes design, not just dates**: tokens/s *and* peak RSS as a function of input length (≈64 / 256 /
  512 / 1024 / 2048 tokens). This is what decides `max_tokens`, whether the batch API is honest about cost, and whether the
  next `CHUNKER_VERSION` should aim at *shorter* chunks. Corpus projection alone only tunes a date;
- **corpus projection with the threshold applied, not implied**: real corpus size × measured chunks/hour against the spec's
  rule — "**keep EmbeddingGemma 2 if a full first pass fits in one evening**" (spec §decision rule) — printed as arithmetic
  and shown passing or failing. Numbers without the threshold they were judged against are how a benchmark becomes a poster;
- **memory floor**: steady-state RSS, and whether two `np` processes coexist with the model resident;
- **quality sanity, not quality proof**: nearest neighbours for a few queries over the fixture corpus, printed for a human
  to read. Recall numbers need labels we do not have; claiming them would be exactly the unearned claim F18 made a rule about.

Plus §5's bytes-per-token measurement and §7 check 3's quantisation cosine distribution, both recorded in the same report:
a document with numbers, dates, host class ("16-core x86_64 Linux, CPU-only"), model id including quantisation, and no
paths or endpoints.

## 9. Rounds, in order, each independently reviewable

Every brief mandates a `wip:` commit at first compile — five workers this session died at ~30-minute endpoints, and the
ones with a checkpoint cost nothing.

1. **R6a — seam + feature.** `local-model` cargo feature, provider type that loads nothing yet but owns the API, error
   taxonomy, dim-mismatch refusal, `[embeddings] max_tokens` (default 2048 then — decision B moved it to 1,024) and config validation (`provider =
   "local-model"` requires a `model` naming an installed row), plus fake-provider tests including §3's "the prefix on the
   row reaches the model". No C++ in default builds; gates unchanged. *If the implementer is still writing error variants at
   25 minutes, config validation splits off.*
2. **R6b0 — dependency and link only.** Add `llama-cpp-2` (pinned, `--locked`), feature-gated, build it on ubuntu and
   Windows in CI, and **verify the vendored llama.cpp revision knows `gemma-embedding2`** by grepping the vendored source.
   Loads nothing. This round exists because a first compile that builds a C++ runtime can eat an implementer's whole
   window before any Rust type-checks.
3. **R6b1 — load → tokenize → batched forward.** Provider construction from a `models` row, artifact load, pooling and
   §5's pool→norm→slice→renorm chain, unit-norm assertion.
4. **R6b2 — budget + verification tests.** `max_tokens` enforcement over prefix+text+specials, batch invariance,
   cross-quantisation cosine, optional Python reference if RAM allows.
5. **R6c — `np embed <ws>`.** Currency query with the `files.state = 'ok'` fence, inference outside transactions, bounded
   writes, resume, three exit states, report + `--json` including the verification-status line, and a fixture proving an
   interrupted run leaves existing vectors intact.
6. **R6d — benchmark.** Harness, ≥2 runs, spread, the length curve, projection against the one-evening threshold,
   bytes-per-token, quantisation cosine distribution.

Then a whole-branch review across the shipped rounds, and merge only on the human's word.

| round | content | why here |
| --- | --- | --- |
| **pre-round (done in `b3f05d2`+)** | width residue cleanup; `MAX_EMBEDDING_TOKENS` 32 768 → **8,192** with its message and doc | one constant, no coupling; a bound above the model's window is a promise nobody can keep |
| **R6b0** | dependency + link only, vendored-revision grep, **the four-step CI job §2 promises**, **the pin table as data** (`const PINNED`, no network), and the reserved-name rule for fetch files (§12) | all offline; nothing dials out; survives a C++ build inside one window |
| **R6b1** *(shipped `ac25c00`, fixes `4fc0aa9`)* | the pinned GGUF opens through our FFI and answers with its own header's numbers | width refusal, drop order, truncated-artifact refusal all tested |
| **R6b2** *(shipped `344692f`+`d1e8fad`+`2e15d33`, review fixes in `HEAD`)* | tokenize → forward pass → pool → L2-normalise; budget enforcement over the **token** count; the window made wide enough that the runtime returns a code instead of aborting | 12 artifact-gated cases, plus the three numbers §14 was missing: size +5.5 MiB, throughput ~130 tok/s, forward-pass RSS curve. Its review found two P0s — a dead buffer-resize path that decoded zeros on a short buffer, and RANK pooling read at the wrong width — both fixed; the window prose now cites the encoder assert that actually fires |
| **R6c** | `np embed <ws>` and §6's four labelled exit arms, reading a marker **read-only** ("artifact absent — run `np models fetch`") | the label exists before the writer does, so R6c never waits on the fetcher |
| **R6d** | benchmark, including whether an mmap-first load reads the whole artifact (which decides §12's digest cost) | **three rounds done 2026-10-31 — the corpus run landed** (it is §14's closing note and the number M4 needs): `local_window.rs` measures the default-budget chunk (403 tokens, 2.61 s, 155 tok/s), a near-ceiling one (7,992 tokens, 98.6 s, 81 tok/s, peak RSS 1,525,500 KiB) and the exact window edge (8,192 accepted in 100.1 s; 8,193 refused before any decode), plus the per-run digest price (309,855,456 bytes in **11.32 s**, 26 MiB/s — D12's cost, now measured rather than assumed). The second round built the pinned tree twice and A/B'd it — separate processes per cell, raw log committed beside the probe — finding that `GGML_OPENMP=ON` moves throughput by a fraction of a percent here while costing a libgomp dependency, so the pinned `OFF` stays for a measured reason; §14's A/B subsection carries the table, the spread and the scope limits. The same runs answered the mmap question: **an mmap-first load pulls the whole artifact through the kernel**, `read_bytes` moving by 309,858,304 B — more than the file's own 309,855,456 B, because that counter is page-granular and reads ahead — inside a load window about 0.1 s longer than a warm one (an upper bound on the read itself: the window also creates the context). The third round ran 2,048 notes through the production API in one process, twice: **16,161 / 16,163 chunks/hour** on
short notes (exact counts; 154.5 tok/s derived from a sampled token count), steady wall **456.20 / 456.16 s**, cold start
timed apart at **0.44 / 0.46 s**, RSS drift **+1,436 / +1,552 KiB across 2,048 decodes** (no leak *detected at this
scale* — the fence would miss a slow one), the next run's currency query at **0.04 s** for 2,048 rows, and a derived
**31.1 / 29.0 ms fixed per decode** against **5.531 / 5.548 ms/token**. That fixed part caps what cross-text batching
could buy at ~14 % of a short decode and ~2 % of a long one, measured at four threads; the split is a two-point solution
validated only against the corpus run's own aggregate (0.6–1.3 %). §14's corpus subsection carries both runs, the
evening-rule arithmetic (a 20,000-note pass fits an evening at short-note lengths, 1.24 h, and does not at near-ceiling
lengths, 7.89–7.91 h), and what each figure is worth. What is left of R6d is a *decision*, not a measurement: batching was gated on D13's thread-count sweep, which ran on 2026-11-02 (below) and came back larger than batching — 2.90×/3.60× against ≤14 % — so both now wait on the same thing, a word about whether any user's default should change |
| **R7a — marker only** *(shipped `ad9ed5a`)* | read/report the `.fetching.*` / `.part.*` names, `"fetching"` listing section, staleness *display* wording, tests that plant files. **No writer**: nothing can create a marker until R7b's first byte, which is why every test plants its own | fully offline-testable; this is the human-visible half of "tell me it is downloading" |
| **R7b — fetch** | HTTP GET → `.part` → streaming digest (incremental API in `hash.rs`) → pin compare → rename-if-absent → `db::insert_model`; two files, two digests; four named refusals; no resume, no retry, no marker reuse | the network round alone, after the marker exists |
| **R7c — multimodal spike (conditional)** | prove or kill a pooled 768-d embedding over mixed text+image tokens for this architecture through the pinned binding | only then does image indexing enter a roadmap; §5's open question |
| **M4** | the "first start" auto-fetch trigger, in `npd` | no other binary dials out unprompted (see §12) |

**Two answers gate R6b0** — width is settled (768, §5) and so is provenance (fetch, §12):

- the pinned binding's vendored llama.cpp revision supports `gemma-embedding2` — grep the vendored source in R6b0, not upstream HEAD;
- and free RAM for R6b2's cross-quantisation check, which may simply have to wait for a quieter machine rather than be assumed.

**R6a has shipped** (`local-model = []`, `embed::LocalModelProvider`, `[embeddings] max_tokens`), so the list below is what
remains — with §12's fetch work placed where review said it belongs, because "add a network client" next to "compile a C++
runtime" is how a round loses its endpoint window:

## 10. Open questions

**Answered by the human on 2026-10-29, and no longer open:** `np` fetches the artifact itself on first start (§12), so nobody
downloads by hand unless they choose the offline door; and stored width is **native 768**, not 512-via-MRL (§5). Both were
locked decisions that the human reversed, which is their right and this document's job to record — `todo.md` carries the
amendments, and §5 names exactly which documents still hold the old numbers as history.

What remains genuinely open for review or measurement, not for preference: whether a pooled multimodal embedding works at all
(§5, R7c), what an mmap-first load actually reads from disk (R6d, decides §12's digest cost), and whether the token ceiling — 8,192 since
decision C, paired with `REQUESTED_CTX` — belongs beside the provider rather than in a global constant (§5's own note on the MiniLM fallback).

**Superseded in part by [ADR 0012](adr/0012-embeddings-may-come-from-an-endpoint.md):** the spelling below is no longer refused —
`openai-compatible` is a working provider ([F53](design-f53-embedding-endpoint.md)). The paragraph is kept as the reasoning it was.

**For review (folded into §2/§5/§7 above):** whether the `openai-compatible` spelling should be deleted or kept-parseable-
and-refused — resolved here in favour of **keeping it parseable and refusing at `Config::load`**, because deletion alone
would fail an existing config with serde's verbatim "unknown variant" text (which `ConfigError::Parse` passes through) and
stop `np scan` cold without naming a reason; the F17 precedent (`continuation_indent`) is exactly this shape. Cost stated so
it isn't discovered mid-round: `EmbeddingProvider`'s doc, the `every_provider_spelling_parses…` case list, and
`embed.rs`'s `Unavailable` doc all mention the spelling today. (Parent §10.3 assigned this decision to "§2 there"; it is
argued here in §10 and cross-referenced from §2.)

## 11. What the design review changed, and what I verified myself

Verdict was *build-with-corrections*. Corrections folded in: stored width (P1-1, **my draft contradicted a locked human
decision** — spec `:84`, `:234`, `:346` and `todo.md:72` all say 512-d MRL, and the shipped config fixture parses
`dim = 512`); provider built from the `models` row (P1-2); the D3 liveness fence in the owed-query (P1-3); inference-outside-
transaction plus a `SQLITE_BUSY` posture (P1-4); three exit states instead of two (P1-5); verification rewritten around
batch-invariance/unit-norm/cross-quantisation with the caveat printed by the command rather than only documented (P1-6);
per-OS feature compile and release-off (P1-7). Folded P2s: runtime claims replaced with evidence; `sliding_window_pattern`
replaces the word "hybrid"; the token-budget claim demoted from theorem to observation with its holes named; `max_tokens`
named as a new key on a strict struct and assigned to R6a; the second cascade qualified; stamp and read rules written down;
the one-evening threshold imported; ONNX's build-time download and missing multi-file install path stated; `@n` gloss
completed with where the number lives; the trained-window sentence marked as reasoning; §2/§10 cross-reference fixed.

Claims I checked rather than trusted (reviewer had no shell, and this repo has already been burned by an invented finding):

| Review claim | Verified by | Result |
| --- | --- | --- |
| stored dim contradicts a locked decision | `grep -n "MRL\|512-d" spec todo.md docs/design-m2-embeddings.md`, `grep dim = 512 tests/config.rs` | **true**, four independent sites — P1-1 stands and my draft was wrong |
| parent design already decided per-OS feature compile | `grep -n "per OS row" docs/design-m2-embeddings.md` | true (§6, "One CI step per OS row runs `cargo check --locked -p np-core --features local-model`") |
| cascade makes the D5 answer true | `grep REFERENCES chunks(id)` → `ON DELETE CASCADE`; tests `deleting_a_note_takes_its_chunks_and_their_vectors`, `deleting_a_model_takes_the_vectors_that_named_it` both present | true, including the second cascade caveat |
| embed-side readers have no liveness fence | `grep "FROM chunks WHERE note_id"` → three readers, none joining `files` | true (D3) |
| busy posture is unstated and real | `BUSY_TIMEOUT_MS: u32 = 1800`; scan's `unchecked_transaction()`/`tx.commit()` | true |
| disabled config is "a count rather than a fault" | `grep -n "count rather than as a fault" embed.rs` → the doc line on `EmbedError::Disabled` | true |
| llama.cpp support unverified | cloned `ggml-org/llama.cpp@0ac1a7f`; `LLM_ARCH_GEMMA_EMBEDDING2` in `src/llama-arch.cpp`, cases in `src/llama-model.cpp`, artifact named in `tests/test-model-resolution.cpp`; GGUF header declares `general.architecture = gemma-embedding2` and `gemma-embedding2.pooling_type` | **now verified at HEAD**, with the pin-time caveat kept (the crate's vendored revision, not upstream main) |
| candle lacks the architecture | `models/mod.rs` on `main`: gemma/2/3/4, paligemma, quantized_gemma3, recurrent variants — no `embedding_gemma2` | true; option (c) stays expensive |
| Transformers may not support the model | HF API: `architectures = ["EmbeddingGemma2Model"]`, tags include `transformers`, `sentence-transformers` | reviewer's open question resolves *yes*, but it needs the 1488.9 MB safetensors — so §7 keeps it optional |
| a maintained Rust binding exists | crates.io sparse index: `llama-cpp-2` `0.1.160`, not yanked, static build default | true; version pin and revision check are R6b0's job |

### Addendum — the §12 review (`d39e3e9f-…`), and two claims of mine it corrected

Verdict *build-with-corrections*: ten P1s, six P2s, no P0. The core was sound (sidecar-before-the-row is correct because
`install` inserts the row only after verification; keeping `install --path` as the offline door matches the amended lock;
refusing rather than fetching inside `np embed`). What the review caught in my text, all verified before accepting:

- **A model id can name the marker file.** `validate_id` allows `.` after the first character, so `alpha.fetching.json` is a
  legal id whose artifact path *is* row `alpha`'s marker path — writing a marker could overwrite a verified artifact. Fixed by
  leading-dot names (`.fetching.<id>.json`, `.part.<id>.<nonce>`), which the first-character rule makes unforgeable **by
  construction**. The same charset fact proved `nonce()`'s doc comment false ("a temp name can never be mistaken for a valid
  id") — corrected in code, not just here.
- **"A fifth `ArtifactState`" was wrong**, and the enum's own doc says why: four arms are mutually exclusive verdicts on one
  artifact, while fetching is orthogonal (no row at all on first start; a present row can be re-fetching). It becomes a
  listing-level `"fetching"` section beside `"unclaimed"`, with `LIST_KEYS` treated as the pinned protocol it is.
- **The marker and `.part` would have been reported as junk** — unclaimed entries — so a fetch was announced twice, and in the
  first-start case only as junk. Recognised names are now excluded from `unclaimed`.
- **"install's publish path exactly" meant copy+rename**, i.e. writing 310–865 MB twice on an 8.9 GB-free host; fetch keeps the
  *rename* discipline and copies nothing.
- **Clock-based staleness was uncheckable** in a repo that deliberately does not trust the clock (`now_secs()` clamps, `nonce()`
  contributes zeroes). Liveness becomes consent: refuse while a marker exists, print its fields, offer an explicit
  `--discard-marker`; never implicit deletion, never resume-by-guessing.
- **Rules 6 and 7 contradicted each other** about naming what was attempted (HTTP error strings carry URLs). Bounded:
  `source_kind` + repo/filename + status class, never host or full URL, with a leak test.

Two of its own questions were settled by measurement rather than argument: the mmproj carries **both** encoders (§5), and
`llama-cpp-2 0.1.160` does expose mtmd — which is how my "no image→embedding path" claim got corrected in both directions, one
too strong and one too narrow. The reviewer's suspicion that audio was unaccounted for in the GGUF pair was itself wrong, and
worth recording as a lesson in the same shape as mine: nobody should conclude what a file contains from its name.

## 12. Fetching the model on first start, and the marker that says it is happening

Amended by the human 2026-10-29: *"it should be automatically downloaded in the first start. And while it downloads add a
flag or marker which we can later use to indicate the user that the model download is currently on going."* That reverses two
locked rules — "downloaded once by `np models install`, no API at index time" and "`install` stays local-file-only" (parent
§10.2) — so it gets its own section rather than a quiet edit elsewhere. `install --path --sha256` is **kept** as the offline
door: an air-gapped machine must still be able to install a model, and a fetch path that cannot fall back to a file the human
placed by hand is one refusal too many.

This section is rewritten after review (`d39e3e9f-…`, ten P1s); §11's addendum records what was wrong in the first draft.

**Premises this amendment retires.** Three documents assert that nothing in `np` can make a network call, and they are true
today because of what does *not* exist — no HTTP crate anywhere (`grep -rn "reqwest|ureq|hyper|rustls" **/Cargo.toml` → no
match), plus a type-level fence (`NoEmbeddingProvider` holds no client; `tests/embed.rs` pins `size_of::<NoEmbeddingProvider>() == 0`)
and `models.rs`'s module doc ("Nothing here contacts anything: no HTTP client, no URL, no key"). Naming the retirement now,
rather than letting a round discover it:

- The **fetcher lives in `np-core::fetch`, behind its own cargo feature `fetch`, and that one is default-ON** — unlike
  `local-model`. A fetch path release builds compile out would defeat the amendment; the cost, stated plainly, is an HTTP+TLS
  dependency on three release OSes. `np scan` still cannot reach it: no call from `scan.rs`, asserted by a test that walks no
  client type, and the `NoEmbeddingProvider` size fence stays exactly as it is because indexing and embedding are where that
  promise lives.
- `models.rs`'s "nothing contacts anything" narrows to "**`install` and `list` contact nothing**; fetching is a separate module
  with its own rules", which is what will actually be true.

### The rules

1. **Who fetches, and when.** `np models fetch <workspace> --id <id>` is the real command and the only thing that dials out in
   this milestone. *(Amended 2026-11-08 by F38: `np embed` and `np setup` now call this same code path when a **pinned** artifact is
   missing, on by default, with three switches to refuse and a compile-time gate for builds that could not use the bytes. The rest of
   this rule still holds as written — `np scan` never fetches, `np search` never fetches, no unpinned id can be fetched, and nothing
   is published without its digest matching. "No other binary starts a nine-hundred-megabyte download because it was invoked while a
   config named a model" became false by deliberate ruling on that date; the reasoning and the guards are in
   `docs/design-f38-auto-fetch.md`, and the reversal of §12's sibling ruling is recorded beside it in `docs/design-m3-hybrid-search.md`
   §7.)* "First start" is satisfied in two halves: R7a/R7b ship the marker and the command, and **the automatic
   trigger belongs to the daemon (M4)** — no other binary starts a nine-hundred-megabyte download because it was invoked while
   a config named a model. `np scan` never fetches; `np embed` refuses with §6's `artifact absent — fetch first` arm rather
   than downloading inline (a nine-minute transfer inside a command that then writes rows is a transactional and UX mess at once).
2. **Names no id can forge.** Marker and temp files are `.fetching.<id>.json` and `.part.<id>.<nonce>` — leading dot, which
   `validate_id`'s first-character rule ("a lowercase letter or a digit") makes unrepresentable as a model id. The first draft's
   `<id>.fetching.json` was forgeable: `alpha.fetching.json` is a legal id whose artifact path *is* row `alpha`'s marker path, so
   writing a marker could overwrite a verified artifact. Recognised fetch names are **excluded from `unclaimed`** — that list keeps
   meaning "nothing this program recognises" — and the marker is rewritten atomically (temp + rename), which creates transient
   `.fetching.*` names for the same rule to cover. This also corrects `models::nonce`'s doc, which claimed a temp name could never
   look like an id: it can, because ids allow dots.
3. **`fetching` is not an `ArtifactState`.** The enum's own doc argues against a fifth arm — four mutually exclusive verdicts on one
   artifact — and fetching is orthogonal to all of them: on first start there is **no row at all**, and a present row can be
   re-fetching. So it is a listing-level section beside `unclaimed`: `{ "models": [...], "fetching": [...], "unclaimed": [...] }`.
   Adding the key is a pinned-protocol change and must fail `crates/np-cli/tests/models_cli.rs`'s `LIST_KEYS` fence, deliberately.
4. **Liveness is consent, not a clock.** The repo never trusts wall time for decisions (`now_secs()` clamps a pre-epoch clock to 0;
   `nonce()` contributes zeroes), and a resumed laptop moves it further than any heartbeat interval. So: if a marker exists when
   `fetch` starts, **refuse** — naming the path, `started_at`, `bytes_done/bytes_total`, and "if no fetch is running, delete this file
   and re-run". Time fields are *displayed*, never used to decide; a crash-restart neither resumes (that needs Range plus proof the
   first half came from the same upstream revision — otherwise we hash a splice and blame the human for our guess) nor discards
   silently: an explicit `--discard-marker` is the only door. The honest alternative that removes guessing entirely — an OS advisory
   lock held on the `.part` — is the same missing piece install design §4 already names, and is deliberately not smuggled in here.
5. **Publish by rename, never by copy.** Download to `.part.<id>.<nonce>` inside the models directory (same filesystem), hash it
   while streaming, then rename — and only into an **absent** target, refusing otherwise. `install`'s `publish_artifact` is
   copy+rename because its source lives elsewhere; reusing "exactly" that path would write 310 MB (or 865) twice on a host with
   8.9 GB free. What is shared is the discipline: temp name in the destination directory, atomic rename, never over existing bytes.
   Whether `fs::rename` replaces or errors when the target exists differs by platform in spirit; R7b pins the behaviour with a test
   on `windows-latest` rather than assuming either answer.
6. **Preflight is an admission check, not a promise.** Refuse before byte one when available bytes < Σ pinned `size_bytes` + margin —
   summed over **both** files (309.9 + 554.8, a factor of 2.8 against guessing one). It cannot prevent failure: free bytes are not
   quota, and ENOSPC can still arrive mid-file. Four named refusals, each its own variant, none of them an accusation it cannot
   support: `FetchInterrupted` (size/`bytes_done` short of total), `FetchDigestMismatch` (size right, digest different — "the published
   file is not the file this build pins: either it was re-uploaded upstream or something altered it in transit; verify with
   `np models hash`, or install a file you trust"), out-of-disk, and transport error. A pinned-digest refusal prints expected, found
   and size — nothing else — and never says "your download is corrupted" when the size matched.
7. **What may not survive the amendment is trust-by-URL.** The pin lives in the binary: `const PINNED: &[PinnedModel]` keyed by model
   id, holding `{id, member name, filename, size_bytes, sha256, read_on}` — what to accept, no host. Both files are pinned (text
   `2188ac1d…`, mmproj `c4a8a526…`, from public LFS metadata 2026-10-29).

   **Corrected by measurement on 2026-11-02, before any fetch shipped.** That mmproj prefix matches **no file in the
   repository**: `mmproj-embeddinggemma-2-Q8_0.gguf` is 554,821,056 bytes with sha256
   `0531309472a6bc6f4b146c3736eee7795ec9db1903c25490d3c937490cef6dd8`, read by downloading the file into a tmpfs and
   hashing it here (`sha256sum`, 3.3 s), with the host's own LFS metadata reporting the same `oid` in the same minute.
   The BF16 sibling is neither value either, so `c4a8a526…` is not a truncation of something correct — it is a wrong
   number, and shipping it would have made every first start refuse a good artifact forever while pointing at the human
   for an answer they could not give. The same metadata call returned `2188ac1d…` for the primary artifact, which is the
   digest this project computed from bytes it holds: the method agrees with the host where both can see the file.
   Lesson kept on record rather than smoothed over — an eight-character prefix copied from a metadata screen is not a
   pin, and a pin nobody can reproduce is a refusal with someone else's name on it.

   The **host is config**: `[models] base_url`, filled from `NP_MODELS_BASE_URL` only when the file leaves that key
   unset — *not* an "env override", which is how this sentence used to read and what the amendment below exists to correct.
   Before 2026-11-04 there was no default at all, so a mirror worked and the origin was not a compile-time secret; see the
   amendment under this rule for what changed. One sentence to keep a future reader
   from "fixing" this: a public artifact host is **not** parent §9's secret class, which protects the self-hosted chat server's URL and
   key. Pin rot is real — nobody notices an upstream re-upload until first start refuses — so `[models] sha256 = "…"` overrides the pin
   with a loud line saying an unpinned digest was accepted; that is no weaker than today, where any human may pass `--sha256`. Silent
   fallback stays impossible.

   **Amended by the human on 2026-11-04: one origin is now compiled in.** Decided in the R7c scope decisions recorded in
   `docs/design-m2-image-embeddings.md` §13 — "the installation of the program should trigger the HuggingFace fetch" — and
   accepted for one reason: **an install that cannot reach a network is an install nobody completes**, and the documented
   install step ("place the binary, then run `np models fetch`") happens before any config file exists to read. So
   `pins::DEFAULT_ORIGIN` is `https://huggingface.co/ggml-org/embeddinggemma-2-GGUF/resolve/main` — the repository the pinned
   digests above were read from, which is the only argument for that host rather than another one.

   The precedence, spelled out because this rule's own paraphrase ("an env override") invites a reading that is not what the
   code does: **the file's `[models] base_url` → `NP_MODELS_BASE_URL`, which fills that key only when the file leaves it unset
   → `DEFAULT_ORIGIN`.** The first two steps are `[models]`'s existing rule, unchanged and shared by every key in that section
   (`crates/np-core/tests/config.rs` pins it); `fetch::resolve_origin` adds the third step and nothing else, so exactly one
   function answers "which origin did this run dial". A mirror therefore stays **one config line away**, a host with no route
   to the internet keeps `install --path --sha256`, and what an unconfigured machine now does is make one outbound request
   during installation instead of being refused.

   What rule 7 still forbids did not move: a **pin row** names no place — a row that grew a URL would break the mirror case and
   hand rule 8 something to leak — the digest alone decides acceptance, so a different host serving these bytes is
   indistinguishable from this one. **What does not exist yet, stated here because an earlier draft claimed it:**
   `[models] sha256` / `NP_MODELS_SHA256` are read, validated and retrievable through
   [`ModelsConfig::unpinned_digest_override`](../crates/np-core/src/config.rs), but **no fetch consults them** — the accessor has
   no production caller — so today the door for an unpinned artifact is `np models install --sha256`, where a human names the
   digest on the command line. Whoever wires that accessor owes rule 6's loud line in the same change. `crates/np-core/tests/pins.rs` keeps
   scanning every row for host-shaped substrings, and now also pins the baked value itself plus §13's member rule: a build
   without image support plans the primary artifact alone, a `vision` build plans both.
8. **Refusals name a class, never a URL.** Rule 6's "name what was attempted" is bounded by rule 7: `source_kind`, repo and filename,
   HTTP status class — no host, no full URL, because client error strings carry them and this text lands in CI logs. R7b ships a test
   that no substring of a loopback base URL appears in any refusal (parent §7's `127.0.0.1:0` precedent).
   Rule 7's 2026-11-04 amendment did not move this boundary: the compiled-in origin is a value an operator may override, never
   one a message may print — `crates/np-core/tests/fetch.rs` now carries `DEFAULT_ORIGIN` and its host on the same no-leak list
   as the loopback address, and np-cli's capability refusal ("this binary was built without image support") is written to name
   a capability rather than a place.
9. **Streaming digests need one home.** `hash.rs` exposes `sha256_file`/`sha256_bytes` only; the fetcher needs an incremental hasher
   because it hashes while counting progress. That goes in `hash.rs` as the program's single SHA-256 definition with two callers — not a
   second one, and not a `sha2` dependency outside np-core (install design §3 refuses exactly that).
10. **N files, N digests — but names first.** Carrying the pair (§5) breaks: `Install { source, sha256 }`, artifact naming `<dir>/<id>`,
    the single `models.sha256` column and its schema fence, `ArtifactDisagrees`' one path, `install --path/--sha256` argv, and
    `LocalModelProvider::new(row, artifact: &Path, dim)` as already shipped. The smallest shape that holds both today's single file and a
    pair: keep one row per model with `models.sha256` = the **primary** artifact's digest (so every existing reader keeps its meaning), add
    migration 8 with a child table `model_files(model, name, sha256, size)` keyed `(model, name)` where `name = 'main'` is the primary;
    API `Install::file(name, path, sha256)`; CLI keeps `--path F --sha256 H` as `main` and adds `--path NAME=F --sha256 NAME=H`, refusing an
    unequal name set rather than zipping by order. **The asymmetry the first draft had backwards:** digests are cheap to retrofit (an
    additive child table), file *names* are not (bytes already on disk under `<dir>/<id>`). So R6b0 reserves the name space and the leading-dot
    rule; migration 8 lands with R7b when there is a second digest to store.

    **As landed, two amendments.** The child table arrived as **migration 9**, not 8: migration 8 was taken on
    2026-10-31 by D12's verify-on-change stamp (`models.verified_size`, `models.verified_mtime`), and renumbering a
    published migration is how two builds end up meaning different numbers. And R7b found the paragraph did not go far
    enough: writing bytes is not enough to make a model, because `models.dim`, `prefix_doc` and `prefix_query` are
    *declared* facts that §2 of the install design refuses to probe from a header. A fetch has to produce a row, so the
    declaration joins the pin tables as `pins::PINNED_IDENTITIES` — compiled in, reviewed beside the digests, and
    **not** guessed at runtime: an id with pinned bytes but no declared identity refuses to fetch. For
    `embeddinggemma-2` that is dim **768** (measured from the artifact's header, §3) with **both prefixes empty**, which
    is a statement about evidence: every embedding run recorded in this repository used no prefix, and because a prefix
    changes vector bytes, adopting an instruction convention later means a **new id** (`@n`), not an edit to these two
    strings. If this round seems to want a migration, install design §6 says
    report the design gap — which is what this paragraph is.
11. **Per-workspace cost becomes automatic.** Install design §4 accepted "N copies for N workspaces" as a deliberate deviation because a
    human ran each `install`. First-start fetching makes it automatic: state in R7b that fetch is **per-workspace on demand** (the workspace
    that needs vectors fetches; nothing loops over configured workspaces dialing out), and the preflight runs per workspace.
12. **`bytes_total` may be unknown.** Chunked transfer or a missing `Content-Length` leaves it undefined: the field is optional, and
    `list` prints "size unknown" rather than inventing a denominator.

### As shipped (R7b, 2026-11-02): what landed, in what order, and one thing still owed

Rules 1–8 and 12 are implemented and tested; the deviations a reader should not have to rediscover:

* **Migration 9, not 8** (rule 10), because D12 took 8 on 2026-10-31 — see the correction inside rule 10.
* **The identity is pinned too.** Rule 7 listed what a pin holds and stopped at bytes; writing a `models` row also needs
  `dim` and both prefixes, so `pins::PINNED_IDENTITIES` carries them (768 / empty / empty for `embeddinggemma-2`) and an
  id with pinned bytes but no declared identity **refuses to fetch** rather than guessing. Rule 10's "names are not
  retrofittable" argument extends to this: a width chosen at download time is a declaration by nobody.
* **`fetch` is default-on in both crates**, as the premises require, and `--no-default-features` removes the subcommand
  from argv entirely rather than leaving a command that refuses at runtime.
* **A marker is removed when the fetch that wrote it returns** — success or refusal. Rule 4 governs *someone else's*
  marker; claiming one and then leaving it behind after dying would make `list` report a download nobody is running.
  `--discard-marker` runs before the origin is required, so a machine with no mirror configured can still clean up.
* **The transport follows redirects**, which rule 8 does not mention: the digest decides acceptance, so a hop that
  changes host cannot substitute accepted bytes — it can only waste bandwidth. Refusing hops would break the ordinary
  upstream layout (`/resolve/main/<file>` answers 302 pointing at a CDN).
* **The local file name is ours, not the origin's** — and that was found by running it, not by reading the code. The
  first live fetch published under the upstream names (`embeddinggemma-2-Q8_0.gguf`, `mmproj-…`) and `np models list`
  then answered `state: missing` for a row whose bytes were on disk, with both files reported as `unclaimed`. Nothing
  in any test could see it: the engine verified its digests, the CLI printed success, and every path it asserted was
  the one it had written. Two rules came out of it — [`crate::models::member_artifact_name`] is the single spelling
  (`<id>` for the primary member, exactly where `install` has always put it; `<id>.<member>` afterwards), and a name is
  claimed by a listing if a **recorded member** names it, so a fetched pair is one model rather than an artifact plus
  junk. The fence is `a_fetched_model_is_the_artifact_list_already_looks_for`, which asserts what the *listing* says;
  deleting the member-claiming loop fails it.
* **Live evidence (2026-11-02, this host)**: `np models fetch <ws> --id embeddinggemma-2` against
  `https://huggingface.co/ggml-org/embeddinggemma-2-GGUF/resolve/main` moved **864,676,512 bytes in 52.4 s** (then
  53.3 s on a clean repeat), both members hashing to the pins — including `mmproj`, whose digest had only ever been
  checked against an API response — and following the upstream redirect through TLS without the client being told
  about it. A second run refused (`refusing to overwrite the existing artifact …`), no marker was left behind, and
  `list` reported `present` / `unclaimed 0`. Free space printed before the transfer (6.3 GB) rather than being assumed.

### What this buys, and what it does not claim

The marker answers the human's actual question — *is it downloading?* — in both cases that matter: no row yet (the listing-level section
carries it), and a row being re-fetched (row state plus a `fetching` line). And the pin table means a first start on a machine that has never
seen this model still refuses anything that does not hash to what the build expects. What it deliberately does not claim: that image or audio
embedding works. §5's open spike (R7c) owns that, and until it lands the encoders are carried because the human asked for the whole model —
with this section saying so out loud rather than letting 865 MB imply a capability nobody has demonstrated.


---

## 13. The runtime reality check (2026-10-29), which fails §9's third gate

Before briefing R6b0 I ran the pre-check that gate asked for — **grep the vendored source, not upstream HEAD**. It failed, and the way it
failed changes what "local embeddings" costs. All of this is measured on this host at 2026-10-29; nothing below is recalled from a changelog.

**What the pinned binding actually contains.** `llama-cpp-sys-2 0.1.160` vendors llama.cpp (40 MB of source, `LLAMA_VERSION` 0.6.x) and is
the **newest published version** (`index.crates.io/ll/am/llama-cpp-sys-2`, last entry). Grepping its vendored tree for the architecture this
model declares:

```
$ grep -rhoE "LLM_ARCH_GEMMA[A-Z0-9_]*" llama.cpp | sort -u
LLM_ARCH_GEMMA  LLM_ARCH_GEMMA2  LLM_ARCH_GEMMA3  LLM_ARCH_GEMMA3N  LLM_ARCH_GEMMA4
LLM_ARCH_GEMMA4_ASSISTANT  LLM_ARCH_GEMMA_EMBEDDING
```

`gemma-embedding2` is **absent**. Upstream at `0ac1a7f` has it (verified earlier by clone), so the gap is between upstream and the crate's
vendored revision — which means the pinned binding cannot resolve `general.architecture = gemma-embedding2` no matter what our code does. mtmd
*is* present (`mtmd_encode_chunk` ×2 in `tools/mtmd/mtmd.h`), so R7c is unaffected by this particular gap.

**There is no override knob.** `build.rs` imports `cmake::Config` and always builds its vendored copy; the env vars it reads are
`BUILD_DEBUG`, `LLAMA_LIB_PROFILE`, `LLAMA_BUILD_SHARED_LIBS`, `CMAKE_*`, backend SDK paths — nothing that points at a different llama.cpp
source tree. `dynamic-link` links against libraries you supply, which means building upstream yourself (still cmake) and owning that build for
three OSes.

**And this host cannot build C++ right now:** `cmake` is **missing**, there is no root (`sudo -n` → "interactive authentication is required"),
and the apt candidate can't be installed. The official Kitware tarball *is* reachable (HTTP 206 on a ranged GET), so provisioning is possible
without root — it just isn't free, and it must be written down rather than discovered mid-round. Resources measured now: **6.3 GB RAM free,
6.8 GB disk free on `/home`, 16 cores** — enough for one llama.cpp build plus a 310 MB artifact, not enough to be careless (the earlier "2 GB
free" note in the session record is stale; `free -m` says otherwise today).

**The consequence for width and window.** A model fact cannot be pinned globally while the model is undecided. §5's ceiling used to be that kind
of pin (8,192, EmbeddingGemma-2's card) and since decision B it is a *build* fact instead — 8,192 today, the width of the context we create (C moved both together), checked
against `REQUESTED_CTX` at compile time. That removes one wrong authority without removing the real problem: whatever shape is chosen below, the
follow-up named in §5 — move the check beside the provider — stops being a nicety and becomes part of the change.

### The three shapes, with their real prices

| | A. Prototype on EmbeddingGemma-**1** | B. Keep EmbeddingGemma-**2**, build llama.cpp ourselves | C. Wait for a binding release |
| --- | --- | --- | --- |
| What it is | `ggml-org/embeddinggemma-300M-GGUF` declares `gemma-embedding.*`, which the pinned binding **does** implement (verified in the vendored enum above; repo ungated, 377k downloads) | Pin a llama.cpp git revision that has `gemma-embedding2`, build it with cmake, link through `dynamic-link`; or vendor a patched `-sys` crate | Do nothing until `llama-cpp-sys-2` ships the newer vendored revision |
| Reaches a prototype | Fastest: no toolchain work, one dependency, one model file | Slowest by weeks: cmake provisioning locally (tarball, no root), plus a reproducible C++ build in CI on Linux/Windows/macOS | Unknown; R6b stalls at "cannot load the model" |
| Keeps your amendments | Text-only — **no vision, no audio**, so amendment (a) is deferred rather than met | Yes: whole model, pair of files, R7c spike stays live | Yes |
| Vector identity | New `@n`, and stored vectors are **not comparable** with EmbeddingGemma-2's; §5's narrowing migration must never mix them | as designed | as designed |
| Honest cost statement | We ship a retrieval prototype whose quality we can measure on your corpus today, and say plainly it is the 300M text model | We spend the next several rounds on build plumbing before one vector exists | We have a plan and no prototype |

**My recommendation for a prototype-first direction is A, with B kept as the upgrade path rather than abandoned**: the seam already takes width
and prefix from the installed row, so switching models later is a new pinned id plus a re-embed — the thing §5 already designed as a migration.
A gets `np search` in front of you while there is still a decision to make about quality; B buys the encoders nobody has yet demonstrated that we
can query. This is your call, not mine: it changes which model answers every question the app will ever ask your notes.


---

## 14. We own the llama.cpp build (decided 2026-10-29, measured the same day)

You answered the §13 question: **use llama.cpp in the back and keep EmbeddingGemma-2**, accepting a bigger package "as long as it is not
getting too big". That closes shape B — and the measurements below are why B turns out to be cheaper than §13 feared, and also why it is
**not** the pinned Rust binding.

### Identity of the vendored tree (A2 review P1-1, closed 2026-10-30)

A2's conditional BLOCK was: *the `.vendor` tree on disk cannot be shown to be the tarball the pin names* — its in-tree
`.vendor-stamp` predated `header_sha256`, `.vendor/.stamps/` did not exist although this script's comment said
provenance lived there, and the tree carries options (LLAMA_BUILD_UI / LLAMA_BUILD_APP at
`.vendor/llama.cpp-v0.8.0/CMakeLists.txt:136-139`) that a reviewer's memory of upstream v0.8.0 did not expect.
What is measured here, on 2026-10-30, and what each fact reaches:

| Check | Result | What it can and cannot certify |
| --- | --- | --- |
| `sha256sum .vendor/llama.cpp-v0.8.0/include/llama.h` | `c0854771d3760a41…` — equal to `third_party/llama-cpp.toml`'s `header_sha256` | Certifies the one file `src/llama_ffi.rs` mirrors. Says nothing about the other 20 MB of the tree |
| Every pinned option is consumed by this tree | Added `LLAMA_BUILD_BOGUS_OPTION = "ON"` to the pin → build refused with *"cmake accepted these options … but filed them as UNINITIALIZED"* (exit 101); pin restored, `cmp` clean, rebuild green | This is the check that answers "options that upstream v0.8.0 does not have": **if** `LLAMA_BUILD_UI` were unknown to this tree, it would trip the same refusal, and every feature-on build would fail. It does not, so those options exist in the tree we build. Cannot say whether that tree matches some other checkout of the tag |
| `./scripts/vendor-llama-cpp.sh` on the existing tree | prints *"already vendored … include/llama.h hashes to the pinned header_sha256; nothing fetched"*, exit 0, and now writes `.vendor/.stamps/v0.8.0.header-match` (contents: the digest, a timestamp, `note=no tarball was fetched in this run`) | The accept path leaves a record outside the tree that says exactly what was checked — A2 P2-9's missing `.stamps/` directory. Rewrites only when absent or holding a different digest, so a no-op run stays silent |
| The stale in-tree stamp | `.vendor/llama.cpp-v0.8.0/.vendor-stamp` deleted (nothing read it: `grep -rn vendor-stamp` over tracked files hits only the script's own historical comment) | Removes an artifact that looked like provenance and certified nothing |

What remains **unprovable on this host**: re-downloading the tarball and re-hashing it would need network egress, so the
tarball digest `51b1e025…` is asserted by the pin and by the vendor-time check that ran when this tree was unpacked —
not re-verified today. The honest summary is that build.rs's per-build header digest plus the option-understanding
refusal identify what we compile against; "this byte-for-byte is GitHub's v0.8.0" is a claim about the machine that ran
the vendor script, and CI on a fresh runner re-runs that path from scratch.

### Measured on this host, no root

All figures re-measured on 2026-10-30 on this host and reproducible: the Rust side is
`cargo test -p np-core --features local-model --test local_load -- --nocapture [--test-threads=1]`, the C side is
`crates/np-core/tests/probes/model_load_probe.c` (committed precisely so the "Rust costs nothing over C" sentence below
has a C number to be compared against; build line in that file's header). **Memory is MiB** — `VmHWM`/`VmRSS` from
`/proc/self/status`, which are KiB, divided by 1024.

| Fact | Value | How |
| --- | --- | --- |
| Load, warm page cache | **0.35 s** first call, 0.30 s on repeats | C probe and the Rust test agree to ~0.05 s; `llama_model_load_from_file` timed around one call |
| Load, artifact evicted from our page-cache view | **0.44 s** | the probe's `--drop-cache`: `posix_fadvise(POSIX_FADV_DONTNEED)` on the file first — no root needed to evict one file's pages, so this is "cold from our side"; the block layer may still hold them, and the honest reading is that the disk read costs ≈ 0.1 s |
| Peak RSS, bare C loader probe (warm) | **419.5 MiB** peak; **383.6 MiB** resident with the model open (5.0 MiB before) | `model_load_probe`, no Rust runtime in the process. This row read "5.0 MiB → 419.4 MiB with the model open" until 2026-10-30, which was a **peak** wearing a resident label: the probe printed `vmhwm_kb()` for both of its right-hand columns, so the two were always equal whatever happened (A2 review P1-3). Fixed to print `VmRSS` for "open" and `VmHWM` for "peak", and re-run against the artifact: resident 392,776 kB, peak 429,552 kB — a 36 MiB gap that had been invisible. The comparisons below are peak-against-peak and still stand; "resident with the model open" is the number to quote when asking what an idling `np embed` holds |
| Peak RSS, our test process, loads serialized | **421.1 MiB**; one load moves resident memory 127.8 → 407.4 MiB (+**279.6 MiB**) | `--test-threads=1`, printed per round with `--nocapture` |
| Rust over C, same artifact | **+1.7 MiB** | 421.1 − 419.4. Not "nothing": earlier prose here said the Rust side cost nothing, which was a rounding of an unattributed pair. It is ~0.4% of the load, and it is now a number rather than an adjective |
| The same suite on libtest's default threads | **523.8 MiB** peak — *not attributable to one load* | concurrent artifact cases share one process-wide `VmHWM`. Loads are serialized by a mutex in the test so the headline figure means something; an unattributed peak is a worse number than a serialized one |
| Three load-and-drop cycles, serialized | open-state RSS 407.5 MiB on all three rounds (±28 KiB), peak moves +164 KiB total, no crash | `loading_and_dropping_three_times_costs_the_same_each_time`. This detects double-free/UAF by crashing; it does **not** detect leaks (see the test's own doc) |
| Widening the window to 8,192 costs nothing at rest | **+0 MiB**: a 133-token sequence through an 8,192-wide context peaks at 429,248 kB against the 429,528 kB model-open baseline (2026-10-30) | `decode_probe nctx=8192`, which also prints `built n_ctx=8192 built n_ubatch=8192` — the readback A1 review P1-1 asked the Rust side to check. This row is why decision C could raise the window without raising the idle footprint |
| **A near-ceiling chunk, measured (decision C's price)** | 7,999 tokens: rc 0, finite pooled row, peak **1,478 MiB** (**+1,058 MiB** over baseline), **101 s** ≈ **79 tok/s** | same probe at `nctx=8192`. The falling rate continues (141 → 120 → 79 tok/s), so §5's interpolated "~63 s for an 8,192-token chunk" was optimistic by ~60% and the measurement supersedes it |
| Context on top of the model, nothing decoded | **+1.8 MiB** resident at `n_ctx = 4096` | same probe. The weights dominate, not the context — and this artifact has no KV cache to dominate anything (`create_memory` returns null), so what that 1.8 MiB buys is a compute buffer and a window number |
| **Corrected in R6b2: that +1.8 MiB was the whole story only because nothing had decoded.** Peak RSS above the C probe's own 419.4 MiB with the model open, by longest sequence run (`n_ctx = n_batch = n_ubatch = 4096`) | 133 tok **+0 MiB** · 513 **+47** · 1,026 **+109** · 2,052 **+218** · 4,085 **+458** | `crates/np-core/tests/probes/decode_probe.c` (committed, build line in its header — it also prints `memory=(nil)` and `n_threads=4`, the two facts behind the encoder-path and CPU-utilisation claims above); a compute buffer is *reserved* at context creation and *touched* per forward pass, so cost tracks the longest sequence actually run, not the ceiling asked for. This is why widening the window to escape the `n_ubatch` abort bought memory only for long notes, and it is the number R6d's peak-RSS headline should be read against. The 8,192 row above extends this curve: the shape holds at the wider window (+0 MiB at rest, ~+1 GiB near the ceiling) |
| **Package size, stripped — re-measured 2026-11-02 after `fetch` became default-on** (`cargo build --release --bin np`, `strip`) | no features **5.7 MiB** (5,931,152 B) · default (`fetch` on) **7.7 MiB** (8,024,912 B) · `fetch` + `local-model` **13.2 MiB** (13,820,984 B). So **`fetch` costs +2.0 MiB** (2,093,760 B: a blocking HTTP client plus rustls and its crypto) and the C++ still costs **+5.5 MiB** on top; all three sit under this section's ≤ **40 MB** ceiling | **superseded figures**, measured 2026-10-30 with `np-cli`'s `local-model` passthrough: feature off 5,780,432 B, on 11,554,872 B — kept because the +5.5 MiB C++ attribution below was derived from them and still holds; the growth since is `fetch`, not the C++. This row is the re-measurement R6d promised before quoting headroom again. **Why the C++ is retained is not that `np` calls it** — nothing in `np-cli` reaches `local_model`; retention follows from np-core's own public code referencing those symbols while `build.rs` emits a plain `-l static=llama` with no `--whole-archive`, so the linker pulls what the references name. That makes +5.5 MiB today's figure rather than a floor: an LTO or `codegen-units` change could reclaim part of it, and R6d re-measures on the release profile before this section's headroom is quoted again. Symbol counts come from the *unstripped* files (`nm --defined-only`: 252 `T llama_` and 1,276 `llama_`/`ggml_` total with the feature on, zero without) — a stripped binary has no symbol table, so counting on it says "0" either way and reads as "nothing was linked in" while 5.7 MB of C++ sits in the file |
| **Package size, stripped — re-measured 2026-11-04, twice** (`cargo build --release --bin np -p np-cli`, `strip`, one host, one run each) | First pass (head `ec8c3b3`): no features **6,093,744 B** · default **8,182,992 B** · `fetch + local-model` **13,983,160 B**. Second pass, after `np-cli`'s dependency on `np-core` gained `default-features = false`: no features **6,047,024 B** (−46,720) · default **8,182,544 B** (−448) · `fetch + local-model` **13,983,672 B** (+512). **The honest reading of that −46 KB:** the alignment removes ureq and rustls from a `--no-default-features` build's *graph*, and the binary shrank by less than 1 % — so most of what those crates could contribute was already being dropped at link time rather than carried. Measured, not explained further: this row records sizes, and §12's ≤ **40 MB** ceiling has ~26 MiB of headroom on the largest shape either way | **`local-model,vision` is not a shape `np` can be built in**, and that is the finding this row exists to record rather than paper over: `crates/np-cli/Cargo.toml` passes through `local-model` and `fetch` but has no `vision` feature, so `cargo build --features local-model,vision -p np-cli` fails with "does not contain this feature" (measured). The fifth archive therefore appears in **no shipped artifact** — §10's package-size question is answered for the three shapes that ship, and the vision size delta can only be measured on an `np-core` build until F28 decides whether the CLI should reach image code at all |
| **Package size, stripped — re-measured 2026-11-06 now that `np-cli` has a `vision` passthrough** (`cargo build --release --locked -p np-cli`, then `strip`; one host, one run per shape, log at `$TMPDIR/sizes/summary.log`. Reproducing it needs `CMAKE=$HOME/tools/cmake/bin/cmake`: without it `crates/np-core/build.rs` panics and the failure reads like a code defect when it is an environment one) | no features **6,080,592 B** · default (`fetch`) **8,223,056 B** · `fetch + local-model` **14,018,104 B** · `fetch + local-model + vision` **15,957,688 B** (15.22 MiB). Deltas: `fetch` **+2,142,464**, the C++ **+5,795,048**, and **the image code +1,939,584**. So the ≤ **40 MB** ceiling holds on the largest shape with ~24.8 MiB to spare — and it holds by more than the entire text-only binary, which is the honest answer to the question F28 raised when it made `vision` a CLI shape | The row above's finding is **retired by measurement rather than by argument**: `local-model,vision` is now a shape `np` can be built in, so the fifth archive exists and has a size. Its **+1.9 MB is attributed by symbol, not by feature name** — `nm --defined-only` on the unstripped pair counts **0** `mtmd_*` and **0** `clip_*` with `local-model` alone against **686** and **928** with `vision`, so the growth is the multimodal encoder arriving, not a coincidence of codegen. Unstripped sizes ride along for anyone who wants them: 7,413,288 / 10,080,328 / 16,742,384 / 18,887,256. A fifth shape was measured and reported as what it is: `--no-default-features --features fetch` comes to the same **8,223,056 B** as `default` while differing in **2,192,920** of those bytes, so equal size here is not the same artifact and this row declines to conclude that the two feature sets compile identically. **What no column captures is the cost that actually matters to a user**: the projector is **554,821,056 B**, ~35× the largest binary in this table, and `np models install --member mmproj` (**F28** step 3) now places it with no network at all — so encoding figures is dominated by the model file, and a ceiling on the executable was never going to be the constraint people feel |
| Throughput, `GGML_OPENMP = OFF`, this host | **141 tok/s** at 543 tokens, **120 tok/s** at 2,163 tokens (3.85 s and 18.0 s per decode; first decode of a run is no slower than a warm one) | `tests/local_embed.rs`'s throughput case prints it on every artifact run — the only one of R6b2's three numbers a test prints. `/usr/bin/time -v` on a 2,052-token pass reports **392% CPU**: with OpenMP off, ggml runs its own pthread pool (`ggml/src/ggml-cpu/ggml-cpu.c` — `ggml_threadpool_new_impl` at `:3324`, created per graph plan at `:3418`, with non-OpenMP worker state under `#ifndef GGML_USE_OPENMP` at `:509` and its barrier at `:2756`) and `llama_n_threads_batch` answers **4**. So "OpenMP off" is not "one core" — and R6d's A/B (below) found that turning OpenMP *on* changes nothing measurable either, at those same four threads
| Independent cross-check of the FFI mirror | C prints `n_embd_out 768, n_embd_inp 512, n_ctx_train 262144, vocab 262144, pooling 1`; Rust's `ModelFacts` prints the same five numbers | two programs, one artifact: a wrong struct field in our mirror shows up as a disagreement rather than as a green suite |


Two readings worth writing down. First, **~420 MiB to open a model is a real prototype constraint** — it is not the 40 MB package ceiling
this section argued about, and on an 8 GB laptop with a browser open it is the difference between "indexes in the background" and "swap
begins". R6d's benchmark should treat peak RSS as a headline number beside tokens/sec, and §3's "one load per process, never per note"
went from a tidiness rule to the thing keeping the host responsive. Second, resident memory moves *with* the open model rather than with
the number of loads: it falls back to 104 MB after both frees — most of what the load touched is handed back, though not down to the ~5 MB
the probe started with — and the second and third loads peak where the first did. So a process that loads once pays once, and one that
loads repeatedly neither grows nor leaks, which is the behaviour §3's "one load per process" rule was written assuming.

Not claimed: any of this on Windows or macOS (§14's per-OS rule — the feature does not build there). The decode figures above are R6b2's,
measured through our own FFI on this host; what is still unmeasured is a *corpus* — thousands of decodes in one process, where the
per-sequence curve above meets §3's "one load per process" and becomes the number that decides whether `np embed` runs in `npd` or in a
foreground command.

### The OpenMP A/B, and what an mmap-first load reads (R6d, 2026-10-31)

The row above ended with "R6d's A/B settles whether the self-containment trade is worth its price". It does, on this
host: **turning OpenMP on changes throughput by at most 0.61 %, never by more than the difference between two processes
running the *same* build, and it adds a runtime dependency**, so `GGML_OPENMP=OFF` stays — kept because it buys nothing measurable here rather than because the question seemed too
expensive to ask.

**How the numbers were produced.** The pinned tree (`third_party/llama-cpp.toml`, tarball `51b1e025…`) was configured
twice with the option set `build.rs` passes and one difference, `-DGGML_OPENMP=OFF` (what we ship) vs `ON`, and built in
36 s each at `-j8`. Then **one process per measurement**: each run loads the artifact, decodes, prints and exits, so the
spread below is between processes rather than inside one warm cache. Eight repeats inside a single process — which is
what the first version of this round reported — is one measurement, not eight, and saying "inside run-to-run noise"
about it was a defect this round's review caught. Cells were run OFF-then-ON back-to-back so host drift hits both sides
equally: **5 processes per cell** at the production chunk length, **3** at the near-ceiling length (the long cells are
~100 s each). Raw evidence is committed beside the probe as
`crates/np-core/tests/probes/openmp-ab-2026-10-31.log` — the probe's own `SUMMARY` lines, 32 of them. If you
change the probe, re-run the matrix in its header and commit the log again before quoting a number from this section.

| cell | samples | `GGML_OPENMP=OFF` | `GGML_OPENMP=ON` | difference in throughput | peak memory (process-lifetime high-water) |
| --- | --- | --- | --- | --- | --- |
| 403 tokens, warm page cache | 5 processes each | **156.3** tok/s (155.8–156.8) | 156.0 tok/s (155.2–156.6) | -0.19 % — inside the process-to-process spread | high-water 463,684–463,816 vs 463,820–463,992 kB (disjoint ranges, median +180 kB) |
| 403 tokens, cold page cache | 5 processes each | **155.8** tok/s (155.4–157.2) | 156.0 tok/s (155.6–156.8) | +0.13 % — inside the process-to-process spread | high-water 463,628–463,860 vs 463,844–464,048 kB (overlapping ranges, median +188 kB) |
| 7,992 tokens, cold page cache | 3 processes each | **81.4** tok/s (81.2–81.8) | 80.9 tok/s (80.7–81.7) | -0.61 % — inside the process-to-process spread | high-water 1,500,724–1,500,792 vs 1,500,996–1,501,060 kB (disjoint ranges, median +224 kB) |
| 7,992 tokens, warm page cache | 3 processes each | **81.5** tok/s (81.2–81.5) | 81.1 tok/s (81.1–81.7) | -0.49 % — inside the process-to-process spread | high-water 1,500,660–1,500,912 vs 1,501,140–1,501,204 kB (disjoint ranges, median +292 kB) |

**Why they look alike, measured rather than inferred.** In every one of the 32 processes this probe's own
`utime + stime` says **396–400 % of one core** during the decode window — four cores' worth of work in flight, whichever
build ran — and llama.cpp reports `n_threads=4 n_threads_batch=4` in both configurations. The kernel's thread count *does*
differ (1 vs 4 threads sampled after the last decode), because libgomp keeps its team alive between parallel regions
while ggml builds a pool per graph plan and tears it down; that is scheduling bookkeeping, not
extra work. So the flag decides *who owns* the threads, not how many cores turn — which is why §14's older 392 % CPU
figure never moved.

**What this does not say.** One Linux host (16 CPUs, 7,419 MB), one Q8_0 artifact, and llama.cpp's default thread count.
It cannot say OpenMP is worthless on a many-core or NUMA machine, on another quantisation or architecture, or on Windows
— where the feature does not build at all (F18). It also compares two *build configurations*, not "the flag in
isolation": the ON side differs in compiler flags, in link dependencies (`-fopenmp`, libgomp mapped at runtime) and in
wait strategy. **What would change the decision:** the same A/B at `n_threads` ∈ {1, 2, 4, nproc} showing >≈10 % at both
lengths with tolerable RSS; CPU or latency evidence that ggml's pool loses to libgomp on many-core/NUMA/Windows; a corpus
run showing per-decode drift or spin-burn; or a llama.cpp upgrade tying `n_threads_batch` to the OpenMP path.

**The one thing ON does cost, measurably.** Peak memory. At 403 tokens the ON high-water mark sits **+180 to +188 kB**
above OFF's median in both page-cache states, and at 7,992 tokens **+224 to +292 kB**; the two builds' ranges do not
overlap in three of the four cells. Small, but it is a real cost sitting next to no measurable gain — which is the honest
form of "the price is zero": ON buys nothing here and charges a dependency plus a few hundred kB.

**An mmap-first load pulls the whole artifact through the kernel.** The same runs compare `posix_fadvise(DONTNEED)` on
the artifact against a warm page cache, reading `/proc/self/io`'s `read_bytes` across the load:

```
LOAD IO    read_bytes_delta = 0 bytes (warm)
LOAD IO    read_bytes_delta = 309,858,304 bytes (evicted) — the same figure in every cold process
           file on disk = 309,855,456 bytes; llama_model_size = 294,064,224 bytes of tensors
LOAD       0.35 s OFF / 0.34 s ON warm, 0.44 s / 0.44 s cold   — the same in both build configurations
```

So `use_mmap` (llama.cpp's default) does not spare us the file: first use takes every byte of it and then some —
309,858,304 exceeds the file by 2,848 B because that counter is page-granular and reads ahead. The cost is the
cold-minus-warm load difference, **≈ 0.09 s**, and it is an *upper bound* on the read alone: the measured window also
builds the context. Against the **11.32 s** our own `sha256_file` spends over the same bytes (R6d, §9) that is about
**126× — two orders of magnitude**, not three, which an earlier draft of this section got wrong. Either way the
conclusion for D12 stands and is now unblocked: reading the artifact is cheap, hashing it in a userspace loop at 26 MiB/s
is what costs, so verify-on-change has no measured downside left to wait for.

**Reconciling the two peak-RSS figures at the ceiling.** This section says 1,500,660–1,501,204 kB for a 7,992-token decode
through the C probe; §9 and `todo.md` say **1,525,500 KiB** for the same length through `local_window.rs`. Both are right
and they are not the same measurement: the Rust path dresses the text with its prefix, runs our pooling and L2
normalisation, and carries a Rust runtime, so it peaks ~24 MiB higher. Quote the harness beside the number; the shape — roughly +1 GiB above the 387 MB the load alone touches, only for notes near the ceiling — is what
both are telling you.

### The corpus run: thousands of decodes, and what the evening rule actually survives (R6d round 3, 2026-10-31)

§9 owed "a *corpus* run (thousands of decodes in one process)". `crates/np-core/tests/local_corpus.rs` is that run:
2,048 notes, one chunk each, through the production path (`embed_run` + `LazyLocalEmbedder`, no C probe), RSS sampled
between batches through the hook R6c1 added to prove a different point. Both runs' output is committed beside the other
probes in `crates/np-core/tests/probes/corpus-run-2026-10-31.log`, which carries the side-by-side table; the harness
prints the same lines on every artifact run.

| What | Measured (run 1 / run 2) | How much to trust it |
|---|---|---|
| Steady first pass, 2,048 short notes (mean **34.4** tokens with the row's prefix), 256 batches of 8 | **456.20 / 456.16 s**; **16,161 / 16,163 chunks/hour** | exact counts — this is the figure to quote |
| The same expressed as tokens/s | **154.5 / 154.5 tok/s** | **derived**, not measured: mean tokens/chunk comes from a 64-of-2,048 sample (3 %) multiplied by an exact chunk count. It inherits that sampling error and should not be quoted as if it were a direct reading |
| Cold start: load plus one decode, timed separately | **0.44 / 0.46 s** | excluded from every steady figure above. Round 3's review caught the first harness charging this to the timed window — a real reporting defect, though on this artifact (warm, mmap-first) it moved the derived fixed cost by less than the run-to-run spread |
| Memory across those 2,048 decodes | `VmRSS` drift **+1,436 / +1,552 KiB** (first→last of 9 mid-run samples); peak (`VmHWM`) **446,896 / 447,180 KiB**; host `MemAvailable` ~5.75 GB | **no leak detected at this scale**, which is not the same sentence as "nothing leaks". The pair differs from itself by 8 %, and the fence is a smoke test: nine samples against a 262 MiB ceiling fails above ~128 KiB retained per chunk, so a 2 KiB-per-decode leak (+4 MiB) walks through it. Untested beyond 2,048 decodes. Round 1's 1.5 GB peak was a *length* effect (a 7,992-token note), not a count effect |
| The next run over the same corpus | **0.04 s** on both runs, `current = 2048`, `embedded = 0`, no model load | two runs agree to the printed precision; the number is small enough that timer granularity, not variance, is the interesting limit |
| Cost shape from two cohorts in one process | fixed **31.1 / 29.0 ms per decode**, marginal **5.531 / 5.548 ms/token** (≈180 tok/s asymptotically) | see the caveat immediately below — this is a two-point solution, and its own residual proves nothing |

**The honest status of the fixed/per-token split.** Two cohorts (33.3 and 251.2 tokens), two unknowns: the fit reproduces
its inputs by construction, so "it matches the cohorts" is algebra and not evidence. What carries weight is a *third*,
independent measurement — the corpus run's own aggregate. Run 1's fit predicts a 34.4-token decode at 221.4 ms (155.4
tok/s) against 154.5 measured, 0.6 % off; run 2 gives 219.8 ms (156.5) against 154.5, 1.3 % off. The caveat that keeps:
the short cohort and the corpus are nearly the same note shape, so this checks consistency between two measurements
rather than extrapolating outside 33–251 tokens.

**What that says about batching.** A perfect cross-text batch API could remove the fixed part: ~14 % of a 33-token decode,
~2 % of a 251-token one. That is the whole prize as measured at four threads. What it is being compared against — thread
count (D13) — has *not* been measured for raising it, so the honest statement is: batching's ceiling is ~14 % on short
notes and ~2 % on long ones, and the thread sweep is the next measurement worth taking because the per-token term is what
dominates above ~50 tokens. The batching decision stays where §9 left it.

**§8's threshold, applied rather than implied.** The spec's rule is "keep EmbeddingGemma 2 if a full first pass fits in
one evening"; this round states an evening as **4 hours** of unattended wall time and prints the arithmetic. Both columns
are single-rate extrapolations (±~1 % run-to-run), so treat the break-evens as approximate:

| Corpus | At the measured short-note rate (16,161–16,163 chunks/h) | At the measured 251-token rate (≈2,530 chunks/h) |
|---|---|---|
| 1,000 notes | 0.06 h ✓ | 0.40 h ✓ |
| 5,000 notes | 0.31 h ✓ | 1.97 h ✓ |
| 20,000 notes | **1.24 h** ✓ | **7.89–7.91 h ✗** |

So the answer is not "it fits" — it is **"it fits a short-note corpus of any realistic size (break-even ≈ 64,600 notes),
and a long-note corpus only to ≈ 10,100 notes."** A vault of near-ceiling notes breaks the rule at a size well inside what
people have, which is the same finding §5's `max_tokens` discussion pointed at from the other direction: the lever that
matters is how much text goes into a decode, not how many decodes are in the process.

**Scope limits, stated.** One host (16-core x86_64 Linux, CPU-only, 7,597,988 kB total / ~5,750,000 kB available), one
artifact (Q8_0), `GGML_OPENMP=OFF`, four threads, `--test-threads=1`, llama.cpp logging left on. The token figure is a
64-chunk sample multiplied by an exact count. The cohorts are synthetic notes of two shapes, not the user's corpus; they
exist to separate fixed from per-token cost, which is what the batching number needs. Nothing in this round changes
runtime behaviour: `EMBED_BATCH_CHUNKS`, `n_threads` and one-decode-per-text all stayed as they were. D13 has since been
measured (next subsection); what is still open there is a decision, not a number.

### D13: the worker count, measured (2026-11-02)

**Why this was worth measuring at all.** R6d's OpenMP A/B moved no throughput, and the reason is a literal:
`llama_context_default_params()` takes both worker counts from `GGML_DEFAULT_N_THREADS`, which is `4` in
`ggml/include/ggml.h:232` with upstream's own comment `// TODO: better default`. Nothing in the chain reads the
hardware. So this feature has always run four workers, on every machine, whatever it has — and the OpenMP experiment
compared one configuration of four workers against another.

**Harness.** `crates/np-core/tests/local_threads.rs` measures one cell per process (a threadpool is process-wide state
and `VmHWM` is a process-lifetime high-water mark: R6d round 2's lesson, and separate processes are also what `np embed`
does), loading through this program's own loader with `local_model::LoadOptions { threads }`, so the numbers belong to
`np embed`'s forward pass rather than to a C probe beside it. Driver: `crates/np-core/tests/probes/thread_sweep.sh`.
Every figure below is a `SUMMARY` row in one of three committed logs — `thread-sweep-short-2026-11-02.log`,
`thread-sweep-long-2026-11-02.log`, `thread-sweep-affinity-2026-11-02.log` — each run **twice**, and the vector
comparison is appended to the log that produced the vectors (`DETERMINISM`/`PAIR` rows, computed by
`thread_vectors_compare.py`). The first version of this section quoted a 32-worker number measured in an ad-hoc loop and
a determinism table that existed only in a terminal; both are now evidence, and the driver puts them there on every run.

Host: 16 CPUs (`Thread(s) per core: 1`, so no hyperthreading to discount), 7,419 MB, this artifact.

| workers | 375-token chunk tok/s | × the default | peak RSS | CPU (whole process) | 7,970-token chunk tok/s | × the default | peak RSS |
| --- | --- | --- | --- | --- | --- | --- | --- |
| 1 | 49.1 | 0.31× | 449.9 MiB | 99 % | — | | |
| 2 | 93.0 | 0.59× | 451.2 MiB | 196 % | 43.6 / 43.6 | 0.54× | 1,479.3 MiB |
| **4 (today)** | **158.7** | 1.00× | 452.2 MiB | 384 % | **80.1 / 80.1** | 1.00× | 1,479.3 MiB |
| 6 | 246.9 | 1.56× | 453.4 MiB | 559 % | — | | |
| 8 | 302.7 | 1.91× | 454.5 MiB | 731 % | 153.2 / 153.3 | 1.91× | 1,479.4 MiB |
| 12 | 395.1 | 2.49× | 456.5 MiB | 1,065 % | — | | |
| **16 = all of them** | **459.6** | **2.90×** | 458.8 MiB | 1,391 % | **288.6 / 288.8** | **3.60×** | 1,479.4 MiB |
| 32 (twice the machine) | **91.4** | 0.58× | 467.4 MiB | **1,553 %** | — | | |

Each pair is a separate process; pass-to-pass agreement is ≤ 0.7 % everywhere except the two noisiest cells
(16 workers short: 1.1 %, and 32 workers: 11.6 %). The default row reproduces §14's earlier figures rather than
contradicting them — 158.7 against 156 tok/s, 80.1 against 81 — which is the cross-check that says the harness measures
the same thing the old probes did.

**What the numbers say.**

* **~3× is sitting in a compile-time constant.** Sixteen workers versus four is **+190 %** on a realistic chunk and
  **+260 %** on a near-window one, for **+6.6 MiB** of peak RSS at the short length and **no measurable difference** at
  the long one (1,479.3 → 1,479.4 MiB, inside pass-to-pass noise). That is the whole cost on this host's memory.
* **More stops being better at or before the machine's own count.** Thirty-two workers — twice `available_parallelism()`
  — ran at **91.4 tok/s, worse than four**, while burning **1,553 % CPU**: more cores asked for, less work done, more of
  the machine consumed doing it. It was also the noisiest cell by a wide margin (24 % within-process spread), which is
  what contention looks like from the inside. The measured claim is therefore "the best count tried was 16 = available,
  and doubling it is worse than the default", not "the optimum is exactly `available_parallelism()`" — nothing between
  16 and 32 was probed, and going above the CPU count is not a design option any policy should offer anyway.
* **The vectors do not move.** Every worker count compared against the default is **bit-identical** —
  `max |Δ| = 0.000e+00`, cosine `1.000000000000` — at 1/2/4/6/8/12/16/**32** workers on the short chunk and 2/4/8/16 on
  the long one, in both logs' `PAIR` rows. The reproducibility objection D13 was filed with is not real *here*, so
  raising the count would not rewrite stored vectors or reorder search results. Its scope is stated because it is not a
  theorem: nothing in ggml promises it — `ggml/src/ggml-cpu/ggml-cpu.c:2410` sizes work as `MIN(n_threads, nrows)`, so
  the split genuinely depends on the count and today's splits happen to sum onto identical float-32. A llama.cpp re-pin
  re-runs the driver (which now appends this table by itself) before anyone quotes the row.
* **Short chunks scale worse than long ones (2.90× against 3.60× at 16 workers), and that same line is the likely
  mechanism** — `MIN(n_threads, nrows)` leaves workers idle when a node has fewer rows than workers, and a 375-token
  sequence has less of everything to divide. Source plus the shape of the two columns; not measured per operator.

**Two facts about the number itself.** `std::thread::available_parallelism()` follows the CPU affinity mask, and the
affinity log carries the rows: the same 4-worker cell reports `available=16` unrestricted, **`available=4`** under
`taskset -c 0-3` and **`available=8`** under `-c 0-7`, at 157.5 / 157.6 / 158.8 tok/s — a cpuset that already fits the
worker count costs nothing, which is what makes a derived default sane inside a container. Rust documents that it also
respects cgroup quotas; this host has no container to try that in, so it is not claimed here. And `llama_n_threads()`
**echoes what the context was told** rather than measuring what ran (`src/llama-context.cpp:204-205` copies the field,
`:954-960` returns it): no cell log contains ggml's `more threads than available` warning — the driver now copies any
warning line into the log rather than grepping in a way that could never match — but the evidence that workers actually
ran is the 9.4× between one worker and sixteen, not the readback.

**What this did decide (same day, after this section was first written).** The human chose option (c) below, and
`docs/design-m2-thread-policy.md` implements it: `[embeddings] threads = "auto"` resolves to
`min(cpus, max(min(cpus, 4), floor(0.8 × cpus)))`, so **this host now runs twelve workers instead of four** and the
throughput rows in this design document — §5's token costs, §9's package table, and every corpus figure in the subsections
above — describe a four-worker run. They are kept as what they are: measurements of the configuration they were taken in,
with `threads = 4` restoring that configuration exactly.

**What remained undecided, and then did not.** The corpus re-measurement under the new default was filed as its own
measurement event; it ran the same day (`### The corpus at twelve workers` below, with its committed log), so §14's
end-to-end figures now exist in both configurations instead of one being extrapolated from a forward-pass ratio. The options, with
numbers from the table: (a) leave it at four; (b) use all of `available_parallelism()` — +190 % / +260 % here, ~14 cores
busy; (c) a fraction of it. On percentages: 80 % of 16 is 12 workers, which buys 395.1 of the available 459.6 tok/s
(86 % of the gain) and leaves four CPUs — but **on a two-core laptop the same 80 % is one worker at 49.1 tok/s, a third
of today**, so a fraction without a floor is a regression aimed at exactly the machines that can least afford it. What
was *not* measured: anything above 16 workers on any host, and the whole command (`np embed`'s chunking and database
writes) rather than the forward pass — §14's corpus rows remain a four-worker measurement.

### The corpus at twelve workers (R8 follow-up, 2026-11-02)

The D13 numbers above are forward-pass throughput. Whether they survive `np embed`'s chunking, hashing and SQLite writes —
the part of the pipeline that does not scale with threads at all — was a ratio waiting to be measured, not a result. It ran
as its own case (`local_corpus.rs`'s `the_corpus_pass_under_the_auto_worker_count_is_measured`) while `run_pass` keeps
pinning four, so nothing above this subsection silently changes meaning. Log:
`crates/np-core/tests/probes/corpus-auto-2026-11-02.log`.

| 2,048 chunks (one corpus pass) | four workers (control, same day) | auto = twelve, run 1 | auto = twelve, run 2 |
|---|---|---|---|
| steady wall time | 456.43 s | **181.41 s** | **180.97 s** |
| chunks/hour | 16,153 | **40,642** | **40,741** |
| tokens/s (sample-derived) | 154.5 | 388.6 | 389.6 |
| `VmRSS` drift across the pass | +1,556 KiB | +1,556 KiB | +1,556 KiB |
| peak `VmHWM` | 447,288 KiB | 446,392 KiB | 446,440 KiB |
| cold start (load + one decode) | 0.42 s | 0.40 s | 0.39 s |

**2.516× / 2.522× end to end**, within a rounding error of the forward-pass ratio D13 predicted (2.49× at twelve workers) —
so the database and chunking cost is not what was limiting the corpus, and it does not become the bottleneck at twelve
workers either. Two runs are quoted side by side rather than averaged (§8), and a **four-worker control was re-run the same
day** because a ratio taken across two days is also a claim about the host: today's four-worker pass reproduces the
2026-10-31 pair to within 0.06 %, so this machine did not simply get faster.

What it does **not** buy, stated because the projection table makes it easy to over-read:

* **The evening rule's verdicts do not flip.** At four workers the largest projected cohort (20,000 notes) already fitted
  inside the 4 h threshold at 1.24 h; at twelve it takes 0.49 h. The gain is headroom — roughly 64,600 chunks per evening
  becoming ~162,900 — not a cohort that previously failed now passing.
* **Memory behaviour is unchanged within measurement.** Drift was +1,556 KiB in all three passes (allocator territory, as
  round 3 concluded), and peak `VmHWM` moved −0.2 %, which at this granularity is "no change". That is not a contradiction
  of D13's "+6.6 MiB for twelve workers": that was mid-run `VmRSS` between two single-chunk probes, while the whole-process
  peak here is dominated by the 1,104 MiB compute reservation.
* **The cohort solve (31.1 ms fixed + 5.53 ms/token) is still four-worker.** It measures per-decode overhead, which is what
  batching would amortise; re-running it at twelve workers would answer a different question and this case deliberately
  does not.

### What this decides about §5's amendments

Keeping EmbeddingGemma-2 keeps amendment (a) alive: the two-file artifact pair stays in the plan, and R7c's spike now runs against v0.8.0's
`tools/mtmd` headers rather than a hypothetical. Native 768-d storage (§5) is unaffected — that was a width decision, not a runtime one.
