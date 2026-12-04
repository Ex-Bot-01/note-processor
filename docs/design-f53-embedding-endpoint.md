# F53 — Embeddings from a self-hosted endpoint: `provider = "openai-compatible"` works

**Status: built.** The ruling is [ADR 0012](adr/0012-embeddings-may-come-from-an-endpoint.md). It reverses the refusal recorded in
[`design-m2-local-embeddings.md`](design-m2-local-embeddings.md) §10. Secrets travel the way
[ADR 0004](adr/0004-endpoint-candidate-and-secret-hygiene.md) says they do. F52 was the last number taken.

## 1. What changes for a user

```toml
[embeddings]
provider = "openai-compatible"
model = "qwen3-embedding"     # the name the server knows
dim = 1024                    # required: the width the server answers with
prefix_doc = ""               # optional, default ""
prefix_query = ""             # optional, default ""
```

```sh
export NP_EMBED_BASE_URL=http://127.0.0.1:8080/v1   # with or without the /v1 path
export NP_EMBED_API_KEY=…                           # optional; sent only when set and non-empty
np embed ~/notes
np search ~/notes "what did we decide about the venue"
```

`np embed`, `np setup` and `np search` then work exactly as they do with the local model. The only differences are where the
vectors are computed and the id they are stored under.

## 2. The provider: `np_core::endpoint::EndpointEmbedder`

- **Request.** `POST {base}/embeddings`, where `base` is `NP_EMBED_BASE_URL` with one trailing `/` removed and nothing else
  changed. The body is `{"model": <embeddings.model>, "input": [<prefixed text>, …]}`. `Authorization: Bearer <key>` is sent
  only when `NP_EMBED_API_KEY` is set and non-empty. One request carries at most 64 inputs, and `embed_run` already hands
  over batches of 8.
- **Prefixes.** `embed` sends `prefix_doc + text` and `embed_query` sends `prefix_query + text`. Both go through
  `embed::prefixed`, and `model_inputs` returns the same strings, so the stamp covers exactly what the server read. Nothing
  else adds a prefix.
- **Answer.** `data[*].embedding`, put back in order by `data[*].index` when the server sends it. The provider refuses any
  of these, before a write:
  - a count that is not one vector per input;
  - a vector whose width is not `embeddings.dim` (`EmbedError::DimensionMismatch`);
  - a component that is not finite.
  Each vector is then scaled to unit length, because search compares unit vectors and refuses a query vector of any other
  length, and servers differ on whether they normalise. A vector of zero length is refused as malformed.
- **Errors**, one `EmbedError` variant per thing that went wrong:

  | Situation | Variant | Sentence carries |
  |---|---|---|
  | `NP_EMBED_BASE_URL` unset or empty, not `http(s)://host…`, or carrying userinfo, a query string or a fragment | `EndpointUnconfigured` | the variable's name and the rule broken, never the value |
  | connect, DNS, TLS or timeout failure | `EndpointUnreachable` | the host (with port) |
  | HTTP 401 or 403 | `EndpointRefused` | the host, the status, and the advice to check `NP_EMBED_API_KEY` |
  | any other non-2xx | `EndpointStatus` | the host and the status |
  | a body that is not the documented JSON | `EndpointMalformed` | the host and which part was wrong |

  The host is cut out of the URL by the provider itself. `ureq`'s own error text names the full URL, so it is never
  forwarded. Because the key exists only in a request header, no sentence can contain it.
- **Construction** reads the two variables once. A missing base URL is `EndpointUnconfigured`, which `np embed` and
  `np search` print as a refusal at exit 1. It is not a panic, and it is not a silent keyword answer, because it is a setup
  mistake that a person has to fix.
- **Timeouts.** 5 s to connect and 120 s to read. A search against a server that is down answers from keywords within the
  connect timeout.

## 3. Identity: which `models` row endpoint vectors live under

`embeddings.model` holds the server's name for its model, such as `Qwen/Qwen3-Embedding-0.6B`. That string cannot be a
`models.id`: ids are lowercase file-name-safe, and the same name could also be a local id. So the stored id is derived:

```
endpoint-<slug>-<12 hex>
```

- `slug` is the model name, lowercased, with every character outside `[a-z0-9._-]` replaced by `-`, and cut to 32 characters.
  It is there for a person reading `np models list`.
- The 12 hex characters are the start of the sha256 of `openai-compatible`, the model name, `dim`, `prefix_doc` and
  `prefix_query`, separated by newlines.

The local design's identity rule (§4 there) carries over unchanged: **width and prefixes are part of identity**. Changing the
endpoint model, the width or either prefix gives a new id. `np embed` then owes every chunk under the new id, and search reads
only the new id's vectors, so two vector spaces are never compared. The old id's rows stay where they are, as they do
when a local model is switched. Every local id is either pinned or installed by a person, and no pinned id starts with
`endpoint-`, so the prefix keeps the two families apart by name. The hash does the same between endpoint configurations.

