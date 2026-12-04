//! `np serve` — JSON-RPC 2.0 over standard input/output, for a program that wants to ask `np` questions without owning a shell.
//!
//! **Why this exists and what it is not.** A frontend needs three things argv does not give it cheaply: no process start per question, no model
//! reload per question (a fresh `np` re-reads a 309 MB artifact before its first search), and one place to hold a workspace open. This module is
//! the smallest surface that provides them: **one long-lived process, newline-delimited JSON in and out, no port, no auth, no daemon**. The
//! loopback HTTP API, watcher and autostart are later milestones with their own design ahead of them; nothing here
//! pre-implements them, and the dispatcher is a plain function so that an HTTP adapter can call it later without re-deciding what a request means.
//!
//! # The one rule everything else follows from
//!
//! **stdout is the protocol.** Every human sentence, every llama.cpp warning, every fetch announcement and every drift notice goes
//! to stderr; stdout carries one JSON object per line and nothing else. That is not a style preference: `np` already guarantees "stdout is
//! exactly one JSON document" under `--json`, and Stage 10 of the operator's harness exists to prove it on Windows. A server that leaked a
//! progress line onto stdout would corrupt a client's parse in a way that looks like an `np` bug.
//!
//! # Results are the CLI's documents, not a second vocabulary
//!
//! Each method returns *the same object* `np <verb> --json` prints — built by the same function on both channels ([`crate::commands::search::search_document`],
//! [`crate::commands::embed::embed_report`] plus [`crate::commands::embed::insert_drift`], [`crate::commands::models::listing_json`]). Two implementations of one state is how a screen starts
//! disagreeing with a terminal about what `vectors: false` meant, which is the failure this whole repository has been carding against.
//! A test asserts the equality directly rather than trusting the intent.
//!
//! # States stay states
//!
//! A locked workspace (`locked: true`), an offline fetch and a degraded hybrid answer come back as a *successful*
//! response whose result says so. Only things that are genuinely the caller's fault — unparseable JSON, an unknown method, parameters that name no
//! such thing, a refusal before any work — use JSON-RPC's `error` object. An app must never have to pattern-match a sentence to learn the network
//! was down; that rule cost three cards to establish and travels here unchanged.

use std::error::Error;
use std::io::{self, Write};
use std::time::Duration;

use serde_json::{json, Value};

use np_core::progress::{Phase, ProgressEvent};
use np_core::search::SearchMode;

/// The protocol version this build speaks. A client sends its own number in `initialize` and compares; an incompatible change is a bump rather
/// than a mystery. Nothing branches on it yet — there is nothing to branch about — which is the point of shipping it now, while adding it is free.
pub const PROTOCOL: u64 = 1;

/// The methods this build answers, in the order a support screen would list them. Kept beside [`dispatch`] rather than derived from it because a
/// client that calls something absent gets `-32601` and a support report that names what *was* available.
pub const METHODS: &[&str] = &[
    // `status.get` is last-but-one because it is the only method that reads state the server did not create this
    // instant — and, with `cancel`, one of the two the reader answers at once, even while another request runs.
    "status.get",
    "initialize",
    "search",
    "scan",
    "embed",
    "models.list",
    // `links.list` is second-to-last because it is the newest reader and, like `status.get`, answers a question the
    // terminal does not ask. It was added inside protocol 1: an added method is a compatible change, and a client
    // that wants to know whether this build has it reads this array — which is the same way `status.get` shipped.
    "links.list",
    // The tasks the notes carry, for a client's daily view (`docs/design-m3a-tasks-as-a-query.md`). A reader like `links.list`,
    // added inside protocol 1 for the same reason.
    "items.list",
    // The door a consent answer needs. Added inside protocol 1 for the same reason `links.list` was —
    // an added method is a compatible change, and a client that must know whether this build can act on *yes* reads this array
    // rather than comparing version strings.
    "embeddings.enable",
    "embeddings.disable",
    // The three doors a long-lived client needs around models the server keeps between requests: stop a request it no longer
    // wants, load ahead of the first query, and hand the memory back. Added inside protocol 1, like every method above.
    "cancel",
    "models.warm",
    "models.release",
    "shutdown",
];

/// A JSON-RPC fault: the caller's request was wrong, or `np` refused before doing any work. Codes are the spec's reserved ones plus `-32000` for
/// "refused", which is deliberately one code rather than a per-sentence numbering — the message carries the sentence verbatim, and it is the same
/// sentence `np:` prints on stderr, so a UI can show it without a translation table.
struct Fault {
    code: i64,
    message: String,
}

impl Fault {
    const PARSE_ERROR: i64 = -32700;
    const INVALID_REQUEST: i64 = -32600;
    const METHOD_NOT_FOUND: i64 = -32601;
    const INVALID_PARAMS: i64 = -32602;
    /// `np` refused before doing work (workspace is not a directory, config is unreadable, provider misconfigured).
    const REFUSED: i64 = -32000;
    /// A panic inside a handler. Reported and survived: one bad note must not end a session.
    const INTERNAL: i64 = -32603;
    /// The client cancelled this request (`cancel`) before it finished. The number LSP uses for the same answer, so a client
    /// that already speaks one JSON-RPC dialect recognises it.
    const CANCELLED: i64 = -32800;

    fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// What a handler may return instead of a document.
///
/// Two kinds because the two kinds need different codes and are different people's problems: [`ServeError::Fault`] is mine or the caller's — a
/// parameter that names no such thing, a method this build does not have — and [`ServeError::Refused`] is the world's: the workspace is not a
/// directory, the config is unreadable, the provider is switched off. Every CLI refusal already reads as a complete sentence (`locked: another
/// process is writing this workspace …`), which is why refusal wraps rather than re-words: the same text a person sees on stderr is what an app
/// can show, with no translation table between them.
enum ServeError {
    Fault(Fault),
    Refused(Box<dyn Error>),
}

impl ServeError {
    fn fault(code: i64, message: impl Into<String>) -> Self {
        Self::Fault(Fault::new(code, message))
    }
}

impl From<Box<dyn Error>> for ServeError {
    fn from(source: Box<dyn Error>) -> Self {
        Self::Refused(source)
    }
}

/// Wrap any lower layer's error as a refusal, so `?` reads the same at every call into the CLI's own functions. Concrete error types
/// (`ScanError`, `ModelError`, `serde_json::Error`) cannot convert themselves through a blanket impl without colliding with the boxed one above,
/// which is why this is a function and not a `From`.
fn refused<E: Into<Box<dyn Error>>>(source: E) -> ServeError {
    ServeError::Refused(source.into())
}

/// Serve until stdin closes. Returns `Ok` on EOF and on `shutdown`: a client that hung up is not a failure, and neither is one that said goodbye.
pub fn serve() -> Result<(), Box<dyn Error>> {
    // One sink for both threads, written a whole line at a time: interleaving bytes on a shared stdout is exactly the
    // corruption a client cannot recover from.
    let clock = crate::serve_channel::SystemClock::new();
    crate::serve_channel::serve_threaded(
        io::stdin().lock(),
        crate::serve_channel::SharedSink::new(crate::serve_channel::StdoutLines(io::stdout())),
        &clock,
        std::sync::Arc::new(crate::serve_channel::Session::default()),
    );
    Ok(())
}

/// One line in, at most one response out (`None` for notifications and unparseable garbage).
///
/// Split from [`serve`] so the whole protocol is testable without a pipe: the tests call this with a string and read a value back.
pub(crate) fn handle_line(line: &str, ch: &mut crate::serve_channel::Channel<'_>) -> Option<Value> {
    if line.trim().is_empty() {
        // A blank line is not a request. Silently ignored rather than faulted, because the likely source is a client writing "\n" to flush or keep
        // the pipe warm — answering that with an error would train it to stop asking. The rule lives here rather than in the read loop so that it
        // is one branch with a unit test, not a line of the loop that no in-process test can reach.
        return None;
    }
    let request: Value = match serde_json::from_str(line) {
        Ok(request) => request,
        Err(source) => {
            // `-32700` carries `id: null` because the id was never readable. A line that is valid JSON but not an object lands here too via the
            // shape check below — both are "I could not read your request", and the caller cannot tell me which because that is what failed.
            return Some(fault(Value::Null, Fault::PARSE_ERROR, source.to_string()));
        }
    };
    let id = request.get("id").cloned();
    let is_notification = id.is_none();
    if request.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return if is_notification {
            None
        } else {
            Some(fault(
                id.unwrap(),
                Fault::INVALID_REQUEST,
                "this interface is JSON-RPC 2.0: send \"jsonrpc\": \"2.0\"",
            ))
        };
    }
    let Some(method) = request.get("method").and_then(Value::as_str) else {
        return if is_notification {
            None
        } else {
            Some(fault(
                id.unwrap(),
                Fault::INVALID_REQUEST,
                "a request needs a \"method\" string",
            ))
        };
    };
    let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
    // A panic in a handler is the caller's bad note or my bug; either way it must cost one response, not the session. `AssertUnwindSafe` is
    // honest here rather than a shrug: the state shared between requests is configuration and an open database handle, and nothing in this module
    // reads a value a panicked handler could have left half-updated — the workspace write lock releases through `Drop` on unwind either way.
    // The id travels with the call: a progress line names the request it belongs to, and a command that arrived as a
    // notification has no id to name — which is a different thing from an id of `null` (**Review Focus 5**).
    let call_id = id.clone();
    // **Every diagnostic this request causes carries the request**. The span opens here,
    // where both facts are known and before anything can emit, and closes on every path out of this function — including
    // the panic path, whose record is the one a reader most needs to place.
    //
    // Both fields are declared empty and recorded only when they exist. A notification has no id and gets no `request`
    // key rather than a null one — the same rule `serve_channel.rs` keeps on the wire, for the same reason: `null` would
    // make "no id", "id is null" and "not part of a request" one indistinguishable answer. A non-string, non-integer id
    // (an object, an array) correlates on nothing, so it too leaves the key out rather than inventing a spelling.
    let span = tracing::info_span!(
        target: np_core::diagnostics::target::SERVE,
        "serve.request",
        request = tracing::field::Empty,
        workspace = tracing::field::Empty,
    );
    match id.as_ref() {
        Some(Value::String(text)) => {
            span.record("request", text.as_str());
        }
        Some(Value::Number(number)) => {
            if let Some(as_u64) = number.as_u64() {
                span.record("request", as_u64);
            } else if let Some(as_i64) = number.as_i64() {
                span.record("request", as_i64);
            }
        }
        _ => {}
    }
    if let Some(workspace) = params.get("workspace").and_then(Value::as_str) {
        span.record("workspace", workspace);
    }
    let _entered = span.enter();
    let rule_records_before = crate::diag::rule_records();
    // Cancelled while it waited in the queue: answered in its turn, as cancelled, without running.
    let outcome = if ch.take_cancelled_before_start() {
        Ok(Err(ServeError::Fault(cancelled(id.as_ref()))))
    } else {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            dispatch(method, &params, call_id.as_ref(), ch)
        }))
    };
    // Every arm below ends the same way: a **fault value** or a **result**, and one terminal notification built from
    // which of the two it was. Doing this in one place rather than per handler is the point — "did this request end well"
    // is one question, and two places answering it is how a degraded success starts reporting itself as an error.
    let mut failure = crate::commands::common::Failure::Other;
    let outcome: Result<Value, Fault> = match outcome {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(ServeError::Fault(fault))) => Err(fault),
        // A search that noticed the cancel between two pairs says so in its own error type; it is the client's cancel, not a
        // refusal, and gets the cancel's code.
        Ok(Err(ServeError::Refused(source)))
            if matches!(
                source.downcast_ref::<np_core::search::SearchError>(),
                Some(np_core::search::SearchError::Cancelled)
            ) =>
        {
            Err(cancelled(id.as_ref()))
        }
        Ok(Err(ServeError::Refused(source))) => {
            // A refusal is `-32000` with the CLI's own sentence, and nothing else: no code per sentence, because a caller that branches on an
            // error *kind* should be branching on a state key in the result (the lock rule), not on a fault number.
            failure = crate::commands::common::Failure::of(&*source);
            Err(Fault::new(Fault::REFUSED, source.to_string()))
        }
        Err(_) => {
            let _ = writeln!(
                io::stderr(),
                "np: serve: `{method}` panicked; the server is still running"
            );
            Err(Fault::new(
                Fault::INTERNAL,
                format!("`{method}` panicked inside np"),
            ))
        }
    };
    // **Every request that did not get its result is explained in the log**, inside the request's span so the record
    // carries `request` and `workspace`. A request whose own code already wrote a rule record (`config-refused`, a rerank
    // decline) is explained once, by that record — "one refusal, one record". `database-busy` is written regardless, because
    // nothing else ever names that failure. A cancel is the client's own choice, not a failure.
    if let Err(fault) = &outcome {
        if failure == crate::commands::common::Failure::Other {
            failure = crate::commands::common::Failure::from_message(&fault.message);
        }
        let explained = crate::diag::rule_records() != rule_records_before;
        if fault.code != Fault::CANCELLED
            && (failure == crate::commands::common::Failure::DatabaseBusy || !explained)
        {
            tracing::error!(
                target: np_core::diagnostics::target::SERVE,
                rule = failure.rule(),
                what = method,
                "`{method}` failed ({}): {}",
                fault.code,
                fault.message
            );
        }
    }
    let elapsed = ch.since_request();
    ch.set_last(last_document(id.as_ref(), method, &outcome, elapsed));
    ch.queue_terminal(terminal_params(id.as_ref(), method, &outcome, elapsed));
    match outcome {
        Ok(result) => (!is_notification)
            .then(|| json!({"jsonrpc": "2.0", "id": id.unwrap(), "result": result})),
        Err(fault) => (!is_notification).then(|| fault_response(id.unwrap_or(Value::Null), fault)),
    }
}

/// The state keys a terminal notification copies from its own result. Copied, never invented: an absent key on
/// the response is an absent key on the line, which is how a client can tell "this run was offline" from "this run said
/// nothing about being offline".
/// `indexed` exists for that reason: a client that shows "not indexed yet — index it?" while a search is in
/// flight needs the workspace's state from the line it already reads, not from a second request.
const TERMINAL_STATE_KEYS: [&str; 6] = [
    "outcome", "locked", "offline", "reason", "vectors", "indexed",
];

