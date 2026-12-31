//! Cross-epoch orchestration: manager-owned artifacts, start/stop/switch, and
//! atomic status publication.

mod apply;
mod dns_sync;
mod publish;
mod quarantine;
mod reconcile;
mod switching;

use std::sync::Arc;

use chimera_utils::process::AtomicStopStrategy;
use enumset::EnumSet;
use serde_yaml_ng::Mapping;
use tokio::sync::{broadcast, watch};

use crate::{
    Epoch, Feature, RuntimeFeature,
    capability::{ResolvedFeatures, VersionCache},
    config::{self, ConfigSnapshot, mihomo},
    dns::{DnsController, DnsOverrideRecord},
    error::Error,
    log::{LOG_CHANNEL_CAPACITY, LogFrame},
    log_sink::{self, SinkOptions},
    probe::ProbeHandle,
    runtime::{
        RuntimeBackend, RuntimeInstance, RuntimeLaunchRequest,
        process::{ProbePlan, ProcessRuntimeBackend},
    },
    runtime_store::{RuntimeConfigStore, RuntimeDirectoryLock, StagedRuntimeConfig},
    spec::{InstanceSpec, LocalIpcPolicy, ManagerOptions, ResolvedController},
    state::{
        ConfigRevision, CoreOwner, CoreState, CoreStatus, InstanceState, InstanceStatus, StopReason,
    },
};

