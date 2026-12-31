pub mod consts;
mod controller_access;
mod events;
mod logger;
mod manager_bridge;
mod routing;
mod transparent_proxy;

use std::sync::Arc;

use chimera_core_manager::{ExecutorExit, LocalIpcPolicy};
use chimera_ipc::{
    SERVICE_PLACEHOLDER,
    api::ws::events::{Event as WsEvent, TraceLog},
    server::create_server,
};
use consts::RuntimeInfos;
pub use events::EventHub;
pub use logger::Logger;
pub use manager_bridge::{CoreManagerService as CoreManager, ServiceDirs};
use routing::{AppState, create_router};
use tokio_util::sync::CancellationToken;
use tracing_attributes::instrument;

const SERVER_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[instrument(skip(runtime))]
pub async fn run(
    runtime: RuntimeInfos,
    local_ipc_policy: LocalIpcPolicy,
    token: CancellationToken,
    #[cfg(windows)] sids: &[&str],
    #[cfg(not(windows))] sids: (),
) -> Result<(), anyhow::Error> {
    let store = crate::core_store::Store::new(
        runtime.service_data_dir.clone(),
        runtime.nyanpasu_app_dir.clone(),
    );
    if runtime.service_data_dir.join("cores").try_exists()? {
        store.recover()?;
    }
    let runtime_dir =
        camino::Utf8PathBuf::from_path_buf(crate::utils::dirs::service_core_runtime_dir())
            .map_err(|path| anyhow::anyhow!("core runtime dir is not UTF-8: {}", path.display()))?;
    let data_dir = camino::Utf8PathBuf::from_path_buf(runtime.nyanpasu_data_dir.clone())
        .map_err(|path| anyhow::anyhow!("nyanpasu data dir is not UTF-8: {}", path.display()))?;
    #[cfg(unix)]
    let owner = crate::utils::native_store_owner::FsOwnerBindingStore::new(
        &runtime.service_config_dir,
        &runtime.nyanpasu_data_dir,
    )
    .load()?;
    #[cfg(unix)]
    let socket_owner_uid = owner.map(|owner| owner.uid);
    let native_store = native_store_for_host(
        &runtime,
        #[cfg(unix)]
        owner,
    )?;
    let (controller_dir, access): (_, Arc<dyn chimera_core_manager::ControllerAccess>) =
        controller_access_for_host(
            sids,
            #[cfg(target_os = "linux")]
            socket_owner_uid,
        )?;
    let core_manager = CoreManager::with_controller_access(
        ServiceDirs {
            runtime: runtime_dir,
            data: data_dir,
        },
        local_ipc_policy,
        controller_dir,
        access,
        native_store,
    )
    .await?;
    let hub = EventHub::new();
    core_manager.spawn_bridges(hub.clone());

    let transparent_proxy = transparent_proxy::TransparentProxy::new(core_manager.clone());
    if let Err(error) = transparent_proxy.recover().await {
        tracing::error!("failed to recover transparent proxy state: {error}");
    }
    let mut core_status = core_manager.subscribe_runtime_status();
    let proxy_lifecycle = transparent_proxy.clone();
    let proxy_shutdown = transparent_proxy.clone();
    let lifecycle_token = token.clone();
    let lifecycle_shutdown = token.clone();
    let lifecycle_task = tokio::spawn(async move {
        let mut retry = tokio::time::interval(std::time::Duration::from_secs(5));
        retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = lifecycle_token.cancelled() => break,
                _ = retry.tick() => {
                    if let Err(error) = proxy_lifecycle.cleanup_if_stale().await {
                        tracing::error!("failed to retry transparent proxy cleanup: {error}");
                    }
                }
                changed = core_status.changed() => {
                    if changed.is_err() { break; }
                    core_status.borrow_and_update();
                    if let Err(error) = proxy_lifecycle.cleanup_if_stale().await {
                        tracing::error!("failed to remove stale transparent proxy rules: {error}");
                    }
                }
            }
        }
        proxy_lifecycle.begin_shutdown();
        if let Err(error) = proxy_lifecycle.cleanup().await {
            tracing::error!("failed to clean transparent proxy rules on shutdown: {error}");
        }
    });

    // Preserve Chimera's service tracing event while the manager owns status
    // and core-log events through the reference EventHub.
    let log_hub = hub.clone();
    let logger = Logger::global().clone();
    logger.set_subscriber(Box::new(move |logging| {
        log_hub.send(WsEvent::new_log(TraceLog {
            timestamp: logging.timestamp,
            level: logging.level,
            message: logging
                .fields
                .get("message")
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_default(),
            target: logging
                .fields
                .get("target")
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_default(),
            fields: logging.fields,
        }));
    }));

    let logs = chimera_logging::LogsClient::start(
        Arc::new(chimera_logging::FsLogFiles::new(
            crate::utils::dirs::service_logs_dir(),
            "nyanpasu-service".into(),
        )),
        Arc::new(chimera_logging::MonotonicClock::default()),
    )
    .await?;
    let state = AppState {
        store,
        logger,
        logs: logs.clone(),
        core_manager: core_manager.clone(),
        hub,
        runtime: Arc::new(runtime),
        transparent_proxy,
    };
    let app = create_router(state);
    tracing::info!("Starting server...");
    let shutdown_token = token.clone();
    let server = create_server(
        SERVICE_PLACEHOLDER,
        app,
        Some(async move {
            shutdown_token.cancelled().await;
        }),
        #[cfg(windows)]
        sids,
        #[cfg(unix)]
        socket_owner_uid,
    );
    tokio::pin!(server);
    enum ServerExit<E> {
        Server(Result<(), E>),
        Cancelled,
        Control(ExecutorExit),
    }
    let exit = tokio::select! {
        result = &mut server => ServerExit::Server(result),
        _ = token.cancelled() => ServerExit::Cancelled,
        // The control plane owns every core transaction. If its executor is
        // gone the daemon cannot serve `/v2/core/*` truthfully, so it stops
        // rather than answering with a control plane that is not there.
        exit = core_manager.until_control_closed() => ServerExit::Control(exit),
    };
    let _ = logs.shutdown().await;
    proxy_shutdown.begin_shutdown();
    lifecycle_shutdown.cancel();
    if let Err(error) = lifecycle_task.await {
        tracing::error!("transparent proxy lifecycle task failed: {error}");
    }
    match exit {
        ServerExit::Server(result) => {
            core_manager.shutdown().await;
            result?;
        }
        ServerExit::Cancelled => {
            core_manager.shutdown().await;
            drain(&mut server).await?;
        }
        ServerExit::Control(exit) => {
            if exit == ExecutorExit::Died {
                tracing::error!("the core control executor died; shutting the service down");
                core_manager.shutdown().await;
                drain(&mut server).await?;
                anyhow::bail!("the core control executor died");
            }
            // Clean: a local shutdown already ran. Nothing maps `Shutdown` onto
            // the wire, so this is the service's own teardown finishing.
            core_manager.shutdown().await;
            drain(&mut server).await?;
        }
    }
    Ok(())
}

