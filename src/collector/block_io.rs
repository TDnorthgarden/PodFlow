use crate::collector::nri_mapping_v2::AttributionSource;
use crate::collector::nri_mapping_v2::NriMappingTableV2;
use crate::collector::CollectorRawOutput;
use crate::types::error::PodflowError;
use crate::types::evidence::*;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct BlockIoCollectorConfig {
    pub task_id: String,
    pub time_window: TimeWindow,
    pub pod: Option<PodInfo>,
    pub container_id: Option<String>,
    pub cgroup_id: Option<String>,
    pub requested_metrics: Vec<String>,
    pub requested_events: Vec<String>,
    /// NRI 映射表引用，用于查询归属
    pub nri_table: Option<Arc<NriMappingTableV2>>,
    /// 目标 PID 列表（BPFtrace 采集时进行 PID 过滤）
    pub target_pids: Option<Vec<u32>>,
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

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[allow(dead_code)]
struct BpftraceBlockIoEvent {
    #[serde(rename = "type")]
    event_type: String,
    pid: Option<u32>,
    comm: Option<String>,
    dev: Option<String>,
    bytes: Option<u64>,
    rw: Option<String>,
    latency_us: Option<u64>,
    ts_ms: Option<u64>,
    #[serde(flatten)]
    extra: HashMap<String, serde_json::Value>,
}

/// 运行 block_io 采集的 raw 阶段：spawn sudo bpftrace、读输出、finalize。
pub fn run_block_io_collect_raw(
    cfg: &BlockIoCollectorConfig,
) -> Result<CollectorRawOutput, PodflowError> {
    let duration_ms = cfg.time_window.end_time_ms - cfg.time_window.start_time_ms;
    let duration_sec = (duration_ms / 1000).clamp(1, 60) as u64;

    let script_path = crate::collector::bpftrace_adapter::resolve_script_path(
        "scripts/bpftrace/block_io/io_latency.bt",
    );

    let mut cmd = Command::new("sudo");
    cmd.arg("bpftrace").arg(&script_path);

    if let Some(ref pids) = cfg.target_pids {
        for pid in pids {
            cmd.arg("-p").arg(pid.to_string());
        }
    }

    let mut child = match cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn() {
        Ok(c) => c,
        Err(e) => {
            return Ok(CollectorRawOutput {
                stdout: Vec::new(),
                stderr: format!("Failed to start bpftrace: {}", e).into_bytes(),
                status: "BPFTRACE_SCRIPT_LOAD_FAILED".to_string(),
                duration_ms: 0,
                timed_out: false,
            });
        }
    };

    let stdout = match child.stdout.take() {
        Some(stdout) => stdout,
        None => {
            return Err(PodflowError::internal(
                "Failed to capture stdout from bpftrace process",
            ));
        }
    };
    let reader = BufReader::new(stdout);

    let start_time = Instant::now();
    let timeout = Duration::from_secs(duration_sec);

    let mut lines = Vec::new();
    let mut saw_control_line = false;
    let mut timed_out = false;

    for line in reader.lines() {
        if start_time.elapsed() > timeout {
            timed_out = true;
            break;
        }
        match line {
            Ok(l) => {
                if let Ok(event) = serde_json::from_str::<BpftraceBlockIoEvent>(&l) {
                    if crate::collector::bpftrace_adapter::is_control_event_type(&event.event_type)
                    {
                        saw_control_line = true;
                    }
                }
                lines.push(l);
            }
            Err(_) => continue,
        }
    }

    let stdout = lines.join("\n").into_bytes();
    let parsed_count = lines.len();

    let finalize_result = crate::collector::bpftrace_adapter::finalize_bpftrace_child(
        child,
        parsed_count,
        saw_control_line,
        timed_out,
    );

    let duration_ms = start_time.elapsed().as_millis() as u64;

    match finalize_result {
        Ok(stderr_lines) => Ok(CollectorRawOutput {
            stdout,
            stderr: stderr_lines.join("\n").into_bytes(),
            status: "success".to_string(),
            duration_ms,
            timed_out,
        }),
        Err(e) => Ok(CollectorRawOutput {
            stdout,
            stderr: e.message.clone().into_bytes(),
            status: e.code.clone(),
            duration_ms,
            timed_out,
        }),
    }
}

/// 解析 block_io 采集输出并构造 Evidence（纯函数）。
pub fn parse_block_io_collect_output(
    cfg: BlockIoCollectorConfig,
    raw: CollectorRawOutput,
) -> Result<Evidence, PodflowError> {
    let scope_key = make_scope_key(
        cfg.pod.as_ref().and_then(|p| p.uid.as_deref()),
        cfg.cgroup_id.as_deref(),
    );
    let collection_id = uuid::Uuid::new_v4().to_string();
    let probe_id = "block_io_latency.bt";

    let mut latencies: Vec<u64> = Vec::new();
    let mut bytes_total: u64 = 0;
    let mut io_count: u64 = 0;
    let mut timeout_count: u64 = 0;
    let mut events: Vec<BpftraceBlockIoEvent> = Vec::new();
    let mut errors: Vec<CollectionError> = Vec::new();
    let mut saw_control_line = false;

    for line in String::from_utf8_lossy(&raw.stdout).lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(event) = serde_json::from_str::<BpftraceBlockIoEvent>(line) {
            if crate::collector::bpftrace_adapter::is_control_event_type(&event.event_type) {
                saw_control_line = true;
                continue;
            }
            match event.event_type.as_str() {
                "io_complete" => {
                    if let Some(latency) = event.latency_us {
                        latencies.push(latency);
                    }
                    if let Some(b) = event.bytes {
                        bytes_total += b;
                    }
                    io_count += 1;
                    events.push(event);
                }
                "io_timeout" => {
                    timeout_count += 1;
                    events.push(event);
                }
                _ => {}
            }
        }
    }

    // 窗口到期且已有数据/控制行时属于正常终止，不再记录 COLLECTION_TIMEOUT。
    if raw.timed_out && events.is_empty() && !saw_control_line {
        errors.push(CollectionError {
            code: "COLLECTION_TIMEOUT".into(),
            message: "Collection timed out".into(),
            retryable: Some(false),
            detail: None,
        });
    }

    if raw.status != "success" {
        errors.push(CollectionError {
            code: raw.status.clone(),
            message: String::from_utf8_lossy(&raw.stderr).to_string(),
            retryable: Some(false),
            detail: None,
        });
    }

    let has_bpftrace_error = errors.iter().any(|e| {
        matches!(
            e.code.as_str(),
            "BPFTRACE_EXIT_NONZERO"
                | "BPFTRACE_NO_OUTPUT"
                | "BPFTRACE_WAIT_FAILED"
                | "BPFTRACE_SCRIPT_LOAD_FAILED"
                | "DAEMON_ERROR"
                | "DAEMON_CANCELLED"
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
        latencies,
        bytes_total,
        io_count,
        timeout_count,
        events,
        errors,
        collection_status,
    ))
}

/// 运行真实的 bpftrace block_io 采集（第 1 周 PoC）
pub fn run_block_io_collect_poc(cfg: BlockIoCollectorConfig) -> Result<Evidence, PodflowError> {
    let raw = run_block_io_collect_raw(&cfg)?;
    parse_block_io_collect_output(cfg, raw)
}

// Internal helper used only once; extracting a struct for these temporary counters
// would add boilerplate without improving readability.
#[allow(clippy::too_many_arguments)]
fn build_evidence(
    cfg: BlockIoCollectorConfig,
    scope_key: String,
    collection_id: String,
    probe_id: &str,
    latencies: Vec<u64>,
    bytes_total: u64,
    io_count: u64,
    timeout_count: u64,
    raw_events: Vec<BpftraceBlockIoEvent>,
    errors: Vec<CollectionError>,
    collection_status: &str,
) -> Evidence {
    let mut metric_summary = HashMap::new();

    let window_duration_sec =
        ((cfg.time_window.end_time_ms - cfg.time_window.start_time_ms) as f64) / 1000.0;

    // 计算延迟分位
    if !latencies.is_empty() {
        let mut sorted = latencies.clone();
        sorted.sort();

        let len = sorted.len();
        let p50 = sorted[len * 50 / 100] as f64 / 1000.0; // us -> ms
        let p90 = sorted[len * 90 / 100] as f64 / 1000.0;
        let p99 = sorted[len * 99 / 100] as f64 / 1000.0;

        let is_requested = |m: &str| {
            cfg.requested_metrics.is_empty() || cfg.requested_metrics.contains(&m.to_string())
        };

        if is_requested("io_latency_p50_ms") {
            metric_summary.insert("io_latency_p50_ms".into(), p50);
        }
        if is_requested("io_latency_p90_ms") {
            metric_summary.insert("io_latency_p90_ms".into(), p90);
        }
        if is_requested("io_latency_p99_ms") {
            metric_summary.insert("io_latency_p99_ms".into(), p99);
        }

        // 计算吞吐和 IOPS
        if window_duration_sec > 0.0 {
            if is_requested("throughput_bytes_per_s") {
                metric_summary.insert(
                    "throughput_bytes_per_s".into(),
                    bytes_total as f64 / window_duration_sec,
                );
            }
            if is_requested("io_ops_per_s") {
                metric_summary.insert("io_ops_per_s".into(), io_count as f64 / window_duration_sec);
            }
        }

        // 超时计数
        if timeout_count > 0 && is_requested("timeout_count") {
            metric_summary.insert("timeout_count".into(), timeout_count as f64);
        }

        // 队列深度（简化：用 io_count / window_duration 作为近似）
        if is_requested("queue_depth") {
            metric_summary.insert(
                "queue_depth".into(),
                io_count as f64 / window_duration_sec.max(1.0),
            );
        }
    }

    // 构建 events_topology
    let mut events_topology = Vec::new();

    // 检测 I/O 延迟突增（阈值 100ms）
    if let Some(p99) = metric_summary.get("io_latency_p99_ms") {
        if *p99 > 100.0 {
            let is_requested = cfg.requested_events.is_empty()
                || cfg
                    .requested_events
                    .contains(&"io_latency_spike".to_string());
            if is_requested {
                events_topology.push(Event {
                    event_type: "io_latency_spike".into(),
                    event_time_ms: cfg.time_window.start_time_ms
                        + (cfg.time_window.end_time_ms - cfg.time_window.start_time_ms) / 2,
                    severity: Some(8),
                    details: Some(json!({
                        "io_latency_ms_at_spike": p99,
                        "delta_p99_ms": p99 - 50.0, // 简化基线
                    })),
                });
            }
        }
    }

    // I/O 超时事件
    if timeout_count > 0 {
        let is_requested = cfg.requested_events.is_empty()
            || cfg.requested_events.contains(&"io_timeout".to_string());
        if is_requested {
            events_topology.push(Event {
                event_type: "io_timeout".into(),
                event_time_ms: cfg.time_window.start_time_ms,
                severity: Some(9),
                details: Some(json!({
                    "timeout_count": timeout_count,
                })),
            });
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

    // 保存 cgroup_id 存在状态（用于后续 fallback）
    let has_cgroup_id = cfg.cgroup_id.is_some();

    // 从 bpftrace 事件中提取唯一 PID 列表
    let collected_pids: Vec<u32> = raw_events
        .iter()
        .filter_map(|e| e.pid)
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();

    // 查询 NRI 映射表获取归属信息
    let attribution_info = if let Some(ref table) = cfg.nri_table {
        let pod_uid = cfg.pod.as_ref().and_then(|p| p.uid.as_deref());
        let cgroup_id = cfg.cgroup_id.as_deref();

        // 优先使用 bpftrace 采集到的实际 PID 进行查询
        let pid_result = if !collected_pids.is_empty() {
            collected_pids
                .iter()
                .filter_map(|&pid| {
                    table
                        .resolve_attribution(pod_uid, cgroup_id, Some(pid))
                        .ok()
                })
                .next()
        } else {
            None
        };

        // 如果 PID 查询失败，回退到仅使用 cgroup/pod 查询
        pid_result.or_else(|| table.resolve_attribution(pod_uid, cgroup_id, None).ok())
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
        // NRI 映射表不可用时的兜底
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

    let evidence_id = make_evidence_id(&cfg.task_id, "block_io", &collection_id, &scope_key);

    Evidence {
        schema_version: "evidence.v0.2".into(),
        task_id: cfg.task_id,
        evidence_id,
        evidence_type: "block_io".into(),
        collection,
        time_window: cfg.time_window,
        scope,
        selection: Some(selection),
        metric_summary,
        events_topology,
        top_calls: None,
        attribution,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collector::CollectorRawOutput;

    fn make_test_cfg() -> BlockIoCollectorConfig {
        BlockIoCollectorConfig {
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
            target_pids: None,
        }
    }

    #[test]
    fn test_parse_block_io_success() {
        let stdout = r#"
{"type":"start"}
{"type":"io_complete","pid":1,"comm":"app","latency_us":1200,"bytes":4096}
{"type":"io_complete","pid":1,"comm":"app","latency_us":800,"bytes":2048}
"#
        .to_string();
        let raw = CollectorRawOutput {
            stdout: stdout.into_bytes(),
            stderr: Vec::new(),
            status: "success".to_string(),
            duration_ms: 100,
            timed_out: false,
        };
        let evidence = parse_block_io_collect_output(make_test_cfg(), raw).unwrap();
        assert_eq!(evidence.evidence_type, "block_io");
        assert!(evidence.metric_summary.contains_key("io_latency_p99_ms"));
    }

    #[test]
    fn test_parse_block_io_error_status() {
        let raw = CollectorRawOutput {
            stdout: Vec::new(),
            stderr: "bpftrace failed".to_string().into_bytes(),
            status: "BPFTRACE_EXIT_NONZERO".to_string(),
            duration_ms: 100,
            timed_out: false,
        };
        let evidence = parse_block_io_collect_output(make_test_cfg(), raw).unwrap();
        assert_eq!(evidence.collection.collection_status, "failed");
    }

    #[test]
    fn test_parse_block_io_timeout() {
        let raw = CollectorRawOutput {
            stdout: Vec::new(),
            stderr: Vec::new(),
            status: "success".to_string(),
            duration_ms: 100,
            timed_out: true,
        };
        let evidence = parse_block_io_collect_output(make_test_cfg(), raw).unwrap();
        assert_eq!(evidence.collection.collection_status, "partial");
        assert!(evidence
            .collection
            .errors
            .iter()
            .any(|e| e.code == "COLLECTION_TIMEOUT"));
    }

    #[test]
    fn test_parse_block_io_healthy_window_zero_events() {
        let raw = CollectorRawOutput {
            stdout: r#"{"type":"start"}
{"type":"stats"}
{"type":"end"}"#
                .to_string()
                .into_bytes(),
            stderr: Vec::new(),
            status: "success".to_string(),
            duration_ms: 100,
            timed_out: false,
        };
        let evidence = parse_block_io_collect_output(make_test_cfg(), raw).unwrap();
        assert_eq!(evidence.collection.collection_status, "success");
    }

    #[test]
    fn test_parse_block_io_timed_out_control_only_is_success() {
        let raw = CollectorRawOutput {
            stdout: b"{\"type\":\"start\"}\n{\"type\":\"stats\"}".to_vec(),
            stderr: Vec::new(),
            status: "success".to_string(),
            duration_ms: 1000,
            timed_out: true,
        };
        let evidence = parse_block_io_collect_output(make_test_cfg(), raw).unwrap();
        assert_eq!(evidence.collection.collection_status, "success");
        assert!(evidence.collection.errors.is_empty());
    }

    #[test]
    fn test_parse_block_io_no_output_status_is_failed() {
        let raw = CollectorRawOutput {
            stdout: Vec::new(),
            stderr: "no output".to_string().into_bytes(),
            status: "BPFTRACE_NO_OUTPUT".to_string(),
            duration_ms: 100,
            timed_out: false,
        };
        let evidence = parse_block_io_collect_output(make_test_cfg(), raw).unwrap();
        assert_eq!(evidence.collection.collection_status, "failed");
        assert!(!evidence.collection.errors.is_empty());
        assert!(evidence
            .collection
            .errors
            .iter()
            .any(|e| e.code == "BPFTRACE_NO_OUTPUT"));
    }
}