/// The last `np/progress` line of a request: `completed` when the answer was a result, `refused` when it was an error
/// object (the terminal rule).
///
/// The names matter more than they look. `ready`/`stopped`, which an earlier draft used, imply that "stopped" went wrong;
/// `{locked: true}` and `{offline: true}` are **results**, so a client that saw them must be told it saw a completion —
/// otherwise every contention refusal becomes a red banner in a GUI that read the phase as a verdict.
fn terminal_params(
    request: Option<&Value>,
    command: &str,
    outcome: &Result<Value, Fault>,
    since: Duration,
) -> Value {
    let mut params = serde_json::Map::new();
    if let Some(id) = request {
        params.insert("request".to_string(), id.clone());
    }
    params.insert("command".to_string(), json!(command));
    params.insert("since_ms".to_string(), json!(since.as_millis() as u64));
    match outcome {
        Ok(result) => {
            params.insert("phase".to_string(), json!("completed"));
            for key in TERMINAL_STATE_KEYS {
                if let Some(value) = result.get(key) {
                    params.insert(key.to_string(), value.clone());
                }
            }
        }
        Err(fault) => {
            params.insert("phase".to_string(), json!("refused"));
            // Only the code travels. The fault's sentence is already in the error object the client received, and a
            // progress line that repeated it would be a second place for prose to drift out of step with the answer.
            params.insert("code".to_string(), json!(fault.code));
        }
    }
    Value::Object(params)
}

/// The one slot of session memory `status.get` reads: what finished, when, and how long it took.
fn last_document(
    request: Option<&Value>,
    command: &str,
    outcome: &Result<Value, Fault>,
    elapsed: Duration,
) -> Value {
    let mut last = serde_json::Map::new();
    if let Some(id) = request {
        last.insert("request".to_string(), id.clone());
    }
    last.insert("command".to_string(), json!(command));
    match outcome {
        Ok(result) => {
            last.insert("phase".to_string(), json!("completed"));
            if let Some(outcome) = result.get("outcome").and_then(Value::as_str) {
                last.insert("outcome".to_string(), json!(outcome));
            }
        }
        Err(fault) => {
            last.insert("phase".to_string(), json!("refused"));
            last.insert("code".to_string(), json!(fault.code));
        }
    }
    last.insert("elapsed_ms".to_string(), json!(elapsed.as_millis() as u64));
    Value::Object(last)
}

/// Route one request. Every mutating method acquires and releases the workspace write lock **inside itself** — never across requests — because a
/// server that held it for its whole life would refuse its own next command after two seconds, which is the lock rule working as designed against the wrong
/// caller.
fn dispatch(
    method: &str,
    params: &Value,
    request: Option<&Value>,
    ch: &mut crate::serve_channel::Channel<'_>,
) -> Result<Value, ServeError> {
    match method {
        "initialize" => initialize(params, ch),
        "search" => search(params, request, ch),
        "scan" => scan(params, request, ch),
        "embed" => embed(params, request, ch),
        "models.list" => models_list(params),
        "links.list" => links_list(params),
        "items.list" => items_list(params),
        "embeddings.enable" => embeddings_enable(params),
        "embeddings.disable" => embeddings_disable(params),

        "status.get" => status(params, ch),
        "cancel" => cancel(params, ch),
        "models.warm" => models_warm(params),
        "models.release" => models_release(ch),
        // The client asked to be done. Answer first, then stop reading: a response that races the pipe closing is a
        // response nobody received. Closing stdin still works and still exits 0 — this only means `shutdown` alone is
        // believed as the request it is, rather than as a hint the server is free to ignore until EOF.
        "shutdown" => {
            ch.request_shutdown();
            Ok(json!({ "protocol": PROTOCOL }))
        }
        other => Err(ServeError::Fault(Fault::new(
            Fault::METHOD_NOT_FOUND,
            format!(
                "unknown method `{other}`: this build answers {}",
                METHODS.join(", ")
            ),
        ))),
    }
}

/// What a client can do with this binary. `features` is the compile-time truth — the same facts an embed refuses on — so a UI decides at startup
/// whether to draw an "embed" control at all instead of discovering the answer through a refusal.
fn initialize(
    params: &Value,
    ch: &mut crate::serve_channel::Channel<'_>,
) -> Result<Value, ServeError> {
    // **The only session-level fact this server keeps**: progress is off unless this connection asked for it,
    // and asking changes nothing else. A v0.3.0 client that never sends `notifications` sees the byte-identical stream
    // it saw before this feature existed.
    // **A wrong type is a fault, not a silence.** `"notifications": "yes"` reads as a request for progress that was
    // understood, and a client whose GUI stayed blank would have nothing to look at. Absent means off; present-and-wrong
    // means the caller's intent was clear and the value was not — the same distinction the config layer draws, where an
    // unknown key is refused rather than ignored because ignoring is how a typo becomes a silent behaviour change.
    let wants_progress = match params.get("notifications") {
        None => false,
        Some(Value::Bool(on)) => *on,
        Some(other) => {
            return Err(ServeError::fault(
                Fault::INVALID_PARAMS,
                format!("`notifications` needs true or false, not {other}"),
            ))
        }
    };
    ch.set_notifications(wants_progress);
    // **How long loaded models outlive the last request.** Absent keeps the server's default; 0 keeps nothing between
    // requests, which is how every search behaved before the server held models at all.
    match params.get("models_idle_secs") {
        None | Some(Value::Null) => {}
        Some(value) => match value.as_u64() {
            Some(secs) => ch.session().set_idle_secs(secs),
            None => {
                return Err(ServeError::fault(
                    Fault::INVALID_PARAMS,
                    format!("`models_idle_secs` needs a whole number of seconds (0 keeps nothing), not {value}"),
                ))
            }
        },
    }
    let mut result = json!({
        "np": env!("CARGO_PKG_VERSION"),
        "protocol": PROTOCOL,
        "features": {
            "local_model": cfg!(feature = "local-model"),
            "vision": cfg!(feature = "vision"),
            "fetch": cfg!(feature = "fetch"),
            // **`rerank` is a version marker rather than a fourth capability.** The stage is compiled into every build and can
            // *run* only where an inference runtime exists, so its value is `local_model`'s by construction; what a client reads
            // is the key's **presence** — "the `rerank` parameter on `search` means something to this server". It needs saying,
            // because only the two `embeddings.*` methods reject an unknown parameter: send `rerank` to an older build and it is
            // ignored, and the answer arrives in retrieval order as though nothing was asked.
            "rerank": cfg!(feature = "local-model"),
        },
        "methods": METHODS,
        // Seconds a loaded model stays resident after the last request — the value in force, whether the client set it or not.
        "models_idle_secs": ch.session().idle_secs(),
        // Where the index and model caches live. A path rather than a host: origin privacy forbids naming an *origin*, and this is the line a support
        // screenshot needs when someone asks "why does this vault have no vectors".
        "data_dir": np_core::config::Config::default().data_dir.display().to_string(),
    });
    // Support is advertised by the key's presence, so a client that asks an older server gets nothing and can fall back
    // to polling without a version check. `protocol` stays 1 either way: an optional parameter and added methods are
    // compatible changes, and reserving the number for incompatible ones is what makes it worth reading.
    if wants_progress {
        result["progress"] = json!(true);
    }
    Ok(result)
}

/// The workspace every method names for itself. No session state: a server holding three vaults open is one process, and "which vault am I on" is
/// the kind of question that produces a confident wrong answer rather than an error.
fn workspace_of(params: &Value) -> Result<std::path::PathBuf, ServeError> {
    let raw = params
        .get("workspace")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ServeError::fault(Fault::INVALID_PARAMS, "params need a \"workspace\" path")
        })?;
    if raw.is_empty() {
        return Err(ServeError::fault(
            Fault::INVALID_PARAMS,
            "\"workspace\" is empty: name the vault to work on",
        ));
    }
    Ok(std::path::PathBuf::from(raw))
}

