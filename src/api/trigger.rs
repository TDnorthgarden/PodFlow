use axum::{
    extract::{Json, State},
    routing::post,
    Router,
};
use serde::Deserialize;
use std::sync::Arc;

use crate::ai::async_bridge::{AiTask, AiTaskPriority, AiTaskQueue};
use crate::ai::{AiAdapter, EvidenceSufficiency};
use crate::api::blocking::spawn_blocking_collect;
use crate::api::condition::TriggerError;
use crate::collector::block_io::BlockIoCollectorConfig;
use crate::collector::cgroup_contention::{collect_from_base_path, CgroupContentionConfig};
use crate::collector::fs_stall::FsStallCollectorConfig;
use crate::collector::network::NetworkCollectorConfig;
use crate::collector::nri_mapping_v2::NriMappingTableV2;
use crate::collector::runtime::CollectorRuntime;
use crate::collector::syscall_latency::SyscallCollectorConfig;
use crate::diagnosis::rule_manager::RuleManager;
use crate::publisher::ResultPublisher;
use crate::types::evidence::{Evidence, NetworkTarget, PodInfo, TimeWindow};

#[derive(Debug, Deserialize)]
pub struct TriggerRequest {
    pub trigger_type: String,
    pub target: Option<TriggerTarget>,
    pub time_window: TriggerTimeWindow,
    pub collection_options: Option<CollectionOptions>,
    pub idempotency_key: String,
}

#[derive(Debug, Deserialize)]
pub struct TriggerTarget {
    pub pod_uid: Option<String>,
    pub namespace: Option<String>,
    pub pod_name: Option<String>,
    pub cgroup_id: Option<String>,
    pub node: Option<String>,
    pub all: Option<bool>,
    pub network_target: Option<NetworkTarget>,
}

#[derive(Debug, Deserialize)]
pub struct TriggerTimeWindow {
    pub start_time_ms: i64,
    pub end_time_ms: i64,
}

#[derive(Debug, Deserialize)]
pub struct CollectionOptions {
    pub requested_evidence_types: Option<Vec<String>>,
    pub requested_metrics_by_type: Option<serde_json::Map<String, serde_json::Value>>,
    pub requested_events_by_type: Option<serde_json::Map<String, serde_json::Value>>,
    /// 目标 PID 列表（BPFtrace 采集时进行 PID 过滤）
    pub target_pids: Option<Vec<u32>>,
}

/// 触发器路由共享状态
#[derive(Clone)]
pub struct TriggerState {
    pub nri_table: Arc<NriMappingTableV2>,
    pub rule_manager: Arc<RuleManager>,
    pub ai_queue: Option<Arc<AiTaskQueue>>,
    pub ai_adapter: Option<Arc<AiAdapter>>,
    pub publisher: Arc<ResultPublisher>,
    pub collector: Arc<CollectorRuntime>,
}

/// 创建触发器路由
///
/// 需要传入共享的 TriggerState，包含 NRI 映射表、规则管理器、
/// 可选的 AI 任务队列和 AI 适配器，以及结果发布器。
pub fn router(state: TriggerState) -> Router {
    Router::new()
        .route("/v1/diagnostics:trigger", post(trigger_handler))
        .with_state(state)
}

