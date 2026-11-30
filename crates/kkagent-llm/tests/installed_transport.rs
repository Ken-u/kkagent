//! A host-installed `HttpTransport` carries real provider calls.
//!
//! This is its own test binary because the installed transport is
//! process-wide: it must not be visible to the provider tests in the library.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use http::{HeaderMap, StatusCode};
use kkagent_llm::{
    create_provider, set_http_transport, ChatContent, ChatMessage, HttpRequest, HttpResponse,
    HttpTransport, LlmRequest, ProviderSettings, StreamEvent, TransportError,
};
use tokio::sync::mpsc;

struct Canned {
    seen: Mutex<Vec<(String, HeaderMap, String)>>,
    status: StatusCode,
    chunks: Vec<&'static str>,
}

#[async_trait]
impl HttpTransport for Canned {
    async fn post(&self, request: HttpRequest) -> Result<HttpResponse, TransportError> {
        self.seen.lock().unwrap().push((
            request.url.clone(),
            request.headers.clone(),
            String::from_utf8_lossy(&request.body).into_owned(),
        ));
        let chunks: Vec<Result<Bytes, TransportError>> = self
            .chunks
            .iter()
            .map(|chunk| Ok(Bytes::from_static(chunk.as_bytes())))
            .collect();
        Ok(HttpResponse {
            status: self.status,
            headers: HeaderMap::new(),
            body: Box::pin(futures::stream::iter(chunks)),
        })
    }
}

fn request() -> LlmRequest {
    LlmRequest {
        model: "gpt-4o-mini".to_string(),
        messages: vec![ChatMessage {
            role: "user".to_string(),
            content: vec![ChatContent::Text {
                text: "hi".to_string(),
            }],
            tools: None,
        }],
        tools: Vec::new(),
        max_tokens: None,
        system: None,
        thinking: None,
        prompt_cache_key: None,
        first_token_timeout: None,
    }
}

async fn run(settings: ProviderSettings) -> (Vec<StreamEvent>, anyhow::Result<()>) {
    let provider = create_provider(&settings, "gpt-4o-mini").unwrap();
    let (tx, mut rx) = mpsc::channel(32);
    let result = provider.stream_chat(request(), tx).await;
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    (events, result)
}

#[tokio::test]
async fn the_installed_transport_carries_the_call_and_its_answer_is_parsed() {
    let transport = Arc::new(Canned {
        seen: Mutex::new(Vec::new()),
        status: StatusCode::OK,
        chunks: vec![
            "data: {\"choices\":[{\"delta\":{\"content\":\"hel\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ],
    });
    set_http_transport(Some(transport.clone()));

    let mut custom = std::collections::HashMap::new();
    custom.insert("x-team".to_string(), "blue".to_string());
    let (events, result) = run(ProviderSettings {
        provider_type: "openai-chat".to_string(),
        base_url: Some("https://gateway.example/v1".to_string()),
        api_key: Some("sk-test".to_string()),
        custom_headers: custom,
        ..ProviderSettings::default()
    })
    .await;
    result.unwrap();

    let text: String = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::TextDelta(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "hello");

    {
        let seen = transport.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let (url, headers, body) = &seen[0];
        assert_eq!(url, "https://gateway.example/v1/chat/completions");
        assert_eq!(headers["authorization"], "Bearer sk-test");
        assert!(headers["authorization"].is_sensitive());
        assert_eq!(headers["x-team"], "blue");
        assert_eq!(headers["accept"], "text/event-stream");
        assert!(body.contains("\"stream\":true"), "{body}");
    }

    // An error status goes through the same classification as the built-in
    // transport: a structured HTTP error with the body the host returned.
    let failing = Arc::new(Canned {
        seen: Mutex::new(Vec::new()),
        status: StatusCode::TOO_MANY_REQUESTS,
        chunks: vec!["{\"error\":\"slow down\"}"],
    });
    set_http_transport(Some(failing));
    let (_, result) = run(ProviderSettings {
        provider_type: "openai-chat".to_string(),
        base_url: Some("https://gateway.example/v1".to_string()),
        ..ProviderSettings::default()
    })
    .await;
    let error = result.unwrap_err();
    let http = error
        .downcast_ref::<kkagent_llm::LlmHttpError>()
        .expect("structured http error");
    assert!(http.is_rate_limited());
    assert!(http.body.contains("slow down"));

    set_http_transport(None);
}
