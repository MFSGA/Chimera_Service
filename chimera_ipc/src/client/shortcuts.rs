use std::{
    borrow::Cow,
    pin::Pin,
    sync::OnceLock,
    task::{Context, Poll},
    time::Duration,
};

use axum::body::Body;
use backon::{BackoffBuilder, ExponentialBuilder};
use futures_util::{SinkExt, Stream, StreamExt};
use hyper::{Request, header::CONTENT_TYPE};
use interprocess::local_socket::tokio::{Stream as LocalSocketStream, prelude::*};
use tokio_tungstenite::{WebSocketStream, client_async, tungstenite::Message};

use crate::{SERVICE_PLACEHOLDER, api, client::send_request};

use super::ClientError;

use std::result::Result as StdResult;

pub struct Client<'a>(Cow<'a, str>);

type Result<'a, T, E = ClientError<'a>> = StdResult<T, E>;

impl<'a> Client<'a> {
    pub fn new(placeholder: &'a str) -> Self {
        Self(Cow::Borrowed(placeholder))
    }

    pub fn service_default() -> &'static Client<'static> {
        static CLIENT: OnceLock<Client<'static>> = OnceLock::new();
        CLIENT.get_or_init(|| Client::new(SERVICE_PLACEHOLDER))
    }

    /// Subscribe to events pushed by the Service over `/ws/events`.
    ///
    /// The connection uses the same local socket as HTTP requests. Windows
    /// named-pipe busy errors are retried before the WebSocket handshake starts;
    /// an established stream or a handshake failure is never replayed.
    pub async fn events(&self) -> Result<'_, EventStream> {
        const EVENT_URL: &str = "ws://chimera-service.localipc/ws/events";