/// A privileged host must never infer the desktop UID from its own UID.
fn native_store_for_host(
    runtime: &RuntimeInfos,
    #[cfg(unix)] owner: Option<crate::utils::native_store_owner::UnixOwner>,
) -> anyhow::Result<Option<Arc<dyn chimera_core_manager::native_store::NativeStore>>> {
    use chimera_core_manager::native_store::{FsNativeStore, StoreOwner, legacy_kind};
    #[cfg(unix)]
    let owner = match owner {
        Some(owner) => StoreOwner::Unix {
            uid: owner.uid,
            gid: owner.gid,
        },
        None => {
            // Existing 1.12 installations can still be updated by a GUI
            // that does not supply the new owner arguments. Do not create
            // root-owned native storage while the explicit binding is absent.
            tracing::warn!(
                "native store owner is unbound; reinstall or update with explicit owner and data directory to enable native storage"
            );
            return Ok(None);
        }
    };
    #[cfg(windows)]
    let owner = StoreOwner::current();
    let data_dir = camino::Utf8PathBuf::from_path_buf(runtime.nyanpasu_data_dir.clone())
        .map_err(|path| anyhow::anyhow!("data dir is not UTF-8: {}", path.display()))?;
    let typed = runtime.nyanpasu_config_dir.join("application.yaml");
    let config = if typed.try_exists()? {
        typed
    } else {
        runtime.nyanpasu_config_dir.join("chimera-config.yaml")
    };
    Ok(Some(Arc::new(FsNativeStore::new(
        data_dir,
        owner,
        legacy_kind(&config)?,
    ))))
}