fn search(
    params: &Value,
    request: Option<&Value>,
    ch: &mut crate::serve_channel::Channel<'_>,
) -> Result<Value, ServeError> {
    let workspace = workspace_of(params)?;
    let query = params.get("query").and_then(Value::as_str).ok_or_else(|| {
        ServeError::fault(Fault::INVALID_PARAMS, "params need a \"query\" string")
    })?;
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(crate::DEFAULT_SEARCH_LIMIT);
    let mode = match params.get("mode") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(match text.as_str() {
            "hybrid" => SearchMode::Hybrid,
            "semantic" => SearchMode::Semantic,
            "keyword" => SearchMode::Keyword,
            other => {
                return Err(ServeError::fault(
                    Fault::INVALID_PARAMS,
                    format!("unknown mode `{other}`: write hybrid, semantic or keyword"),
                ))
            }
        }),
        Some(_) => {
            return Err(ServeError::fault(
                Fault::INVALID_PARAMS,
                "\"mode\" must be a string: hybrid, semantic or keyword",
            ))
        }
    };
    // **`prefix` widens words; it does not sanitise them** (#6). Absent or `false` is `Prefix::Marked` — the same
    // rule the CLI runs with no flag, where a query word written `grand*` matches word beginnings because its author marked
    // it. `true` is `Prefix::EveryTerm`: every word in the query reaches what begins with it, which is the shape of
    // a front end's "match word beginnings" toggle. Saying plainly that `false` does not un-mark a typed `*` matters, because
    // a caller could otherwise read this key as a way to make query text literal — and it is not.
    let prefix = match params.get("prefix") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => np_core::search::Prefix::Marked,
        Some(Value::Bool(true)) => np_core::search::Prefix::EveryTerm,
        Some(_) => {
            return Err(ServeError::fault(
                Fault::INVALID_PARAMS,
                "\"prefix\" must be true or false",
            ))
        }
    };
    // `announce` false: the facts an announcement would print are in the document (`fetched.origin_kind`, `reason`), and stderr stays quiet for a
    // request that asked for neither prose nor progress.
    // **O2 brought search into scope** because hybrid may dial out: the default mode can trigger the same 309 MB pinned
    // fetch that `np embed` does, and a client watching a search that appears to hang on nothing would otherwise have no
    // way to learn it is downloading a model.
    let progress = crate::serve_channel::ServeProgress::new(ch, request.cloned(), "search");
    // **The rerank options mirror the two flags** (**F51**): `"rerank": true|false` says something, `null` (or the key absent)
    // says nothing and lets `[search] rerank` decide; `"rerank_text"` takes `"title-body"` or `"body"`. A value of the wrong type
    // is a fault naming the parameter, because a server that quietly ignored it would answer a different question than the one
    // the client asked.
    let rerank = match params.get("rerank") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(on)) => Some(*on),
        Some(_) => {
            return Err(ServeError::fault(
                Fault::INVALID_PARAMS,
                "\"rerank\" must be true, false or null",
            ))
        }
    };
    let rerank_text = match params.get("rerank_text") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => match text.parse::<np_core::search::RerankText>() {
            Ok(policy) => Some(policy),
            // The CLI's own sentence, verbatim: one refusal wording for both doors, so a client and a human reading the same
            // mistake get the same two accepted words.
            Err(err) => return Err(ServeError::fault(Fault::INVALID_PARAMS, err.to_string())),
        },
        Some(_) => {
            return Err(ServeError::fault(
                Fault::INVALID_PARAMS,
                "\"rerank_text\" must be a string: title-body or body",
            ))
        }
    };
    let run = crate::commands::search::search_run(
        &workspace,
        query,
        limit,
        mode,
        prefix,
        false,
        &progress,
        rerank,
        rerank_text,
    )?;
    Ok(crate::commands::search::search_document(&run))
}

fn scan(
    params: &Value,
    request: Option<&Value>,
    ch: &mut crate::serve_channel::Channel<'_>,
) -> Result<Value, ServeError> {
    let workspace = workspace_of(params)?;
    let cfg = crate::commands::common::load_config().map_err(refused)?;
    // **`locking` before the attempt, not after the grant**: a client watching a first run needs to see that
    // np is waiting on another writer, because from outside a blocked write and a slow scan look identical. The walk
    // itself stays unreported until scan grows a seam; this line is the part that needs none.
    let progress = crate::serve_channel::ServeProgress::new(ch, request.cloned(), "scan");
    crate::serve_channel::report(&progress, Phase::Locking, ProgressEvent::default());
    // The lock is taken and released inside this one request. A held-across-requests design would have the server refuse *itself* after 2 s,
    // which is the lock rule doing its job against the wrong caller.
    let _writer = match crate::commands::common::server_writer_lock(&cfg, &workspace, "scan")? {
        crate::commands::common::LockGrant::Contended(document) => return Ok(document),
        crate::commands::common::LockGrant::Held(guard) => guard,
    };
    // **Bookended, not live**: one line when the walk starts, one when it ends with its counts. A solo scan of
    // 4 000 notes measured 2.6 s, so per-file callbacks would mean threading a reporter through the hottest loop in
    // np-core to narrate two seconds — and `files_seen` / `notes_seen` already exist in the report the walk produces.
    // The opening bookend: no counts yet, because none have been counted.
    crate::serve_channel::report(&progress, Phase::Indexing, ProgressEvent::default());
    let report = np_core::scan(&workspace, &cfg).map_err(refused)?;
    let mut params = crate::serve_channel::progress_params(
        request,
        "scan",
        Phase::Indexing,
        &ProgressEvent::default(),
        ch.since_request(),
    );
    // `files_seen` is the files this pass looked at — new, changed, moved and unchanged. Removed paths are not counted:
    // they were seen by an earlier pass, and a count that mixed the two would not match the per-category numbers a
    // reader is reading beside it.
    let files_seen = report
        .added
        .saturating_add(report.modified)
        .saturating_add(report.moved)
        .saturating_add(report.unchanged);
    params["files_seen"] = json!(files_seen);
    params["notes_seen"] = json!(report.notes);
    ch.notify_unthrottled(Phase::Indexing, params);
    serde_json::to_value(report).map_err(refused)
}

fn embed(
    params: &Value,
    request: Option<&Value>,
    ch: &mut crate::serve_channel::Channel<'_>,
) -> Result<Value, ServeError> {
    let workspace = workspace_of(params)?;
    let cfg = crate::commands::common::load_config().map_err(refused)?;
    // Reported before the lock is attempted, for the same reason `scan` says it: waiting is the state a GUI has to draw.
    let progress = crate::serve_channel::ServeProgress::new(ch, request.cloned(), "embed");
    crate::serve_channel::report(&progress, Phase::Locking, ProgressEvent::default());
    let _writer = match crate::commands::common::server_writer_lock(&cfg, &workspace, "embed")? {
        crate::commands::common::LockGrant::Contended(document) => return Ok(document),
        crate::commands::common::LockGrant::Held(guard) => guard,
    };
    // (The reporter was built above, before the lock: `Channel::notify` is what knows whether this connection opted in,
    // so a handler that decided for itself would be a second place where "did they ask?" can be answered wrongly.)
    // The same function `np embed` runs — arm order, fetch trigger and all — with the human channel off. The drift notice still prints, on
    // stderr, because it is prose about a state the document also reports in `prefix_drift`.
    let report = crate::commands::embed::embed_report(
        &workspace,
        crate::commands::embed::AutoFetch::Deferred,
        false,
        &progress,
    )
    .map_err(refused)?;
    // The run stopped at a batch boundary because the client cancelled: every batch before it is committed and the rest stay
    // owed, so the next `embed` resumes rather than repeats. The report would describe a run nobody is waiting for.
    if np_core::progress::Progress::cancelled(&progress) {
        return Err(ServeError::Fault(cancelled(request)));
    }
    let drift = match report.model.as_deref() {
        Some(id) => crate::commands::embed::prefix_drift_notice(
            &crate::commands::common::load_config().map_err(refused)?,
            &workspace,
            id,
        )
        .map_err(refused)?,
        None => None,
    };
    crate::commands::embed::insert_drift(serde_json::to_value(&report).map_err(refused)?, drift)
        .map_err(refused)
}

