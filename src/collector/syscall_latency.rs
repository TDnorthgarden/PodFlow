use crate::collector::nri_mapping_v2::AttributionSource;
use crate::collector::nri_mapping_v2::NriMappingTableV2;
use crate::types::error::PodflowError;
use crate::types::evidence::*;
use crate::types::evidence::{TopCall, TopCalls};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub struct SyscallCollectorConfig {
    pub task_id: String,
    pub time_window: TimeWindow,
    pub pod: Option<PodInfo>,
    pub container_id: Option<String>,
    pub cgroup_id: Option<String>,
    pub requested_metrics: Vec<String>,
    pub requested_events: Vec<String>,
    /// NRI 映射表引用，用于查询归属
    pub nri_table: Option<Arc<NriMappingTableV2>>,
}

#[derive(Debug, Clone, Deserialize)]
struct BpftraceSyscallEvent {
    #[serde(rename = "type")]
    event_type: String,
    #[allow(dead_code)]
    pid: Option<u32>,
    #[allow(dead_code)]
    comm: Option<String>,
    #[serde(default)]
    syscall_name: Option<String>,
    #[serde(default)]
    syscall_id: Option<u32>,
    #[serde(alias = "duration_us")]
    latency_us: Option<u64>,
    #[allow(dead_code)]
    ts_ms: Option<u64>,
    #[allow(dead_code)]
    #[serde(flatten)]
    extra: HashMap<String, serde_json::Value>,
}

fn make_scope_key(pod_uid: Option<&str>, cgroup_id: Option<&str>) -> String {
    let u = pod_uid.unwrap_or("");
    let c = cgroup_id.unwrap_or("");
    let mut hasher = Sha256::new();
    hasher.update(format!("{u}|{c}"));
    format!("{:x}", hasher.finalize())
}

fn make_evidence_id(
    task_id: &str,
    evidence_type: &str,
    collection_id: &str,
    scope_key: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!(
        "{task_id}|{evidence_type}|{collection_id}|{scope_key}"
    ));
    format!("{:x}", hasher.finalize())
}

