use std::sync::Arc;

use axum::{
    body::{Body, to_bytes},
    http::{
        Method, Request, StatusCode,
        header::{CONTENT_TYPE, HeaderName},
    },
    response::Response,
};
use camino::Utf8PathBuf;
use chimera_core_manager::LocalIpcPolicy;
use chimera_ipc::api::{
    ResponseCode,
    contract::{Status as StatusOp, *},
    core::stop::{CORE_STOP_ENDPOINT, CoreStopRes},
    status::{CoreState, CoreStateDetail, STATUS_ENDPOINT, StatusRes},
};
use serde::de::DeserializeOwned;
use tempfile::TempDir;
use tower::ServiceExt;

use super::{AppState, create_router};
use crate::server::{
    CoreManager, EventHub, ServiceDirs, consts::RuntimeInfos, transparent_proxy::TransparentProxy,
};

struct TestEnv {
    state: AppState,
    _dir: TempDir,
}

impl TestEnv {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let runtime_dir =
            Utf8PathBuf::from_path_buf(root.join("core-runtime")).expect("temp path is UTF-8");
        let data_dir =
            Utf8PathBuf::from_path_buf(root.join("nyanpasu-data")).expect("temp path is UTF-8");
        let core_manager = CoreManager::new(
            ServiceDirs {
                runtime: runtime_dir,
                data: data_dir,
            },
            LocalIpcPolicy::Disable,
        )
        .await
        .unwrap();
        let runtime = Arc::new(RuntimeInfos {
            service_data_dir: root.join("service-data"),
            service_config_dir: root.join("service-config"),
            nyanpasu_config_dir: root.join("nyanpasu-config"),
            nyanpasu_data_dir: root.join("nyanpasu-data"),
            nyanpasu_app_dir: root.join("nyanpasu-app"),
        });
        let transparent_proxy = TransparentProxy::new(core_manager.clone());
        let state = AppState {
            core_manager,
            hub: EventHub::new(),
            runtime,
            logs: chimera_logging::LogsClient::start(
                Arc::new(chimera_logging::FsLogFiles::new(
                    root.join("service-logs"),
                    "nyanpasu-service".into(),
                )),
                Arc::new(chimera_logging::MonotonicClock::default()),
            )
            .await
            .unwrap(),
            transparent_proxy,
        };
        Self { state, _dir: dir }
    }
}