async fn drain<E: std::error::Error + Send + Sync + 'static>(
    server: impl std::future::Future<Output = Result<(), E>> + Unpin,
) -> Result<(), anyhow::Error> {
    match tokio::time::timeout(SERVER_DRAIN_TIMEOUT, server).await {
        Ok(result) => result?,
        Err(_) => tracing::warn!(
            "pipe server did not drain within {SERVER_DRAIN_TIMEOUT:?}; abandoning open connections"
        ),
    }
    Ok(())
}

fn controller_access_for_host(
    #[cfg(windows)] sids: &[&str],
    #[cfg(not(windows))] _sids: (),
    #[cfg(target_os = "linux")] desktop_uid: Option<u32>,
) -> anyhow::Result<(
    Option<camino::Utf8PathBuf>,
    Arc<dyn chimera_core_manager::ControllerAccess>,
)> {
    #[cfg(windows)]
    {
        Ok((
            None,
            Arc::new(controller_access::WindowsControllerAccess::new(sids)?),
        ))
    }
    #[cfg(unix)]
    {
        // The installation establishes this authorization group for GUI users.
        let mut group = std::mem::MaybeUninit::<libc::group>::uninit();
        let mut result = std::ptr::null_mut();
        let mut buffer = vec![0u8; 16 * 1024];
        let error = unsafe {
            libc::getgrnam_r(
                c"chimera".as_ptr(),
                group.as_mut_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                &mut result,
            )
        };
        if error == 0 && !result.is_null() {
            let gid = unsafe { group.assume_init().gr_gid };
            let root = std::path::Path::new("/var/run/nyanpasu-core");
            match controller_access::UnixControllerAccess::prepare(
                root,
                gid,
                #[cfg(target_os = "linux")]
                desktop_uid,
            ) {
                Ok(access) => {
                    let path = root
                        .canonicalize()
                        .ok()
                        .and_then(|path| camino::Utf8PathBuf::from_path_buf(path).ok());
                    if path.is_some() {
                        return Ok((path, Arc::new(access)));
                    }
                }
                Err(error) => tracing::warn!("service core IPC is unavailable: {error}"),
            }
        }
    }
    #[cfg(not(windows))]
    Ok((
        None,
        Arc::new(controller_access::UnavailableControllerAccess),
    ))
}

#[cfg(all(test, unix))]
mod native_store_tests {
    use super::*;
    use crate::utils::native_store_owner::UnixOwner;

    #[test]
    fn only_bound_installations_enable_native_storage() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = RuntimeInfos {
            service_data_dir: dir.path().join("service-data"),
            service_config_dir: dir.path().join("service-config"),
            nyanpasu_config_dir: dir.path().join("app-config"),
            nyanpasu_data_dir: dir.path().join("app-data"),
            nyanpasu_app_dir: dir.path().join("app"),
        };
        assert!(native_store_for_host(&runtime, None).unwrap().is_none());
        std::fs::create_dir(&runtime.nyanpasu_data_dir).unwrap();
        let store = native_store_for_host(
            &runtime,
            Some(UnixOwner {
                uid: unsafe { libc::geteuid() },
                gid: unsafe { libc::getegid() },
            }),
        )
        .unwrap()
        .unwrap();
        assert_eq!(store.data_dir().as_std_path(), runtime.nyanpasu_data_dir);
        assert!(
            store
                .acquire(chimera_core_manager::CoreKind::Mihomo)
                .is_ok()
        );
    }
}
