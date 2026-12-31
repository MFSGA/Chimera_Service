use chimera_ipc::{api::contract::Status, server::RegisterOperation};
use std::borrow::Cow;

use axum::{Json, Router, extract::State, http::StatusCode};

use chimera_ipc::api::{
    RBuilder,
    status::{LogPathsInfo, RuntimeInfos, StatusRes, StatusResBody},
};

use super::AppState;

pub fn setup() -> Router<AppState> {
    let router = Router::new();
    router.register(Status, status)
}

pub async fn status(State(state): State<AppState>) -> (StatusCode, Json<StatusRes<'static>>) {
    let status = state.core_manager.status().await;
    let runtime_infos = &state.runtime;
    let res = RBuilder::success(StatusResBody {
        core_compat_sha256: Some(crate::core_store::policy::digest()),
        version: Cow::Borrowed(crate::consts::APP_VERSION),
        log_query_version: Some(chimera_ipc::api::log::LOG_QUERY_VERSION),
        core_infos: status,
        logs: Some(LogPathsInfo {
            service_dir: crate::utils::dirs::service_logs_dir(),
            core_dir: state.core_manager.core_log_dir(),
        }),
        runtime_infos: RuntimeInfos {
            service_data_dir: Cow::Owned(runtime_infos.service_data_dir.clone()),
            service_config_dir: Cow::Owned(runtime_infos.service_config_dir.clone()),
            nyanpasu_config_dir: Cow::Owned(runtime_infos.nyanpasu_config_dir.clone()),
            nyanpasu_data_dir: Cow::Owned(runtime_infos.nyanpasu_data_dir.clone()),
        },
    });

    (StatusCode::OK, Json(res))
}
