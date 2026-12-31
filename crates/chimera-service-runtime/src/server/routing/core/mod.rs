use axum::Router;
use chimera_ipc::{api::contract::*, server::RegisterOperation};

use super::AppState;

pub mod check;
mod ingest;
use axum::routing::post;
use chimera_ipc::api::core::ingest::{CURRENT, FINISH, INGEST};

pub mod restart;
pub mod start;
pub mod stop;
pub mod v2;

pub fn setup() -> Router<AppState> {
    Router::new()
        .route(INGEST, post(ingest::ingest))
        .route(FINISH, post(ingest::finish))
        .route(CURRENT, post(ingest::current))
        .register(CoreStart, start::start)
        .register(CoreCheck, check::check)
        .register(CoreStop, stop::stop)
        .register(CoreRestart, restart::restart)
        .register(CoreV2Submit, v2::submit)
        .register(CoreV2Operation, v2::operation)
        .register(CoreV2Status, v2::status)
        .register(CoreV2EffectiveConfig, v2::effective_config)
        .register(CoreV2ApiConnection, v2::api_connection)
}
