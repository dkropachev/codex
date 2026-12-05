use crate::RESPONSES_PATH;
use crate::auth::SharedAuthProvider;
use crate::common::ResponsesWsRequest;
use crate::endpoint::responses_websocket_probe::ResponsesWebsocketClose;
use crate::endpoint::responses_websocket_probe::ResponsesWebsocketProbe;
use crate::endpoint::responses_websocket_probe::ResponsesWebsocketProbeError;
use crate::endpoint::responses_websocket_probe::ResponsesWebsocketProbeFailureStage;
use crate::error::ApiError;
use crate::provider::Provider;
use crate::responses_headers::json_headers_to_http_headers;
use crate::telemetry::WebsocketTelemetry;
use bytes::Bytes;
use codex_client::TransportError;
use codex_http_client::HttpClientFactory;
use codex_http_client::RetryAfter;
use codex_websocket_client::WebSocketConnection;
use codex_websocket_client::WebSocketConnector;
use futures::SinkExt;
use futures::StreamExt;
use http::HeaderMap;
use http::StatusCode;
use serde::Deserialize;
use serde_json::Value;
use serde_json::map::Map as JsonMap;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::Utf8Bytes;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::client::Response;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::Fragment;
use tokio_tungstenite::tungstenite::protocol::frame::Frame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::frame::coding::Data;
use tracing::error;
use tracing::info;
use tracing::instrument::WithSubscriber;
use tungstenite::extensions::ExtensionsConfig;
use tungstenite::extensions::compression::deflate::DeflateConfig;
use tungstenite::protocol::WebSocketConfig;
use url::Url;

struct WsStream {
    max_message_bytes: Option<usize>,
    routing_affinity: Option<codex_http_client::ChatGptRoutingAffinity>,
    tx_command: mpsc::Sender<WsCommand>,
    rx_message: mpsc::UnboundedReceiver<Result<Message, WsError>>,
    pump_task: tokio::task::JoinHandle<()>,
}

struct WsRequestText {
    text: Utf8Bytes,
    private: bool,
}

enum WsCommand {
    Send {
        request: WsRequestText,
        tx_result: oneshot::Sender<Result<(), WsError>>,
    },
}

/// Send large Responses turns as one text message with backpressure between frames.
async fn send_message(
    socket: &mut (impl futures::Sink<Message, Error = WsError> + Unpin),
    message: Message,
) -> Result<(), WsError> {
    const FRAGMENT_SIZE: usize = 1024 * 1024;

    let Message::Text(text) = message else {
        return socket.send(message).await;
    };
    if text.len() <= FRAGMENT_SIZE {
        return socket.send(Message::Text(text)).await;
    }

    let mut data = Bytes::from(text);
    let mut opcode = Data::Text;
    while !data.is_empty() {
        let payload = data.split_to(data.len().min(FRAGMENT_SIZE));
        let fragment = if data.is_empty() {
            Fragment::Final
        } else {
            Fragment::More
        };
        let frame = Frame::message_fragment(payload, opcode, fragment);
        socket.send(Message::Frame(frame)).await?;
        opcode = Data::Continue;
    }
    Ok(())
}

impl WsStream {
    fn new(inner: WebSocketConnection, max_message_bytes: Option<usize>) -> Self {
        let routing_affinity = inner.routing_affinity().cloned();
        let (tx_command, mut rx_command) = mpsc::channel::<WsCommand>(32);
        let (tx_message, rx_message) = mpsc::unbounded_channel::<Result<Message, WsError>>();

        let pump_task = tokio::spawn(async move {
            let mut inner = inner;
            loop {
                tokio::select! {
                    command = rx_command.recv() => {
                        let Some(command) = command else {
                            break;
                        };
                        match command {
                            WsCommand::Send { request, tx_result } => {
                                let send = send_message(&mut inner, Message::Text(request.text));
                                // Tungstenite traces frame payloads from inside this future.
                                let result = if request.private {
                                    send.with_subscriber(tracing::Dispatch::none()).await
                                } else {
                                    send.await
                                };
                                let should_break = result.is_err();
                                let _ = tx_result.send(result);
                                if should_break {
                                    break;
                                }
                            }
                        }
                    }
                    message = inner.next() => {
                        let Some(message) = message else {
                            break;
                        };
                        match message {
                            Ok(Message::Ping(payload)) => {
                                if let Err(err) = inner.send(Message::Pong(payload)).await {
                                    let _ = tx_message.send(Err(err));
                                    break;
                                }
                            }
                            Ok(Message::Pong(_)) => {}
                            Ok(message @ (Message::Text(_)
                            | Message::Binary(_)
                            | Message::Close(_)
                            | Message::Frame(_))) => {
                                let is_close = matches!(message, Message::Close(_));
                                if tx_message.send(Ok(message)).is_err() {
                                    break;
                                }
                                if is_close {
                                    break;
                                }
                            }
                            Err(err) => {
                                let _ = tx_message.send(Err(err));
                                break;
                            }
                        }
                    }
                }
            }
        });

        Self {
            max_message_bytes,
            routing_affinity,
            tx_command,
            rx_message,
            pump_task,
        }
    }