        let websocket = self.connect_event_stream(EVENT_URL).await?;
        let events = futures_util::stream::unfold(
            (websocket, false),
            |(mut websocket, closed)| async move {
                if closed {
                    return None;
                }
                loop {
                    match websocket.next().await {
                        Some(Ok(Message::Text(text))) => {
                            return Some((decode_event(text.as_bytes()), (websocket, false)));
                        }
                        Some(Ok(Message::Binary(bytes))) => {
                            return Some((decode_event(&bytes), (websocket, false)));
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            if let Err(source) = websocket.send(Message::Pong(payload)).await {
                                return Some((
                                    Err(ClientError::WebSocket {
                                        operation: api::ws::events::EVENT_URI,
                                        source,
                                    }),
                                    (websocket, true),
                                ));
                            }
                        }
                        Some(Ok(Message::Pong(_))) => {}
                        Some(Ok(Message::Close(_))) | None => return None,
                        Some(Ok(_)) => {}
                        Some(Err(source)) => {
                            return Some((
                                Err(ClientError::WebSocket {
                                    operation: api::ws::events::EVENT_URI,
                                    source,
                                }),
                                (websocket, true),
                            ));
                        }
                    }
                }
            },
        );
        Ok(EventStream {
            inner: Box::pin(events),
        })
    }

    async fn connect_event_stream(
        &self,
        uri: &'static str,
    ) -> Result<'_, WebSocketStream<LocalSocketStream>> {
        let started = tokio::time::Instant::now();
        let mut backoff = ExponentialBuilder::default()
            .with_min_delay(Duration::from_millis(50))
            .with_max_delay(Duration::from_millis(200))
            .with_jitter()
            .without_max_times()
            .build();

        loop {
            let name = crate::utils::get_name(&self.0)?;
            match LocalSocketStream::connect(name).await {
                Ok(socket) => {
                    return client_async(uri, socket)
                        .await
                        .map(|(websocket, _response)| websocket)
                        .map_err(|source| ClientError::WebSocket {
                            operation: api::ws::events::EVENT_URI,
                            source,
                        });
                }
                Err(error) if cfg!(windows) && error.raw_os_error() == Some(231) => {
                    let Some(delay) = backoff.next() else {
                        return Err(error.into());
                    };
                    if started.elapsed() + delay > Duration::from_secs(1) {
                        return Err(error.into());
                    }
                    tokio::time::sleep(delay).await;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Call the same operation contract that the service registers.
    pub async fn call<Op: api::contract::IpcOperation>(
        &self,
        body: Option<&Op::Req<'_>>,
    ) -> Result<'_, api::contract::OpResponse<Op>> {
        let builder = Request::builder().method(Op::METHOD).uri(Op::PATH);
        let request = if let Some(body) = body {
            builder
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(simd_json::serde::to_string(body)?))?
        } else {
            builder.body(Body::empty())?
        };
        let response = send_request(&self.0, request)
            .await?
            .cast_body::<api::contract::OpResponse<Op>>()
            .await?;
        if response.code != api::ResponseCode::Ok {
            return Err(ClientError::ServerResponseFailed(api::R {
                code: response.code,
                msg: response.msg,
                data: None,
                ts: response.ts,
                error_kind: response.error_kind,
                retryable: response.retryable,
            }));
        }
        Ok(response)
    }

    async fn call_data<Op: api::contract::IpcOperation>(
        &self,
        body: Option<&Op::Req<'_>>,
    ) -> Result<'_, Op::Data> {
        self.call::<Op>(body)
            .await?
            .data
            .ok_or(ClientError::EmptyData {
                operation: Op::PATH,
            })
    }

    pub async fn status(&self) -> Result<'_, api::status::StatusResBody<'static>> {
        self.call_data::<api::contract::Status>(None).await
    }

    pub async fn start_core(&self, payload: &api::core::start::CoreStartReq<'_>) -> Result<'_, ()> {
        self.call::<api::contract::CoreStart>(Some(payload))
            .await
            .map(|_| ())
    }

    pub async fn check_config(
        &self,
        payload: &api::core::check::CoreCheckReq<'_>,
    ) -> Result<'_, ()> {
        self.call::<api::contract::CoreCheck>(Some(payload))
            .await
            .map(|_| ())
    }

    pub async fn stop_core(&self) -> Result<'_, ()> {
        self.call::<api::contract::CoreStop>(None).await.map(|_| ())
    }

    pub async fn restart_core(&self) -> Result<'_, ()> {
        self.call::<api::contract::CoreRestart>(None)
            .await
            .map(|_| ())
    }

    pub async fn submit_core(
        &self,
        payload: &api::core::v2::CoreSubmitReq<'_>,
    ) -> Result<'_, api::core::v2::OperationInfo> {
        self.call_data::<api::contract::CoreV2Submit>(Some(payload))
            .await
    }

    pub async fn core_operation(
        &self,
        payload: &api::core::v2::CoreOperationReq<'_>,
    ) -> Result<'_, api::core::v2::OperationInfo> {
        self.call_data::<api::contract::CoreV2Operation>(Some(payload))
            .await
    }

    pub async fn core_status_v2(&self) -> Result<'_, api::status::CoreInfos> {
        self.call_data::<api::contract::CoreV2Status>(None).await
    }

    pub async fn core_api_connection(
        &self,
    ) -> Result<'_, Option<api::core::v2::CoreApiConnection>> {
        Ok(self
            .call::<api::contract::CoreV2ApiConnection>(None)
            .await?
            .data
            .flatten())
    }

    pub async fn effective_config_v2(
        &self,
    ) -> Result<'_, Option<api::core::v2::CoreEffectiveConfig>> {
        Ok(self
            .call::<api::contract::CoreV2EffectiveConfig>(None)
            .await?
            .data
            .flatten())
    }

    pub async fn log_files(
        &self,
    ) -> Result<'_, chimera_logging::LogResult<Vec<chimera_logging::LogFileInfo>>> {
        self.call_data::<api::contract::LogFiles>(None).await
    }

    pub async fn open_logs(
        &self,
        payload: &api::log::OwnedLogRequest<chimera_logging::OpenLogs>,
    ) -> Result<'_, chimera_logging::LogResult<chimera_logging::LogSession>> {
        self.call_data::<api::contract::LogOpen>(Some(payload))
            .await
    }

    pub async fn query_logs(
        &self,
        payload: &api::log::OwnedLogRequest<chimera_logging::QueryLogs>,
    ) -> Result<'_, chimera_logging::LogResult<chimera_logging::LogPage>> {
        self.call_data::<api::contract::LogQuery>(Some(payload))
            .await
    }

    pub async fn close_logs(
        &self,
        payload: &api::log::OwnedLogRequest<String>,
    ) -> Result<'_, chimera_logging::LogResult<()>> {
        self.call_data::<api::contract::LogClose>(Some(payload))
            .await
    }

    pub async fn inspect_logs(&self) -> Result<'_, api::log::LogsResBody<'static>> {
        self.call_data::<api::contract::LogsInspect>(None).await
    }

    pub async fn retrieve_logs(&self) -> Result<'_, api::log::LogsResBody<'static>> {
        self.call_data::<api::contract::LogsRetrieve>(None).await
    }

    pub async fn set_dns(
        &self,
        payload: &api::network::set_dns::NetworkSetDnsReq<'_>,
    ) -> Result<'_, ()> {
        self.call::<api::contract::NetworkSetDns>(Some(payload))
            .await
            .map(|_| ())
    }

    pub async fn reconcile_transparent_proxy(
        &self,
        payload: &api::network::transparent_proxy::NetworkTransparentProxyRequest,
    ) -> Result<'_, api::network::transparent_proxy::NetworkTransparentProxyStatus> {
        self.call_data::<api::contract::NetworkTransparentProxyReconcile>(Some(payload))
            .await
    }

    pub async fn transparent_proxy_status(
        &self,
    ) -> Result<'_, api::network::transparent_proxy::NetworkTransparentProxyStatus> {
        self.call_data::<api::contract::NetworkTransparentProxyStatusQuery>(None)
            .await
    }
}

fn decode_event(bytes: &[u8]) -> Result<'static, api::ws::events::Event> {
    serde_json::from_slice(bytes).map_err(|source| ClientError::EventDecode {
        operation: api::ws::events::EVENT_URI,
        source,
    })
}

/// A decoded event stream from the local IPC Service endpoint.
pub struct EventStream {
    inner: Pin<Box<dyn Stream<Item = Result<'static, api::ws::events::Event>> + Send>>,
}

impl Stream for EventStream {
    type Item = Result<'static, api::ws::events::Event>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.poll_next_unpin(context)
    }
}

impl std::fmt::Debug for EventStream {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EventStream")
            .finish_non_exhaustive()
    }
}
