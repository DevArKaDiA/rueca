//! Endpoints (RFC 0007 §18.6) against a local fake server: the probe
//! accepts a server with the model's weights and refuses one without,
//! documents go to the endpoint and queries stay local, and the reranker
//! endpoint reads the shapes servers answer with.
#![cfg(feature = "embeddings")]

mod common;

use std::time::Duration;

use common::{Reply, Seen, serve};
use rueca_embed::endpoint::{EndpointConfig, EndpointEmbedder, EndpointReranker, PROBE_MIN_COSINE, probe_texts};
use rueca_embed::hashing::HashingEmbedder;
use rueca_embed::http::Backoff;
use rueca_embed::{Backend, EmbedInput, Embedder, Error, Reranker};
use serde_json::{Value, json};

const DIMS: usize = 64;

fn config(url: &str) -> EndpointConfig {
    EndpointConfig {
        url: url.to_string(),
        model: "served-model".into(),
        key: Some("test-key".into()),
        backoff: Backoff { attempts: 3, base: Duration::from_millis(5), max: Duration::from_millis(20) },
    }
}

fn local(budget: usize) -> Box<dyn Embedder> {
    Box::new(HashingEmbedder::new(DIMS, 1, budget))
}

/// An OpenAI-compatible embeddings answer: each input embedded by
/// `model`, then changed by `weights` (the identity for the same weights),
/// unnormalized so that the client has to normalize.
fn embeddings(req: &Seen, model: &HashingEmbedder, weights: impl Fn(Vec<f32>) -> Vec<f32>) -> Reply {
    let inputs: Vec<EmbedInput> =
        req.body["input"].as_array().unwrap().iter().map(|t| EmbedInput::document(t.as_str().unwrap())).collect();
    let data: Vec<Value> = model
        .embed(&inputs)
        .unwrap()
        .into_iter()
        .enumerate()
        .rev()
        .map(|(i, v)| {
            let v: Vec<f32> = weights(v).into_iter().map(|x| x * 3.0).collect();
            json!({"object": "embedding", "index": i, "embedding": v})
        })
        .collect();
    (200, vec![], json!({"object": "list", "data": data}).to_string())
}

/// `v` mixed with its mirror image: other weights, `amount` away.
fn drift(v: Vec<f32>, amount: f32) -> Vec<f32> {
    let mirrored: Vec<f32> = v.iter().rev().copied().collect();
    v.iter().zip(mirrored).map(|(a, b)| a + amount * b).collect()
}

#[test]
fn the_same_weights_pass_the_probe_and_only_documents_leave() {
    let (url, seen) = serve(|_, req| embeddings(req, &HashingEmbedder::new(DIMS, 1, 512), |v| v));
    let e = EndpointEmbedder::connect(local(512), config(&url)).expect("the probe passes");
    // The keys are the local model's: the vectors mix with local ones.
    let reference = HashingEmbedder::new(DIMS, 1, 512);
    assert_eq!(e.meta().embed_key, reference.meta().embed_key);
    assert_eq!(e.model_key(), reference.model_key());
    assert_eq!(e.meta().backend, Backend::Endpoint);
    assert_eq!(serde_json::to_value(e.meta()).unwrap()["backend"], "endpoint");
    assert_eq!(e.meta().runtime_version, format!("served-model at {url}"));

    let inputs = [
        EmbedInput::document("fn parse_config(path: &Path) -> Config"),
        EmbedInput::query("where is the secret question asked"),
        EmbedInput::document("def send_email(to, subject, body)"),
    ];
    let out = e.embed(&inputs).unwrap();
    let expected = reference.embed(&inputs).unwrap();
    for (a, b) in out.iter().zip(&expected) {
        assert!(rueca_embed::vector::cosine(a, b) > 0.9999);
        assert!((a.iter().map(|x| x * x).sum::<f32>() - 1.0).abs() < 1e-4, "normalized on arrival");
    }
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "the probe, then one batch of documents");
    assert_eq!(seen[0].body["input"].as_array().unwrap().len(), probe_texts().len());
    assert_eq!(seen[1].path, "/v1/embeddings");
    assert_eq!(seen[1].header("authorization"), Some("Bearer test-key"));
    assert_eq!(seen[1].body["model"], "served-model");
    assert_eq!(seen[1].body["input"], json!([inputs[0].text, inputs[2].text]));
    // The query was embedded here: no request holds it.
    assert!(seen.iter().all(|r| !r.body.to_string().contains("secret question")));
}

#[test]
fn a_server_with_other_weights_is_refused_before_anything_is_embedded() {
    let (url, seen) = serve(|_, req| embeddings(req, &HashingEmbedder::new(DIMS, 1, 512), |v| drift(v, 1.0)));
    let Err(err) = EndpointEmbedder::connect(local(512), config(&url)) else { panic!("the probe must fail") };
    let Error::Probe { cosine, min, texts, .. } = &err else { panic!("{err}") };
    assert!(*cosine < *min && *min == PROBE_MIN_COSINE && *texts == probe_texts().len(), "{err}");
    let text = err.to_string();
    assert!(
        text.contains(&format!("the endpoint {url} (model `served-model`) does not serve the weights of `hashing`"))
    );
    assert!(text.contains("nothing was embedded"), "{text}");
    assert_eq!(seen.lock().unwrap().len(), 1, "only the probe was sent");
}