**The base URL is not part of identity.** Including it would put a fingerprint of the address in the database, and it would
re-embed a whole vault when only a port changes. Two servers that serve the same model name are assumed to produce the same
vectors. If they do not, give the model a different name in config.

`np embed` writes the row when it is absent: `sha256 = NULL`, the existing marker for a provider with no local weights, plus
the width and both prefixes. Search never writes it. A search before the first embed finds no vectors under that id and
answers the way it always does for that state.

## 4. Configuration

- `openai-compatible` loads. `model` must be set: non-empty, at most 256 characters, no control characters. `dim` must be
  set, and it is already bounded to 1..=65535.
- `prefix_doc` and `prefix_query` are new keys with the same names as the `models` columns they become. Only this provider
  reads them. A local model's prefixes come from its row, as before. `max_tokens`, `threads`, `query_threads` and
  `log_level` are local-only, as before.
- No key holds a URL or a key. `NP_EMBED_*` are read by the provider and by nothing in `config.rs`, so `np scan` behaves the
  same whether or not they are set.

## 5. Doors

- **`embeddings.enable`** takes optional `provider` (`"local-model"`, the default, or `"openai-compatible"`). With
  `openai-compatible` it requires `model` and `dim`, and accepts `prefix_doc` and `prefix_query`. The base URL and the key
  are never parameters. An unknown key is still refused, and so are `dim` or a prefix sent with `local-model`.
  `config_write` writes `provider`, `model`, `dim`, `prefix_doc` and `prefix_query` through the same validate-by-loading path.
  `changed` lists only keys whose resolved value moved. An omitted prefix means `""`, so it clears a prefix written earlier.
  The answer gains one key, `endpoint: {model_id, dim, base_url_set, api_key_set}`, which is present only for this provider. The endpoint
  provider needs `fetch` and not `local-model`, so a build with the HTTP client can enable it without the runtime.
- **A local enable over an endpoint config** also rewrites `dim` to the pin's width when the file holds a different one.
  Otherwise the next `embed` would refuse with a width mismatch that the enable itself created.
- **`status.get` and `models.list`** (serve) gain `embedding_provider`:
  `{provider, model, dim, model_id}`, plus `base_url_set` and `api_key_set` when the provider is `openai-compatible`.
  `model_id` is the id vectors are stored under, which for this provider is the derived one.
- **Search.** A hybrid search whose query embedding fails with `EndpointUnreachable`, or with a 5xx status, answers from
  keywords with `offline: true` and the new reason token `endpoint-unreachable`. Its diagnostic rule is the existing
  `offline`, which an operator's alert already matches. `--mode semantic` refuses with the provider's sentence. A 401 or a
  malformed answer is not a down server: it refuses in both modes, so a wrong key is not hidden behind keyword results.
- **`np embed`** with an unreachable endpoint reports arm (iv), `owed and not produced`, with the provider's sentence and
  `offline: true`. Nothing is written for the batch that failed.

## 6. What is not built

- **Images.** Figures are not sent to the endpoint. They count as refused under the existing `build` class, the same answer
  a build without the vision runtime gives.
- **Token budgets.** np has no tokenizer for a remote model, so `max_tokens` is not enforced for this provider. A chunk the
  server rejects as too long arrives as `EndpointStatus`.
- **Retries.** A failed request is reported, not retried. The next `np embed` resumes from the chunks that are still owed.
- **Holding the provider between requests in `np serve`.** There are no weights to keep resident, so `models.warm` answers
  `loaded: false` for this provider, with a note saying the endpoint holds its own model.

## 7. How it is tested

Every case runs against a server on `127.0.0.1:0`, started inside the test on a `std::net::TcpListener`. The server records
each request and answers from a script. Nothing leaves the machine, and no test reads a real `NP_EMBED_*` value.

- `crates/np-core/tests/endpoint.rs` covers: passages and queries round-trip; each prefix is applied once; the bearer header
  is present only with a non-empty key; a width mismatch is refused; a 401 names neither the key nor the full URL; an
  unreachable port is `EndpointUnreachable`; malformed JSON is `EndpointMalformed`; base URLs with and without `/v1` and a
  trailing `/` all reach `/embeddings`; the derived id differs per model, width and prefix and is never a pinned id.
- `crates/np-core/tests/config.rs` covers: `openai-compatible` loads with `model` and `dim` and refuses without either.
- `crates/np-core/tests/config_write.rs` covers: the endpoint target writes and validates its keys, and a local enable
  repairs a foreign `dim`.
- `crates/np-cli/tests/cli.rs` covers: `np embed` then `np search` through the fake server; a hybrid search against a closed
  port falls back to keywords with `offline: true`; a missing `NP_EMBED_BASE_URL` refuses.
- `crates/np-cli/tests/serve.rs` covers: `embeddings.enable` with the endpoint params, its refusals, and
  `embedding_provider` on `status.get` and `models.list`.