/// What this connection knows, and what the disk says is being downloaded.
///
/// Every key always present — a client should be able to read `result["running"]` without first asking whether this
/// build has it:
///
/// * `last`: the finished activity this connection most recently answered (`{request, command, phase, elapsed_ms, …}`),
///   or `null` on a connection that has done nothing yet.
/// * `fetch_markers`: every `.fetching.*` marker in this workspace's models directory, read from disk. Reported, never
///   touched (the read-only-marker rule).
/// * `running`: the request the worker is handling right now (`{request, command, since_ms}`), or `null` when it is idle.
///   `status.get` is answered by the reader thread the moment it arrives, so this is a live answer, not the last one.
/// * `queued`: how many requests wait behind it.
/// * `models_held`: the model ids whose weights this server keeps resident between requests.
/// * `last_scan`: unix seconds of the last scan whose rows **committed** in this workspace, or `null` when none has —
///   including for a path that is not an indexed workspace at all. This is the question a GUI asks most often ("is what I'm
///   showing stale?"), and until now the only way to answer it was to run a scan, which is work rather than a reading. The
///   stamp is written inside the scan's own transaction (`np_core::scan::LAST_SCAN_KEY`), so a scan that never committed
///   cannot leave a timestamp claiming it did.
///
/// Nothing here **creates** a database. `last_scan` is read only when the workspace's `.sqlite` file already exists, because
/// `Db::open` mints directories and an empty file — a status question that created one would make every typo'd vault in
/// someone's config read as an indexed workspace to the next tool that looks.
fn status(params: &Value, ch: &crate::serve_channel::Channel<'_>) -> Result<Value, ServeError> {
    let workspace = workspace_of(params)?;
    let config = crate::commands::common::load_config().map_err(refused)?;
    let models_dir = config.workspace_models_dir(&workspace);
    let markers: Vec<Value> = np_core::models::list_fetch_markers(&models_dir)
        .into_iter()
        .map(|marker| match marker.state {
            np_core::models::MarkerState::Running {
                bytes_done,
                bytes_total,
                started_at,
            } => {
                let mut object = json!({
                    "id": marker.id,
                    "state": "running",
                    "bytes_done": bytes_done,
                    "started_at": started_at,
                });
                // Absent rather than null: an unannounced size is unknown, and a GUI that renders `0` for unknown shows
                // a download that never progresses.
                if let Some(total) = bytes_total {
                    object["bytes_total"] = json!(total);
                }
                object
            }
            np_core::models::MarkerState::Unreadable { reason } => json!({
                "id": marker.id,
                "state": "unreadable",
                "reason": reason,
            }),
        })
        .collect();
    Ok(json!({
        "last": ch.last().unwrap_or(Value::Null),
        "fetch_markers": markers,
        // Answered by the reader thread while the worker runs, so this is the request in flight right now — its id, method and
        // how long it has run — or `null` when the worker is idle.
        "running": ch.session().running(),
        "queued": ch.session().queued(),
        // Model ids whose weights this server holds resident between requests, as the worker last reported them.
        "models_held": ch.session().held(),
        // Which provider the config names and, for an endpoint, whether its two variables are set in this server's environment —
        // booleans, never values. Read from config on every call, so an `embeddings.enable` is visible on the next status.
        "embedding_provider": crate::commands::embeddings::embedding_provider_json(&config),
        // Tested for the file, then opened — in that order. `Db::open` creates directories and an empty database, so a
        // check afterwards could not un-mint the thing this function promises not to make.
        "last_scan": if config.workspace_db(&workspace).is_file() {
            let db = crate::commands::common::workspace_db(&config, &workspace).map_err(refused)?;
            np_core::scan::last_scan(&db)
                .map(|stamp| stamp.map_or(Value::Null, |secs| json!(secs)))
                .map_err(refused)?
        } else {
            Value::Null
        },
    }))
}

/// The fault a cancelled request is answered with.
fn cancelled(request: Option<&Value>) -> Fault {
    Fault::new(
        Fault::CANCELLED,
        match request {
            Some(id) => format!("request {id} was cancelled by the client"),
            None => "the request was cancelled by the client".to_string(),
        },
    )
}

/// **Stop a request the client no longer wants.** Answered by the reader thread at once, whatever the worker is doing.
///
/// `state` says where the request was: `queued` (it will be answered with `-32800` in its turn, without running),
/// `running` (it stops at its next checkpoint — between rerank pairs, between embed batches, between a search's phases — and
/// is answered with `-32800`; work that has no checkpoint left finishes and answers normally), or `unknown` (it already
/// finished, or never arrived — nothing to stop).
fn cancel(params: &Value, ch: &crate::serve_channel::Channel<'_>) -> Result<Value, ServeError> {
    let request = match params.get("request") {
        Some(id @ (Value::String(_) | Value::Number(_))) => id.clone(),
        _ => {
            return Err(ServeError::fault(
                Fault::INVALID_PARAMS,
                "params need the \"request\" id to cancel, as a string or a number",
            ))
        }
    };
    let state = ch.session().cancel(&request);
    Ok(json!({
        "request": request,
        "state": state,
        "cancelled": state != "unknown",
    }))
}

