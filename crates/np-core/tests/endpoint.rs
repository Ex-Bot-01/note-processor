//! The `openai-compatible` provider against a fake server on `127.0.0.1`, started inside each test.
//!
//! Nothing here leaves the machine and nothing reads a real `NP_EMBED_*` value: every provider is built with
//! `EndpointEmbedder::new`, which takes the base URL and key as arguments, so no test touches process-global environment.

use np_core::config::{EmbeddingProvider, EmbeddingsConfig};
use np_core::endpoint::{Address, EndpointSpec, ID_PREFIX};

fn spec(model: &str, dim: u16, prefix_doc: &str, prefix_query: &str) -> EndpointSpec {
    EndpointSpec {
        model: model.to_string(),
        dim,
        prefix_doc: prefix_doc.to_string(),
        prefix_query: prefix_query.to_string(),
    }
}

#[test]
fn the_derived_id_changes_with_model_width_and_prefixes_and_is_never_a_local_one() {
    let base = spec("Org/Embed-Model", 1024, "", "");
    let id = base.model_id();
    assert!(id.starts_with(ID_PREFIX), "{id}");
    np_core::models::validate_id(&id)
        .unwrap_or_else(|err| panic!("{id} must be a legal models.id: {err}"));
    assert_eq!(
        id,
        base.model_id(),
        "the same configuration names the same row every time"
    );
    for pinned in np_core::pins::PINNED_IDENTITIES {
        assert!(
            !pinned.id.starts_with(ID_PREFIX),
            "a pinned id must not share the endpoint prefix: {}",
            pinned.id
        );
    }
    let others = [
        spec("Org/Other-Model", 1024, "", ""),
        spec("Org/Embed-Model", 768, "", ""),
        spec("Org/Embed-Model", 1024, "passage: ", ""),
        spec("Org/Embed-Model", 1024, "", "query: "),
    ];
    for other in others {
        assert_ne!(
            other.model_id(),
            id,
            "{other:?} must not share a vector space with {base:?}"
        );
    }
    // A long name with punctuation still makes a legal id.
    let long = spec(&"A/b c:".repeat(40), 8, "", "");
    np_core::models::validate_id(&long.model_id())
        .expect("a long server name still derives a legal id");
}

#[test]
fn a_spec_comes_only_from_an_endpoint_config_with_a_model_and_a_width() {
    let mut cfg = EmbeddingsConfig {
        provider: EmbeddingProvider::OpenAiCompatible,
        model: Some("m".to_string()),
        dim: Some(4),
        ..EmbeddingsConfig::default()
    };
    assert_eq!(EndpointSpec::from_config(&cfg), Some(spec("m", 4, "", "")));
    cfg.dim = None;
    assert_eq!(EndpointSpec::from_config(&cfg), None);
    cfg.dim = Some(4);
    cfg.provider = EmbeddingProvider::LocalModel;
    assert_eq!(
        EndpointSpec::from_config(&cfg),
        None,
        "a local config is not an endpoint"
    );
}

#[test]
fn a_base_url_that_cannot_be_called_is_refused_without_quoting_it() {
    for (base, secret) in [
        (None, None),
        (Some(""), None),
        (Some("127.0.0.1:8080"), None),
        (Some("ftp://host/v1"), None),
        (Some("http://user:hunter2@host/v1"), Some("hunter2")),
        (Some("http://host/v1?token=hunter2"), Some("hunter2")),
        (Some("http:///v1"), None),
    ] {
        let err = Address::parse(base).expect_err("an unusable base URL is refused");
        let message = err.to_string();
        assert!(
            matches!(err, np_core::embed::EmbedError::EndpointUnconfigured { .. }),
            "{base:?}: {err:?}"
        );
        assert!(
            message.contains("NP_EMBED_BASE_URL"),
            "the refusal names the variable: {message}"
        );
        if let Some(secret) = secret {
            assert!(
                !message.contains(secret),
                "the refusal must not quote the value: {message}"
            );
        }
    }
}