async fn body_of<T: DeserializeOwned>(response: Response) -> T {
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn viewer_rpc_reads_files_and_scopes_sessions() {
    use chimera_ipc::api::{R, log::*};
    use chimera_logging::*;
    let env = TestEnv::new().await;
    let directory = env._dir.path().join("service-logs");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join("nyanpasu-service.2026-09-11.app.log"),
        b"{\"level\":\"INFO\",\"fields\":{\"message\":\"service own log\"}}\n",
    )
    .unwrap();
    let app = create_router(env.state.clone());
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(LOG_FILES_ENDPOINT)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let catalog: R<'static, LogResult<Vec<LogFileInfo>>> = body_of(response).await;
    assert_eq!(catalog.data.unwrap().unwrap().len(), 1);
    let post = |endpoint: &str, body: serde_json::Value| {
        Request::builder()
            .method(Method::POST)
            .uri(endpoint)
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let response=app.clone().oneshot(post(LOG_OPEN_ENDPOINT,serde_json::json!({"owner":"client/window","request":{"request_id":"open","file":null}}))).await.unwrap();
    let opened: R<'static, LogResult<LogSession>> = body_of(response).await;
    let session = opened.data.unwrap().unwrap();
    let request = QueryLogs {
        session: session.id.clone(),
        filter: Filter::default(),
        direction: Direction::Latest,
        cursor: None,
        limit: 200,
    };
    let page = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let response = app
                .clone()
                .oneshot(post(
                    LOG_QUERY_ENDPOINT,
                    serde_json::json!({"owner":"client/window","request":request}),
                ))
                .await
                .unwrap();
            let page: R<'static, LogResult<LogPage>> = body_of(response).await;
            let page = page.data.unwrap().unwrap();
            if !page.building {
                break page;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(page.rows[0].message, "service own log");
    let response = app
        .clone()
        .oneshot(post(
            LOG_QUERY_ENDPOINT,
            serde_json::json!({"owner":"another-client","request":request}),
        ))
        .await
        .unwrap();
    let rejected: R<'static, LogResult<LogPage>> = body_of(response).await;
    assert_eq!(
        rejected.data.unwrap().unwrap_err(),
        LogError::SessionExpired
    );
    let response = app
        .oneshot(post(
            LOG_CLOSE_ENDPOINT,
            serde_json::json!({"owner":"client/window","request":session.id}),
        ))
        .await
        .unwrap();
    let closed: R<'static, LogResult<()>> = body_of(response).await;
    assert!(closed.data.unwrap().is_ok());
    env.state.logs.shutdown().await.unwrap();
    env.state.core_manager.shutdown().await;
}

#[tokio::test]
async fn status_reports_a_stopped_core_and_echoes_the_injected_runtime_dirs() {
    let env = TestEnv::new().await;
    let runtime = env.state.runtime.clone();
    let response = create_router(env.state.clone())
        .oneshot(
            Request::builder()
                .uri(STATUS_ENDPOINT)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let envelope: StatusRes<'static> = body_of(response).await;
    assert_eq!(envelope.code, ResponseCode::Ok);
    assert_eq!(envelope.msg, ResponseCode::Ok.msg());
    let body = envelope.data.unwrap();
    assert_eq!(body.version, crate::consts::APP_VERSION);
    assert!(matches!(body.core_infos.state, CoreState::Stopped(None)));
    assert!(body.core_infos.r#type.is_none());
    assert!(body.core_infos.config_path.is_none());
    assert_eq!(
        body.runtime_infos.service_data_dir.as_ref(),
        &runtime.service_data_dir
    );
    assert_eq!(
        body.runtime_infos.service_config_dir.as_ref(),
        &runtime.service_config_dir
    );
    assert_eq!(
        body.runtime_infos.nyanpasu_config_dir.as_ref(),
        &runtime.nyanpasu_config_dir
    );
    assert_eq!(
        body.runtime_infos.nyanpasu_data_dir.as_ref(),
        &runtime.nyanpasu_data_dir
    );
}

#[tokio::test]
async fn stopping_an_idle_core_keeps_the_legacy_error_envelope() {
    let env = TestEnv::new().await;
    let response = create_router(env.state.clone())
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(CORE_STOP_ENDPOINT)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let envelope: CoreStopRes<'static> = body_of(response).await;
    assert_eq!(envelope.code, ResponseCode::OtherError);
    assert_eq!(envelope.msg, "core is already stopped");
    assert!(envelope.data.is_none());
}

#[tokio::test]
async fn two_states_are_independent() {
    let first = TestEnv::new().await;
    let second = TestEnv::new().await;

    assert_ne!(
        first.state.runtime.service_data_dir,
        second.state.runtime.service_data_dir
    );

    let first_response = create_router(first.state.clone())
        .oneshot(
            Request::builder()
                .uri(STATUS_ENDPOINT)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let second_response = create_router(second.state.clone())
        .oneshot(
            Request::builder()
                .uri(STATUS_ENDPOINT)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(first_response.status(), StatusCode::OK);
    assert_eq!(second_response.status(), StatusCode::OK);
    let first_envelope: StatusRes<'static> = body_of(first_response).await;
    let second_envelope: StatusRes<'static> = body_of(second_response).await;
    let first_body = first_envelope.data.unwrap();
    let second_body = second_envelope.data.unwrap();
    assert_eq!(
        first_body.runtime_infos.service_data_dir.as_ref(),
        &first.state.runtime.service_data_dir
    );
    assert_eq!(
        second_body.runtime_infos.service_data_dir.as_ref(),
        &second.state.runtime.service_data_dir
    );
}

/// Ask the router for `Op`'s address and report only whether it is mounted.
/// A body-less POST to `/core/start` is answered 4xx by the extractor, which
/// still proves the route exists — 404/405 are the only failures here.
async fn probe(state: AppState, method: Method, path: &str) -> StatusCode {
    create_router(state)
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn every_operation_is_mounted_where_its_contract_says() {
    let env = TestEnv::new().await;
    let addresses = [
        (StatusOp::METHOD, StatusOp::PATH),
        (CoreStart::METHOD, CoreStart::PATH),
        (CoreStop::METHOD, CoreStop::PATH),
        (CoreCheck::METHOD, CoreCheck::PATH),
        (CoreV2Submit::METHOD, CoreV2Submit::PATH),
        (CoreV2Operation::METHOD, CoreV2Operation::PATH),
        (CoreV2Status::METHOD, CoreV2Status::PATH),
        (LogsRetrieve::METHOD, LogsRetrieve::PATH),
        (LogsInspect::METHOD, LogsInspect::PATH),
        (NetworkSetDns::METHOD, NetworkSetDns::PATH),
        (CoreRestart::METHOD, CoreRestart::PATH),
        (CoreV2EffectiveConfig::METHOD, CoreV2EffectiveConfig::PATH),
        (CoreV2ApiConnection::METHOD, CoreV2ApiConnection::PATH),
        (LogFiles::METHOD, LogFiles::PATH),
        (LogOpen::METHOD, LogOpen::PATH),
        (LogQuery::METHOD, LogQuery::PATH),
        (LogClose::METHOD, LogClose::PATH),
        (
            NetworkTransparentProxyReconcile::METHOD,
            NetworkTransparentProxyReconcile::PATH,
        ),
        (
            NetworkTransparentProxyStatusQuery::METHOD,
            NetworkTransparentProxyStatusQuery::PATH,
        ),
    ];
    for (method, path) in addresses {
        let status = probe(env.state.clone(), method, path).await;
        assert_ne!(status, StatusCode::NOT_FOUND, "{path} is not mounted");
        assert_ne!(
            status,
            StatusCode::METHOD_NOT_ALLOWED,
            "{path} is mounted with the wrong method"
        );
    }
}

#[tokio::test]
async fn an_unknown_path_answers_with_the_envelope() {
    let env = TestEnv::new().await;
    let response = create_router(env.state.clone())
        .oneshot(
            Request::builder()
                .uri("/does/not/exist")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let envelope: CoreStopRes<'static> = body_of(response).await;
    assert_eq!(envelope.code, ResponseCode::OtherError);
    assert_eq!(envelope.msg, "not found");
}

#[tokio::test]
async fn a_wrong_method_answers_with_the_envelope() {
    let env = TestEnv::new().await;
    let response = create_router(env.state.clone())
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(STATUS_ENDPOINT)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    let envelope: CoreStopRes<'static> = body_of(response).await;
    assert_eq!(envelope.code, ResponseCode::OtherError);
    assert_eq!(envelope.msg, "method not allowed");
}

#[tokio::test]
async fn responses_carry_a_request_id() {
    let env = TestEnv::new().await;
    let header = HeaderName::from_static("x-request-id");

    let generated = create_router(env.state.clone())
        .oneshot(
            Request::builder()
                .uri(STATUS_ENDPOINT)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(generated.headers().contains_key(&header));

    let echoed = create_router(env.state.clone())
        .oneshot(
            Request::builder()
                .uri(STATUS_ENDPOINT)
                .header(&header, "caller-supplied")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(echoed.headers().get(&header).unwrap(), "caller-supplied");
}

#[tokio::test]
async fn status_projects_the_new_fields_from_the_manager_snapshot() {
    let env = TestEnv::new().await;
    let response = create_router(env.state.clone())
        .oneshot(
            Request::builder()
                .uri(STATUS_ENDPOINT)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let envelope: StatusRes<'static> = body_of(response).await;
    let body = envelope.data.unwrap();
    // A never-started core: the manager has no instance to report an
    // endpoint, health observation or revision for.
    assert!(body.core_infos.controller.is_none());
    assert!(body.core_infos.health.is_none());
    assert!(body.core_infos.revision.is_none());
    // `detail` is populated even when the others are not, and unlike the
    // two-valued `state` it names the stop reason slot explicitly.
    assert_eq!(
        body.core_infos.detail,
        Some(CoreStateDetail::Stopped { reason: None })
    );
}
