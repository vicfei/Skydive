//! The HTTP transport, against a server on this machine that answers like an
//! OpenAI-compatible endpoint, and like a broken one.

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use skydive_model_http::{
    ChatRequest, ChatTransport, ContentPart, HttpTransport, Image, Message, TransportError,
};
use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;

/// What the server was asked, each time it was asked.
#[derive(Debug, Clone)]
struct Asked {
    method: String,
    path: String,
    authorization: Option<String>,
    body: serde_json::Value,
}

/// What the server answers: a status, a body, and how long it waits first.
struct Reply {
    status: StatusCode,
    body: String,
    after: Duration,
}

/// A server on this machine that answers with `replies` in order, and remembers
/// what it was asked. Returns its base URL, the record, and its task.
async fn serve(
    replies: Vec<Reply>,
) -> (String, Arc<Mutex<Vec<Asked>>>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let replies = Arc::new(Mutex::new(replies.into_iter().collect::<VecDeque<_>>()));
    let handle = tokio::spawn({
        let asked = asked.clone();
        let replies = replies.clone();
        async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let asked = asked.clone();
                let replies = replies.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |request: Request<Incoming>| {
                        let asked = asked.clone();
                        let replies = replies.clone();
                        async move {
                            let (parts, body) = request.into_parts();
                            let body = body.collect().await.unwrap().to_bytes();
                            let reply = replies.lock().unwrap().pop_front().unwrap_or(Reply {
                                status: StatusCode::INTERNAL_SERVER_ERROR,
                                body: "no reply left".to_owned(),
                                after: Duration::ZERO,
                            });
                            asked.lock().unwrap().push(Asked {
                                method: parts.method.to_string(),
                                path: parts.uri.path().to_owned(),
                                authorization: parts
                                    .headers
                                    .get("authorization")
                                    .and_then(|value| value.to_str().ok())
                                    .map(str::to_owned),
                                body: serde_json::from_slice(&body)
                                    .unwrap_or(serde_json::Value::Null),
                            });
                            tokio::time::sleep(reply.after).await;
                            Ok::<_, Infallible>(
                                Response::builder()
                                    .status(reply.status)
                                    .header("content-type", "application/json")
                                    .body(Full::new(Bytes::from(reply.body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        }
    });
    (format!("http://{address}/v1"), asked, handle)
}

fn request() -> ChatRequest {
    ChatRequest {
        model: "a-vision-model".to_owned(),
        max_tokens: 300,
        messages: vec![
            Message::System {
                content: "You are the eyes.".to_owned(),
            },
            Message::User {
                content: vec![
                    ContentPart::Text {
                        text: "TASK: switch the lamp on".to_owned(),
                    },
                    ContentPart::ImageUrl {
                        image_url: Image {
                            url: "data:image/jpeg;base64,/9j/2Q==".to_owned(),
                        },
                    },
                ],
            },
        ],
    }
}

const ANSWER: &str = r#"{"id":"chatcmpl-1","choices":[{"index":0,"message":{"role":"assistant","content":"{\"action\":{\"kind\":\"done\",\"summary\":\"ok\"}}"},"finish_reason":"stop"}],"usage":{"prompt_tokens":100,"completion_tokens":9}}"#;

#[tokio::test]
async fn a_request_is_an_openai_chat_completion() {
    let (base, asked, server) = serve(vec![Reply {
        status: StatusCode::OK,
        body: ANSWER.to_owned(),
        after: Duration::ZERO,
    }])
    .await;
    let transport = HttpTransport::new(&base, "a-key", Duration::from_secs(10)).unwrap();
    assert_eq!(transport.url(), format!("{base}/chat/completions"));

    let text = transport.complete(&request()).await.unwrap();
    assert_eq!(text, r#"{"action":{"kind":"done","summary":"ok"}}"#);

    let record = asked.lock().unwrap();
    let [one] = record.as_slice() else {
        panic!("one request was made: {record:?}")
    };
    assert_eq!(
        (one.method.as_str(), one.path.as_str()),
        ("POST", "/v1/chat/completions")
    );
    assert_eq!(one.authorization.as_deref(), Some("Bearer a-key"));
    assert_eq!(one.body["model"], "a-vision-model");
    assert_eq!(one.body["max_tokens"], 300);
    assert_eq!(
        one.body["messages"][0],
        serde_json::json!({"role": "system", "content": "You are the eyes."})
    );
    assert_eq!(
        one.body["messages"][1],
        serde_json::json!({"role": "user", "content": [
            {"type": "text", "text": "TASK: switch the lamp on"},
            {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,/9j/2Q=="}}
        ]})
    );
    drop(record);
    server.abort();
}

#[tokio::test]
async fn a_base_url_may_end_in_a_slash() {
    let (base, asked, server) = serve(vec![Reply {
        status: StatusCode::OK,
        body: ANSWER.to_owned(),
        after: Duration::ZERO,
    }])
    .await;
    let transport =
        HttpTransport::new(&format!("{base}/"), "a-key", Duration::from_secs(10)).unwrap();
    transport.complete(&request()).await.unwrap();
    assert_eq!(asked.lock().unwrap()[0].path, "/v1/chat/completions");
    server.abort();
}

#[tokio::test]
async fn a_refusal_is_reported_with_its_status_and_what_it_said() {
    let refusal = r#"{"error":{"message":"Rate limit reached","type":"rate_limit"}}"#;
    let (base, _, server) = serve(vec![
        Reply {
            status: StatusCode::TOO_MANY_REQUESTS,
            body: refusal.to_owned(),
            after: Duration::ZERO,
        },
        Reply {
            status: StatusCode::OK,
            body: ANSWER.to_owned(),
            after: Duration::ZERO,
        },
    ])
    .await;
    let transport = HttpTransport::new(&base, "a-key", Duration::from_secs(10)).unwrap();
    assert_eq!(
        transport.complete(&request()).await,
        Err(TransportError::Status {
            status: 429,
            body: refusal.to_owned()
        })
    );
    // refused once is not refused for good: the next request goes as before
    assert!(transport.complete(&request()).await.is_ok());
    server.abort();
}

#[tokio::test]
async fn an_answer_that_is_not_a_chat_completion_is_called_malformed() {
    let (base, _, server) = serve(vec![
        Reply {
            status: StatusCode::OK,
            body: "<html>a captive portal</html>".to_owned(),
            after: Duration::ZERO,
        },
        Reply {
            status: StatusCode::OK,
            body: r#"{"choices":[]}"#.to_owned(),
            after: Duration::ZERO,
        },
        Reply {
            status: StatusCode::OK,
            body: r#"{"choices":[{"message":{"content":null}}]}"#.to_owned(),
            after: Duration::ZERO,
        },
    ])
    .await;
    let transport = HttpTransport::new(&base, "a-key", Duration::from_secs(10)).unwrap();
    // not JSON; JSON that is not a chat completion; a completion with nothing said
    let errors = [
        transport.complete(&request()).await.unwrap_err(),
        transport.complete(&request()).await.unwrap_err(),
        transport.complete(&request()).await.unwrap_err(),
    ];
    for error in &errors {
        assert!(matches!(error, TransportError::Malformed { .. }), "{error}");
    }
    assert!(
        matches!(&errors[0], TransportError::Malformed { detail } if detail.contains("expected value"))
    );
    assert!(
        matches!(&errors[1], TransportError::Malformed { detail } if detail.contains("holds no message"))
    );
    assert!(
        matches!(&errors[2], TransportError::Malformed { detail } if detail.contains("holds no message"))
    );
    server.abort();
}

#[tokio::test]
async fn a_long_refusal_is_kept_to_what_is_worth_reading() {
    let (base, _, server) = serve(vec![Reply {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        body: "x".repeat(2_000),
        after: Duration::ZERO,
    }])
    .await;
    let transport = HttpTransport::new(&base, "a-key", Duration::from_secs(10)).unwrap();
    let error = transport.complete(&request()).await.unwrap_err();
    assert!(
        matches!(&error, TransportError::Status { status, body } if *status == 500 && body.chars().count() == 500),
        "{error}"
    );
    server.abort();
}

#[tokio::test]
async fn an_endpoint_that_does_not_answer_in_time_is_a_timeout() {
    let (base, _, server) = serve(vec![Reply {
        status: StatusCode::OK,
        body: ANSWER.to_owned(),
        after: Duration::from_secs(30),
    }])
    .await;
    let transport = HttpTransport::new(&base, "a-key", Duration::from_millis(150)).unwrap();
    let started = std::time::Instant::now();
    assert_eq!(
        transport.complete(&request()).await,
        Err(TransportError::Timeout)
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    server.abort();
}

#[tokio::test]
async fn an_endpoint_that_is_not_there_is_unreachable() {
    // a port that was open a moment ago and is not any more
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let transport = HttpTransport::new(
        &format!("http://{address}/v1"),
        "the-key-that-must-not-be-named",
        Duration::from_secs(10),
    )
    .unwrap();
    let error = transport.complete(&request()).await.unwrap_err();
    let detail = match &error {
        TransportError::Unreachable { detail } => detail.clone(),
        other => panic!("a connection that is refused is unreachable: {other}"),
    };
    assert!(
        !detail.contains("the-key-that-must-not-be-named"),
        "{detail}"
    );
}
