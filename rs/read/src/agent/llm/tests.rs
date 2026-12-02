use super::*;
use serde_json::json;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct Reply {
    status: u16,
    headers: String,
    body: String,
    delay: Duration,
}
impl Reply {
    fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            headers: String::new(),
            body: body.to_string(),
            delay: Duration::ZERO,
        }
    }
    fn retry(status: u16, wait: &str) -> Self {
        Self {
            headers: format!("Retry-After: {wait}\r\n"),
            ..Self::json(status, json!({}))
        }
    }
}
struct Mock {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}
impl Mock {
    async fn new(replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let task = tokio::spawn(async move {
            for reply in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0; 4096];
                loop {
                    let count = socket.read(&mut buffer).await.unwrap();
                    if count == 0 {
                        break;
                    }
                    bytes.extend_from_slice(&buffer[..count]);
                    if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
                        let length = headers
                            .lines()
                            .find_map(|line| {
                                line.strip_prefix("content-length: ")
                                    .and_then(|length| length.parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if bytes.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                captured
                    .lock()
                    .unwrap()
                    .push(String::from_utf8(bytes).unwrap());
                tokio::time::sleep(reply.delay).await;
                let header = format!(
                    "HTTP/1.1 {} Test\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n{}\r\n",
                    reply.status,
                    reply.body.len(),
                    reply.headers
                );
                let _ = socket.write_all(header.as_bytes()).await;
                let _ = socket.write_all(reply.body.as_bytes()).await;
            }
        });
        Self {
            url,
            requests,
            task,
        }
    }
    fn client(&self) -> MistralClient {
        let key = credentials::load(|_| Some("fixture-mistral-key".into())).unwrap();
        MistralClient::build(
            key,
            &format!("{}/v1/chat/completions", self.url),
            Duration::from_secs(2),
        )
        .unwrap()
    }
    fn captured(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}
impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort();
    }
}
fn success() -> Reply {
    Reply::json(
        200,
        json!({"model": models::MODELS[0].id, "choices": [{"finish_reason":"stop", "message":{"content":"{\"reply\":\"ready\"}"}}], "usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}}),
    )
}
fn request() -> Request {
    Request {
        model: models::MODELS[0].id.to_owned(),
        messages: vec![Message {
            role: Role::System,
            content: "Return one json object.".into(),
        }],
        max_tokens: 1024,
    }
}
fn failure(result: Result<Completion, Failure>) -> Failure {
    match result {
        Err(error) => error,
        Ok(_) => panic!("expected refusal"),
    }
}

#[tokio::test]
async fn retries_rate_limit_with_same_key() {
    let mock = Mock::new(vec![Reply::retry(429, "1"), success()]).await;
    let start = Instant::now();
    let completion = mock.client().complete(&request()).await.unwrap();
    assert!(start.elapsed() >= Duration::from_secs(1));
    assert_eq!(mock.captured().len(), 2);
    assert_eq!(completion.receipts.len(), 2);
    assert!(completion.receipts.iter().all(|r| r.slot == 1));
}

#[tokio::test]
async fn unauthorized_key_stays_disabled_without_retry() {
    for status in [401, 403] {
        let mock = Mock::new(vec![Reply::json(status, json!({}))]).await;
        let client = mock.client();
        let error = failure(client.complete(&request()).await);
        assert_eq!(error.code, ErrorCode::NoCredentials);
        assert_eq!(error.receipts.len(), 1);
        assert_eq!(error.receipts[0].status, Some(status));
        let disabled = failure(client.complete(&request()).await);
        assert_eq!(disabled.code, ErrorCode::NoCredentials);
        assert!(disabled.receipts.is_empty());
        assert_eq!(mock.captured().len(), 1);
    }
}

#[tokio::test]
async fn retry_after_is_honoured_and_attempts_are_bounded() {
    let mock = Mock::new(vec![
        Reply::retry(503, "1"),
        Reply::retry(502, "0"),
        Reply::retry(504, "0"),
    ])
    .await;
    let started = Instant::now();
    let error = failure(mock.client().complete(&request()).await);
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert_eq!(error.receipts.len(), 3);
    assert_eq!(mock.captured().len(), 3);
}

#[tokio::test]
async fn long_or_invalid_retry_after_gives_up_immediately() {
    for wait in ["31", "999999999999999999999999", "invalid"] {
        let mock = Mock::new(vec![Reply::retry(503, wait)]).await;
        let error = failure(mock.client().complete(&request()).await);
        assert_eq!(error.code, ErrorCode::RetryDeferred);
        assert_eq!(error.receipts.len(), 1);
    }
}

#[test]
fn retry_after_dates_and_exponential_fallback() {
    assert_eq!(retry_wait(None, 1).unwrap(), Duration::from_secs(2));
    assert_eq!(retry_wait(None, 2).unwrap(), Duration::from_secs(4));
    let past = reqwest::header::HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT");
    assert_eq!(retry_wait(Some(&past), 1).unwrap(), Duration::ZERO);
    let future = reqwest::header::HeaderValue::from_static("Wed, 21 Oct 2099 07:28:00 GMT");
    assert_eq!(retry_wait(Some(&future), 1), Err(ErrorCode::RetryDeferred));
}

#[tokio::test]
async fn response_size_cap_rejects_large_body() {
    let mut reply = success();
    reply.body = " ".repeat(RESPONSE_LIMIT + 1);
    let mock = Mock::new(vec![reply]).await;
    assert_eq!(
        failure(mock.client().complete(&request()).await).code,
        ErrorCode::ResponseLimit
    );
}

#[tokio::test]
async fn total_timeout_is_not_retried() {
    let mut reply = success();
    reply.delay = Duration::from_secs(1);
    let mock = Mock::new(vec![reply]).await;
    let mut client = mock.client();
    client.http = Client::builder()
        .timeout(Duration::from_millis(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let error = failure(client.complete(&request()).await);
    assert_eq!(error.code, ErrorCode::Timeout);
    assert_eq!(error.receipts.len(), 1);
}

#[tokio::test]
async fn redirects_and_other_http_failures_are_not_retried() {
    for status in [302, 400, 408, 500] {
        let mut reply = Reply::json(status, json!({}));
        reply.headers = "Location: /elsewhere\r\n".into();
        let mock = Mock::new(vec![reply]).await;
        let error = failure(mock.client().complete(&request()).await);
        assert_eq!(error.receipts.len(), 1);
        assert_eq!(error.receipts[0].status, Some(status));
        assert_eq!(mock.captured().len(), 1);
    }
}

#[tokio::test]
async fn request_headers_body_and_receipts_keep_credentials_separate() {
    let mock = Mock::new(vec![success()]).await;
    let completion = mock.client().complete(&request()).await.unwrap();
    let requests = mock.captured();
    let (headers, body) = requests[0].split_once("\r\n\r\n").unwrap();
    assert!(headers.to_lowercase().contains("user-agent: verdaxis/"));
    assert!(headers.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"));
    assert!(
        !headers
            .lines()
            .any(|line| line.to_ascii_lowercase().starts_with("x-"))
    );
    assert!(headers.contains("Bearer fixture-mistral-key"));
    assert!(!body.contains("fixture-mistral"));
    let receipt = serde_json::to_string(&completion.receipts).unwrap();
    assert!(!receipt.contains("fixture-mistral"));
    assert_eq!(completion.receipts[0].usage.total_tokens, Some(12));
    assert!(completion.receipts[0].cost.is_none());
    let body: Value = serde_json::from_str(body).unwrap();
    assert!(body.get("thinking").is_none());
    assert!(body.get("reasoning_effort").is_none());
    assert_eq!(body["response_format"], json!({"type": "json_object"}));
    assert_eq!(body["max_tokens"], 5120);
}

#[tokio::test]
async fn credentials_in_prompt_are_refused_before_network() {
    let mock = Mock::new(vec![]).await;
    let mut request = request();
    request.messages[0].content.push_str(" fixture-mistral-key");
    let error = failure(mock.client().complete(&request).await);
    assert_eq!(error.code, ErrorCode::CredentialRejected);
    assert!(error.receipts.is_empty());
    assert!(mock.captured().is_empty());
}

#[tokio::test]
async fn echoed_credentials_never_enter_receipts_or_output() {
    for body in [
        json!({"error":"fixture-mistral-key"}),
        json!({"error":"fixture-mistral-key"})
            .to_string()
            .replace("fixture", "\\u0066ixture")
            .parse::<Value>()
            .unwrap(),
    ] {
        let mock = Mock::new(vec![Reply::json(200, body)]).await;
        let error = failure(mock.client().complete(&request()).await);
        assert_eq!(error.code, ErrorCode::CredentialEcho);
        assert!(!format!("{error:?}").contains("fixture-mistral"));
        assert!(
            !serde_json::to_string(&error.receipts)
                .unwrap()
                .contains("fixture-mistral")
        );
    }
}

#[test]
fn credentials_and_model_contract_are_validated_without_values() {
    for key in ["a\nb", "a\tb", "a\u{7f}b", "a\u{0}b"] {
        assert!(credentials::load(|_| Some(key.into())).is_err());
    }
    assert!(credentials::load(|_| Some("x".repeat(513))).is_err());
    assert!(credentials::load(|_| None).is_err());
    assert!(models::settings("unlisted").is_err());
    assert_eq!(MODELS_COUNT, 1);
    let mut request = request();
    request.messages[0].content = "No format instruction".into();
    assert!(models::payload(&request.model, 1024, &request.messages).is_err());
    let body = models::payload(
        &request.model,
        1024,
        &[Message {
            role: Role::System,
            content: "json".into(),
        }],
    )
    .unwrap();
    assert!(body.get("thinking").is_none());
}
const MODELS_COUNT: usize = models::MODELS.len();

#[tokio::test]
async fn encoded_decision_credentials_are_refused() {
    let content = format!(r#"{{"reply":"{}u0066ixture-mistral-key"}}"#, char::from(92));
    let reply = Reply::json(
        200,
        json!({"model": models::MODELS[0].id,
        "choices": [{"finish_reason":"stop","message":{"content":content}}]}),
    );
    let mock = Mock::new(vec![reply]).await;
    let error = failure(mock.client().complete(&request()).await);
    assert_eq!(error.code, ErrorCode::CredentialEcho);
    assert!(!format!("{error:?}").contains("fixture-mistral"));
}

#[tokio::test]
async fn oversized_retryable_error_body_does_not_cancel_retry() {
    let mut reply = Reply::retry(503, "0");
    reply.body = " ".repeat(RESPONSE_LIMIT + 1);
    let mock = Mock::new(vec![reply, success()]).await;
    let completion = mock.client().complete(&request()).await.unwrap();
    assert_eq!(completion.receipts.len(), 2);
    assert_eq!(completion.receipts[0].error, Some(ErrorCode::ResponseLimit));
}

#[tokio::test]
async fn zero_cost_stays_unknown_but_positive_cost_is_retained() {
    for (cost, known) in [(0, false), (1, true)] {
        let reply = Reply::json(
            200,
            json!({"model":models::MODELS[0].id,
            "choices":[{"finish_reason":"stop","message":{"content":"{}"}}],"usage":{"cost":cost}}),
        );
        let mock = Mock::new(vec![reply]).await;
        let completion = mock.client().complete(&request()).await.unwrap();
        assert_eq!(completion.receipts[0].cost.is_some(), known);
    }
}

#[tokio::test]
async fn shared_client_runs_delayed_completions_concurrently() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<MistralClient>();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut handlers = tokio::task::JoinSet::new();
        for _ in 0..2 {
            let (mut socket, _) = listener.accept().await.unwrap();
            handlers.spawn(async move {
                let mut bytes = [0; 8192];
                let count = socket.read(&mut bytes).await.unwrap();
                assert!(count > 0);
                tokio::time::sleep(Duration::from_millis(600)).await;
                let reply = success();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    reply.body.len(),
                    reply.body
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            });
        }
        while let Some(result) = handlers.join_next().await {
            result.unwrap();
        }
    });
    let keys = credentials::load(|name| {
        (name == credentials::VARIABLES[0]).then(|| "fixture-mistral-key".into())
    })
    .unwrap();
    let client = Arc::new(MistralClient::build(keys, &url, Duration::from_secs(2)).unwrap());
    let started = Instant::now();
    let first = client.clone();
    let second = client.clone();
    let a = tokio::spawn(async move { first.complete(&request()).await.unwrap().receipts.len() });
    let b = tokio::spawn(async move { second.complete(&request()).await.unwrap().receipts.len() });
    assert_eq!(a.await.unwrap(), 1);
    assert_eq!(b.await.unwrap(), 1);
    assert!(
        started.elapsed() < Duration::from_millis(1050),
        "calls must overlap two 600ms responses"
    );
    server.await.unwrap();
}

/// Persona round nine (N7): a refused response with HTTP 200 had no reason in its
/// receipt. The receipt names the failed check with a fixed code, never content.
#[tokio::test]
async fn refused_responses_name_the_failed_check_without_content() {
    let model = models::MODELS[0].id;
    let message = json!({"content": "{\"reply\":\"private answer\"}"});
    let choice = json!({"finish_reason": "stop", "message": message});
    let cases = [
        (json!({"model": model}), "choices"),
        (
            json!({"model": "other-model", "choices": [choice]}),
            "model",
        ),
        (
            json!({"model": model, "choices": [choice, choice]}),
            "choice_count",
        ),
        (
            json!({"model": model, "choices": [{"finish_reason": "length", "message": message}]}),
            "finish_reason",
        ),
        (
            json!({"model": model, "choices": [{"finish_reason": "stop",
                "message": {"content": "{}", "tool_calls": [{"id": "call"}]}}]}),
            "tool_calls",
        ),
        (
            json!({"model": model, "choices": [{"finish_reason": "stop", "message": {"content": 7}}]}),
            "content_type",
        ),
        (
            json!({"model": model, "choices": [{"finish_reason": "stop",
                "message": {"content": "{\"reply\":\"DSML private\"}"}}]}),
            "control_text",
        ),
        // Persona round eleven: thinking text with its end marker before the decision.
        (
            json!({"model": model, "choices": [{"finish_reason": "stop",
                "message": {"content": "<｜end▁of▁thinking｜>{\"reply\":\"ok\",\"citations\":[]}"}}]}),
            "control_text",
        ),
    ];
    let not_json = Reply {
        status: 200,
        headers: String::new(),
        body: "private answer".into(),
        delay: Duration::ZERO,
    };
    let mut replies: Vec<(Reply, &str)> = vec![(not_json, "not_json")];
    replies.extend(
        cases
            .into_iter()
            .map(|(body, check)| (Reply::json(200, body), check)),
    );
    for (reply, check) in replies {
        let mock = Mock::new(vec![reply]).await;
        let error = failure(mock.client().complete(&request()).await);
        assert_eq!(error.code, ErrorCode::InvalidResponse, "{check}");
        assert_eq!(error.receipts.len(), 1, "{check}");
        let receipt = serde_json::to_value(&error.receipts[0]).unwrap();
        assert_eq!(receipt["refused_check"], check);
        assert!(!receipt.to_string().contains("private"), "{check}");
    }
    let mock = Mock::new(vec![success()]).await;
    let completion = mock.client().complete(&request()).await.unwrap();
    let receipt = serde_json::to_value(&completion.receipts[0]).unwrap();
    assert!(receipt.get("refused_check").is_some());
    assert!(receipt["refused_check"].is_null());
}