/// 运行 bpftrace syscall 采集探针
pub fn run_syscall_collect_poc(cfg: SyscallCollectorConfig) -> Result<Evidence, PodflowError> {
    let scope_key = make_scope_key(
        cfg.pod.as_ref().and_then(|p| p.uid.as_deref()),
        cfg.cgroup_id.as_deref(),
    );

    let collection_id = uuid::Uuid::new_v4().to_string();
    let probe_id = "syscall_latency.bt";

    // 计算采集持续时间
    let duration_ms = cfg.time_window.end_time_ms - cfg.time_window.start_time_ms;
    let duration_sec = (duration_ms / 1000).clamp(1, 60) as u64;

    let script_path = crate::collector::bpftrace_adapter::resolve_script_path(
        "scripts/bpftrace/templates/syscall_latency.bt",
    );

    // 存储采集结果
    let syscall_stats: Arc<Mutex<HashMap<String, Vec<u64>>>> = Arc::new(Mutex::new(HashMap::new()));
    let errors = Arc::new(Mutex::new(Vec::<CollectionError>::new()));

    let stats_clone = syscall_stats.clone();

    // 启动 bpftrace 采集
    let mut child = match Command::new("sudo")
        .args(["bpftrace", &script_path])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            let mut errors_guard = errors
                .lock()
                .map_err(|_| PodflowError::lock_error("Failed to acquire lock"))?;
            errors_guard.push(CollectionError {
                code: "BPFTRACE_SCRIPT_LOAD_FAILED".into(),
                message: format!("Failed to start bpftrace: {}", e),
                retryable: Some(false),
                detail: None,
            });
            drop(errors_guard);
            // 错误路径：安全获取数据
            let stats: std::collections::HashMap<String, Vec<u64>> = Arc::try_unwrap(stats_clone)
                .map(|m| m.into_inner().unwrap_or_default())
                .unwrap_or_else(|arc| arc.lock().map(|m| m.clone()).unwrap_or_default());
            let errors: Vec<CollectionError> = Arc::try_unwrap(errors)
                .map(|m| m.into_inner().unwrap_or_default())
                .unwrap_or_else(|arc| arc.lock().map(|m| m.clone()).unwrap_or_default());
            return Ok(build_evidence(
                cfg,
                scope_key,
                collection_id,
                probe_id,
                stats,
                errors,
                "failed",
            ));
        }
    };

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| PodflowError::internal("Failed to capture stdout"))?;
    let reader = BufReader::new(stdout);

    // 采集超时控制
    let start_time = Instant::now();
    let timeout = Duration::from_secs(duration_sec);

    // 解析 bpftrace 输出
    let mut saw_control_line = false;
    let mut timed_out = false;
    for line in reader.lines() {
        if start_time.elapsed() > timeout {
            timed_out = true;
            break;
        }

        let line_str = match line {
            Ok(l) => l,
            Err(_) => continue,
        };

        // 解析 JSON 输出
        if let Ok(event) = serde_json::from_str::<BpftraceSyscallEvent>(&line_str) {
            if crate::collector::bpftrace_adapter::is_control_event_type(&event.event_type) {
                saw_control_line = true;
                continue;
            }
            if event.event_type.as_str() == "syscall_exit" {
                if let Some(latency) = event.latency_us {
                    let call_name = event
                        .syscall_name
                        .or_else(|| event.syscall_id.map(|id| format!("syscall_{id}")))
                        .unwrap_or_else(|| "unknown".to_string());
                    let mut stats = stats_clone
                        .lock()
                        .map_err(|_| PodflowError::lock_error("Failed to acquire lock"))?;
                    stats
                        .entry(call_name)
                        .or_insert_with(Vec::new)
                        .push(latency);
                }
            }
        }
    }

    // 停止 bpftrace 并校验退出状态（仅因到达窗口 deadline 而 break 时视为预期停止）
    let parsed_count: usize = syscall_stats
        .lock()
        .map_err(|_| PodflowError::lock_error("Failed to acquire lock"))?
        .values()
        .map(|v| v.len())
        .sum();
    if let Err(e) = crate::collector::bpftrace_adapter::finalize_bpftrace_child(
        child,
        parsed_count,
        saw_control_line,
        timed_out,
    ) {
        let mut errors_guard = errors
            .lock()
            .map_err(|_| PodflowError::lock_error("Failed to acquire lock"))?;
        errors_guard.push(e);
        drop(errors_guard);
    }

    // 收集结果（使用 lock 获取数据，避免 Arc::try_unwrap 因引用计数失败）
    let syscall_stats: std::collections::HashMap<String, Vec<u64>> = Arc::try_unwrap(syscall_stats)
        .map(|m| m.into_inner().unwrap_or_default())
        .unwrap_or_else(|arc| arc.lock().map(|m| m.clone()).unwrap_or_default());
    let errors: Vec<CollectionError> = Arc::try_unwrap(errors)
        .map(|m| m.into_inner().unwrap_or_default())
        .unwrap_or_else(|arc| arc.lock().map(|m| m.clone()).unwrap_or_default());

    let has_bpftrace_error = errors.iter().any(|e| {
        matches!(
            e.code.as_str(),
            "BPFTRACE_EXIT_NONZERO" | "BPFTRACE_NO_OUTPUT" | "BPFTRACE_WAIT_FAILED"
        )
    });
    let collection_status = if errors.is_empty() {
        "success"
    } else if has_bpftrace_error {
        "failed"
    } else {
        "partial"
    };

    Ok(build_evidence(
        cfg,
        scope_key,
        collection_id,
        probe_id,
        syscall_stats,
        errors,
        collection_status,
    ))
}

