//! The `openai-compatible` embedding provider: vectors from a self-hosted server instead of a model in this process
//! (`docs/design-f53-embedding-endpoint.md`, ruled by ADR 0012).
//!
//! Two halves with different build rules:
//!
//! - [`EndpointSpec`] and the identity it derives are compiled in every build, because `embed_run` must know which
//!   `models` row a configuration means even in a binary that cannot call the server — otherwise a `--no-default-features`
//!   build would report about the wrong id.
//! - [`EndpointEmbedder`], the client, exists only under the `fetch` feature, the one that already carries `ureq`.
//!
//! The address and the key are read from the environment ([`BASE_URL_VAR`], [`API_KEY_VAR`]) and nowhere else: no config
//! key holds them, and nothing here formats either into an error. The host is the only part of the URL a sentence may name.

use crate::config::{EmbeddingProvider, EmbeddingsConfig};
use crate::embed::EmbedError;

/// The environment variable holding the server's base URL — `http://host:port` or `http://host:port/v1`, without
/// `/embeddings`, which the provider appends.
pub const BASE_URL_VAR: &str = "NP_EMBED_BASE_URL";

/// The environment variable holding the bearer key. Optional: a server on loopback commonly wants none.
pub const API_KEY_VAR: &str = "NP_EMBED_API_KEY";

/// What every endpoint-derived id starts with. No pinned id starts with it, so a local row and an endpoint row cannot be
/// one name.
pub const ID_PREFIX: &str = "endpoint-";

/// The readable part of a derived id is cut here, so the id stays within `models::validate_id`'s 64 characters with the
/// prefix, a separator and the hash.
const SLUG_MAX_CHARS: usize = 32;

/// Hex characters of the identity digest kept in the id: 48 bits, enough that two configurations one person writes do not
/// collide, short enough to read in `np models list`.
const ID_HASH_CHARS: usize = 12;

/// The most inputs one request carries. `embed_run` hands over smaller batches already; this bound holds for any other
/// caller, so a large `embed` call cannot become one request a server rejects for size.
pub const MAX_INPUTS_PER_REQUEST: usize = 64;

/// Everything about an endpoint configuration that decides what its vectors mean, read from `[embeddings]`.
///
/// The base URL is deliberately not here: it is not part of identity (the design's §3), and keeping it out of this type is
/// what keeps it out of every id, row and report built from one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointSpec {
    /// The name the server knows the model by, sent as `"model"` in every request.
    pub model: String,
    /// The width every returned vector must have.
    pub dim: u16,
    /// Prepended to every passage.
    pub prefix_doc: String,
    /// Prepended to every query.
    pub prefix_query: String,
}

impl EndpointSpec {
    /// The endpoint configuration `cfg` describes, or `None` when the provider is not `openai-compatible` or `model` or
    /// `dim` is absent — states `Config::load` refuses, reachable only from a configuration built in memory.
    pub fn from_config(cfg: &EmbeddingsConfig) -> Option<Self> {
        if cfg.provider != EmbeddingProvider::OpenAiCompatible {
            return None;
        }
        Some(Self {
            model: cfg.model.clone()?,
            dim: cfg.dim?,
            prefix_doc: cfg.prefix_doc.clone(),
            prefix_query: cfg.prefix_query.clone(),
        })
    }

    /// The `models.id` this configuration's vectors are stored under: `endpoint-<slug>-<12 hex>`.
    ///
    /// The hash covers the model name, the width and both prefixes, because each of them changes what a stored vector
    /// means; changing any one gives a new id, so a switch re-embeds instead of ranking one vector space against another.
    /// The slug is for a person reading a listing and carries no identity of its own.
    pub fn model_id(&self) -> String {
        let material = format!(
            "openai-compatible\n{}\n{}\n{}\n{}",
            self.model, self.dim, self.prefix_doc, self.prefix_query
        );
        let digest = crate::hash::sha256_bytes(material.as_bytes());
        let slug: String = self
            .model
            .chars()
            .map(|c| {
                let c = c.to_ascii_lowercase();
                if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-') {
                    c
                } else {
                    '-'
                }
            })
            .take(SLUG_MAX_CHARS)
            .collect();
        format!("{ID_PREFIX}{slug}-{}", &digest[..ID_HASH_CHARS])
    }
}