async fn trigger_handler(
    State(state): State<TriggerState>,
    Json(req): Json<TriggerRequest>,
) -> Result<Json<serde_json::Value>, TriggerError> {
    let task_id = uuid::Uuid::new_v4().to_string();
    let start_time = chrono::Utc::now().timestamp_millis();

    // 确定需要采集的证据类型
    let evidence_types = req
        .collection_options
        .as_ref()
        .and_then(|o| o.requested_evidence_types.clone())
        .unwrap_or_else(|| vec!["network".to_string(), "block_io".to_string()]);

    let mut evidences: Vec<Evidence> = Vec::new();

    // NRI 映射表已接入：通过 axum State 从全局状态传入
    let nri_table: Option<Arc<NriMappingTableV2>> = Some(Arc::clone(&state.nri_table));

    // 采集 network 证据
    if evidence_types.contains(&"network".to_string()) {
        let network_cfg = NetworkCollectorConfig {
            task_id: task_id.clone(),
            time_window: TimeWindow {
                start_time_ms: req.time_window.start_time_ms,
                end_time_ms: req.time_window.end_time_ms,
                collection_interval_ms: None,
            },
            pod: Some(PodInfo {
                uid: req.target.as_ref().and_then(|t| t.pod_uid.clone()),
                name: req.target.as_ref().and_then(|t| t.pod_name.clone()),
                namespace: req.target.as_ref().and_then(|t| t.namespace.clone()),
            }),
            container_id: None,
            cgroup_id: req.target.as_ref().and_then(|t| t.cgroup_id.clone()),
            network_target: req.target.as_ref().and_then(|t| t.network_target.clone()),
            requested_metrics: extract_string_list(
                &req.collection_options,
                "network",
                "requested_metrics_by_type",
            ),
            requested_events: extract_string_list(
                &req.collection_options,
                "network",
                "requested_events_by_type",
            ),
            nri_table: nri_table.clone(),
            target_pids: req
                .collection_options
                .as_ref()
                .and_then(|o| o.target_pids.clone()),
        };

        let evidence = state.collector.collect_network(network_cfg).await?;
        evidences.push(evidence);
    }

    // 采集 block_io 证据
    if evidence_types.contains(&"block_io".to_string()) {
        let block_io_cfg = BlockIoCollectorConfig {
            task_id: task_id.clone(),
            time_window: TimeWindow {
                start_time_ms: req.time_window.start_time_ms,
                end_time_ms: req.time_window.end_time_ms,
                collection_interval_ms: None,
            },
            pod: Some(PodInfo {
                uid: req.target.as_ref().and_then(|t| t.pod_uid.clone()),
                name: req.target.as_ref().and_then(|t| t.pod_name.clone()),
                namespace: req.target.as_ref().and_then(|t| t.namespace.clone()),
            }),
            container_id: None,
            cgroup_id: req.target.as_ref().and_then(|t| t.cgroup_id.clone()),
            requested_metrics: extract_string_list(
                &req.collection_options,
                "block_io",
                "requested_metrics_by_type",
            ),
            requested_events: extract_string_list(
                &req.collection_options,
                "block_io",
                "requested_events_by_type",
            ),
            nri_table: nri_table.clone(),
            target_pids: req
                .collection_options
                .as_ref()
                .and_then(|o| o.target_pids.clone()),
        };

        let evidence = state.collector.collect_block_io(block_io_cfg).await?;
        evidences.push(evidence);
    }

    // 采集 syscall_latency 证据
    if evidence_types.contains(&"syscall_latency".to_string()) {
        let syscall_cfg = SyscallCollectorConfig {
            task_id: task_id.clone(),
            time_window: TimeWindow {
                start_time_ms: req.time_window.start_time_ms,
                end_time_ms: req.time_window.end_time_ms,
                collection_interval_ms: None,
            },
            pod: Some(PodInfo {
                uid: req.target.as_ref().and_then(|t| t.pod_uid.clone()),
                name: req.target.as_ref().and_then(|t| t.pod_name.clone()),
                namespace: req.target.as_ref().and_then(|t| t.namespace.clone()),
            }),
            container_id: None,
            cgroup_id: req.target.as_ref().and_then(|t| t.cgroup_id.clone()),
            requested_metrics: extract_string_list(
                &req.collection_options,
                "syscall_latency",
                "requested_metrics_by_type",
            ),
            requested_events: extract_string_list(
                &req.collection_options,
                "syscall_latency",
                "requested_events_by_type",
            ),
            nri_table: nri_table.clone(),
        };

        let evidence = state.collector.collect_syscall_latency(syscall_cfg).await?;
        evidences.push(evidence);
    }

    // 采集 fs_stall 证据
    if evidence_types.contains(&"fs_stall".to_string()) {
        let fs_stall_cfg = FsStallCollectorConfig {
            task_id: task_id.clone(),
            time_window: TimeWindow {
                start_time_ms: req.time_window.start_time_ms,
                end_time_ms: req.time_window.end_time_ms,
                collection_interval_ms: None,
            },
            pod: Some(PodInfo {
                uid: req.target.as_ref().and_then(|t| t.pod_uid.clone()),
                name: req.target.as_ref().and_then(|t| t.pod_name.clone()),
                namespace: req.target.as_ref().and_then(|t| t.namespace.clone()),
            }),
            container_id: None,
            cgroup_id: req.target.as_ref().and_then(|t| t.cgroup_id.clone()),
            requested_metrics: extract_string_list(
                &req.collection_options,
                "fs_stall",
                "requested_metrics_by_type",
            ),
            requested_events: extract_string_list(
                &req.collection_options,
                "fs_stall",
                "requested_events_by_type",
            ),
            nri_table: nri_table.clone(),
        };

        let evidence = state.collector.collect_fs_stall(fs_stall_cfg).await?;
        evidences.push(evidence);
    }

    // 采集 cgroup 资源争抢证据
    if evidence_types.contains(&"cgroup_contention".to_string()) {
        let cgroup_cfg = CgroupContentionConfig {
            task_id: task_id.clone(),
            time_window: TimeWindow {
                start_time_ms: req.time_window.start_time_ms,
                end_time_ms: req.time_window.end_time_ms,
                collection_interval_ms: None,
            },
            pod: Some(PodInfo {
                uid: req.target.as_ref().and_then(|t| t.pod_uid.clone()),
                name: req.target.as_ref().and_then(|t| t.pod_name.clone()),
                namespace: req.target.as_ref().and_then(|t| t.namespace.clone()),
            }),
            container_id: None,
            cgroup_id: req.target.as_ref().and_then(|t| t.cgroup_id.clone()),
            requested_metrics: extract_string_list(
                &req.collection_options,
                "cgroup_contention",
                "requested_metrics_by_type",
            ),
            requested_events: extract_string_list(
                &req.collection_options,
                "cgroup_contention",
                "requested_events_by_type",
            ),
            nri_table: nri_table.clone(),
            cgroup_root: state.collector.config.cgroup_root.clone(),
        };

        match spawn_blocking_collect(move || {
            Ok(collect_from_base_path(
                &cgroup_cfg,
                std::path::Path::new(&cgroup_cfg.cgroup_root),
            )?)
        })
        .await
        {
            Ok(evidence) => evidences.push(evidence),
            Err(e) => tracing::warn!("Failed to collect cgroup_contention: {:?}", e),
        }
    }

    // 运行诊断引擎（使用共享 RuleManager 中的规则引擎）
    let diagnosis = {
        let engine_arc = state.rule_manager.get_engine();
        let engine = engine_arc.read().await;
        engine.diagnose(&evidences)
    };

    // 发布结果（同步写文件包入 spawn_blocking，避免阻塞 async 运行时）
    let publisher = Arc::clone(&state.publisher);
    let evidences_for_publish = evidences.clone();
    let diagnosis_for_publish = diagnosis.clone();
    tokio::task::spawn_blocking(move || {
        for evidence in &evidences_for_publish {
            if let Err(e) = publisher.publish_evidence(evidence) {
                tracing::warn!("Failed to publish evidence: {:?}", e);
            }
        }
        if let Err(e) = publisher.publish_diagnosis(&diagnosis_for_publish) {
            tracing::warn!("Failed to publish diagnosis: {:?}", e);
        }
    });

    // 发布告警（异步，仅推送告警，本地文件已在 spawn_blocking 中写入）
    let publisher = Arc::clone(&state.publisher);
    let diagnosis_for_alert = diagnosis.clone();
    let evidences_for_alert = evidences.clone();
    tokio::spawn(async move {
        if let Err(e) = publisher
            .push_alerts_only(&diagnosis_for_alert, &evidences_for_alert)
            .await
        {
            tracing::warn!("Failed to publish alert: {:?}", e);
        }
    });

    // 提交 AI 增强任务（异步处理，带证据充分性门控）
    let ai_skip_reason = if let Some(ref queue) = state.ai_queue {
        // 先做证据充分性检查
        if let Some(ref adapter) = state.ai_adapter {
            match adapter.check_evidence_sufficiency(&diagnosis, &evidences) {
                EvidenceSufficiency::Sufficient => {
                    // 根据严重程度决定优先级
                    let max_severity = diagnosis
                        .conclusions
                        .iter()
                        .filter_map(|c| c.severity)
                        .max()
                        .unwrap_or(0);
                    let priority = if max_severity >= 9 {
                        AiTaskPriority::Critical
                    } else if max_severity >= 7 {
                        AiTaskPriority::High
                    } else {
                        AiTaskPriority::Normal
                    };

                    let ai_task = AiTask::new(
                        task_id.clone(),
                        diagnosis.clone(),
                        evidences.clone(),
                        priority,
                    );
                    match queue.submit(ai_task).await {
                        Ok(_) => {
                            tracing::info!(
                                "[Trigger] AI enhancement task submitted: {} (priority={:?})",
                                task_id,
                                priority
                            );
                            None
                        }
                        Err(e) => {
                            tracing::warn!("[Trigger] Failed to submit AI task: {}", e);
                            Some(format!("queue_submit_failed: {}", e))
                        }
                    }
                }
                EvidenceSufficiency::Insufficient(reason) => {
                    tracing::info!(
                        "[Trigger] AI enhancement skipped for task {}: evidence insufficient ({:?})",
                        task_id, reason
                    );
                    Some(format!("evidence_insufficient: {:?}", reason))
                }
            }
        } else {
            tracing::debug!("[Trigger] AI enhancement skipped (adapter not available)");
            Some("no_adapter".to_string())
        }
    } else {
        tracing::debug!("[Trigger] AI enhancement skipped (queue not available)");
        Some("no_queue".to_string())
    };

    let end_time = chrono::Utc::now().timestamp_millis();
    let duration_ms = end_time - start_time;

    Ok(Json(serde_json::json!({
        "task_id": task_id,
        "status": "done",
        "duration_ms": duration_ms,
        "evidence_count": evidences.len(),
        "conclusion_count": diagnosis.conclusions.len(),
        "ai_enhancement": if let Some(ref reason) = ai_skip_reason {
            serde_json::json!({"submitted": false, "reason": reason})
        } else {
            serde_json::json!({"submitted": true})
        },
        "diagnosis_preview": diagnosis,
    })))
}

fn extract_string_list(
    options: &Option<CollectionOptions>,
    etype: &str,
    field: &str,
) -> Vec<String> {
    let map_opt = match (options, field) {
        (Some(o), "requested_metrics_by_type") => o.requested_metrics_by_type.as_ref(),
        (Some(o), "requested_events_by_type") => o.requested_events_by_type.as_ref(),
        _ => None,
    };

    map_opt
        .and_then(|m| m.get(etype))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}