/// **Load ahead of the first question.** Resolves the workspace's embedding model exactly as a search would — verified bytes,
/// no download — and makes it resident; with `"rerank": true` (or `[search] rerank` on and no `rerank` key) the reranker too.
/// A client calls this when its window opens, or right after `np models fetch` put new bytes on disk, so the person's first
/// search is not the one that pays for reading them.
fn models_warm(params: &Value) -> Result<Value, ServeError> {
    let workspace = workspace_of(params)?;
    let rerank = match params.get("rerank") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(on)) => Some(*on),
        Some(_) => {
            return Err(ServeError::fault(
                Fault::INVALID_PARAMS,
                "\"rerank\" must be true, false or null",
            ))
        }
    };
    let cfg = crate::commands::common::load_config().map_err(refused)?;
    let resolved = crate::commands::embed::embed_provider(
        &cfg,
        &workspace,
        false,
        false,
        np_core::progress::none(),
    )
    .map_err(refused)?;
    let embedder = match resolved.state {
        // The endpoint keeps its own model resident; there are no weights here to load, and saying `loaded: false` with the
        // reason is truer than a load time for work that did not happen.
        crate::commands::embed::ProviderState::Ready(provider)
            if cfg.embeddings.provider == np_core::config::EmbeddingProvider::OpenAiCompatible =>
        {
            json!({
                "model": provider.model_id(),
                "loaded": false,
                "note": "vectors come from the embedding endpoint, which holds its own model; nothing loads in np",
            })
        }
        crate::commands::embed::ProviderState::Ready(provider) => {
            let mut object = json!({ "model": provider.model_id() });
            match crate::commands::hold::warm_embedder() {
                Some(Ok(load)) => {
                    object["loaded"] = json!(true);
                    object["reused"] = json!(load.reused);
                    object["load_ms"] = json!(load.load_ms);
                    object["query_threads"] = json!(resolved.query_workers);
                }
                Some(Err(err)) => {
                    object["loaded"] = json!(false);
                    object["note"] = json!(err.to_string());
                }
                None => {
                    object["loaded"] = json!(false);
                    object["note"] = json!(
                        "this binary was built without the `local-model` feature, so no model can load"
                    );
                }
            }
            object
        }
        crate::commands::embed::ProviderState::Placeholder { reason, .. } => {
            json!({ "loaded": false, "note": reason.sentence(&workspace) })
        }
        crate::commands::embed::ProviderState::ArtifactAbsent => json!({
            "loaded": false,
            "note": np_core::embed_run::install_hint(&workspace),
        }),
        crate::commands::embed::ProviderState::FetchSkippedOffline { id } => json!({
            "model": id,
            "loaded": false,
            "note": "the model artifact is not on disk; warming never downloads",
        }),
    };
    let plan = match rerank {
        Some(false) => None,
        asked => crate::commands::rerank::plan(&cfg, asked, None),
    };
    let reranker = match plan {
        None => Value::Null,
        Some(plan) => match crate::commands::rerank::prepare(&cfg, &workspace, &plan, false)
            .map_err(refused)?
        {
            crate::commands::rerank::Opened::Ready { load, threads, .. } => json!({
                "model": np_core::pins::RERANKER_ID,
                "loaded": true,
                "reused": load.reused,
                "load_ms": load.load_ms,
                "threads": threads,
            }),
            crate::commands::rerank::Opened::Declined(note) => json!({
                "model": np_core::pins::RERANKER_ID,
                "loaded": false,
                "reason": note.token(),
                "note": note.label(),
            }),
        },
    };
    Ok(json!({
        "held": crate::commands::hold::held(),
        "embedder": embedder,
        "reranker": reranker,
    }))
}

/// **Hand the memory back.** Drops every model this server holds; the next request that needs one loads it again. For a
/// client that knows search has gone quiet sooner than the idle timeout would notice.
fn models_release(ch: &crate::serve_channel::Channel<'_>) -> Result<Value, ServeError> {
    let released = crate::commands::hold::release();
    ch.session().set_held(Vec::new());
    Ok(json!({ "released": released }))
}

fn models_list(params: &Value) -> Result<Value, ServeError> {
    let workspace = workspace_of(params)?;
    let config = crate::commands::common::load_config().map_err(refused)?;
    let db = crate::commands::common::workspace_db(&config, &workspace).map_err(refused)?;
    let mut document = match np_core::models::list(&db, &config, &workspace) {
        Ok(listing) => crate::commands::models::listing_json(
            &listing.models,
            &listing.fetching,
            &listing.unclaimed,
            listing.reranker.as_ref(),
            &crate::commands::models::pinned_json(&config),
            None,
        ),
        // A directory we cannot read is a state the document already knows how to carry (`models_dir_error`), so it stays a result rather than
        // becoming a fault: `np models list --json` prints the same object and exits non-zero, and exit codes do not exist here.
        Err(err @ np_core::models::ModelError::ModelsDir { .. }) => {
            // Nothing about the bytes under that directory is known — including whether a reranker is among them — so
            // `null`, which reads "unknown here" rather than claiming "absent".
            crate::commands::models::listing_json(
                &[],
                &[],
                &[],
                None,
                &crate::commands::models::pinned_json(&config),
                Some(&err.to_string()),
            )
        }
        Err(err) => return Err(refused(err)),
    };
    // The same helper `np models list --json` prints through, so the two answers stay one document.
    document = crate::commands::models::listing_with_provider(document, &config);
    Ok(document)
}

/// **"May np download the embedding model?" — someone said yes, so say it to the config file.**
///
/// `embed` answers `embedded: 0` and *success* when `[embeddings]` is absent, which is accurate and unactionable from a
/// window; until now the only way out was for the application to open np's TOML and edit it — re-implementing np's validation
/// badly, in a file whose semantics it cannot check. This method is that action taken by the code that owns those rules: it
/// writes through `np_core::config_write`, which validates its own bytes by loading them, refuses an id this build does not
/// pin, and refuses a build with no inference runtime rather than writing a provider that cannot embed anything.
///
/// **Nothing is fetched here.** The answer quotes the price (`fetch.bytes_total`, from the same pin table as `models.list`'s
/// `pinned` and the terminal prompt) so consent is informed, and the download happens where it was placed: at the first `embed`,
/// announced, digest-checked. A method that downloaded on the click that only *allowed* a download would be a different
/// product.
///
/// **`provider: "openai-compatible"`** (with `model`, `dim`, and optionally `prefix_doc` / `prefix_query`) writes an endpoint
/// configuration instead (ADR 0012). There is nothing to price or fetch, so `fetch` is `null` and the answer adds `endpoint`.
/// The server's address and key are not parameters and cannot become config: they are read from this process's environment.
fn embeddings_enable(params: &Value) -> Result<Value, ServeError> {
    let invalid = |message: String| ServeError::fault(Fault::INVALID_PARAMS, message);
    let model = match params.get("model") {
        None | Some(Value::Null) => {
            return Err(ServeError::fault(
                Fault::INVALID_PARAMS,
                "params need a \"model\" this build pins — `models.list` answers one under `pinned`, with its byte count",
            ))
        }
        Some(Value::String(id)) if id.trim().is_empty() => {
            return Err(ServeError::fault(
                Fault::INVALID_PARAMS,
                "\"model\" is empty: name the model this answer consents to",
            ))
        }
        Some(Value::String(id)) => id.clone(),
        Some(other) => return Err(invalid(format!("\"model\" must be a string, not {other}"))),
    };
    refuse_unknown_keys(
        params,
        &["model", "provider", "dim", "prefix_doc", "prefix_query"],
    )?;
    // The optional strings share one rule: absent and null mean "not given", anything but a string is the caller's mistake.
    let text = |key: &str| -> Result<Option<String>, ServeError> {
        match params.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.clone())),
            Some(other) => Err(invalid(format!("\"{key}\" must be a string, not {other}"))),
        }
    };
    let provider = text("provider")?;
    let prefix_doc = text("prefix_doc")?;
    let prefix_query = text("prefix_query")?;
    let dim = match params.get("dim") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .and_then(|dim| u16::try_from(dim).ok())
                .filter(|dim| *dim > 0)
                .ok_or_else(|| {
                    invalid(format!(
                        "\"dim\" must be a whole number from 1 to 65535, not {value}"
                    ))
                })?,
        ),
    };
    // The base URL and the key are never parameters (ADR 0012): they come from np's environment, set by whoever started
    // `np serve`, so an unknown-key refusal above is also the refusal for a client that tries to send one.
    let target = crate::commands::embeddings::enable_target(
        provider.as_deref(),
        &model,
        dim,
        prefix_doc.as_deref(),
        prefix_query.as_deref(),
    )
    .map_err(invalid)?;
    crate::commands::embeddings::embeddings_apply(
        target,
        np_core::config_write::WriteSurface::Serve,
    )
    .map(|outcome| outcome.document)
    .map_err(refused)
}