    async fn request(
        &mut self,
        make_command: impl FnOnce(oneshot::Sender<Result<(), WsError>>) -> WsCommand,
    ) -> Result<(), WsError> {
        let (tx_result, rx_result) = oneshot::channel();
        if self.tx_command.send(make_command(tx_result)).await.is_ok()
            && let Ok(result) = rx_result.await
        {
            return result;
        }
        while let Some(message) = self.rx_message.recv().await {
            message?;
        }
        Err(WsError::ConnectionClosed)
    }

    async fn send(&mut self, request: WsRequestText) -> Result<(), WsError> {
        self.request(|tx_result| WsCommand::Send { request, tx_result })
            .await
    }

    async fn next(&mut self) -> Option<Result<Message, WsError>> {
        self.rx_message.recv().await
    }
}

impl Drop for WsStream {
    fn drop(&mut self) {
        self.pump_task.abort();
    }
}

const X_CODEX_TURN_STATE_HEADER: &str = "x-codex-turn-state";
const X_CODEX_WEBSOCKET_MAX_MESSAGE_BYTES_HEADER: &str = "x-codex-websocket-max-message-bytes";
const X_MODELS_ETAG_HEADER: &str = "x-models-etag";
const X_REASONING_INCLUDED_HEADER: &str = "x-reasoning-included";
const OPENAI_MODEL_HEADER: &str = "openai-model";
const WEBSOCKET_CONNECTION_LIMIT_REACHED_CODE: &str = "websocket_connection_limit_reached";
const WEBSOCKET_CONNECTION_LIMIT_REACHED_MESSAGE: &str = "Responses websocket connection limit reached (60 minutes). Create a new websocket connection to continue.";
const PREVIOUS_RESPONSE_NOT_FOUND_CODE: &str = "previous_response_not_found";
const PREVIOUS_RESPONSE_NOT_FOUND_MESSAGE: &str =
    "Previous response was not found. Retrying the full request.";
const RESPONSES_WEBSOCKET_TIMING_KIND: &str = "responsesapi.websocket_timing";
const RESPONSES_WEBSOCKET_TIMING_EVENT_TARGET: &str = "codex_api::responses_websocket_timing";
const SESSION_ID_CLIENT_METADATA_KEY: &str = "session_id";
const THREAD_ID_CLIENT_METADATA_KEY: &str = "thread_id";
const TURN_ID_CLIENT_METADATA_KEY: &str = "turn_id";
const WS_STREAM_REQUEST_START_MS_CLIENT_METADATA_KEY: &str = "x-codex-ws-stream-request-start-ms";

struct ResponsesWebsocketTimingLogContext {
    model: String,
    session_id: Option<String>,
    thread_id: Option<String>,
    turn_id: Option<String>,
    traceparent: Option<String>,
    previous_response_id: Option<String>,
    request_start_ms: Option<String>,
    warmup: bool,
    connection_reused: bool,
}

pub struct ResponsesWebsocketConnection {
    routing_affinity: Option<codex_http_client::ChatGptRoutingAffinity>,
    stream: Arc<Mutex<Option<WsStream>>>,
    // TODO (pakrym): is this the right place for timeout?
    idle_timeout: Duration,
    server_reasoning_included: bool,
    server_model: Option<String>,
    telemetry: Option<Arc<dyn WebsocketTelemetry>>,
}

impl std::fmt::Debug for ResponsesWebsocketConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResponsesWebsocketConnection")
            .field("stream", &"<ws-stream>")
            .field("idle_timeout", &self.idle_timeout)
            .field("server_reasoning_included", &self.server_reasoning_included)
            .field("server_model", &self.server_model)
            .field("telemetry", &self.telemetry.as_ref().map(|_| "<telemetry>"))
            .finish()
    }
}