fn build_evidence(
    cfg: SyscallCollectorConfig,
    scope_key: String,
    collection_id: String,
    probe_id: &str,
    syscall_stats: HashMap<String, Vec<u64>>,
    errors: Vec<CollectionError>,
    collection_status: &str,
) -> Evidence {
    let mut metric_summary = HashMap::new();

    // 计算所有系统调用的总延迟分布
    let all_latencies: Vec<u64> = syscall_stats
        .values()
        .flat_map(|v| v.iter().cloned())
        .collect();

    if !all_latencies.is_empty() {
        let mut sorted = all_latencies.clone();
        sorted.sort();

        let len = sorted.len();
        let p99_index = (len * 99 / 100).min(len.saturating_sub(1));
        let p99 = sorted[p99_index] as f64 / 1000.0; // us -> ms

        let is_requested = |m: &str| {
            cfg.requested_metrics.is_empty() || cfg.requested_metrics.contains(&m.to_string())
        };

        if is_requested("syscall_latency_p99_ms") {
            metric_summary.insert("syscall_latency_p99_ms".into(), p99);
        }
    }

    // 构建 top_calls
    let mut top_calls_vec: Vec<(String, u64, f64)> = syscall_stats
        .iter()
        .map(|(name, latencies)| {
            let count = latencies.len() as u64;
            let p99 = if !latencies.is_empty() {
                let mut sorted = latencies.clone();
                sorted.sort();
                let len = sorted.len();
                let idx = (len * 99 / 100).min(len.saturating_sub(1));
                sorted[idx] as f64 / 1000.0
            } else {
                0.0
            };
            (name.clone(), count, p99)
        })
        .collect();

    // 按 count 排序，取 Top N
    top_calls_vec.sort_by(|a, b| b.1.cmp(&a.1));

    let top_calls_by_call: Vec<TopCall> = top_calls_vec
        .iter()
        .take(10) // Top 10
        .map(|(name, count, p99)| TopCall {
            call_name: name.clone(),
            count: *count,
            p95_latency_ms: None,
            p99_latency_ms: Some(*p99),
        })
        .collect();

    let top_calls = if !top_calls_by_call.is_empty() {
        Some(TopCalls {
            by_call: top_calls_by_call,
        })
    } else {
        None
    };

    // 构建 events_topology
    let mut events_topology = Vec::new();

    // 检测系统调用延迟突增（阈值 10ms）
    if let Some(p99) = metric_summary.get("syscall_latency_p99_ms") {
        if *p99 > 10.0 {
            let is_requested = cfg.requested_events.is_empty()
                || cfg
                    .requested_events
                    .contains(&"syscall_latency_spike".to_string());
            if is_requested {
                // 找出导致突增的主要系统调用
                let top_call = top_calls_vec
                    .first()
                    .map(|(name, _, _)| name.clone())
                    .unwrap_or_default();

                events_topology.push(Event {
                    event_type: "syscall_latency_spike".into(),
                    event_time_ms: cfg.time_window.start_time_ms
                        + (cfg.time_window.end_time_ms - cfg.time_window.start_time_ms) / 2,
                    severity: Some(7),
                    details: Some(json!({
                        "top_call_name": top_call,
                        "delta_p99_ms": p99 - 5.0, // 简化基线
                        "syscall_latency_p99_ms": p99,
                    })),
                });
            }
        }
    }

    let collected_metrics: Vec<String> = metric_summary.keys().cloned().collect();
    let collected_events: Vec<String> = events_topology
        .iter()
        .map(|e| e.event_type.clone())
        .collect();

    let selection = Selection {
        requested_metrics: cfg.requested_metrics.clone(),
        collected_metrics,
        requested_events: cfg.requested_events.clone(),
        collected_events,
    };

    // 保存 cgroup_id 存在状态
    let has_cgroup_id = cfg.cgroup_id.is_some();

    // 查询 NRI 映射表获取归属信息
    let attribution_info = if let Some(ref table) = cfg.nri_table {
        let pod_uid = cfg.pod.as_ref().and_then(|p| p.uid.as_deref());
        let cgroup_id = cfg.cgroup_id.as_deref();
        table.resolve_attribution(pod_uid, cgroup_id, None).ok()
    } else {
        None
    };

    let scope = Scope {
        pod: cfg.pod,
        container_id: cfg.container_id,
        cgroup_id: cfg.cgroup_id,
        pid_scope: None,
        scope_key: scope_key.clone(),
        network_target: None,
    };

    // 根据 NRI 映射结果构建归因信息
    let attribution = if let Some(ref info) = attribution_info {
        Attribution {
            status: info.status.to_string(),
            confidence: Some(info.confidence),
            source: Some(match info.source {
                AttributionSource::Nri => "nri".into(),
                AttributionSource::PidMap => "pid_map".into(),
                AttributionSource::Uncertain => "uncertain".into(),
            }),
            mapping_version: Some(info.mapping_version.clone()),
        }
    } else {
        Attribution {
            status: if has_cgroup_id {
                "nri_mapped".into()
            } else {
                "pid_cgroup_fallback".into()
            },
            confidence: Some(if has_cgroup_id { 0.9 } else { 0.6 }),
            source: if has_cgroup_id {
                Some("nri".into())
            } else {
                Some("pid_map".into())
            },
            mapping_version: None,
        }
    };

    let collection = CollectionMeta {
        collection_id: collection_id.clone(),
        collection_status: collection_status.into(),
        probe_id: probe_id.into(),
        errors,
    };

    let evidence_id = make_evidence_id(&cfg.task_id, "syscall_latency", &collection_id, &scope_key);

    Evidence {
        schema_version: "evidence.v0.2".into(),
        task_id: cfg.task_id,
        evidence_id,
        evidence_type: "syscall_latency".into(),
        collection,
        time_window: cfg.time_window,
        scope,
        selection: Some(selection),
        metric_summary,
        events_topology,
        top_calls,
        attribution,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_syscall_exit_with_id_only() {
        // Real output from scripts/bpftrace/templates/syscall_latency.bt syscall_exit probe.
        // Contains syscall_id but no syscall_name.
        let line = r#"{"type":"syscall_exit","pid":1234,"comm":"app","syscall_id":7,"duration_us":250,"ret":0,"ts_ms":1700000001}"#;
        let event: BpftraceSyscallEvent =
            serde_json::from_str(line).expect("deserialize syscall_exit with id");
        assert_eq!(event.event_type, "syscall_exit");
        assert_eq!(event.syscall_name, None);
        assert_eq!(event.syscall_id, Some(7));
        assert_eq!(event.latency_us, Some(250));

        let call_name = event
            .syscall_name
            .or_else(|| event.syscall_id.map(|id| format!("syscall_{id}")))
            .unwrap_or_else(|| "unknown".to_string());
        assert_eq!(call_name, "syscall_7");
    }

    #[test]
    fn test_legacy_syscall_exit_with_name() {
        // Backward-compatible output that already includes syscall_name.
        let line = r#"{"type":"syscall_exit","pid":1234,"comm":"app","syscall_name":"read","syscall_id":0,"duration_us":150,"ret":0,"ts_ms":1700000002}"#;
        let event: BpftraceSyscallEvent =
            serde_json::from_str(line).expect("deserialize syscall_exit with name");
        assert_eq!(event.event_type, "syscall_exit");
        assert_eq!(event.syscall_name, Some("read".to_string()));

        let call_name = event
            .syscall_name
            .or_else(|| event.syscall_id.map(|id| format!("syscall_{id}")))
            .unwrap_or_else(|| "unknown".to_string());
        assert_eq!(call_name, "read");
    }

    #[test]
    fn test_non_syscall_event_ignored() {
        // Stats output line should deserialize without panic and not be treated as syscall_exit.
        let line = r#"{"type":"stats","ts_ms":1700000003}"#;
        let event: BpftraceSyscallEvent =
            serde_json::from_str(line).expect("deserialize stats event");
        assert_eq!(event.event_type, "stats");
        assert_eq!(event.syscall_name, None);
        assert_eq!(event.syscall_id, None);
    }

    fn make_test_config() -> SyscallCollectorConfig {
        SyscallCollectorConfig {
            task_id: "test-task".to_string(),
            time_window: TimeWindow {
                start_time_ms: 0,
                end_time_ms: 1000,
                collection_interval_ms: None,
            },
            pod: None,
            container_id: None,
            cgroup_id: None,
            requested_metrics: vec![],
            requested_events: vec![],
            nri_table: None,
        }
    }

    #[test]
    fn test_syscall_p99_single_element() {
        let mut stats = HashMap::new();
        stats.insert("read".to_string(), vec![5_000]); // 5000 us
        let evidence = build_evidence(
            make_test_config(),
            "scope".to_string(),
            "cid".to_string(),
            "probe",
            stats,
            vec![],
            "success",
        );
        assert_eq!(
            evidence.metric_summary.get("syscall_latency_p99_ms"),
            Some(&5.0)
        );
        let top = evidence.top_calls.unwrap();
        assert_eq!(top.by_call[0].p99_latency_ms, Some(5.0));
    }

    #[test]
    fn test_syscall_p99_fifty_elements() {
        let mut stats = HashMap::new();
        let latencies: Vec<u64> = (1..=50).map(|v| v * 100).collect(); // 100..5000 us
        stats.insert("read".to_string(), latencies);
        let evidence = build_evidence(
            make_test_config(),
            "scope".to_string(),
            "cid".to_string(),
            "probe",
            stats,
            vec![],
            "success",
        );
        // Global p99 index = (50 * 99 / 100).min(49) = 49 -> 5000 us = 5.0 ms
        assert_eq!(
            evidence.metric_summary.get("syscall_latency_p99_ms"),
            Some(&5.0)
        );
        let top = evidence.top_calls.unwrap();
        assert_eq!(top.by_call[0].p99_latency_ms, Some(5.0));
    }
}