use publish::instance_core_state;
use quarantine::{quarantine_error, reject_quarantine, sweep_orphans};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DegradeReason {
    NotRunning,
    UnsupportedKind,
    DnsListen,
    InboundConflict,
    PatchFailed,
    HttpController,
    NativeStoreShared,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchOutcome {
    Graceful,
    Hard {
        reason: DegradeReason,
    },
    DurabilityUncertain {
        outcome: Box<SwitchOutcome>,
        warning: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// Nothing was running; the desired runtime was started cold. Only
    /// [`CoreManager::reconcile`] produces this — the legacy `apply_config`
    /// path requires a running core.
    Started {
        revision: ConfigRevision,
    },
    Noop {
        revision: ConfigRevision,
    },
    Patched {
        revision: ConfigRevision,
    },
    Reloaded {
        revision: ConfigRevision,
    },
    Restarted {
        revision: ConfigRevision,
    },
    /// The process spec itself changed (a different core, binary, or launch
    /// option), so the old epoch was stopped and a new one started. Distinct
    /// from [`Self::Restarted`], which replaces the process inside one epoch.
    Switched {
        revision: ConfigRevision,
    },
    RolledBack {
        revision: ConfigRevision,
        failed_apply: String,
    },
    DurabilityUncertain {
        outcome: Box<ApplyOutcome>,
        warning: String,
    },
}

/// A cheap-to-clone handle; every clone shares the same orchestrator state.
#[derive(Clone)]
pub struct CoreManager {
    inner: Arc<Inner>,
}

pub struct CoreManagerBuilder {
    options: ManagerOptions,
    probes: ProbePlan,
    backend: Option<Arc<dyn RuntimeBackend>>,
    dns: Option<Arc<dyn DnsController>>,
    controller_access: Option<Arc<dyn crate::ControllerAccess>>,
    native_store: Option<Arc<dyn crate::native_store::NativeStore>>,
    stop_strategy: Option<Arc<AtomicStopStrategy>>,
}

struct Inner {
    options: ManagerOptions,
    backend: Arc<dyn RuntimeBackend>,
    dns: Option<Arc<dyn DnsController>>,
    config_commits: watch::Sender<Option<crate::EffectiveConfigSnapshot>>,
    controller_access: Option<Arc<dyn crate::ControllerAccess>>,
    native_store: Option<Arc<dyn crate::native_store::NativeStore>>,
    store: RuntimeConfigStore,
    ctrl: tokio::sync::Mutex<Ctrl>,
    status_tx: watch::Sender<CoreStatus>,
    /// Outlives every epoch, so callers can subscribe before the first start and
    /// keep receiving across restarts and core switches.
    log_tx: broadcast::Sender<Arc<LogFrame>>,
    version_cache: VersionCache,
    /// `Some` while the JSONL sink is running. `None` means the caller turned it
    /// off, and there is deliberately no path to report — nothing will ever
    /// appear there.
    log_dir: Option<camino::Utf8PathBuf>,
    /// Dropping the manager without calling `shutdown()` abandons at most the
    /// final batch. This is diagnostic data and best-effort by design;
    /// `shutdown()` is the graceful path.
    log_sink: tokio::sync::Mutex<Option<log_sink::SinkHandle>>,
    // Declared last so ordinary Inner destruction drops instances/tasks before
    // releasing directory ownership.
    _runtime_lock: RuntimeDirectoryLock,
}

struct Ctrl {
    epochs: EpochAllocator,
    current: Option<Active>,
    last_spec: Option<InstanceSpec>,
    quarantine: Vec<QuarantinedEpoch>,
    /// The persisted-and-live DNS override, when a controller is injected and
    /// an override is in place. Serialized by the control lock like the rest.
    dns_record: Option<DnsOverrideRecord>,
}

impl Ctrl {
    fn new(max_epoch: u64) -> Self {
        Self {
            epochs: EpochAllocator::seeded(max_epoch),
            current: None,
            last_spec: None,
            quarantine: Vec::new(),
            dns_record: None,
        }
    }
}

/// Hands out epoch numbers: monotone for the manager's lifetime and seeded
/// past every artifact found on disk, so a number is never reused within one
/// runtime directory. It lives under the control lock because every allocation
/// happens inside a control transaction, which is also why it is not atomic.
/// Never returns 0, which is reserved for "no epoch"; exhausting 2^64 epochs in
/// one directory is an invariant violation, not a wrap.
struct EpochAllocator {
    last: u64,
}

impl EpochAllocator {
    fn seeded(max_seen: u64) -> Self {
        Self { last: max_seen }
    }

    fn next(&mut self) -> Epoch {
        self.last = self.last.checked_add(1).expect("epoch space exhausted");
        Epoch::new(self.last).expect("a checked increment cannot produce zero")
    }
}

#[derive(Debug, Clone)]
struct QuarantinedEpoch {
    epoch: Epoch,
    reason: String,
    death_proven: bool,
}

/// Everything the manager knows about one epoch besides the live process.
/// Built once by a prepare step, carried whole into [`Active`], and reused
/// verbatim to relaunch the same epoch on rollback. Deliberately not `Clone`:
/// every consumer moves or borrows it; a clone would be two sources of truth
/// for one epoch.
struct EpochPlan {
    source_spec: InstanceSpec,
    effective_spec: InstanceSpec,
    controller: ResolvedController,
    revision: ConfigRevision,
    capabilities: EnumSet<Feature>,
    runtime_features: EnumSet<RuntimeFeature>,
    source_document: Mapping,
    effective_document: Arc<Mapping>,
}

impl EpochPlan {
    fn effective_config_snapshot(&self, instance_id: uuid::Uuid) -> crate::EffectiveConfigSnapshot {
        crate::EffectiveConfigSnapshot {
            instance_id,
            revision: self.revision.clone(),
            config: Arc::clone(&self.effective_document),
        }
    }

    fn classification_view(&self) -> mihomo::ConfigClassificationView<'_> {
        mihomo::ConfigClassificationView {
            source: &self.source_document,
            effective: &self.effective_document,
            spec: &self.source_spec,
        }
    }
}

struct Active {
    instance: Box<dyn RuntimeInstance>,
    forwarder: tokio::task::JoinHandle<()>,
    plan: EpochPlan,
}

/// A stop that could not be proven, carrying the epoch it belongs to. What to
/// do about it — discard a half-built candidate first, wrap the error, publish,
/// latch quarantine — differs per transaction and stays with the caller, in the
/// order that caller already has.
struct RetireFailure {
    epoch: Epoch,
    error: Error,
}

struct PreparedGraceful {
    plan: EpochPlan,
    full_staged: StagedRuntimeConfig,
    restoration: Option<(Box<clash_api::ConfigPatch>, mihomo::RuntimeProjection)>,
}

struct PreparedApply {
    plan: EpochPlan,
    staged: StagedRuntimeConfig,
}

impl CoreManagerBuilder {
    pub fn readiness_probe(mut self, probe: ProbeHandle) -> Self {
        self.probes.readiness = Some(probe);
        self
    }

    pub fn liveness_probe(mut self, probe: ProbeHandle) -> Self {
        self.probes.liveness = Some(probe);
        self.probes.liveness_with_readiness = false;
        self
    }

    pub fn liveness_with_readiness_probe(mut self) -> Self {
        self.probes.liveness = None;
        self.probes.liveness_with_readiness = true;
        self
    }

    /// Replaces the default process backend. The probe methods on this builder
    /// configure the default backend only; a custom backend owns its own
    /// probing.
    pub fn runtime_backend(mut self, backend: Arc<dyn RuntimeBackend>) -> Self {
        self.backend = Some(backend);
        self
    }

    /// Injects the host DNS override component (amendment A5 ③). Without one
    /// the manager has zero DNS behavior.
    pub fn dns_controller(mut self, dns: Arc<dyn DnsController>) -> Self {
        self.dns = Some(dns);
        self
    }

    pub fn controller_access(mut self, access: Arc<dyn crate::ControllerAccess>) -> Self {
        self.controller_access = Some(access);
        self
    }

    pub fn native_store(mut self, store: Arc<dyn crate::native_store::NativeStore>) -> Self {
        self.native_store = Some(store);
        self
    }

    /// Shares the host's stop strategy with all default process supervisors.
    pub fn stop_strategy(mut self, strategy: Arc<AtomicStopStrategy>) -> Self {
        self.stop_strategy = Some(strategy);
        self
    }

    pub async fn build(self) -> Result<CoreManager, Error> {
        CoreManager::build_configured(self).await
    }
}

impl CoreManager {
    pub fn builder(options: ManagerOptions) -> CoreManagerBuilder {
        CoreManagerBuilder {
            options,
            probes: ProbePlan::default(),
            backend: None,
            dns: None,
            controller_access: None,
            native_store: None,
            stop_strategy: None,
        }
    }

    pub async fn new(options: ManagerOptions) -> Result<Self, Error> {
        Self::builder(options).build().await
    }

    async fn build_configured(builder: CoreManagerBuilder) -> Result<Self, Error> {
        let CoreManagerBuilder {
            options,
            mut probes,
            backend,
            dns,
            controller_access,
            native_store,
            stop_strategy,
        } = builder;
        let runtime_dir = options
            .runtime_dir
            .clone()
            .ok_or_else(|| Error::InvalidManagerOptions("runtime_dir is required".into()))?;
        let store = RuntimeConfigStore::new(runtime_dir).await?;
        let runtime_lock = store.acquire_ownership().await?;

        // Validated under every policy: a template that cannot produce an
        // endpoint is a configuration error whether or not this core ends up
        // selecting local IPC, and construction is the caller's last chance to
        // fix it.
        config::validate_managed_endpoint(
            options.controller_dir.as_deref().unwrap_or(store.dir()),
            options.controller_template.as_deref(),
        )?;
        for (name, timeout) in [
            ("control_timeout", options.control_timeout),
            ("reconcile_timeout", options.reconcile_timeout),
            ("stop_timeout", options.stop_timeout),
            ("dns_timeout", options.dns_timeout),
        ] {
            if timeout.is_zero() {
                return Err(Error::InvalidManagerOptions(format!(
                    "{name} must be greater than zero"
                )));
            }
        }
        // Validated whether or not the sink is enabled, for the same reason the
        // controller template above is validated under every policy:
        // construction is the caller's last chance to hear about it.
        if options.log_max_bytes == 0 {
            return Err(Error::InvalidManagerOptions(
                "log_max_bytes must be greater than zero".into(),
            ));
        }
        if options.log_max_files == 0 {
            return Err(Error::InvalidManagerOptions(
                "log_max_files must be greater than zero".into(),
            ));
        }
        let (max_epoch, quarantine) = sweep_orphans(&store, &options).await?;
        let mut ctrl = Ctrl::new(max_epoch);
        ctrl.quarantine = quarantine;
        let startup_quarantine = quarantine_error(&ctrl);
        dns_sync::reconcile_orphan_record(&store, dns.as_deref(), options.dns_timeout).await;
        let (status_tx, _) = watch::channel(CoreStatus::initial());
        let (log_tx, _) = broadcast::channel(LOG_CHANNEL_CAPACITY);
        // Subscribed here rather than inside the task, and before any instance
        // can exist, so the sink cannot miss the start-up burst.
        let (log_dir, log_sink) = if options.log_sink_enabled {
            let prepared = async {
                let dir = log_sink::prepare_dir(store.dir()).await?;
                let handle = log_sink::spawn(
                    dir.clone(),
                    SinkOptions {
                        max_bytes: options.log_max_bytes,
                        max_files: options.log_max_files,
                    },
                    log_tx.subscribe(),
                    options.cancel_token.child_token(),
                )
                .await?;
                Ok::<_, Error>((Some(dir), Some(handle)))
            }
            .await;
            match prepared {
                Ok(sink) => sink,
                Err(error) => {
                    let path = match &error {
                        Error::UnsafeRuntimeArtifact(path) => path,
                        Error::LogSinkIo { path, source }
                            if matches!(
                                source.kind(),
                                std::io::ErrorKind::IsADirectory
                                    | std::io::ErrorKind::NotADirectory
                            ) =>
                        {
                            path
                        }
                        _ => return Err(error),
                    };
                    tracing::warn!(
                        %path,
                        %error,
                        action = "disabled disk logging; memory log broadcast remains available",
                        "invalid core log filesystem node"
                    );
                    (None, None)
                }
            }
        } else {
            (None, None)
        };
        probes.controller_access = controller_access.clone();
        let backend = backend.unwrap_or_else(|| {
            Arc::new(ProcessRuntimeBackend::new(
                probes,
                options.cancel_token.clone(),
                native_store.clone(),
                options.windows_shutdown_helper.clone(),
                stop_strategy,
            ))
        });
        let manager = Self {
            inner: Arc::new(Inner {
                options,
                backend,
                dns,
                config_commits: watch::Sender::new(None),
                controller_access,
                native_store,
                store,
                ctrl: tokio::sync::Mutex::new(ctrl),
                status_tx,
                log_tx,
                version_cache: VersionCache::default(),
                log_dir,
                log_sink: tokio::sync::Mutex::new(log_sink),
                _runtime_lock: runtime_lock,
            }),
        };
        if let Some(error) = startup_quarantine {
            manager.publish_terminal_error(&error);
        }
        Ok(manager)
    }

    pub fn subscribe(&self) -> watch::Receiver<CoreStatus> {
        self.inner.status_tx.subscribe()
    }

    pub fn subscribe_logs(&self) -> broadcast::Receiver<Arc<LogFrame>> {
        self.inner.log_tx.subscribe()
    }

    /// Where the JSONL core-log archive is written, or `None` when the sink is
    /// disabled. Constant for the manager's lifetime, which is why it is an
    /// accessor and not a field on the status snapshot: putting it there would
    /// republish an unchanging string on every transition.
    pub fn log_dir(&self) -> Option<&camino::Utf8Path> {
        self.inner.log_dir.as_deref()
    }

    /// Read credentials from the applied plan, never from a desired config.
    pub async fn api_connection(&self) -> Option<crate::ApiConnection> {
        let ctrl = self.inner.ctrl.lock().await;
        let active = ctrl.current.as_ref()?;
        let snapshot = active.instance.state().borrow().clone();
        if !matches!(snapshot.state, crate::InstanceState::Running { .. }) {
            return None;
        }
        Some(crate::ApiConnection {
            instance_id: snapshot.instance_id?,
            controller: active.plan.controller.clone(),
        })
    }

    pub fn status(&self) -> CoreStatus {
        self.inner.status_tx.borrow().clone()
    }

    /// Test-only fault hook for the installed-but-parent-sync-failed branch.
    #[cfg(feature = "test-hooks")]
    #[doc(hidden)]
    pub fn inject_runtime_parent_sync_failure_once_for_test(&self) {
        self.inner.store.inject_replace_parent_sync_failure_once();
    }

    pub async fn start(&self, spec: InstanceSpec) -> Result<(), Error> {
        let mut ctrl = self.inner.ctrl.lock().await;
        reject_quarantine(&ctrl)?;
        let running = ctrl
            .current
            .as_ref()
            .is_some_and(|active| !active.instance.state().borrow().state.is_terminal());
        if running {
            return Err(Error::AlreadyRunning);
        }
        self.discard_stale(&mut ctrl).await?;
        let result = self.start_locked(&mut ctrl, spec).await;
        self.finish_dns_converge(&mut ctrl, result).await
    }

    async fn start_locked(&self, ctrl: &mut Ctrl, spec: InstanceSpec) -> Result<(), Error> {
        let epoch = ctrl.epochs.next();
        let snapshot = match ConfigSnapshot::load(&spec.config_path).await {
            Ok(snapshot) => snapshot,
            Err(error) => {
                self.publish_terminal_error(&error);
                return Err(error);
            }
        };
        let prepared = match self.prepare_launch(&spec, epoch, &snapshot).await {
            Ok(prepared) => prepared,
            Err(error) => {
                let _ = self.cleanup_epoch(epoch).await;
                self.publish_terminal_error(&error);
                return Err(error);
            }
        };
        self.start_prepared(ctrl, prepared).await
    }

    async fn start_prepared(&self, ctrl: &mut Ctrl, plan: EpochPlan) -> Result<(), Error> {
        let epoch = plan.revision.epoch;
        self.inner
            .publish(CoreState::Starting { epoch }, Some(&plan));
        let instance = match self.spawn_instance(&plan).await {
            Ok(instance) => instance,
            Err(error) => {
                let _ = self.cleanup_epoch(epoch).await;
                self.publish_terminal_error(&error);
                return Err(error);
            }
        };

        if let Err(readiness_error) = instance.wait_ready().await {
            match instance
                .stop_and_confirm_dead(self.inner.options.stop_timeout)
                .await
            {
                Ok(()) => {
                    let _ = self.cleanup_epoch(epoch).await;
                    self.publish_terminal_error(&readiness_error);
                    return Err(readiness_error);
                }
                Err(stop_error) => {
                    let error = Error::StopUnconfirmed(format!(
                        "{readiness_error}; failed to stop rejected initial instance: {stop_error}"
                    ));
                    return Err(self.latch_quarantine(ctrl, epoch, error));
                }
            }
        }

        let pid = instance.pid().unwrap_or_default();
        self.inner
            .publish_instance(instance.as_ref(), CoreState::Running { epoch, pid }, &plan);
        self.install(ctrl, instance, plan);
        Ok(())
    }

    /// Stops the active instance even while another epoch is quarantined.
    ///
    /// This intentionally bypasses the quarantine gate so callers can reduce
    /// the number of possibly live processes; it does not clear quarantine.
    pub async fn stop(&self) -> Result<(), Error> {
        let mut ctrl = self.inner.ctrl.lock().await;
        self.stop_locked(&mut ctrl).await
    }

    /// Stop the observed process only if both its process identity and applied
    /// revision are still current. The manager lock serializes manager
    /// commands; the instance supervisor closes the separate auto-respawn
    /// window while DNS is restored and restarts are cancelled.
    pub async fn stop_if_owner(&self, expected: CoreOwner) -> Result<(), Error> {
        let mut ctrl = self.inner.ctrl.lock().await;
        let Some(active) = ctrl.current.take() else {
            return Ok(());
        };
        let snapshot = active.instance.state().borrow().clone();
        let actual = snapshot.instance_id.map(|instance_id| CoreOwner {
            instance_id,
            revision: active.plan.revision.id(),
        });
        let InstanceState::Running { pid } = snapshot.state else {
            ctrl.current = Some(active);
            return Err(Error::OwnerConflict { expected, actual });
        };
        if actual.as_ref() != Some(&expected) {
            ctrl.current = Some(active);
            return Err(Error::OwnerConflict { expected, actual });
        }
        let before_cancel = Box::pin(async {
            self.dns_restore(&mut ctrl).await;
            Ok(())
        });
        match active
            .instance
            .cancel_if_owner(expected.instance_id, pid, before_cancel)
            .await
        {
            Ok(true) => self.stop_active_locked(&mut ctrl, active).await,
            Ok(false) => Err({
                let error = Error::OwnerConflict {
                    expected,
                    // The supervisor no longer identifies the observed
                    // process, and its latest UUID may not have reached the
                    // status watch yet.
                    actual: None,
                };
                ctrl.current = Some(active);
                error
            }),
            Err(error) => {
                ctrl.current = Some(active);
                Err(error)
            }
        }
    }

    async fn stop_locked(&self, ctrl: &mut Ctrl) -> Result<(), Error> {
        // Restore at the head of the stop transaction: resolution must never
        // point at a core that is being torn down.
        self.dns_restore(ctrl).await;
        let Some(active) = ctrl.current.take() else {
            return Err(Error::NotStarted);
        };
        self.stop_active_locked(ctrl, active).await
    }

    async fn stop_active_locked(&self, ctrl: &mut Ctrl, active: Active) -> Result<(), Error> {
        let Active {
            instance,
            forwarder,
            plan,
        } = active;
        let captured_status = instance.state().borrow().clone();
        abort_and_await(forwarder).await;
        if captured_status.state.is_terminal() {
            let epoch = instance.epoch();
            self.inner.publish(
                instance_core_state(epoch, &captured_status.state),
                Some(&plan),
            );
            if let Err(error) = instance
                .stop_and_confirm_dead(self.inner.options.stop_timeout)
                .await
            {
                if matches!(error, Error::StopUnconfirmed(_)) {
                    return Err(self.latch_quarantine(ctrl, epoch, error));
                }
                return Err(error);
            }
            if let Err(error) = self.cleanup_epoch(epoch).await {
                self.publish_terminal_error(&error);
                return Err(error);
            }
            return Err(Error::NotStarted);
        }
        let epoch = instance.epoch();
        self.inner
            .publish(CoreState::Stopping { epoch }, Some(&plan));
        if let Err(error) = instance
            .stop_and_confirm_dead(self.inner.options.stop_timeout)
            .await
        {
            if matches!(error, Error::StopUnconfirmed(_)) {
                return Err(self.latch_quarantine(ctrl, epoch, error));
            }
            self.publish_terminal_error(&error);
            return Err(error);
        }
        if let Err(error) = self.cleanup_epoch(epoch).await {
            self.publish_terminal_error(&error);
            return Err(error);
        }
        self.inner.publish(
            CoreState::Stopped {
                reason: Some(StopReason::User),
            },
            None,
        );
        Ok(())
    }

    /// Reads identity and the full committed document under one transaction lock.
    pub async fn effective_config(&self) -> Option<crate::EffectiveConfigSnapshot> {
        let ctrl = self.inner.ctrl.lock().await;
        let active = ctrl.current.as_ref()?;
        let instance = active.instance.state().borrow().clone();
        if !matches!(instance.state, crate::InstanceState::Running { .. }) {
            return None;
        }
        Some(active.plan.effective_config_snapshot(instance.instance_id?))
    }

    pub async fn check_config(&self, spec: &InstanceSpec) -> Result<(), Error> {
        self.inner.backend.check_config(spec).await
    }

    fn controller_dir(&self) -> &camino::Utf8Path {
        self.inner
            .options
            .controller_dir
            .as_deref()
            .unwrap_or(self.inner.store.dir())
    }

    async fn cleanup_epoch(&self, epoch: Epoch) -> Result<(), Error> {
        quarantine::cleanup_controller(&self.inner.options, epoch).await?;
        self.inner.store.cleanup_epoch(epoch).await?;
        Ok(())
    }

    /// Latest committed full configuration, retained after stop. Intermediate
    /// commits may coalesce. Consumers run outside manager transactions and must
    /// use `effective_config()` to resynchronize current running state.
    pub fn subscribe_config_commits(&self) -> crate::ConfigCommitSubscription {
        crate::ConfigCommitSubscription {
            receiver: self.inner.config_commits.subscribe(),
        }
    }

    pub(crate) fn default_local_ipc_settings(&self) -> crate::LocalIpcSettings {
        crate::LocalIpcSettings {
            policy: self.inner.options.local_ipc_policy,
            keep_http_controller: false,
        }
    }

    fn local_ipc_settings(&self, spec: &InstanceSpec) -> crate::LocalIpcSettings {
        spec.options
            .local_ipc
            .unwrap_or_else(|| self.default_local_ipc_settings())
    }

    async fn resolve_features(&self, spec: &InstanceSpec) -> Result<ResolvedFeatures, Error> {
        let policy = self.local_ipc_settings(spec).policy;
        let available = self
            .inner
            .controller_access
            .as_ref()
            .is_none_or(|access| access.supports_local_ipc());
        if !available && policy == LocalIpcPolicy::Force {
            return Err(Error::InvalidManagerOptions(
                "the host cannot authorize local IPC".into(),
            ));
        }
        crate::capability::resolve_features(
            &self.inner.version_cache,
            &spec.core,
            if available {
                policy
            } else {
                LocalIpcPolicy::Disable
            },
        )
        .await
    }

    fn warn_http_fallback(
        &self,
        spec: &InstanceSpec,
        resolved_version: Option<&str>,
        rewrote_controller: bool,
    ) {
        let core = &spec.core;
        if self.local_ipc_settings(spec).policy == LocalIpcPolicy::Prefer && !rewrote_controller {
            tracing::warn!(
                kind = %core.kind,
                version = resolved_version.or(core.version.as_deref()).unwrap_or("unknown"),
                "local IPC is unavailable for this core or host; falling back to the configured HTTP controller"
            );
        }
    }

    /// Stops the active instance even while another epoch is quarantined.
    ///
    /// Like [`Self::stop`], shutdown intentionally bypasses the quarantine
    /// gate and never treats an unrelated uncertain epoch as recovered.
    pub async fn shutdown(&self) -> Result<(), Error> {
        // Held through sink finalization so no control-plane operation can interleave
        // between core stop and archive teardown.
        let mut ctrl = self.inner.ctrl.lock().await;
        // Same head restore as `stop`.
        self.dns_restore(&mut ctrl).await;
        let result: Result<(), Error> = async {
            if let Some(active) = ctrl.current.take() {
                let Active {
                    instance,
                    forwarder,
                    plan,
                } = active;
                abort_and_await(forwarder).await;
                let epoch = instance.epoch();
                self.inner
                    .publish(CoreState::Stopping { epoch }, Some(&plan));
                if let Err(error) = instance
                    .stop_and_confirm_dead(self.inner.options.stop_timeout)
                    .await
                {
                    if matches!(error, Error::StopUnconfirmed(_)) {
                        return Err(self.latch_quarantine(&mut ctrl, epoch, error));
                    }
                    self.publish_terminal_error(&error);
                    return Err(error);
                }
                if let Err(error) = self.cleanup_epoch(epoch).await {
                    self.publish_terminal_error(&error);
                    return Err(error);
                }
                self.inner.publish(
                    CoreState::Stopped {
                        reason: Some(StopReason::User),
                    },
                    None,
                );
            }
            Ok(())
        }
        .await;
        let log_sink = self.inner.log_sink.lock().await.take();
        if let Some(log_sink) = log_sink {
            log_sink.shutdown().await;
        }
        result
    }

    async fn spawn_instance(&self, plan: &EpochPlan) -> Result<Box<dyn RuntimeInstance>, Error> {
        self.inner
            .backend
            .launch(RuntimeLaunchRequest {
                capabilities: plan.capabilities,
                effective_spec: plan.effective_spec.clone(),
                epoch: plan.revision.epoch,
                controller: plan.controller.clone(),
                log_tx: self.inner.log_tx.clone(),
            })
            .await
    }

    /// The one place an epoch enters the slot: forwarder, retained spec,
    /// current. Publishes nothing. Every caller keeps its own `Running`
    /// publication where it is today — before this call in `start` and the
    /// graceful switch, after it in the apply compensations. The forwarder
    /// publishes without the control lock, so which frame reaches the watch
    /// first is observable downstream and is not this function's to decide.
    fn install<'c>(
        &self,
        ctrl: &'c mut Ctrl,
        instance: Box<dyn RuntimeInstance>,
        plan: EpochPlan,
    ) -> &'c mut Active {
        let forwarder = spawn_forwarder(&self.inner, instance.state(), plan.revision.epoch);
        ctrl.last_spec = Some(plan.source_spec.clone());
        ctrl.current.insert(Active {
            instance,
            forwarder,
            plan,
        })
    }

    /// The mechanics every stop shares: take the epoch out of the slot, silence
    /// its forwarder, prove the process dead. Publishes nothing and latches no
    /// quarantine — an unproven stop comes back as [`RetireFailure`] for the
    /// caller to place in its own sequence.
    async fn retire_current(&self, ctrl: &mut Ctrl) -> Result<Option<EpochPlan>, RetireFailure> {
        let Some(Active {
            instance,
            forwarder,
            plan,
        }) = ctrl.current.take()
        else {
            return Ok(None);
        };
        abort_and_await(forwarder).await;
        let epoch = plan.revision.epoch;
        instance
            .stop_and_confirm_dead(self.inner.options.stop_timeout)
            .await
            .map_err(|error| RetireFailure { epoch, error })?;
        Ok(Some(plan))
    }

    /// Stale-epoch hygiene shared by start, switch and reconcile: a terminal
    /// epoch still sitting in the slot is retired and its artifacts removed
    /// before the slot is reused.
    async fn discard_stale(&self, ctrl: &mut Ctrl) -> Result<(), Error> {
        match self.retire_current(ctrl).await {
            Ok(None) => Ok(()),
            Ok(Some(plan)) => self.cleanup_epoch(plan.revision.epoch).await,
            Err(RetireFailure { epoch, error }) => {
                Err(if matches!(error, Error::StopUnconfirmed(_)) {
                    self.latch_quarantine(ctrl, epoch, error)
                } else {
                    error
                })
            }
        }
    }
}