/// Whether `var` is set to something non-empty. Surfaces that report the endpoint answer this boolean and never the value.
pub fn env_is_set(var: &str) -> bool {
    std::env::var_os(var).is_some_and(|value| !value.is_empty())
}

/// Where requests go: the full `…/embeddings` URL and the host a sentence may name.
///
/// `Debug` is written by hand so that printing one shows the host alone: the URL is not a key, but a base URL can carry a
/// path that identifies a tenant, and nothing gains from seeing it in a test failure.
#[derive(Clone, PartialEq, Eq)]
pub struct Address {
    url: String,
    host: String,
}

impl std::fmt::Debug for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Address").field("host", &self.host).finish()
    }
}

impl Address {
    /// Read a base URL, refusing what this provider cannot call without guessing.
    ///
    /// One trailing `/` comes off and `/embeddings` goes on, so `http://h:8080`, `http://h:8080/` and `http://h:8080/v1`
    /// all work, the last reaching `/v1/embeddings`. A query string or fragment is refused rather than kept, because
    /// appending a path after one would send the request somewhere nobody wrote. Userinfo is refused because the key has
    /// its own variable, and a credential inside the URL is one that every surface printing the URL would leak.
    pub fn parse(base: Option<&str>) -> Result<Self, EmbedError> {
        let refuse = |reason: &'static str| Err(EmbedError::EndpointUnconfigured { reason });
        let base = match base.map(str::trim) {
            None => return refuse("it is not set"),
            Some("") => return refuse("it is empty"),
            Some(base) => base,
        };
        let Some((scheme, rest)) = base.split_once("://") else {
            return refuse("it has no `://`, so there is no scheme to call");
        };
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return refuse("its scheme is neither http nor https");
        }
        if base.contains(['?', '#']) {
            return refuse("it carries a query string or a fragment; give the base URL alone");
        }
        let authority = &rest[..rest.find('/').unwrap_or(rest.len())];
        if authority.is_empty() {
            return refuse("no host follows the scheme");
        }
        if authority.contains('@') {
            return refuse("it carries credentials; put the key in NP_EMBED_API_KEY instead");
        }
        if authority.chars().any(char::is_whitespace) {
            return refuse("its host contains whitespace");
        }
        let trimmed = base.strip_suffix('/').unwrap_or(base);
        Ok(Self {
            url: format!("{trimmed}/embeddings"),
            host: authority.to_string(),
        })
    }

    /// The host and port, which is all of the URL an error message names.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The URL requests are posted to.
    pub fn url(&self) -> &str {
        &self.url
    }
}

#[cfg(feature = "fetch")]
pub use client::EndpointEmbedder;

#[cfg(feature = "fetch")]
mod client {
    use std::io::Read;
    use std::time::Duration;

    use serde_json::{json, Value};

    use super::{Address, EndpointSpec, API_KEY_VAR, BASE_URL_VAR, MAX_INPUTS_PER_REQUEST};
    use crate::embed::{prefixed, EmbedError, Embedder, Vector};

    /// How long a connection attempt may take. Short, because a search against a stopped server waits this long before it
    /// answers from keywords.
    const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

    /// How long one read may stall. Long, because a server on a CPU can take tens of seconds over a batch.
    const READ_TIMEOUT: Duration = Duration::from_secs(120);

    /// The largest answer read. A batch of 64 vectors 4096 wide is about 5 MB of JSON; the bound is there so a server that
    /// streams forever cannot fill memory.
    const MAX_BODY_BYTES: u64 = 64 * 1024 * 1024;

    /// The provider behind `embeddings.provider = "openai-compatible"`.
    ///
    /// `Debug` is hand-written so it can never print the key.
    pub struct EndpointEmbedder {
        spec: EndpointSpec,
        id: String,
        address: Address,
        key: Option<String>,
        agent: ureq::Agent,
    }

