use axum::{Json, extract::State, http::StatusCode};
use chimera_ipc::api::{
    RBuilder,
    core::check::{CoreCheckReq, CoreCheckRes},
};

use crate::server::routing::AppState;

pub async fn check(
    State(state): State<AppState>,
    Json(payload): Json<CoreCheckReq<'_>>,
) -> (StatusCode, Json<CoreCheckRes<'static>>) {
    match state
        .core_manager
        .check_with_store(
            &state.runtime,
            &payload.core_type,
            &payload.config_file,
            &state.store,
            payload.binary_sha256,
            payload.transaction,
        )
        .await
    {
        Ok(()) => (StatusCode::OK, Json(RBuilder::success(()))),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(error.into_envelope()),
        ),
    }
}