/// **The other half of consent: revoking it.** `provider = "none"`, and `embeddings.model` is left exactly where it
/// is — withdrawing permission to download is not permission to erase which model was chosen, and the file stays one key away
/// from being on again.
///
/// It needs no runtime, so a build that cannot embed can still turn embeddings off; #7 asked for the enable half first and
/// could live without this one, which is precisely the kind of thing an application says before it discovers it needs it.
fn embeddings_disable(params: &Value) -> Result<Value, ServeError> {
    refuse_unknown_keys(params, &[])?;
    crate::commands::embeddings::embeddings_apply(
        np_core::config_write::EmbeddingsTarget::Off,
        np_core::config_write::WriteSurface::Serve,
    )
    .map(|outcome| outcome.document)
    .map_err(refused)
}

/// Refuse a parameter this method has no use for. **Only these two methods do this**, and only because they write: a typo'd
/// `"modle"` ignored here would consent to nothing while answering as though it had, which is the same failure the config layer refuses in
/// `config.toml` for the same reason. A reader that sends an extra key is asking a question about state; a writer is changing it.
fn refuse_unknown_keys(params: &Value, allowed: &[&str]) -> Result<(), ServeError> {
    let Some(keys) = params.as_object() else {
        return Ok(());
    };
    if let Some(key) = keys.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(ServeError::fault(
            Fault::INVALID_PARAMS,
            format!(
                "unknown parameter \"{key}\" — this method takes {}",
                if allowed.is_empty() {
                    "no parameters".to_string()
                } else {
                    allowed
                        .iter()
                        .map(|key| format!("\"{key}\""))
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            ),
        ));
    }
    Ok(())
}

/// **Who links here, and where is this dead target written?** (issue **#2**)
///
/// `np` computes the whole link graph on every scan and had no read for any of it. The caller that asked for this — a
/// note editor with a backlinks pane, a fix-at-source marker and a rename-rewriting pass to build — was left choosing
/// between re-parsing every note with its own wikilink grammar (which drifts from np's in ways no test catches) and
/// selecting from `links` in `<data_dir>/workspaces/<key>.sqlite`, an internal schema migrations reshape without
/// warning. This method is the third door, and it is a reader: no write lock, nothing installed, nothing created.
///
/// `params.rel` scopes to one note and means **"this note is either end of the edge"**, not "incoming": the three
/// features that asked for this read need two different filters, and a parameter silently meaning one thing for `edges`
/// and another for `unresolved` is how a pane lists a note as its own backlink. Every entry names both of its ends, so
/// the client says which one it wanted by comparing `dst` to the path it asked about. See [`np_core::links::listing`] for
/// what does and does not appear — prose origins, live sources, no attachments, a stale destination counted as
/// unresolved.
fn links_list(params: &Value) -> Result<Value, ServeError> {
    let workspace = workspace_of(params)?;
    // **An empty or mistyped `rel` is a fault, not an empty answer.** A GUI that sent `"rel": ""` and got back two empty
    // lists would conclude the note is unlinked; the rule drawn for configuration values applies to protocol parameters for
    // the same reason — ignoring a value you did not understand is how a typo becomes a silent behaviour change.
    let rel = match params.get("rel") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if !text.is_empty() => {
            Some(np_core::path_keys::RelPath::from_display(text))
        }
        Some(Value::String(_)) => {
            return Err(ServeError::fault(
                Fault::INVALID_PARAMS,
                "`rel` is empty: name one note the way a report spells it (`welcome.md`), or leave the key out",
            ))
        }
        Some(other) => {
            return Err(ServeError::fault(
                Fault::INVALID_PARAMS,
                format!("`rel` needs a workspace-relative path string, not {other}"),
            ))
        }
    };
    let config = crate::commands::common::load_config().map_err(refused)?;
    // A workspace that is not a directory refuses like every other reader's, before any state is claimed about it.
    np_core::models::require_workspace_dir(&workspace).map_err(refused)?;

    // **Tested for the file, then opened — in that order** (`status.get`'s rule, and the ask in the report). `Db::open`
    // mints directories and an empty database, so a backlinks pane that polls would create an index for every folder it
    // ever hovered over. With no database there is nothing to read and one honest answer to give: two empty lists beside
    // `indexed: false`, which is the distinction `indexed` exists to draw — "nobody has scanned this" is not the sentence "nothing links
    // here", and a rename tool that confuses them orphans a note.
    if !config.workspace_db(&workspace).is_file() {
        return Ok(crate::commands::models::links_json(
            &np_core::links::LinkListing::default(),
            false,
        ));
    }
    let db = crate::commands::common::workspace_db(&config, &workspace).map_err(refused)?;
    let indexed = np_core::scan::indexed(&db).map_err(refused)?;
    let scope = match &rel {
        Some(path) => np_core::links::LinkScope::Note(path),
        None => np_core::links::LinkScope::All,
    };
    let listing = np_core::links::listing(&db, scope).map_err(refused)?;
    Ok(crate::commands::models::links_json(&listing, indexed))
}

/// `items.list`: the tasks a workspace's notes carry, filtered — the document `np items --json` prints.
///
/// A reader under `links.list`'s rules: no lock, nothing created, `indexed: false` for a workspace nobody has scanned.
/// Every parameter is optional except `workspace`, and every one that is present must be the type it names: a mistyped
/// filter is a fault, because answering with the filter silently ignored is a start page full of the wrong tasks.
fn items_list(params: &Value) -> Result<Value, ServeError> {
    let workspace = workspace_of(params)?;
    let text = |key: &str| -> Result<Option<String>, ServeError> {
        match params.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) => Ok(Some(value.clone())),
            Some(other) => Err(ServeError::fault(
                Fault::INVALID_PARAMS,
                format!("`{key}` needs a string, not {other}"),
            )),
        }
    };
    let texts = |key: &str| -> Result<Vec<String>, ServeError> {
        match params.get(key) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Array(values)) => values
                .iter()
                .map(|value| match value {
                    Value::String(text) => Ok(text.clone()),
                    other => Err(ServeError::fault(
                        Fault::INVALID_PARAMS,
                        format!("`{key}` needs an array of strings, and {other} is not one"),
                    )),
                })
                .collect(),
            Some(other) => Err(ServeError::fault(
                Fault::INVALID_PARAMS,
                format!("`{key}` needs an array of strings, not {other}"),
            )),
        }
    };
    let limit = match params.get("limit") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_u64().and_then(|n| usize::try_from(n).ok()) {
            Some(n) => Some(n),
            None => {
                return Err(ServeError::fault(
                    Fault::INVALID_PARAMS,
                    format!("`limit` needs a whole number of at least 1, not {value}"),
                ))
            }
        },
    };
    let query = crate::commands::items::build_query(
        &texts("state")?,
        text("since")?,
        text("until")?,
        text("prefix")?,
        texts("exclude")?,
        text("anchor")?,
        limit,
    )
    .map_err(|message| ServeError::fault(Fault::INVALID_PARAMS, message))?;
    crate::commands::items::items_document(&workspace, &query).map_err(refused)
}

/// A JSON-RPC error object. Kept in one place so the envelope shape cannot vary by fault kind.
fn fault(id: Value, code: i64, message: impl Into<String>) -> Value {
    fault_response(
        id,
        Fault {
            code,
            message: message.into(),
        },
    )
}

fn fault_response(id: Value, fault: Fault) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": fault.code, "message": fault.message },
    })
}

#[cfg(test)]
mod tests {
    use super::{handle_line, Fault};

    /// Drive one line through [`handle_line`] with a throwaway channel. The assertions below are the ones written
    /// against the pure function; the channel exists because the request handler is about to need it, and a test that
    /// threw its `Vec<u8>` away would still be asserting exactly what it asserted before.
    fn answer(line: &str) -> Option<Value> {
        let mut sink: Vec<u8> = Vec::new();
        let clock = crate::serve_channel::SystemClock::new();
        let mut ch = crate::serve_channel::Channel::new(&mut sink, &clock);
        handle_line(line, &mut ch)
    }

