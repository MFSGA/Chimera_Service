use crate::api::R;
use serde::{Deserialize, Serialize};
use std::{borrow::Cow, path::PathBuf};

pub const STATUS_ENDPOINT: &str = "/status";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub enum CoreState {
    Running,
    Stopped(Option<String>),
}

impl Default for CoreState {
    fn default() -> Self {
        Self::Stopped(None)
    }
}

/// The active core's controller endpoint without its private credential.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub enum CoreControllerInfo {
    NamedPipe(PathBuf),
    UnixSocket(PathBuf),
    Http(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub enum CoreHealthState {
    Starting,
    Healthy,
    Unhealthy,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct CoreHealthInfo {
    pub state: CoreHealthState,
    pub changed_at: i64,
    pub consecutive_failures: u32,
    pub last_error: Option<String>,
    pub last_success_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct ConfigRevisionInfo {
    pub epoch: u64,
    pub generation: u64,
    pub source_hash: String,
    pub effective_hash: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct RevisionIdInfo {
    pub epoch: u64,
    pub generation: u64,
    pub effective_hash: String,
}

impl ConfigRevisionInfo {
    pub fn id(&self) -> RevisionIdInfo {
        RevisionIdInfo {
            epoch: self.epoch,
            generation: self.generation,
            effective_hash: self.effective_hash.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub enum CoreStateDetail {
    Stopped { reason: Option<String> },
    Starting { epoch: u64 },
    Running { epoch: u64, pid: u32 },
    Restarting { epoch: u64, attempt: u32 },
    Switching { from: Option<u64>, to: u64 },
    Stopping { epoch: u64 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct CoreInfos {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    pub r#type: Option<chimera_utils::core::CoreType>,
    pub state: CoreState,
    pub state_changed_at: i64,
    pub config_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controller: Option<CoreControllerInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<CoreHealthInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<ConfigRevisionInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<CoreStateDetail>,
}

/// Where this service writes logs.
///
/// These are the service's own facts, not an echo of what the caller passed at
/// start-up, which is why they are here and not in [`RuntimeInfos`].
///
/// **These are locations, not a grant.** The paths may be restricted to the
/// service account and local administrators, so an ordinary caller
/// may not be able to read them — surface the path
/// for a support request rather than building a tail on it. Live core output is
/// on the event stream. The service's own files are queried through the bounded
/// `/v1/logs/*` session RPCs when `log_query_version` is present; directory
/// permissions remain unchanged; legacy event subscribers remain supported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct LogPathsInfo {
    /// The service's own logs: JSON lines from `tracing-appender`, rotated
    /// daily, seven files kept.
    pub service_dir: PathBuf,
    /// The core log archive: one rolling JSONL stream, rotated by size and
    /// retained by count. Absent when the manager's sink is switched off, in
    /// which case no such directory exists at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct RuntimeInfos<'a> {
    pub service_data_dir: Cow<'a, PathBuf>,
    pub service_config_dir: Cow<'a, PathBuf>,
    pub nyanpasu_config_dir: Cow<'a, PathBuf>,
    pub nyanpasu_data_dir: Cow<'a, PathBuf>,
}

// TODO: more health check fields
#[derive(Debug, Serialize, Deserialize, Clone)]
#[cfg_attr(feature = "specta", derive(specta::Type))]
pub struct StatusResBody<'a> {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub core_compat_sha256: Option<chimera_core_metadata::Sha256Hex>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_query_version: Option<u32>,
    pub version: Cow<'a, str>,
    pub core_infos: CoreInfos,
    pub runtime_infos: RuntimeInfos<'a>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logs: Option<LogPathsInfo>,
}

pub type StatusRes<'a> = R<'a, StatusResBody<'a>>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_core_status_decodes_without_v2_fields() {
        let legacy = serde_json::json!({
            "type": null,
            "state": { "Stopped": null },
            "state_changed_at": 12,
            "config_path": null
        });

        let status: CoreInfos = serde_json::from_value(legacy).unwrap();

        assert!(status.instance_id.is_none());
        assert!(status.controller.is_none());
        assert!(status.health.is_none());
        assert!(status.revision.is_none());
        assert!(status.detail.is_none());
    }

    #[test]
    fn absent_v2_status_fields_stay_off_the_legacy_wire() {
        let status = CoreInfos {
            instance_id: None,
            r#type: None,
            state: CoreState::Stopped(None),
            state_changed_at: 12,
            config_path: None,
            controller: None,
            health: None,
            revision: None,
            detail: None,
        };

        let encoded = serde_json::to_value(status).unwrap();
        let object = encoded.as_object().unwrap();

        for field in ["instance_id", "controller", "health", "revision", "detail"] {
            assert!(!object.contains_key(field));
        }
    }
}