#[test]
fn every_base_url_shape_reaches_embeddings_under_it() {
    for (base, url, host) in [
        ("http://h:8080", "http://h:8080/embeddings", "h:8080"),
        ("http://h:8080/", "http://h:8080/embeddings", "h:8080"),
        ("http://h:8080/v1", "http://h:8080/v1/embeddings", "h:8080"),
        ("https://h/v1/", "https://h/v1/embeddings", "h"),
    ] {
        let address = Address::parse(Some(base)).expect("a usable base URL");
        assert_eq!(address.url(), url, "{base}");
        assert_eq!(address.host(), host, "{base}");
    }
}

#[cfg(feature = "fetch")]
mod against_a_fake_server {
    use super::spec;
    use np_core::embed::{EmbedError, Embedder};
    use np_core::endpoint::EndpointEmbedder;
    use serde_json::{json, Value};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// The first component over the second: normalisation scales a vector, so this ratio is what still says which input it
    /// came from.
    fn ratio(vector: &np_core::embed::Vector) -> f32 {
        vector.components()[0] / vector.components()[1]
    }

    fn assert_close(got: f32, want: f32, what: &str) {
        assert!((got - want).abs() < 1e-3, "{what}: got {got}, want {want}");
    }

    /// One request as the fake server saw it.
    #[derive(Debug, Clone)]
    struct Seen {
        path: String,
        authorization: Option<String>,
        body: Value,
    }

    /// A server on an ephemeral loopback port that records every request and answers through `respond`.
    struct Fake {
        port: u16,
        seen: Arc<Mutex<Vec<Seen>>>,
    }