    use super::*;

    /// A response to every request that carries an id, and to none that does not — the notification rule, which is what lets a client fire a
    /// `scan` and keep asking questions.
    #[test]
    fn a_notification_gets_no_response_at_all() {
        assert!(answer(r#"{"jsonrpc":"2.0","method":"nope"}"#).is_none());
        let reply = answer(r#"{"jsonrpc":"2.0","id":7,"method":"nope"}"#);
        assert!(reply.is_some(), "the same call with an id must be answered");
    }

    /// Every unparseable line is answered, with `id: null` — including one that a notification-lover would call noise.
    ///
    /// The temptation is to treat "I cannot read this" as "there is no id, so it is a notification". That inference is unsound in the one direction
    /// that matters: a client whose buffer got truncated mid-request *did* send an id and would wait forever for its answer. JSON-RPC 2.0 §5
    /// resolves it the same way for the same reason, so `np serve` answers `-32700` and lets the client notice its own mistake. `crates/np-cli/tests/serve.rs`
    /// proves the same thing through a real pipe; this case pins the branch itself.
    #[test]
    fn every_unparseable_line_is_answered_with_a_null_id() {
        for line in ["{not json", "total garbage", r#"{"jsonrpc":"2.0","#] {
            let reply = answer(line).unwrap_or_else(|| panic!("`{line}` went unanswered"));
            assert_eq!(
                reply["error"]["code"],
                Fault::PARSE_ERROR,
                "{line} → {reply}"
            );
            assert!(reply["id"].is_null(), "no id was readable: {reply}");
        }
    }

    /// A blank line is the one input that is silently ignored: there is nothing there to have failed, and the likely writer is a client flushing a
    /// keepalive. Answering it would train that client to stop sending requests.
    #[test]
    fn a_blank_line_is_not_a_request() {
        assert!(answer("").is_none());
        assert!(answer("   ").is_none());
    }

    /// An unknown method names the ones this build has. A support report should be self-explanatory, and a client that typed `models.list` as
    /// `models_list` should find out in one round trip rather than by reading source.
    #[test]
    fn an_unknown_method_lists_what_this_build_answers() {
        let reply = answer(r#"{"jsonrpc":"2.0","id":3,"method":"models_list"}"#).expect("answered");
        assert_eq!(reply["error"]["code"], Fault::METHOD_NOT_FOUND);
        let message = reply["error"]["message"].as_str().expect("a message");
        assert!(message.contains("search"), "{message}");
        assert!(message.contains("models.list"), "{message}");
    }

    /// `initialize` is the capability answer a UI needs before it draws anything, and it must never require a workspace.
    #[test]
    fn initialize_reports_version_protocol_and_features() {
        let reply = answer(r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#).expect("answered");
        assert_eq!(reply["result"]["protocol"], PROTOCOL);
        assert!(reply["result"]["np"].is_string(), "{reply}");
        for key in ["local_model", "vision", "fetch", "rerank"] {
            assert!(
                reply["result"]["features"][key].is_boolean(),
                "`{key}` must be a compile-time boolean, not absent: {}",
                reply["result"]
            );
        }
        let methods: Vec<&str> = reply["result"]["methods"]
            .as_array()
            .expect("an array")
            .iter()
            .map(|m| m.as_str().expect("strings"))
            .collect();
        assert_eq!(methods, METHODS);
    }

    /// A missing or empty workspace is a parameter fault, not a filesystem event: refusing here is what keeps step 0 true — no data directory
    /// and no lock file are created for a vault that was never named.
    #[test]
    fn a_request_without_a_workspace_is_an_invalid_params_fault() {
        for body in [
            r#"{"jsonrpc":"2.0","id":1,"method":"search","params":{"query":"x"}}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"scan","params":{"workspace":""}}"#,
        ] {
            let reply = answer(body).expect("answered");
            assert_eq!(
                reply["error"]["code"],
                Fault::INVALID_PARAMS,
                "{body} → {reply}"
            );
        }
    }

    /// **The handshake's version has to be a version.** The first version of this case asserted
    /// `env!("CARGO_PKG_VERSION") == "0.3.0"`, which tested nothing about the program and instead failed every release bump — three
    /// gate rows went red on 0.3.1 for a literal nobody had read. What is worth asserting is that the value a client compares against
    /// `np --version` is shaped like one: equality with the CLI's own string is already pinned by `tests/serve.rs`, so the surviving
    /// risk is an empty or mangled version reaching the handshake, not a number being one higher than someone expected.
    #[test]
    fn initialize_names_a_version_shaped_string() {
        let reply = answer(r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#).expect("answered");
        let version = reply["result"]["np"].as_str().expect("a version string");
        let bytes: Vec<char> = version.chars().collect();
        let dots = bytes.iter().filter(|c| **c == '.').count();
        assert_eq!(dots, 2, "expected major.minor.patch, got `{version}`");
        for part in version.split('.') {
            assert!(
                !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()),
                "`{version}` is not a semver-shaped release tag"
            );
        }
        assert_eq!(
            version,
            env!("CARGO_PKG_VERSION"),
            "the handshake and `np --version` must agree, or a client's compatibility check reads the wrong build"
        );
    }

    /// **The state keys have to reach the terminal line, or a client cannot tell the endings apart.** `outcome` is the key
    /// an embed uses to say *which* arm it took — offline, model missing, over budget — and every existing assertion reads
    /// it off the response document. Deleting this copy would therefore change nothing observable to those tests while
    /// leaving a notification that says only "completed", which is the difference between a GUI that reports "no network"
    /// and one that reports "done".
    #[test]
    fn a_terminal_line_copies_the_state_keys_that_were_in_the_result() {
        let outcome = Ok(json!({
            "outcome": {"offline": {"id": "embeddinggemma-2"}},
            "offline": true,
            "vectors": false,
            "embedded": 0,
        }));
        let params = terminal_params(
            Some(&json!(7)),
            "embed",
            &outcome,
            std::time::Duration::from_millis(12),
        );
        assert_eq!(params["phase"], "completed", "{params}");
        assert_eq!(params["request"], 7, "{params}");
        assert_eq!(
            params["outcome"],
            json!({"offline": {"id": "embeddinggemma-2"}}),
            "**§2**: the arm travels on the line too: {params}"
        );
        assert_eq!(params["offline"], true, "{params}");
        assert_eq!(params["vectors"], false, "{params}");
        // Copied, never invented: a key the response did not carry must not appear here as a guess.
        assert!(
            params.get("embedded").is_none(),
            "only the state keys are copied, and `embedded` is not one: {params}"
        );
        assert!(
            params.get("locked").is_none() && params.get("reason").is_none(),
            "an absent key stays absent so a client can tell 'no' from 'unsaid': {params}"
        );

        let refused = terminal_params(
            None,
            "scan",
            &Err(Fault::new(
                Fault::REFUSED,
                "workspace unreadable".to_string(),
            )),
            std::time::Duration::from_millis(3),
        );
        assert_eq!(refused["phase"], "refused", "{refused}");
        assert_eq!(refused["code"], -32000, "{refused}");
        assert!(
            !refused.as_object().expect("params").contains_key("request"),
            "a request with no id gets no `request` key: {refused}"
        );
        assert!(
            !refused.to_string().contains("unreadable"),
            "the fault's sentence belongs to the error object, not to two lines: {refused}"
        );
    }
}
