# ADR 0012 — Embeddings may come from a self-hosted endpoint

**Status:** accepted. **Asked:** May np take its vectors from an external, self-hosted OpenAI-compatible embedding server
instead of a model running in its own process?
**Recorded here:** 2026-12-04, the day this record was written (`date -u`). The ruling reached this round as the repository
owner's instruction rather than as a dated document, so no earlier ruling date is quoted.

## Decision

**Yes.** `embeddings.provider = "openai-compatible"` is a working provider. np sends passages and queries to
`POST {NP_EMBED_BASE_URL}/embeddings` and stores what comes back, beside the local provider of
[ADR 0003](0003-local-embeddinggemma-at-768.md) rather than instead of it. The design is
[`design-f53-embedding-endpoint.md`](../design-f53-embedding-endpoint.md).

## What this supersedes

- The refusal `Config::load` gave for this spelling ("embeddings are local now: nothing in np dials out for a vector") and
  the matching refusal in np-cli's provider resolution. Both are removed.
- The ruling recorded in [`design-m2-local-embeddings.md`](../design-m2-local-embeddings.md) §10 that kept the spelling
  "parseable and refused". The spelling stays as it was. What changes is that it is no longer refused.
- Nothing in ADR 0003. The local model remains the default path, the one `embeddings.enable` with a pinned id selects, and
  the one the release assets are built to run.

## Guard rails, which are part of the decision

1. **The address and the key come only from the environment** — `NP_EMBED_BASE_URL` and `NP_EMBED_API_KEY`, as
   [ADR 0004](0004-endpoint-candidate-and-secret-hygiene.md) already says. No config key holds either, no serve parameter
   carries either, and `config_write` cannot write either. Whoever starts `np` (or `np serve`) sets them.
2. **The key never appears in a log line, a diagnostics record or an error message.** The base URL's host may appear, so a
   refusal can say which server refused. Its userinfo, path and query string never appear. A surface that reports the
   endpoint reports whether each variable is set, as a boolean, and never its value.
3. **Keyword fallback when the endpoint is down.** A hybrid search whose endpoint cannot be reached answers from the keyword
   index and says so (`offline: true`), exactly as it does when a model fetch finds no network. `--mode semantic` refuses,
   as it already does for every missing semantic half.
4. **Vectors from different models are never mixed.** The id stored with endpoint vectors is derived from the endpoint
   model's name, the width and both prefixes. It cannot equal a local model id, and it changes whenever one of those
   inputs changes, so switching the endpoint model re-embeds under a new id rather than comparing across vector spaces.
5. **Nothing in CI authenticates to a real endpoint.** The tests run a fake server on `127.0.0.1` inside the test process.

## Consequences

- The network client that `fetch` already compiles in (`ureq` with TLS) now has a second caller. The provider lives behind
  the same `fetch` feature, which is default-on and part of every release asset, so a build that opted out of the network
  opted out of both.
- Indexing (`np scan`) still contacts nothing. Only `np embed`, `np setup` and a search that embeds its query can reach the
  endpoint.
- A vault embedded through the endpoint needs that endpoint to search by meaning. When it is unreachable, search degrades
  to keywords and does not fail.