impl ResponsesWebsocketConnection {
    fn new(
        mut stream: WsStream,
        idle_timeout: Duration,
        server_reasoning_included: bool,
        server_model: Option<String>,
        telemetry: Option<Arc<dyn WebsocketTelemetry>>,
    ) -> Self {
        let routing_affinity = stream.routing_affinity.take();
        Self {
            stream: Arc::new(Mutex::new(Some(stream))),
            idle_timeout,
            server_reasoning_included,
            server_model,
            telemetry,
            routing_affinity,
        }
    }

    pub async fn is_closed(&self) -> bool {
        self.stream
            .lock()
            .await
            .as_ref()
            .is_none_or(|stream| stream.pump_task.is_finished())
    }
}

mod connector;
mod response_stream;

/// Client for connecting to the Responses WebSocket endpoint for one provider.
pub struct ResponsesWebsocketClient {
    provider: Provider,
    auth: SharedAuthProvider,
}

impl ResponsesWebsocketClient {
    /// Creates a Responses WebSocket client for an already-resolved provider and auth source.
    pub fn new(provider: Provider, auth: SharedAuthProvider) -> Self {
        Self { provider, auth }
    }

    pub async fn connect(
        &self,
        http_client_factory: &HttpClientFactory,
        extra_headers: HeaderMap,
        default_headers: HeaderMap,
        turn_state: Option<Arc<OnceLock<String>>>,
        telemetry: Option<Arc<dyn WebsocketTelemetry>>,
    ) -> Result<ResponsesWebsocketConnection, ApiError> {
        let connector = WebSocketConnector::new(http_client_factory)
            .map_err(|err| ApiError::Stream(format!("failed to configure websocket TLS: {err}")))?;
        self.connect_with_connector(
            &connector,
            extra_headers,
            default_headers,
            turn_state,
            telemetry,
        )
        .await
    }

    /// Opens a WebSocket connection long enough to validate the upgrade response.
    ///
    /// The probe uses the same URL construction, headers, authentication, TLS,
    /// and custom-CA path as a real Responses WebSocket connection, but it does
    /// not send a request frame. After the HTTP 101 upgrade succeeds, it waits
    /// briefly for an immediate server close frame so diagnostics can distinguish
    /// a usable connection from a policy rejection that closes right away.
    pub async fn probe_handshake(
        &self,
        http_client_factory: &HttpClientFactory,
        extra_headers: HeaderMap,
        default_headers: HeaderMap,
        immediate_close_timeout: Duration,
    ) -> Result<ResponsesWebsocketProbe, ResponsesWebsocketProbeError> {
        let ws_url = self
            .provider
            .websocket_url_for_path(RESPONSES_PATH)
            .map_err(|err| {
                ResponsesWebsocketProbeError::before_upgrade(
                    ApiError::Stream(format!("failed to build websocket URL: {err}")),
                    ResponsesWebsocketProbeFailureStage::Unknown,
                )
            })?;

        let headers = merge_request_headers(&self.provider.headers, extra_headers, default_headers);
        let headers = self.auth.apply_auth_headers(headers).await.map_err(|err| {
            ResponsesWebsocketProbeError::before_upgrade(
                err.into(),
                ResponsesWebsocketProbeFailureStage::Unknown,
            )
        })?;

        let connector = WebSocketConnector::new(http_client_factory).map_err(|err| {
            ResponsesWebsocketProbeError::before_upgrade(
                ApiError::Stream(format!("failed to configure websocket TLS: {err}")),
                ResponsesWebsocketProbeFailureStage::Tls,
            )
        })?;
        let (mut stream, response, reasoning_included, server_model) = connect_websocket(
            ws_url.clone(),
            headers,
            &connector,
            /*turn_state*/ None,
        )
        .await?;
        let status = response.status();
        let mut headers = HeaderMap::new();
        for name in [
            "x-request-id",
            "x-oai-request-id",
            "cf-ray",
            "x-ms-request-id",
        ] {
            for value in response.headers().get_all(name) {
                headers.append(name, value.clone());
            }
        }
        let immediate_close = tokio::time::timeout(immediate_close_timeout, stream.next())
            .await
            .ok()
            .flatten()
            .transpose()
            .map_err(|error| ResponsesWebsocketProbeError {
                error: Box::new(map_ws_stream_error(error)),
                stage: ResponsesWebsocketProbeFailureStage::Unknown,
                status: Some(status),
                headers: Some(headers.clone()),
            })?
            .and_then(immediate_close_from_message);

        Ok(ResponsesWebsocketProbe {
            url: ws_url.to_string(),
            status,
            headers,
            reasoning_included,
            server_model_present: server_model.is_some(),
            immediate_close,
        })
    }
}