    impl std::fmt::Debug for EndpointEmbedder {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("EndpointEmbedder")
                .field("id", &self.id)
                .field("address", &self.address)
                .field("key_set", &self.key.is_some())
                .finish()
        }
    }

    impl EndpointEmbedder {
        /// Build the provider from `NP_EMBED_BASE_URL` and `NP_EMBED_API_KEY`, read once, here.
        pub fn from_env(spec: EndpointSpec) -> Result<Self, EmbedError> {
            let base = std::env::var(BASE_URL_VAR).ok();
            let key = std::env::var(API_KEY_VAR).ok();
            Self::new(spec, base.as_deref(), key.as_deref())
        }

        /// Build the provider from explicit values — what [`Self::from_env`] does after reading the environment, and what a
        /// test calls so it never touches process-global state. An empty key counts as no key.
        pub fn new(
            spec: EndpointSpec,
            base: Option<&str>,
            key: Option<&str>,
        ) -> Result<Self, EmbedError> {
            let address = Address::parse(base)?;
            let key = key.filter(|key| !key.is_empty()).map(str::to_string);
            Ok(Self {
                id: spec.model_id(),
                spec,
                address,
                key,
                // No redirects: a hop to another host would carry the bearer header to a server nobody configured, so a
                // 3xx is reported as the status it is.
                agent: ureq::AgentBuilder::new()
                    .timeout_connect(CONNECT_TIMEOUT)
                    .timeout_read(READ_TIMEOUT)
                    .redirects(0)
                    .build(),
            })
        }

        /// The host requests go to, for a report that wants to say which server answered.
        pub fn host(&self) -> &str {
            self.address.host()
        }

        /// One request: `inputs` are already prefixed, and come back as one vector each, in order.
        fn request(&self, inputs: &[String]) -> Result<Vec<Vector>, EmbedError> {
            let host = || self.address.host().to_string();
            let body = json!({ "model": self.spec.model, "input": inputs }).to_string();
            let mut request = self
                .agent
                .post(self.address.url())
                .set("Content-Type", "application/json");
            if let Some(key) = &self.key {
                request = request.set("Authorization", &format!("Bearer {key}"));
            }
            let response = match request.send_string(&body) {
                Ok(response) => response,
                Err(ureq::Error::Status(status @ (401 | 403), _)) => {
                    return Err(EmbedError::EndpointRefused {
                        host: host(),
                        status,
                    })
                }
                Err(ureq::Error::Status(status, _)) => {
                    return Err(EmbedError::EndpointStatus {
                        host: host(),
                        status,
                    })
                }
                Err(ureq::Error::Transport(transport)) => {
                    return Err(EmbedError::EndpointUnreachable {
                        host: host(),
                        class: transport_class(transport.kind()),
                    })
                }
            };
            // `ureq` hands back a 3xx as a response when redirects are off; anything outside 2xx is not an answer.
            let status = response.status();
            if !(200..300).contains(&status) {
                return Err(EmbedError::EndpointStatus {
                    host: host(),
                    status,
                });
            }
            let mut bytes = Vec::new();
            if response
                .into_reader()
                .take(MAX_BODY_BYTES)
                .read_to_end(&mut bytes)
                .is_err()
            {
                return Err(EmbedError::EndpointUnreachable {
                    host: host(),
                    class: "the connection broke while the answer was being read",
                });
            }
            parse_answer(&bytes, inputs.len(), usize::from(self.spec.dim)).map_err(
                |what| match what {
                    Refusal::Malformed(what) => {
                        EmbedError::EndpointMalformed { host: host(), what }
                    }
                    Refusal::Width { got } => EmbedError::DimensionMismatch {
                        expected: usize::from(self.spec.dim),
                        got,
                    },
                    Refusal::NonFinite { index } => EmbedError::NonFiniteComponent { index },
                },
            )
        }
    }

    /// A label for each transport failure. `ureq`'s own text names the full URL, so only the kind travels.
    fn transport_class(kind: ureq::ErrorKind) -> &'static str {
        match kind {
            ureq::ErrorKind::Dns => "the host name did not resolve",
            ureq::ErrorKind::ConnectionFailed => "the connection was refused or failed",
            ureq::ErrorKind::Io => "the connection broke or timed out",
            ureq::ErrorKind::InvalidUrl | ureq::ErrorKind::UnknownScheme => {
                "the HTTP client could not use the configured URL"
            }
            _ => "the HTTP transport failed",
        }
    }

    /// Why an answer cannot be stored, before the host is attached.
    enum Refusal {
        Malformed(String),
        Width { got: usize },
        NonFinite { index: usize },
    }

    /// Read `{"data": [{"embedding": [...], "index": n}, ...]}` into `expected` vectors of `dim` components.
    ///
    /// `index` is honoured when every item carries one, because the API allows answers out of order; a set of indexes
    /// that is not exactly `0..expected` is refused, since storing chunk B's vector under chunk A is invisible afterwards.
    fn parse_answer(bytes: &[u8], expected: usize, dim: usize) -> Result<Vec<Vector>, Refusal> {
        let malformed = |what: &str| Refusal::Malformed(what.to_string());
        let value: Value =
            serde_json::from_slice(bytes).map_err(|_| malformed("the body is not JSON"))?;
        let items = value
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| malformed("there is no `data` array"))?;
        if items.len() != expected {
            return Err(Refusal::Malformed(format!(
                "{} vectors came back for {expected} inputs",
                items.len()
            )));
        }
        let mut slots: Vec<Option<Vector>> = vec![None; expected];
        let indexed = items.iter().all(|item| item.get("index").is_some());
        for (position, item) in items.iter().enumerate() {
            let slot = if indexed {
                item.get("index")
                    .and_then(Value::as_u64)
                    .and_then(|index| usize::try_from(index).ok())
                    .filter(|index| *index < expected)
                    .ok_or_else(|| malformed("an `index` is not a position in the request"))?
            } else {
                position
            };
            let components = item
                .get("embedding")
                .and_then(Value::as_array)
                .ok_or_else(|| malformed("an `embedding` is not an array of numbers"))?;
            if components.len() != dim {
                return Err(Refusal::Width {
                    got: components.len(),
                });
            }
            let mut vector = Vec::with_capacity(dim);
            for (index, component) in components.iter().enumerate() {
                let number = component
                    .as_f64()
                    .ok_or_else(|| malformed("an `embedding` is not an array of numbers"))?;
                let narrowed = number as f32;
                if !narrowed.is_finite() {
                    return Err(Refusal::NonFinite { index });
                }
                vector.push(narrowed);
            }
            // Search compares unit vectors and refuses any other query vector, and servers differ on whether they normalise, so
            // the provider does it — in f64, as the local runtime does, so the stored row is unit length to f32 precision.
            let norm = vector
                .iter()
                .map(|component| f64::from(*component).powi(2))
                .sum::<f64>()
                .sqrt();
            if norm == 0.0 || !norm.is_finite() {
                return Err(malformed(
                    "a vector has no direction (zero or unbounded length)",
                ));
            }
            let vector: Vec<f32> = vector
                .iter()
                .map(|component| (f64::from(*component) / norm) as f32)
                .collect();
            if slots[slot].replace(Vector::new(vector)).is_some() {
                return Err(malformed("two vectors claim the same `index`"));
            }
        }
        // Every slot is filled: `expected` items each filled a distinct slot below `expected`.
        Ok(slots.into_iter().flatten().collect())
    }

    impl Embedder for EndpointEmbedder {
        /// Each text with `prefix_doc` in front, through the one spelling of a prefix ([`prefixed`]). This is exactly the
        /// string `embed` sends, so the stamp covers what the server read.
        fn model_inputs(&self, texts: &[&str]) -> Vec<String> {
            texts
                .iter()
                .map(|text| prefixed(&self.spec.prefix_doc, text))
                .collect()
        }

        /// The derived id ([`EndpointSpec::model_id`]), never the server's model name.
        fn model_id(&self) -> &str {
            &self.id
        }

        fn dim(&self) -> usize {
            usize::from(self.spec.dim)
        }

        /// One request per [`MAX_INPUTS_PER_REQUEST`] texts, answers concatenated in order. An empty batch sends nothing.
        fn embed(&self, texts: &[&str]) -> Result<Vec<Vector>, EmbedError> {
            let inputs = self.model_inputs(texts);
            let mut vectors = Vec::with_capacity(inputs.len());
            for batch in inputs.chunks(MAX_INPUTS_PER_REQUEST) {
                vectors.extend(self.request(batch)?);
            }
            Ok(vectors)
        }

        /// The query with `prefix_query` in front, in a request of its own.
        fn embed_query(&self, text: &str) -> Result<Vector, EmbedError> {
            let mut vectors = self.request(&[prefixed(&self.spec.prefix_query, text)])?;
            // `request` refuses any count but one for one input, so this pop always yields.
            vectors.pop().ok_or_else(|| EmbedError::EndpointMalformed {
                host: self.address.host().to_string(),
                what: "no vector came back for the query".to_string(),
            })
        }
    }
}