/// The threshold: weights a little off (a quantization, another backend)
/// pass; weights that are merely similar do not.
#[test]
fn the_probe_threshold_separates_the_same_model_from_a_similar_one() {
    let (near, _) = serve(|_, req| embeddings(req, &HashingEmbedder::new(DIMS, 1, 512), |v| drift(v, 0.05)));
    let e = EndpointEmbedder::connect(local(512), config(&near)).expect("0.05 of drift is the same model");
    let cosine = e.probe().unwrap();
    assert!((PROBE_MIN_COSINE..1.0).contains(&cosine), "{cosine}");
    let (far, _) = serve(|_, req| embeddings(req, &HashingEmbedder::new(DIMS, 1, 512), |v| drift(v, 0.4)));
    let Err(Error::Probe { cosine, .. }) = EndpointEmbedder::connect(local(512), config(&far)) else {
        panic!("0.4 of drift is another model")
    };
    assert!((0.5..PROBE_MIN_COSINE).contains(&cosine), "{cosine}");
}

#[test]
fn another_width_or_a_broken_server_is_refused() {
    let (narrow, _) = serve(|_, req| embeddings(req, &HashingEmbedder::new(32, 1, 512), |v| v));
    let err = EndpointEmbedder::connect(local(512), config(&narrow)).err().unwrap().to_string();
    assert!(err.contains("returned 32 dimensions, `hashing` has 64: the server runs another model"), "{err}");
    // 401: no retry, the server's message is shown.
    let (denied, seen) = serve(|_, _| (401, vec![], "{\"error\":\"invalid key\"}".into()));
    let err = EndpointEmbedder::connect(local(512), config(&denied)).err().unwrap().to_string();
    assert!(err.contains("HTTP 401") && err.contains("invalid key") && err.starts_with("endpoint http://"), "{err}");
    assert_eq!(seen.lock().unwrap().len(), 1);
    // 503 is retried, then reported.
    let (down, seen) = serve(|_, _| (503, vec![("retry-after", "0".into())], "{}".into()));
    let err = EndpointEmbedder::connect(local(512), config(&down)).err().unwrap().to_string();
    assert!(err.contains("HTTP 503") && err.contains("after 3 attempts"), "{err}");
    assert_eq!(seen.lock().unwrap().len(), 3);
    // Nobody listening.
    let err = EndpointEmbedder::connect(local(512), config("http://127.0.0.1:9")).err().unwrap();
    assert!(matches!(err, Error::Remote { .. }), "{err}");
}

/// The server never sees more of a document than the local token budget
/// keeps.
#[test]
fn a_document_is_cut_to_the_local_token_budget_before_it_is_sent() {
    let (url, seen) = serve(|_, req| embeddings(req, &HashingEmbedder::new(DIMS, 1, 512), |v| v));
    let e = EndpointEmbedder::connect(local(16), config(&url)).expect("probe");
    let long: String = (0..100).map(|i| format!("word{i} ")).collect();
    e.embed(&[EmbedInput::document(long.as_str()), EmbedInput::document("short text")]).unwrap();
    let seen = seen.lock().unwrap();
    let sent = seen.last().unwrap().body["input"].as_array().unwrap().clone();
    let words = sent[0].as_str().unwrap().split_whitespace().count();
    assert_eq!(words, 16, "the budget's words of 100");
    assert!(long.starts_with(sent[0].as_str().unwrap()), "a prefix of the document");
    assert_eq!(sent[1], "short text");
}

#[test]
fn the_reranker_endpoint_reads_the_shapes_servers_answer_with() {
    // Cohere / Jina / llama-server / vLLM: `results` of `relevance_score`.
    let (url, seen) = serve(|_, req| {
        let n = req.body["documents"].as_array().unwrap().len();
        let rows: Vec<Value> = (0..n).rev().map(|i| json!({"index": i, "relevance_score": 0.1 * i as f64})).collect();
        (200, vec![], json!({"model": "m", "results": rows}).to_string())
    });
    let r = EndpointReranker::new(config(&url));
    let s = r.rerank("which one", &["a", "b", "c"]).unwrap();
    assert!(s[2] > s[1] && s[1] > s[0], "{s:?}");
    assert_eq!((r.preset(), r.model_key().len(), r.remote()), ("endpoint:served-model", 64, true));
    assert!(r.rerank("q", &[]).unwrap().is_empty());
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "no request for no documents");
        assert_eq!(seen[0].path, "/v1/rerank");
        assert_eq!(seen[0].header("authorization"), Some("Bearer test-key"));
        let body = json!({"model": "served-model", "query": "which one", "documents": ["a", "b", "c"], "top_n": 3});
        assert_eq!(seen[0].body, body);
    }
    // A bare array of `score` (TEI's shape).
    let (bare, _) =
        serve(|_, _| (200, vec![], json!([{"index": 1, "score": 0.9}, {"index": 0, "score": 0.2}]).to_string()));
    assert_eq!(EndpointReranker::new(config(&bare)).rerank("q", &["a", "b"]).unwrap(), vec![0.2, 0.9]);
    // A document without a score is an error, not a zero.
    let (short, _) =
        serve(|_, _| (200, vec![], json!({"results": [{"index": 0, "relevance_score": 1.0}]}).to_string()));
    let err = EndpointReranker::new(config(&short)).rerank("q", &["a", "b"]).unwrap_err().to_string();
    assert!(err.contains("a document has no score"), "{err}");
}