async fn abort_and_await(mut forwarder: tokio::task::JoinHandle<()>) {
    forwarder.abort();
    let _ = (&mut forwarder).await;
}

fn spawn_forwarder(
    inner: &Arc<Inner>,
    mut state_rx: watch::Receiver<InstanceStatus>,
    epoch: Epoch,
) -> tokio::task::JoinHandle<()> {
    let inner = Arc::downgrade(inner);
    tokio::spawn(async move {
        while state_rx.changed().await.is_ok() {
            let status = state_rx.borrow_and_update().clone();
            let terminal = status.state.is_terminal();
            let Some(inner) = inner.upgrade() else {
                break;
            };
            inner.publish_epoch_status(epoch, status);
            if terminal {
                break;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use super::{Active, CoreManager, EpochAllocator, EpochPlan};
    use crate::{
        Feature, RuntimeFeature,
        epoch::epoch,
        kind::CoreKind,
        probe::{ProbePhase, ProbeResult},
        runtime::{BoxFuture, RuntimeInstance},
        spec::{CoreSpec, InstanceOptions, InstanceSpec, ManagerOptions, ResolvedController},
        state::{ConfigRevision, CoreOwner, InstanceState, InstanceStatus},
    };
    use camino::Utf8PathBuf;
    use enumset::EnumSet;
    use serde_yaml_ng::Mapping;
    use tokio::sync::watch;

    pub(super) struct FenceRuntimeInstance {
        pub(super) epoch: crate::Epoch,
        pub(super) spec: InstanceSpec,
        pub(super) controller: ResolvedController,
        pub(super) state: watch::Receiver<InstanceStatus>,
        pub(super) state_tx: watch::Sender<InstanceStatus>,
        pub(super) stop_calls: Arc<AtomicUsize>,
        pub(super) replacement_during_before_cancel: Option<(uuid::Uuid, u32)>,
    }

    impl RuntimeInstance for FenceRuntimeInstance {
        fn epoch(&self) -> crate::Epoch {
            self.epoch
        }

        fn spec(&self) -> &InstanceSpec {
            &self.spec
        }

        fn controller(&self) -> &ResolvedController {
            &self.controller
        }

        fn pid(&self) -> Option<u32> {
            Some(7)
        }

        fn state(&self) -> watch::Receiver<InstanceStatus> {
            self.state.clone()
        }

        fn wait_ready<'a>(&'a self) -> BoxFuture<'a, Result<(), crate::Error>> {
            Box::pin(async { Ok(()) })
        }

        fn probe_now<'a>(&'a self, _phase: ProbePhase) -> BoxFuture<'a, ProbeResult> {
            Box::pin(async { ProbeResult::Healthy })
        }

        fn cancel_if_owner<'a>(
            &'a self,
            instance_id: uuid::Uuid,
            pid: u32,
            before_cancel: BoxFuture<'a, Result<(), crate::Error>>,
        ) -> BoxFuture<'a, Result<bool, crate::Error>> {
            let state = self.state.clone();
            let state_tx = self.state_tx.clone();
            let replacement = self.replacement_during_before_cancel;
            Box::pin(async move {
                let matches = |status: &InstanceStatus| {
                    status.instance_id == Some(instance_id)
                        && matches!(status.state, InstanceState::Running { pid: current } if current == pid)
                };
                if !matches(&state.borrow()) {
                    return Ok(false);
                }
                before_cancel.await?;
                if let Some((replacement_id, replacement_pid)) = replacement {
                    state_tx.send_modify(|status| {
                        status.instance_id = Some(replacement_id);
                        status.state = InstanceState::Running {
                            pid: replacement_pid,
                        };
                    });
                }
                Ok(matches(&state.borrow()))
            })
        }

        fn stop_and_confirm_dead(
            self: Box<Self>,
            _timeout: Duration,
        ) -> BoxFuture<'static, Result<(), crate::Error>> {
            self.stop_calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(()) })
        }
    }

    #[test]
    fn epochs_are_monotone_past_the_seed_and_never_zero() {
        let mut fresh = EpochAllocator::seeded(0);
        assert_eq!(fresh.next(), epoch(1));
        let mut seeded = EpochAllocator::seeded(7);
        assert_eq!((seeded.next(), seeded.next()), (epoch(8), epoch(9)));
    }

    #[test]
    #[should_panic(expected = "epoch space exhausted")]
    fn epoch_exhaustion_is_an_invariant_violation_not_a_wrap() {
        EpochAllocator::seeded(u64::MAX).next();
    }

    #[tokio::test]
    async fn startup_sweeps_a_record_whose_pid_was_reused() {
        let temp = tempfile::tempdir().unwrap();
        let runtime_dir = Utf8PathBuf::from_path_buf(temp.path().join("runtime")).unwrap();
        std::fs::create_dir_all(&runtime_dir).unwrap();
        let runtime_config = runtime_dir.join("config-8.yaml");
        std::fs::write(&runtime_config, "stale: true\n").unwrap();
        let hex =
            |text: &str| -> String { text.bytes().map(|byte| format!("{byte:02x}")).collect() };
        let pid_path = runtime_dir.join("core-8.pid");
        std::fs::write(
            &pid_path,
            format!(
                "version=2\npid={}\nepoch=8\nexecutable={}\nstart-token=1\nruntime-config={}\n",
                std::process::id(),
                hex("mihomo"),
                hex(runtime_config.as_str()),
            ),
        )
        .unwrap();

        let manager = CoreManager::new(ManagerOptions {
            runtime_dir: Some(runtime_dir),
            ..ManagerOptions::default()
        })
        .await
        .expect("a reused pid must not prevent manager startup");

        assert!(!pid_path.exists(), "the stale PID record should be swept");
        assert!(
            !runtime_config.exists(),
            "stale runtime configuration should be swept"
        );
        manager.shutdown().await.unwrap();
    }

    // Port the reference startup_recovery scenarios using actual files and
    // a disposable child. The uncertain record must never authorize a signal.
    #[tokio::test]
    async fn unusable_startup_pid_records_are_preserved_and_not_rediscovered() {
        for (epoch, bad) in [(7, "garbage"), (8, "version=999"), (0, "zero")] {
            let temp = tempfile::tempdir().unwrap();
            let runtime_dir = Utf8PathBuf::from_path_buf(temp.path().join("runtime")).unwrap();
            std::fs::create_dir_all(&runtime_dir).unwrap();
            let pid = runtime_dir.join(format!("core-{epoch}.pid"));
            let config = runtime_dir.join(format!("config-{epoch}.yaml"));
            let backup = runtime_dir.join(format!("config-{epoch}.yaml.backup-1"));
            std::fs::write(&pid, bad).unwrap();
            std::fs::write(&config, "stale").unwrap();
            std::fs::write(&backup, "old").unwrap();
            let options = ManagerOptions {
                runtime_dir: Some(runtime_dir.clone()),
                log_sink_enabled: false,
                ..Default::default()
            };
            let manager = CoreManager::new(options.clone()).await.unwrap();
            assert!(!pid.exists());
            assert!(!config.exists());
            assert!(!backup.exists());
            let records = std::fs::read_dir(&runtime_dir)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|p| {
                    p.file_name()
                        .unwrap()
                        .to_string_lossy()
                        .contains(".pid.corrupt-")
                })
                .collect::<Vec<_>>();
            assert_eq!(records.len(), 1);
            assert_eq!(std::fs::read_to_string(&records[0]).unwrap(), bad);
            assert!(
                manager
                    .inner
                    .store
                    .artifact_epochs()
                    .await
                    .unwrap()
                    .is_empty()
            );
            manager.shutdown().await.unwrap();
            drop(manager);
            let second = CoreManager::new(options).await.unwrap();
            assert_eq!(std::fs::read_to_string(&records[0]).unwrap(), bad);
            assert!(
                second
                    .inner
                    .store
                    .artifact_epochs()
                    .await
                    .unwrap()
                    .is_empty()
            );
            second.shutdown().await.unwrap();
        }
    }

    #[tokio::test]
    async fn startup_quarantine_is_observable_and_recovery_requires_identity_proof() {
        let temp = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(temp.path().to_path_buf()).unwrap();
        let runtime = root.join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        let config = runtime.join("config-7.yaml");
        let pid_path = runtime.join("core-7.pid");
        let backup = runtime.join("config-7.yaml.backup-1");
        // The reference process helper publishes a real record. Launch only a
        // disposable child, never a user core or a process selected by PID.
        let hex =
            |text: &str| -> String { text.bytes().map(|byte| format!("{byte:02x}")).collect() };
        #[cfg(unix)]
        let (program, args) = ("sleep", vec!["30"]);
        #[cfg(windows)]
        let (program, args) = (
            "cmd.exe",
            vec!["/D", "/S", "/C", "ping -n 30 127.0.0.1 >NUL"],
        );
        std::fs::write(&config, "stale").unwrap();
        let (child, _events) = chimera_utils::process::Command::new(program)
            .args(args)
            .epoch_pid_file(chimera_utils::process::EpochPidFile::new(
                chimera_utils::process::EpochPidFileSpec {
                    pid_path: pid_path.as_std_path(),
                    runtime_config: config.as_std_path(),
                    epoch: 7,
                },
            ))
            .spawn()
            .await
            .unwrap();
        let raw = std::fs::read_to_string(&pid_path).unwrap();
        let uncertain: String = raw
            .lines()
            .map(|line| {
                if line.starts_with("executable=") {
                    format!("executable={}\n", hex("unproven-core"))
                } else {
                    format!("{line}\n")
                }
            })
            .collect();
        std::fs::write(&pid_path, &uncertain).unwrap();
        std::fs::write(&backup, "retained artifact").unwrap();
        std::fs::write(runtime.join("config-8.yaml"), "stale").unwrap();
        let manager = CoreManager::new(ManagerOptions {
            runtime_dir: Some(runtime.clone()),
            log_sink_enabled: false,
            ..Default::default()
        })
        .await
        .unwrap();
        let first = manager.subscribe().borrow().clone();
        let crate::CoreState::Stopped {
            reason: Some(crate::StopReason::Error(reason)),
        } = first.state
        else {
            panic!("first status lacks quarantine reason");
        };
        let spec = InstanceSpec {
            core: CoreSpec {
                execution_guard: None,
                kind: CoreKind::Mihomo,
                binary_path: root.join("unused"),
                version: None,
                features: vec![],
            },
            config_path: root.join("unused.yaml"),
            working_dir: root.clone(),
            pid_file: None,
            options: InstanceOptions::default(),
        };
        let error = manager.reconcile(spec, None).await.unwrap_err();
        assert!(
            matches!(&error, crate::Error::ManagerQuarantined { epoch, .. } if epoch.get() == 7)
        );
        assert_eq!(reason, error.to_string());
        assert_eq!(std::fs::read_to_string(&pid_path).unwrap(), uncertain);
        assert!(config.exists() && backup.exists());
        assert!(!runtime.join("config-8.yaml").exists());
        assert!(chimera_utils::process::recorded_process_is_alive(&raw).unwrap());
        assert!(matches!(
            manager.recover_quarantine().await,
            Err(crate::Error::ManagerQuarantined { .. })
        ));
        assert!(pid_path.exists());
        child.kill().await.unwrap();
        child.wait().await.unwrap();
        // The process handle may remove its own record when it exits; keep
        // the exact recorded evidence so the reaper can prove the death.
        std::fs::write(&pid_path, &uncertain).unwrap();
        manager.recover_quarantine().await.unwrap();
        assert!(matches!(
            manager.status().state,
            crate::CoreState::Stopped { reason: None }
        ));
        assert!(!pid_path.exists());
        assert!(!config.exists() && !backup.exists());
        let mut ctrl = manager.inner.ctrl.lock().await;
        assert!(ctrl.quarantine.is_empty());
        assert!(ctrl.epochs.next().get() > 8);
        drop(ctrl);
        manager.shutdown().await.unwrap();
    }

    /// Initial state: the manager has one running instance/revision. Operation:
    /// try a stale process token, then the exact token. Observation: only the
    /// exact token reaches `stop_and_confirm_dead`; a regression that compares
    /// after releasing the manager lock could stop a replacement core.
    #[tokio::test]
    async fn stop_if_owner_leaves_a_replacement_running() {
        let temp = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(temp.path().to_path_buf()).unwrap();
        let manager = CoreManager::new(ManagerOptions {
            runtime_dir: Some(root.join("runtime")),
            log_sink_enabled: false,
            ..ManagerOptions::default()
        })
        .await
        .unwrap();
        let epoch = epoch(1);
        let instance_id = uuid::Uuid::new_v4();
        let revision = crate::RevisionId {
            epoch,
            generation: 1,
            effective_hash: "effective".into(),
        };
        let spec = InstanceSpec {
            core: CoreSpec {
                execution_guard: None,
                kind: CoreKind::Mihomo,
                binary_path: root.join("mihomo"),
                version: Some("test".into()),
                features: Vec::new(),
            },
            config_path: root.join("source.yaml"),
            working_dir: root.clone(),
            pid_file: None,
            options: InstanceOptions::default(),
        };
        let controller = ResolvedController {
            host: crate::Host::url("http://127.0.0.1:9090").unwrap(),
            secret: None,
        };
        let plan = EpochPlan {
            source_spec: spec.clone(),
            effective_spec: spec.clone(),
            controller: controller.clone(),
            revision: ConfigRevision {
                epoch,
                generation: 1,
                source_hash: "source".into(),
                effective_hash: "effective".into(),
                runtime_path: root.join("runtime/config-1.yaml"),
            },
            capabilities: EnumSet::<Feature>::new(),
            runtime_features: EnumSet::<RuntimeFeature>::new(),
            source_document: Mapping::new(),
            effective_document: Arc::new(Mapping::new()),
        };
        let (state_tx, state) = watch::channel(InstanceStatus {
            instance_id: Some(instance_id),
            state: InstanceState::Running { pid: 7 },
            health: None,
        });
        let stop_calls = Arc::new(AtomicUsize::new(0));
        let runtime = FenceRuntimeInstance {
            epoch,
            spec,
            controller,
            state,
            state_tx,
            stop_calls: stop_calls.clone(),
            replacement_during_before_cancel: None,
        };
        let forwarder = tokio::spawn(std::future::pending::<()>());
        manager.inner.ctrl.lock().await.current = Some(Active {
            instance: Box::new(runtime),
            forwarder,
            plan,
        });

        let stale = CoreOwner {
            instance_id: uuid::Uuid::new_v4(),
            revision: revision.clone(),
        };
        let error = manager
            .stop_if_owner(stale)
            .await
            .expect_err("a different instance must fail the owner fence");
        assert!(matches!(error, crate::Error::OwnerConflict { .. }));
        assert!(manager.inner.ctrl.lock().await.current.is_some());
        assert_eq!(stop_calls.load(Ordering::SeqCst), 0);

        let stale_revision = CoreOwner {
            instance_id,
            revision: crate::RevisionId {
                generation: 2,
                ..revision.clone()
            },
        };
        let error = manager
            .stop_if_owner(stale_revision)
            .await
            .expect_err("the same process with another revision must fail the owner fence");
        assert!(matches!(error, crate::Error::OwnerConflict { .. }));
        assert!(manager.inner.ctrl.lock().await.current.is_some());
        assert_eq!(stop_calls.load(Ordering::SeqCst), 0);

        manager
            .stop_if_owner(CoreOwner {
                instance_id,
                revision,
            })
            .await
            .unwrap();
        assert!(manager.inner.ctrl.lock().await.current.is_none());
        assert_eq!(stop_calls.load(Ordering::SeqCst), 1);
        manager.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn stop_if_owner_does_not_stop_a_respawn_during_pre_stop_work() {
        let temp = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(temp.path().to_path_buf()).unwrap();
        let manager = CoreManager::new(ManagerOptions {
            runtime_dir: Some(root.join("runtime")),
            log_sink_enabled: false,
            ..ManagerOptions::default()
        })
        .await
        .unwrap();
        let epoch = epoch(1);
        let instance_id = uuid::Uuid::new_v4();
        let revision = crate::RevisionId {
            epoch,
            generation: 1,
            effective_hash: "effective".into(),
        };
        let spec = InstanceSpec {
            core: CoreSpec {
                execution_guard: None,
                kind: CoreKind::Mihomo,
                binary_path: root.join("mihomo"),
                version: Some("test".into()),
                features: Vec::new(),
            },
            config_path: root.join("source.yaml"),
            working_dir: root.clone(),
            pid_file: None,
            options: InstanceOptions::default(),
        };
        let controller = ResolvedController {
            host: crate::Host::url("http://127.0.0.1:9090").unwrap(),
            secret: None,
        };
        let plan = EpochPlan {
            source_spec: spec.clone(),
            effective_spec: spec.clone(),
            controller: controller.clone(),
            revision: ConfigRevision {
                epoch,
                generation: 1,
                source_hash: "source".into(),
                effective_hash: "effective".into(),
                runtime_path: root.join("runtime/config-1.yaml"),
            },
            capabilities: EnumSet::<Feature>::new(),
            runtime_features: EnumSet::<RuntimeFeature>::new(),
            source_document: Mapping::new(),
            effective_document: Arc::new(Mapping::new()),
        };
        let (state_tx, state) = watch::channel(InstanceStatus {
            instance_id: Some(instance_id),
            state: InstanceState::Running { pid: 7 },
            health: None,
        });
        let replacement_id = uuid::Uuid::new_v4();
        let stop_calls = Arc::new(AtomicUsize::new(0));
        let runtime = FenceRuntimeInstance {
            epoch,
            spec,
            controller,
            state,
            state_tx,
            stop_calls: stop_calls.clone(),
            replacement_during_before_cancel: Some((replacement_id, 8)),
        };
        let forwarder = tokio::spawn(std::future::pending::<()>());
        manager.inner.ctrl.lock().await.current = Some(Active {
            instance: Box::new(runtime),
            forwarder,
            plan,
        });

        let error = manager
            .stop_if_owner(CoreOwner {
                instance_id,
                revision,
            })
            .await
            .expect_err("a respawned owner must not be stopped using the prior token");
        assert!(matches!(error, crate::Error::OwnerConflict { .. }));
        let status = {
            let ctrl = manager.inner.ctrl.lock().await;
            ctrl.current
                .as_ref()
                .unwrap()
                .instance
                .state()
                .borrow()
                .clone()
        };
        assert_eq!(status.instance_id, Some(replacement_id));
        assert_eq!(status.state, InstanceState::Running { pid: 8 });
        assert_eq!(stop_calls.load(Ordering::SeqCst), 0);
        manager.shutdown().await.unwrap();
    }

    #[test]
    fn effective_config_snapshots_share_the_committed_document() {
        let spec = InstanceSpec {
            core: CoreSpec {
                execution_guard: None,
                kind: CoreKind::Mihomo,
                binary_path: Utf8PathBuf::new(),
                version: None,
                features: Vec::new(),
            },
            config_path: Utf8PathBuf::new(),
            working_dir: Utf8PathBuf::new(),
            pid_file: None,
            options: InstanceOptions::default(),
        };
        let plan = EpochPlan {
            source_spec: spec.clone(),
            effective_spec: spec,
            controller: ResolvedController {
                host: crate::Host::url("http://127.0.0.1:9090").unwrap(),
                secret: None,
            },
            revision: ConfigRevision {
                epoch: epoch(1),
                generation: 1,
                source_hash: "source".into(),
                effective_hash: "effective".into(),
                runtime_path: Utf8PathBuf::new(),
            },
            capabilities: EnumSet::<Feature>::new(),
            runtime_features: EnumSet::<RuntimeFeature>::new(),
            source_document: Mapping::new(),
            effective_document: Arc::new(Mapping::new()),
        };

        let queried = plan.effective_config_snapshot(uuid::Uuid::nil());
        let published = plan.effective_config_snapshot(uuid::Uuid::nil());

        assert!(Arc::ptr_eq(&queried.config, &published.config));
        assert!(Arc::ptr_eq(&plan.effective_document, &queried.config));
        assert_eq!(queried.revision, published.revision);
    }
}
