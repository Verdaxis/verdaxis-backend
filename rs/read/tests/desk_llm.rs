//! The desk model client against a loopback stub. No provider is called.
//!
//! Each case serves canned chat completion responses and checks the native
//! tool-call parsing, the removal of provider control text and the single
//! automatic retry.
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use verdaxis_read::desk::llm::{
    ChatMessage, ChatRequest, DeskModel, MODELS, ModelError, ToolSpec, mistral::MistralDeskClient,
};

const KEY: &str = "desk-stub-key-0123456789";

/// One canned response.
struct Reply {
    status: u16,
    body: String,
}

impl Reply {
    fn json(status: u16, body: Value) -> Self {
        Self {
            status,
            body: body.to_string(),
        }
    }

    /// A 200 response with one choice of `content` and `tool_calls`.
    fn message(content: Value, tool_calls: Value) -> Self {
        let body = json!({
            "choices": [{"message": {"role": "assistant", "content": content, "tool_calls": tool_calls}}],
            "usage": {"prompt_tokens": 40, "completion_tokens": 8},
        });
        Self::json(200, body)
    }
}

/// A loopback server that answers one request per reply, in order, and keeps
/// every raw request.
struct Stub {
    endpoint: String,
    requests: Arc<Mutex<Vec<String>>>,
}

impl Stub {
    async fn new(replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        tokio::spawn(async move {
            for reply in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_request(&mut socket).await;
                captured.lock().unwrap().push(request);
                let head = format!(
                    "HTTP/1.1 {} Stub\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\
                     Connection: close\r\n\r\n",
                    reply.status,
                    reply.body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(reply.body.as_bytes()).await;
            }
        });
        Self { endpoint, requests }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

/// Read one HTTP request: the head and a body of its content length.
async fn read_request(socket: &mut tokio::net::TcpStream) -> String {
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let count = socket.read(&mut buffer).await.unwrap();
        if count == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..count]);
        let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&bytes[..end]).to_ascii_lowercase();
        let length = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .and_then(|length| length.parse::<usize>().ok())
            .unwrap_or(0);
        if bytes.len() >= end + 4 + length {
            break;
        }
    }
    String::from_utf8(bytes).unwrap()
}

fn request() -> ChatRequest {
    ChatRequest {
        model: MODELS[0].to_owned(),
        messages: vec![
            ChatMessage::System("You are a desk.".to_owned()),
            ChatMessage::User("Find B100 offers in ARA.".to_owned()),
        ],
        tools: vec![ToolSpec {
            name: "find_offers",
            description: "Find offers.",
            parameters: json!({"type": "object", "properties": {}}),
        }],
        max_tokens: 400,
    }
}

fn client(stub: &Stub) -> MistralDeskClient {
    MistralDeskClient::new(KEY.to_owned(), &stub.endpoint).unwrap()
}

#[tokio::test]
async fn native_tool_calls_are_returned_and_the_request_carries_the_tools() {
    let calls = json!([{
        "id": "call-1",
        "type": "function",
        "function": {"name": "find_offers", "arguments": "{\"market_product\":\"B100\"}"},
    }]);
    let stub = Stub::new(vec![Reply::message(Value::Null, calls)]).await;
    let reply = client(&stub).chat(&request()).await.unwrap();
    assert_eq!(reply.tool_calls.len(), 1);
    assert_eq!(reply.tool_calls[0].name, "find_offers");
    assert_eq!(reply.attempts, 1);
    assert_eq!(reply.usage.prompt_tokens, 40);
    let requests = stub.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0]
            .to_ascii_lowercase()
            .contains(&format!("authorization: bearer {KEY}").to_ascii_lowercase())
    );
    assert!(requests[0].contains("\"tool_choice\":\"auto\""));
    assert!(requests[0].contains("\"temperature\":0"));
}

#[tokio::test]
async fn leaked_tool_markup_is_retried_once_and_the_clean_reply_wins() {
    let leaked = json!("<｜DSML｜function_calls>\n<｜DSML｜invoke name=\"find_offers\">");
    let stub = Stub::new(vec![
        Reply::message(leaked, Value::Null),
        Reply::message(
            json!("The cheapest offer is in Rotterdam.<｜end▁of▁thinking｜>"),
            Value::Null,
        ),
    ])
    .await;
    let reply = client(&stub).chat(&request()).await.unwrap();
    assert_eq!(reply.content, "The cheapest offer is in Rotterdam.");
    assert_eq!(reply.attempts, 2);
    assert_eq!(stub.requests().len(), 2);
}

#[tokio::test]
async fn a_second_leak_without_visible_text_is_refused() {
    let leaked = json!("<｜DSML｜function_calls>");
    let stub = Stub::new(vec![
        Reply::message(leaked.clone(), Value::Null),
        Reply::message(leaked, Value::Null),
    ])
    .await;
    let refused = client(&stub).chat(&request()).await.unwrap_err();
    assert_eq!(refused, ModelError::ControlText);
    assert_eq!(stub.requests().len(), 2);
}

#[tokio::test]
async fn a_server_error_gets_one_retry_and_a_client_error_gets_none() {
    let retried = Stub::new(vec![
        Reply::json(503, json!({"error": "busy"})),
        Reply::message(json!("Done."), Value::Null),
    ])
    .await;
    let reply = client(&retried).chat(&request()).await.unwrap();
    assert_eq!(reply.content, "Done.");
    assert_eq!(reply.attempts, 2);
    let refused = Stub::new(vec![Reply::json(400, json!({"error": "bad request"}))]).await;
    assert_eq!(
        client(&refused).chat(&request()).await.unwrap_err(),
        ModelError::HttpStatus
    );
    assert_eq!(refused.requests().len(), 1);
}

#[tokio::test]
async fn an_echoed_credential_is_refused_and_never_returned() {
    let stub = Stub::new(vec![Reply::message(
        json!(format!("Your key is {KEY}")),
        Value::Null,
    )])
    .await;
    assert_eq!(
        client(&stub).chat(&request()).await.unwrap_err(),
        ModelError::CredentialEcho
    );
}

#[tokio::test]
async fn a_rejected_credential_reports_no_credentials() {
    let stub = Stub::new(vec![Reply::json(401, json!({"error": "unauthorized"}))]).await;
    assert_eq!(
        client(&stub).chat(&request()).await.unwrap_err(),
        ModelError::NoCredentials
    );
    assert_eq!(stub.requests().len(), 1);
}