    impl Fake {
        fn start(respond: impl Fn(&Seen) -> (u16, String) + Send + 'static) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("test setup: bind loopback");
            let port = listener
                .local_addr()
                .expect("test setup: local addr")
                .port();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&seen);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    let Some(request) = read_request(&mut stream) else {
                        continue;
                    };
                    log.lock().expect("log").push(request.clone());
                    let (status, body) = respond(&request);
                    let reply = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes());
                }
            });
            Self { port, seen }
        }

        fn base(&self, path: &str) -> String {
            format!("http://127.0.0.1:{}{path}", self.port)
        }

        fn seen(&self) -> Vec<Seen> {
            self.seen.lock().expect("log").clone()
        }
    }

    fn read_request(stream: &mut std::net::TcpStream) -> Option<Seen> {
        let mut reader = BufReader::new(stream.try_clone().ok()?);
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let path = line.split_whitespace().nth(1)?.to_string();
        let mut length = 0usize;
        let mut authorization = None;
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).ok()?;
            let header = header.trim_end();
            if header.is_empty() {
                break;
            }
            let (name, value) = header.split_once(':')?;
            match name.to_ascii_lowercase().as_str() {
                "content-length" => length = value.trim().parse().ok()?,
                "authorization" => authorization = Some(value.trim().to_string()),
                _ => {}
            }
        }
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body).ok()?;
        Some(Seen {
            path,
            authorization,
            body: serde_json::from_slice(&body).unwrap_or(Value::Null),
        })
    }

    /// The well-behaved server: one vector per input, `dim` wide, whose first component is the input's byte length — so a
    /// test can tell which input a vector came from, and that the prefix was applied exactly once.
    fn echo(dim: usize) -> impl Fn(&Seen) -> (u16, String) {
        move |seen: &Seen| {
            let inputs = seen.body["input"].as_array().cloned().unwrap_or_default();
            let data: Vec<Value> = inputs
                .iter()
                .enumerate()
                .map(|(index, input)| {
                    let mut embedding = vec![0.5f32; dim];
                    embedding[0] = input.as_str().unwrap_or("").len() as f32;
                    json!({ "object": "embedding", "index": index, "embedding": embedding })
                })
                .collect();
            (200, json!({ "object": "list", "data": data }).to_string())
        }
    }

    #[test]
    fn passages_round_trip_with_the_document_prefix_applied_once() {
        let fake = Fake::start(echo(4));
        let provider = EndpointEmbedder::new(
            spec("Org/M", 4, "passage: ", "query: "),
            Some(&fake.base("/v1")),
            None,
        )
        .expect("a provider");
        let vectors = provider.embed(&["a", "bbb"]).expect("embedded");
        assert_eq!(vectors.len(), 2);
        assert_close(
            ratio(&vectors[0]),
            20.0,
            "\"passage: a\" is 10 bytes, against a 0.5 neighbour",
        );
        assert_close(ratio(&vectors[1]), 24.0, "\"passage: bbb\" is 12 bytes");
        for vector in &vectors {
            let norm: f32 = vector
                .components()
                .iter()
                .map(|c| c * c)
                .sum::<f32>()
                .sqrt();
            assert_close(
                norm,
                1.0,
                "stored vectors are unit length, as search requires",
            );
        }
        let seen = fake.seen();
        assert_eq!(seen.len(), 1, "one batch is one request");
        assert_eq!(seen[0].path, "/v1/embeddings");
        assert_eq!(seen[0].body["model"], "Org/M");
        assert_eq!(seen[0].body["input"], json!(["passage: a", "passage: bbb"]));
        assert_eq!(
            provider.model_inputs(&["a"]),
            vec!["passage: a".to_string()],
            "the stamp covers exactly what was sent"
        );
        assert_eq!(provider.dim(), 4);
        assert!(provider
            .model_id()
            .starts_with(np_core::endpoint::ID_PREFIX));
    }

    #[test]
    fn a_query_carries_the_query_prefix_once_and_only_that() {
        let fake = Fake::start(echo(3));
        let provider = EndpointEmbedder::new(
            spec("m", 3, "passage: ", "query: "),
            Some(&fake.base("")),
            None,
        )
        .expect("a provider");
        let vector = provider.embed_query("q").expect("a query vector");
        assert_close(
            ratio(&vector),
            16.0,
            "\"query: q\" is 8 bytes, against a 0.5 neighbour",
        );
        let seen = fake.seen();
        assert_eq!(seen[0].path, "/embeddings");
        assert_eq!(seen[0].body["input"], json!(["query: q"]));
    }

    #[test]
    fn the_bearer_header_travels_only_with_a_key() {
        let fake = Fake::start(echo(2));
        for (key, expected) in [
            (Some("k-123"), Some("Bearer k-123")),
            (Some(""), None),
            (None, None),
        ] {
            let provider =
                EndpointEmbedder::new(spec("m", 2, "", ""), Some(&fake.base("/v1/")), key)
                    .expect("a provider");
            provider.embed(&["x"]).expect("embedded");
            let last = fake.seen().pop().expect("a request");
            assert_eq!(last.authorization.as_deref(), expected, "key {key:?}");
            assert_eq!(
                last.path, "/v1/embeddings",
                "a trailing slash is trimmed before the path is appended"
            );
        }
        let with_key =
            EndpointEmbedder::new(spec("m", 2, "", ""), Some(&fake.base("")), Some("k-123"))
                .expect("a provider");
        assert!(
            !format!("{with_key:?}").contains("k-123"),
            "Debug never prints the key"
        );
    }

    #[test]
    fn a_vector_of_the_wrong_width_is_refused() {
        let fake = Fake::start(echo(5));
        let provider = EndpointEmbedder::new(spec("m", 4, "", ""), Some(&fake.base("")), None)
            .expect("a provider");
        match provider.embed(&["x"]) {
            Err(EmbedError::DimensionMismatch {
                expected: 4,
                got: 5,
            }) => {}
            other => panic!("a 5-wide answer to a 4-wide config is refused, got {other:?}"),
        }
    }

    #[test]
    fn a_refused_key_names_neither_the_key_nor_the_full_url() {
        let fake = Fake::start(|_| (401, "{\"error\":\"bad key\"}".to_string()));
        let key = "sk-very-secret-value";
        let provider = EndpointEmbedder::new(
            spec("m", 2, "", ""),
            Some(&fake.base("/tenant-7/v1")),
            Some(key),
        )
        .expect("a provider");
        let err = provider.embed(&["x"]).expect_err("a 401 is a refusal");
        assert!(
            matches!(err, EmbedError::EndpointRefused { status: 401, .. }),
            "{err:?}"
        );
        assert!(!err.endpoint_down(), "a wrong key is not an outage");
        let message = err.to_string();
        assert!(!message.contains(key), "{message}");
        assert!(
            !message.contains("tenant-7") && !message.contains("http://"),
            "{message}"
        );
        assert!(
            message.contains(&format!("127.0.0.1:{}", fake.port)),
            "the host is named: {message}"
        );
        assert!(
            message.contains("NP_EMBED_API_KEY"),
            "the advice names the variable: {message}"
        );
    }

    #[test]
    fn a_server_error_is_an_outage_and_malformed_json_is_not() {
        let down = Fake::start(|_| (503, "{}".to_string()));
        let provider = EndpointEmbedder::new(spec("m", 2, "", ""), Some(&down.base("")), None)
            .expect("a provider");
        let err = provider.embed_query("x").expect_err("a 503 is a refusal");
        assert!(
            matches!(err, EmbedError::EndpointStatus { status: 503, .. }),
            "{err:?}"
        );
        assert!(err.endpoint_down());

        let garbled = Fake::start(|_| (200, "not json".to_string()));
        let provider = EndpointEmbedder::new(spec("m", 2, "", ""), Some(&garbled.base("")), None)
            .expect("a provider");
        let err = provider.embed(&["x"]).expect_err("garbage is refused");
        assert!(
            matches!(err, EmbedError::EndpointMalformed { .. }),
            "{err:?}"
        );
        assert!(!err.endpoint_down());

        let short = Fake::start(|_| (200, json!({ "data": [] }).to_string()));
        let provider = EndpointEmbedder::new(spec("m", 2, "", ""), Some(&short.base("")), None)
            .expect("a provider");
        let err = provider
            .embed(&["x"])
            .expect_err("no vector for an input is refused");
        assert!(
            matches!(err, EmbedError::EndpointMalformed { .. }),
            "{err:?}"
        );
    }

    #[test]
    fn an_unreachable_endpoint_is_an_outage_naming_its_host() {
        // A port that was just free: bind, read it, release it.
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|listener| listener.local_addr())
            .expect("test setup: a free port")
            .port();
        let provider = EndpointEmbedder::new(
            spec("m", 2, "", ""),
            Some(&format!("http://127.0.0.1:{port}/v1")),
            None,
        )
        .expect("a provider");
        let err = provider.embed_query("x").expect_err("nobody is listening");
        assert!(
            matches!(err, EmbedError::EndpointUnreachable { .. }),
            "{err:?}"
        );
        assert!(err.endpoint_down());
        assert!(
            err.to_string().contains(&format!("127.0.0.1:{port}")),
            "{err}"
        );
    }

    #[test]
    fn answers_out_of_order_are_put_back_by_index_and_large_batches_are_split() {
        let fake = Fake::start(|seen: &Seen| {
            let inputs = seen.body["input"].as_array().cloned().unwrap_or_default();
            let data: Vec<Value> = inputs
                .iter()
                .enumerate()
                .rev()
                .map(|(index, input)| json!({ "index": index, "embedding": [input.as_str().unwrap_or("").len() as f32, 1.0] }))
                .collect();
            (200, json!({ "data": data }).to_string())
        });
        let provider = EndpointEmbedder::new(spec("m", 2, "", ""), Some(&fake.base("")), None)
            .expect("a provider");
        let texts: Vec<String> = (0..70).map(|n| "x".repeat(n + 1)).collect();
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        let vectors = provider.embed(&refs).expect("embedded");
        assert_eq!(vectors.len(), 70);
        for (n, vector) in vectors.iter().enumerate() {
            assert_close(
                ratio(vector),
                (n + 1) as f32,
                "vector {n} belongs to input {n}",
            );
        }
        assert_eq!(fake.seen().len(), 2, "70 inputs travel as 64 + 6");
        assert!(provider.embed(&[]).expect("nothing to embed").is_empty());
        assert_eq!(fake.seen().len(), 2, "an empty batch sends nothing");
    }
}