fn immediate_close_from_message(message: Message) -> Option<ResponsesWebsocketClose> {
    let Message::Close(frame) = message else {
        return None;
    };
    Some(match frame {
        Some(frame) => close_frame_to_probe(frame),
        None => ResponsesWebsocketClose {
            code: "1005".to_string(),
            reason: String::new(),
        },
    })
}

fn close_frame_to_probe(frame: CloseFrame) -> ResponsesWebsocketClose {
    ResponsesWebsocketClose {
        code: frame.code.to_string(),
        reason: frame.reason.to_string(),
    }
}

fn merge_request_headers(
    provider_headers: &HeaderMap,
    extra_headers: HeaderMap,
    default_headers: HeaderMap,
) -> HeaderMap {
    let mut headers = provider_headers.clone();
    headers.extend(extra_headers);
    for (name, value) in &default_headers {
        if let http::header::Entry::Vacant(entry) = headers.entry(name) {
            entry.insert(value.clone());
        }
    }
    headers
}

async fn connect_websocket(
    url: Url,
    headers: HeaderMap,
    connector: &WebSocketConnector,
    turn_state: Option<Arc<OnceLock<String>>>,
) -> Result<(WsStream, Response, bool, Option<String>), ResponsesWebsocketProbeError> {
    info!("connecting to Responses WebSocket");

    let mut request = url.as_str().into_client_request().map_err(|err| {
        ResponsesWebsocketProbeError::before_upgrade(
            ApiError::Stream(format!("failed to build websocket request: {err}")),
            ResponsesWebsocketProbeFailureStage::Unknown,
        )
    })?;
    request.headers_mut().extend(headers);

    let response = connector.connect(request, websocket_config()).await;

    let (stream, response) = match response {
        Ok((stream, response)) => {
            info!(
                status = response.status().as_u16(),
                "successfully connected to Responses WebSocket"
            );
            (stream, response)
        }
        Err(err) => {
            // Tokio-rustls wraps certificate failures in I/O errors.
            let is_tls = match &err {
                WsError::Tls(_) => true,
                WsError::Io(error) => {
                    matches!(error.get_ref(), Some(source) if source.is::<rustls::Error>())
                }
                _ => false,
            };
            let stage = if is_tls {
                ResponsesWebsocketProbeFailureStage::Tls
            } else {
                ResponsesWebsocketProbeFailureStage::Unknown
            };
            error!(?stage, "failed to connect to Responses WebSocket");
            return Err(ResponsesWebsocketProbeError::before_upgrade(
                map_ws_error(err, &url),
                stage,
            ));
        }
    };

    let max_message_bytes = response
        .headers()
        .get(X_CODEX_WEBSOCKET_MAX_MESSAGE_BYTES_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok());
    let reasoning_included = response.headers().contains_key(X_REASONING_INCLUDED_HEADER);
    let server_model = response
        .headers()
        .get(OPENAI_MODEL_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(ToString::to_string);
    if let Some(turn_state) = turn_state
        && let Some(header_value) = response
            .headers()
            .get(X_CODEX_TURN_STATE_HEADER)
            .and_then(|value| value.to_str().ok())
    {
        let _ = turn_state.set(header_value.to_string());
    }
    Ok((
        WsStream::new(stream, max_message_bytes),
        response,
        reasoning_included,
        server_model,
    ))
}

fn websocket_config() -> WebSocketConfig {
    let mut extensions = ExtensionsConfig::default();
    extensions.permessage_deflate = Some(DeflateConfig::default());

    let mut config = WebSocketConfig::default();
    config.extensions = extensions;
    config
}

fn map_ws_stream_error(error: WsError) -> ApiError {
    match codex_websocket_client::network_policy_denial(&error) {
        Some(denied) => ApiError::Transport(TransportError::Policy(denied)),
        None => ApiError::Stream(error.to_string()),
    }
}

fn map_ws_error(err: WsError, url: &Url) -> ApiError {
    if let Some(denied) = codex_websocket_client::network_policy_denial(&err) {
        return ApiError::Transport(TransportError::Policy(denied));
    }
    match err {
        WsError::Http(response) => {
            let status = response.status();
            let headers = response.headers().clone();
            let retry_after = RetryAfter::from_headers(&headers);
            let body = response
                .body()
                .as_ref()
                .and_then(|bytes| String::from_utf8(bytes.clone()).ok());
            ApiError::Transport(TransportError::Http {
                status,
                url: Some(url.to_string()),
                headers: Some(headers),
                body,
                retry_after,
            })
        }
        WsError::ConnectionClosed | WsError::AlreadyClosed => {
            ApiError::Stream("websocket closed".to_string())
        }
        WsError::Io(err) => ApiError::Transport(TransportError::Network(err.to_string())),
        other => ApiError::Transport(TransportError::Network(other.to_string())),
    }
}

#[derive(Debug, Deserialize)]
struct WrappedWebsocketError {
    code: Option<String>,
    message: Option<String>,
    #[serde(default)]
    headers: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct WrappedWebsocketErrorEvent {
    #[serde(rename = "type")]
    kind: String,
    #[serde(alias = "status_code")]
    status: Option<u16>,
    #[serde(default)]
    error: Option<WrappedWebsocketError>,
    #[serde(default)]
    headers: Option<JsonMap<String, Value>>,
}

fn parse_wrapped_websocket_error_event(payload: &str) -> Option<WrappedWebsocketErrorEvent> {
    let event: WrappedWebsocketErrorEvent = serde_json::from_str(payload).ok()?;
    if event.kind != "error" {
        return None;
    }
    Some(event)
}

fn map_wrapped_websocket_error_event(
    event: WrappedWebsocketErrorEvent,
    original_payload: String,
) -> Option<ApiError> {
    let WrappedWebsocketErrorEvent {
        status,
        error,
        headers,
        ..
    } = event;
    let retry_after = [
        error
            .as_ref()
            .and_then(|error| error.headers.as_ref())
            .and_then(Value::as_object),
        headers.as_ref(),
    ]
    .into_iter()
    .flatten()
    .find_map(|headers| RetryAfter::from_headers(&json_headers_to_http_headers(headers)));

    if let Some(error) = error.as_ref()
        && let Some(code) = error.code.as_deref()
        && let Some(fallback_message) = match code {
            WEBSOCKET_CONNECTION_LIMIT_REACHED_CODE => {
                Some(WEBSOCKET_CONNECTION_LIMIT_REACHED_MESSAGE)
            }
            PREVIOUS_RESPONSE_NOT_FOUND_CODE => Some(PREVIOUS_RESPONSE_NOT_FOUND_MESSAGE),
            _ => None,
        }
    {
        return Some(ApiError::Retryable {
            message: error
                .message
                .clone()
                .unwrap_or_else(|| fallback_message.to_string()),
            retry_after,
        });
    }

    let status = StatusCode::from_u16(status?).ok()?;
    if status.is_success() {
        return None;
    }

    Some(ApiError::Transport(TransportError::Http {
        status,
        url: None,
        headers: headers.as_ref().map(json_headers_to_http_headers),
        body: Some(original_payload),
        retry_after,
    }))
}

fn emit_responses_websocket_timing_event(
    kind: &str,
    payload: &str,
    context: &ResponsesWebsocketTimingLogContext,
) {
    if kind != RESPONSES_WEBSOCKET_TIMING_KIND {
        return;
    }

    // This full payload is excluded from always-on sinks. Opt in with
    // `RUST_LOG='codex_api::responses_websocket_timing=trace'`.
    tracing::event!(
        name: RESPONSES_WEBSOCKET_TIMING_KIND,
        target: RESPONSES_WEBSOCKET_TIMING_EVENT_TARGET,
        tracing::Level::TRACE,
        model = context.model.as_str(),
        session_id = context.session_id.as_deref().unwrap_or_default(),
        thread_id = context.thread_id.as_deref().unwrap_or_default(),
        turn_id = context.turn_id.as_deref().unwrap_or_default(),
        traceparent = context.traceparent.as_deref().unwrap_or_default(),
        previous_response_id = context.previous_response_id.as_deref().unwrap_or_default(),
        request_start_ms = context.request_start_ms.as_deref().unwrap_or_default(),
        warmup = context.warmup,
        connection_reused = context.connection_reused,
        payload,
        "responses websocket timing"
    );
}

fn serialize_websocket_request(request: &ResponsesWsRequest<'_>) -> Result<String, ApiError> {
    serde_json::to_string(request)
        .map_err(|err| ApiError::Stream(format!("failed to encode websocket request: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::ResponseCreateWsRequest;
    use crate::common::ResponsesApiRequest;
    use codex_protocol::ResponseItemId;
    use codex_protocol::models::ContentItem;
    use codex_protocol::models::ResponseItem;
    use http::HeaderValue;
    use pretty_assertions::assert_eq;
    use serde_json::json;
    use serde_json::value::RawValue;
    use serde_json::value::to_raw_value;
    use std::collections::HashMap;
    use std::sync::Arc;

    #[test]
    fn direct_serialization_preserves_websocket_request_payload() {
        for (country_code, expected_country) in [
            (None, None),
            (Some(" de "), Some(json!("DE"))),
            (Some("xX"), Some(Value::Null)),
        ] {
            assert_serialized_request(country_code, expected_country);
        }
    }

    fn assert_serialized_request(country_code: Option<&str>, expected_country: Option<Value>) {
        let api_request = ResponsesApiRequest {
            request_country: country_code
                .map(codex_protocol::RequestCountry::from_iso_code)
                .transpose()
                .expect("country is valid")
                .unwrap_or_default(),
            model: "gpt-test".to_string(),
            input: vec![ResponseItem::Message {
                status: None,
                encrypted_content: None,
                id: Some(ResponseItemId::with_suffix("msg", "1")),
                role: "user".to_string(),
                content: vec![ContentItem::InputText {
                    text: "hello".to_string(),
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            }],
            tools: Some(
                Arc::<RawValue>::from(
                    to_raw_value(&vec![json!({
                        "type": "function",
                        "name": "lookup",
                        "parameters": {"type": "object"}
                    })])
                    .expect("serialize tools"),
                )
                .into(),
            ),
            tool_choice: "auto".to_string(),
            parallel_tool_calls: true,
            reasoning: None,
            store: false,
            stream: true,
            stream_options: None,
            include: vec!["reasoning.encrypted_content".to_string()],
            service_tier: Some("priority".to_string()),
            prompt_cache_key: Some("cache-key".to_string()),
            prompt_cache_options: Some(crate::PromptCacheOptions {
                ttl: codex_protocol::turn_input::PromptCacheTtl::TwelveHours,
            }),
            text: None,
            access_programs: Some(
                codex_protocol::turn_input::CyberAccessProgram::DaybreakBlue.into(),
            ),
            client_metadata: Some(HashMap::from([(
                "traceparent".to_string(),
                "00-0123456789abcdef0123456789abcdef-0123456789abcdef-01".to_string(),
            )])),
        };
        let request = ResponsesWsRequest::ResponseCreate(ResponseCreateWsRequest {
            previous_response_id: Some("resp-1".to_string()),
            generate: Some(false),
            ..ResponseCreateWsRequest::from(&api_request)
        });

        let mut expected_payload =
            serde_json::to_value(&api_request).expect("serialize responses API request");
        assert_eq!(
            expected_payload.get("request_country"),
            expected_country.as_ref()
        );
        expected_payload["type"] = json!("response.create");
        expected_payload["previous_response_id"] = json!("resp-1");
        expected_payload["generate"] = json!(false);
        let request_text =
            serialize_websocket_request(&request).expect("serialize websocket request");
        assert!(request_text.starts_with(
            r#"{"type":"response.create","model":"gpt-test","stream":true,"service_tier":"priority","previous_response_id":"resp-1","input":"#
        ));
        let wire_payload =
            serde_json::from_str::<Value>(&request_text).expect("parse websocket request");

        assert_eq!(
            wire_payload.get("request_country"),
            expected_country.as_ref()
        );
        assert_eq!(wire_payload, expected_payload);
    }

    #[tokio::test]
    async fn large_turn_is_one_text_message_in_bounded_frames() {
        const MIB: usize = 1024 * 1024;
        let (tx, mut frames) = futures::channel::mpsc::unbounded();
        let mut socket = tx.sink_map_err(|_| WsError::ConnectionClosed);

        let at_limit = Message::text("a".repeat(MIB));
        send_message(&mut socket, at_limit.clone()).await.unwrap();
        assert_eq!(frames.next().await, Some(at_limit));

        let mut text = "a".repeat(MIB - 1);
        text.push('🌱');
        text.push_str(&"b".repeat(MIB));
        send_message(&mut socket, Message::text(text.clone()))
            .await
            .unwrap();
        drop(socket);
        for (i, expected) in text.as_bytes().chunks(MIB).enumerate() {
            let Some(Message::Frame(frame)) = frames.next().await else {
                panic!("expected a data frame");
            };
            let opcode = if i == 0 { Data::Text } else { Data::Continue };
            assert_eq!(
                frame.header().opcode,
                tokio_tungstenite::tungstenite::protocol::frame::coding::OpCode::Data(opcode)
            );
            assert_eq!(frame.header().is_final, (i + 1) * MIB >= text.len());
            assert_eq!(frame.payload(), expected);
        }
        assert!(frames.next().await.is_none());
    }

    #[test]
    fn websocket_config_enables_permessage_deflate() {
        let config = websocket_config();
        assert!(config.extensions.permessage_deflate.is_some());
    }

    #[test]
    fn parse_wrapped_websocket_error_event_maps_to_transport_http() {
        let payload = json!({
            "type": "error",
            "status": 429,
            "error": {
                "type": "usage_limit_reached",
                "message": "The usage limit has been reached",
                "plan_type": "pro",
                "resets_at": 1738888888
            },
            "headers": {
                "x-codex-primary-used-percent": "100.0",
                "x-codex-primary-window-minutes": 15
            }
        })
        .to_string();

        let wrapped_error = parse_wrapped_websocket_error_event(&payload)
            .expect("expected websocket error payload to be parsed");
        let api_error = map_wrapped_websocket_error_event(wrapped_error, payload)
            .expect("expected websocket error payload to map to ApiError");

        let ApiError::Transport(TransportError::Http {
            status,
            headers,
            body,
            ..
        }) = api_error
        else {
            panic!("expected ApiError::Transport(Http)");
        };

        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        let headers = headers.expect("expected headers");
        assert_eq!(
            headers
                .get("x-codex-primary-used-percent")
                .and_then(|value| value.to_str().ok()),
            Some("100.0")
        );
        assert_eq!(
            headers
                .get("x-codex-primary-window-minutes")
                .and_then(|value| value.to_str().ok()),
            Some("15")
        );
        let body = body.expect("expected body");
        assert!(body.contains("usage_limit_reached"));
        assert!(body.contains("The usage limit has been reached"));
    }

    /// Websocket error advice uses the shared HTTP value validation and duplicate handling.
    #[tokio::test(start_paused = true)]
    async fn wrapped_websocket_retry_after_uses_http_header_validation() {
        for (error_headers, expected_seconds) in [
            (json!("invalid"), 12),
            (json!({"retry-after": "\n5\n"}), 12),
            (json!({"retry-after": "\t5\t"}), 5),
            (json!({"Retry-After": "5", "retry-after": "30"}), 30),
        ] {
            let payload = json!({
                "type": "error",
                "status": 429,
                "error": {"code": "rate_limit_exceeded", "headers": error_headers},
                "headers": {"retry-after": "12"}
            })
            .to_string();
            let wrapped = parse_wrapped_websocket_error_event(&payload).unwrap();
            let Some(ApiError::Transport(TransportError::Http { retry_after, .. })) =
                map_wrapped_websocket_error_event(wrapped, payload)
            else {
                panic!("expected a websocket HTTP error");
            };
            assert_eq!(
                retry_after,
                RetryAfter::from_delay(Duration::from_secs(expected_seconds))
            );
        }
    }

    #[test]
    fn wrapped_websocket_usage_limit_preserves_optional_window() {
        for (window, expected) in [(Some(10080), Some(10080)), (None, None)] {
            let mut payload = json!({
                "type": "error",
                "status": 429,
                "error": {
                    "type": "usage_limit_reached",
                    "plan_type": "pro"
                }
            });
            if let Some(window) = window {
                payload["error"]["limit_window_minutes"] = json!(window);
            }
            let payload = payload.to_string();
            let wrapped = parse_wrapped_websocket_error_event(&payload).expect("websocket error");
            let api_error = map_wrapped_websocket_error_event(wrapped, payload).expect("API error");
            let err = crate::api_bridge::map_api_error(api_error);
            let codex_protocol::error::CodexErrorDetails::UsageLimitReached(usage_limit) =
                err.details()
            else {
                panic!("expected usage-limit error, got {err:?}");
            };
            assert_eq!(usage_limit.limit_window_minutes, expected);
        }
    }

    #[test]
    fn parse_wrapped_websocket_error_event_ignores_non_error_payloads() {
        let payload = json!({
            "type": "response.created",
            "response": {
                "id": "resp-1"
            }
        })
        .to_string();

        let wrapped_error = parse_wrapped_websocket_error_event(&payload);
        assert!(wrapped_error.is_none());
    }

    #[test]
    fn parse_wrapped_websocket_error_event_with_status_maps_invalid_request() {
        let payload = json!({
            "type": "error",
            "status": 400,
            "error": {
                "type": "invalid_request_error",
                "message": "Model does not support image inputs"
            }
        })
        .to_string();

        let wrapped_error = parse_wrapped_websocket_error_event(&payload)
            .expect("expected websocket error payload to be parsed");
        let api_error = map_wrapped_websocket_error_event(wrapped_error, payload)
            .expect("expected websocket error payload to map to ApiError");
        let ApiError::Transport(TransportError::Http { status, body, .. }) = api_error else {
            panic!("expected ApiError::Transport(Http)");
        };
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let body = body.expect("expected body");
        assert!(body.contains("invalid_request_error"));
        assert!(body.contains("Model does not support image inputs"));
    }

    #[test]
    fn wrapped_context_length_error_respects_http_status() {
        for status in [400, 503] {
            let payload = json!({
                "type": "error",
                "status": status,
                "error": {"code": "context_length_exceeded"}
            })
            .to_string();
            let event = parse_wrapped_websocket_error_event(&payload).unwrap();
            let error = map_wrapped_websocket_error_event(event, payload).unwrap();
            let error = crate::api_bridge::map_api_error(error);
            assert_eq!(
                matches!(
                    error.details(),
                    codex_protocol::error::CodexErrorDetails::ContextWindowExceeded
                ),
                status == 400
            );
            assert_eq!(
                error.retry_delay(/*retry_count*/ 1).is_some(),
                status == 503
            );
        }
    }

    #[test]
    fn parse_wrapped_websocket_error_event_with_connection_limit_maps_retryable() {
        let payload = json!({
            "type": "error",
            "status": 400,
            "error": {
                "type": "invalid_request_error",
                "code": "websocket_connection_limit_reached",
                "message": "Responses websocket connection limit reached (60 minutes). Create a new websocket connection to continue."
            }
        })
        .to_string();

        let wrapped_error = parse_wrapped_websocket_error_event(&payload)
            .expect("expected websocket error payload to be parsed");
        let api_error = map_wrapped_websocket_error_event(wrapped_error, payload)
            .expect("expected websocket error payload to map to ApiError");
        let ApiError::Retryable {
            message,
            retry_after,
        } = api_error
        else {
            panic!("expected ApiError::Retryable");
        };
        assert_eq!(message, WEBSOCKET_CONNECTION_LIMIT_REACHED_MESSAGE);
        assert_eq!(retry_after, None);
    }

    #[test]
    fn parse_wrapped_websocket_error_event_without_status_is_not_mapped() {
        let payload = json!({
            "type": "error",
            "error": {
                "type": "usage_limit_reached",
                "message": "The usage limit has been reached"
            },
            "headers": {
                "x-codex-primary-used-percent": "100.0",
                "x-codex-primary-window-minutes": 15
            }
        })
        .to_string();

        let wrapped_error = parse_wrapped_websocket_error_event(&payload)
            .expect("expected websocket error payload to be parsed");
        let api_error = map_wrapped_websocket_error_event(wrapped_error, payload);
        assert!(api_error.is_none());
    }

    #[test]
    fn merge_request_headers_matches_http_precedence() {
        let mut provider_headers = HeaderMap::new();
        provider_headers.insert(
            "originator",
            HeaderValue::from_static("provider-originator"),
        );
        provider_headers.insert("x-priority", HeaderValue::from_static("provider"));

        let mut extra_headers = HeaderMap::new();
        extra_headers.insert("x-priority", HeaderValue::from_static("extra"));

        let mut default_headers = HeaderMap::new();
        default_headers.insert("originator", HeaderValue::from_static("default-originator"));
        default_headers.insert("x-priority", HeaderValue::from_static("default"));
        default_headers.insert("x-default-only", HeaderValue::from_static("default-only"));

        let merged = merge_request_headers(&provider_headers, extra_headers, default_headers);

        assert_eq!(
            merged.get("originator"),
            Some(&HeaderValue::from_static("provider-originator"))
        );
        assert_eq!(
            merged.get("x-priority"),
            Some(&HeaderValue::from_static("extra"))
        );
        assert_eq!(
            merged.get("x-default-only"),
            Some(&HeaderValue::from_static("default-only"))
        );
    }
}
