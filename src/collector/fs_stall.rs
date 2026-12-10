use crate::collector::nri_mapping_v2::AttributionSource;
use crate::collector::nri_mapping_v2::NriMappingTableV2;
use crate::collector::CollectorRawOutput;
use crate::types::error::PodflowError;
use crate::types::evidence::*;
use crate::types::evidence::{TopCall, TopCalls};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub struct FsStallCollectorConfig {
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
struct BpftraceFsEvent {
    #[serde(rename = "type")]
    event_type: String,
    #[allow(dead_code)]
    pid: Option<u32>,
    #[allow(dead_code)]
    comm: Option<String>,
    syscall_name: Option<String>,
    #[serde(alias = "duration_us")]
    latency_us: Option<u64>,
    fs_op: Option<String>, // 文件系统操作类型：read/write/open/close/sync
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

/// 运行 fs_stall 采集的 raw 阶段：spawn sudo bpftrace、读输出、finalize。
pub fn run_fs_stall_collect_raw(
    cfg: &FsStallCollectorConfig,
) -> Result<CollectorRawOutput, PodflowError> {
    let duration_ms = cfg.time_window.end_time_ms - cfg.time_window.start_time_ms;
    let duration_sec = (duration_ms / 1000).clamp(1, 60) as u64;

    let script_path = crate::collector::bpftrace_adapter::resolve_script_path(
        "scripts/bpftrace/templates/fs_stall.bt",
    );

    let mut child = match Command::new("sudo")
        .args(["bpftrace", &script_path])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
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

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| PodflowError::internal("Failed to capture stdout"))?;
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
                if let Ok(event) = serde_json::from_str::<BpftraceFsEvent>(&l) {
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

/// 解析 fs_stall 采集输出并构造 Evidence（纯函数）。
pub fn parse_fs_stall_collect_output(
    cfg: FsStallCollectorConfig,
    raw: CollectorRawOutput,
) -> Result<Evidence, PodflowError> {
    let scope_key = make_scope_key(
        cfg.pod.as_ref().and_then(|p| p.uid.as_deref()),
        cfg.cgroup_id.as_deref(),
    );
    let collection_id = uuid::Uuid::new_v4().to_string();
    let probe_id = "fs_stall.bt";

    let mut fs_latencies: Vec<u64> = Vec::new();
    let mut fs_ops: HashMap<String, Vec<u64>> = HashMap::new();
    let mut errors: Vec<CollectionError> = Vec::new();
    let mut saw_control_line = false;

    for line in String::from_utf8_lossy(&raw.stdout).lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(event) = serde_json::from_str::<BpftraceFsEvent>(line) {
            if crate::collector::bpftrace_adapter::is_control_event_type(&event.event_type) {
                saw_control_line = true;
                continue;
            }
            match event.event_type.as_str() {
                "fs_stall" | "io_stall" | "lock_stall" | "cache_stall" => {
                    if let Some(latency) = event.latency_us {
                        fs_latencies.push(latency);
                        let op_type = event
                            .fs_op
                            .clone()
                            .or_else(|| event.syscall_name.clone())
                            .unwrap_or_else(|| "unknown".to_string());
                        fs_ops.entry(op_type).or_default().push(latency);
                    }
                }
                _ => {}
            }
        }
    }

    // 窗口到期且已有数据/控制行时属于正常终止，不再记录 COLLECTION_TIMEOUT。
    let has_data = !fs_latencies.is_empty() || saw_control_line;
    if raw.timed_out && !has_data {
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
        fs_latencies,
        fs_ops,
        errors,
        collection_status,
    ))
}

/// 运行 bpftrace 文件系统卡顿采集探针
///
/// 最小实现方案：监控文件系统相关系统调用（read/write/open/sync等）的延迟
/// 与 block_io 证据联动分析，可形成"文件系统卡顿与I/O"的关联结论
pub fn run_fs_stall_collect_poc(cfg: FsStallCollectorConfig) -> Result<Evidence, PodflowError> {
    let raw = run_fs_stall_collect_raw(&cfg)?;
    parse_fs_stall_collect_output(cfg, raw)
}

// Internal helper used once to assemble Evidence; a dedicated struct would be
// unnecessary boilerplate for these temporary values.
#[allow(clippy::too_many_arguments)]
fn build_evidence(
    cfg: FsStallCollectorConfig,
    scope_key: String,
    collection_id: String,
    probe_id: &str,
    fs_latencies: Vec<u64>,
    fs_ops: HashMap<String, Vec<u64>>,
    errors: Vec<CollectionError>,
    collection_status: &str,
) -> Evidence {
    let mut metric_summary = HashMap::new();

    // 计算文件系统操作延迟分位
    if !fs_latencies.is_empty() {
        let mut sorted = fs_latencies.clone();
        sorted.sort();

        let len = sorted.len();
        let p50 = sorted[(len * 50 / 100).min(len.saturating_sub(1))] as f64 / 1000.0; // us -> ms
        let p90 = sorted[(len * 90 / 100).min(len.saturating_sub(1))] as f64 / 1000.0;
        let p99 = sorted[(len * 99 / 100).min(len.saturating_sub(1))] as f64 / 1000.0;

        let is_requested = |m: &str| {
            cfg.requested_metrics.is_empty() || cfg.requested_metrics.contains(&m.to_string())
        };

        if is_requested("fs_stall_p50_ms") {
            metric_summary.insert("fs_stall_p50_ms".into(), p50);
        }
        if is_requested("fs_stall_p90_ms") {
            metric_summary.insert("fs_stall_p90_ms".into(), p90);
        }
        if is_requested("fs_stall_p99_ms") {
            metric_summary.insert("fs_stall_p99_ms".into(), p99);
        }

        // 计算平均延迟
        if is_requested("fs_stall_avg_ms") {
            let avg = sorted.iter().sum::<u64>() as f64 / len as f64 / 1000.0;
            metric_summary.insert("fs_stall_avg_ms".into(), avg);
        }
    }

    // 构建 top_calls（文件系统操作 Top N）
    let mut top_calls_vec: Vec<(String, u64, f64)> = fs_ops
        .iter()
        .map(|(op, latencies)| {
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
            (op.clone(), count, p99)
        })
        .collect();

    top_calls_vec.sort_by(|a, b| b.1.cmp(&a.1)); // 按 count 排序

    let top_calls_by_call: Vec<TopCall> = top_calls_vec
        .iter()
        .take(10)
        .map(|(op, count, p99)| TopCall {
            call_name: op.clone(),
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

    // 检测文件系统卡顿突增（阈值 50ms）
    if let Some(p99) = metric_summary.get("fs_stall_p99_ms") {
        if *p99 > 50.0 {
            let is_requested = cfg.requested_events.is_empty()
                || cfg.requested_events.contains(&"fs_stall_spike".to_string());
            if is_requested {
                // 找出导致卡顿的主要操作
                let top_op = top_calls_vec
                    .first()
                    .map(|(op, _, _)| op.clone())
                    .unwrap_or_default();

                // spike_window / baseline_window 默认切分
                let window_duration = cfg.time_window.end_time_ms - cfg.time_window.start_time_ms;
                let spike_start = cfg.time_window.start_time_ms + window_duration / 2;

                events_topology.push(Event {
                    event_type: "fs_stall_spike".into(),
                    event_time_ms: spike_start,
                    severity: Some(8),
                    details: Some(json!({
                        "latency_ms_at_spike": p99,
                        "delta_p99_ms": p99 - 20.0, // 简化基线 20ms
                        "top_op_name": top_op,
                        "spike_window": {
                            "start_time_ms": spike_start,
                            "end_time_ms": cfg.time_window.end_time_ms,
                        },
                        "baseline_window": {
                            "start_time_ms": cfg.time_window.start_time_ms,
                            "end_time_ms": spike_start,
                        },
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

    let evidence_id = make_evidence_id(&cfg.task_id, "fs_stall", &collection_id, &scope_key);

    Evidence {
        schema_version: "evidence.v0.2".into(),
        task_id: cfg.task_id,
        evidence_id,
        evidence_type: "fs_stall".into(),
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
    use crate::collector::CollectorRawOutput;

    fn make_test_cfg() -> FsStallCollectorConfig {
        FsStallCollectorConfig {
            task_id: "test-task".to_string(),
            time_window: TimeWindow {
                start_time_ms: 1000,
                end_time_ms: 2000,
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
    fn test_p99_len_1() {
        // len==1 时不应越界，p99 = 唯一元素
        let cfg = make_test_cfg();
        let latencies = vec![1000u64]; // 1000 us
        let evidence = build_evidence(
            cfg,
            "scope".to_string(),
            "cid".to_string(),
            "fs_stall",
            latencies,
            HashMap::new(),
            vec![],
            "success",
        );
        assert_eq!(evidence.metric_summary.get("fs_stall_p99_ms"), Some(&1.0));
    }

    #[test]
    fn test_p99_len_50() {
        // len==50 时 p99 索引 = (50*99/100).min(49) = 49
        let cfg = make_test_cfg();
        let latencies: Vec<u64> = (1..=50).map(|x| x * 100).collect();
        let evidence = build_evidence(
            cfg,
            "scope".to_string(),
            "cid".to_string(),
            "fs_stall",
            latencies.clone(),
            HashMap::new(),
            vec![],
            "success",
        );
        assert_eq!(
            evidence.metric_summary.get("fs_stall_p99_ms"),
            Some(&(latencies[49] as f64 / 1000.0))
        );
    }

    #[test]
    fn test_event_types_mapping() {
        // 验证 fs_stall.bt 真实输出的事件类型都能被反序列化并携带关键字段
        let lines = vec![
            r#"{"type":"fs_stall","pid":1,"comm":"bash","fs_op":"read","syscall_name":"vfs_read","duration_us":1200,"ret":0,"ts_ms":1700000000000}"#,
            r#"{"type":"io_stall","pid":2,"comm":"kworker","fs_op":"io","duration_us":6000,"ts_ms":1700000000001}"#,
            r#"{"type":"lock_stall","pid":3,"comm":"app","fs_op":"lock","duration_us":15000,"ts_ms":1700000000002}"#,
            r#"{"type":"cache_stall","pid":4,"comm":"cache","fs_op":"cache","duration_us":2000,"ts_ms":1700000000003}"#,
        ];

        for line in lines {
            let event: BpftraceFsEvent =
                serde_json::from_str(line).expect("failed to parse fs stall event");
            assert!(
                event.latency_us.is_some(),
                "event should have latency_us: {}",
                line
            );
            assert!(event.fs_op.is_some(), "event should have fs_op: {}", line);
        }
    }

    #[test]
    fn test_top_calls_p99_no_panic() {
        // top_calls 的 p99 在 len=1/50 时都不应越界
        let cfg = make_test_cfg();
        let mut ops = HashMap::new();
        ops.insert("read".to_string(), vec![1000u64]);
        ops.insert("io".to_string(), (1..=50).map(|x| x * 100).collect());
        let evidence = build_evidence(
            cfg,
            "scope".to_string(),
            "cid".to_string(),
            "fs_stall",
            vec![],
            ops,
            vec![],
            "success",
        );
        assert!(evidence.top_calls.is_some());
    }

    #[test]
    fn test_parse_fs_stall_success() {
        let stdout = r#"
{"type":"start"}
{"type":"fs_stall","pid":1,"comm":"bash","fs_op":"read","syscall_name":"vfs_read","duration_us":1200,"ts_ms":1700000000000}
{"type":"io_stall","pid":2,"comm":"kworker","fs_op":"io","duration_us":6000,"ts_ms":1700000000001}
"#;
        let raw = CollectorRawOutput {
            stdout: stdout.to_string().into_bytes(),
            stderr: Vec::new(),
            status: "success".to_string(),
            duration_ms: 100,
            timed_out: false,
        };
        let evidence = parse_fs_stall_collect_output(make_test_cfg(), raw).unwrap();
        assert_eq!(evidence.evidence_type, "fs_stall");
        assert!(evidence.metric_summary.contains_key("fs_stall_p99_ms"));
    }

    #[test]
    fn test_parse_fs_stall_error_status() {
        let raw = CollectorRawOutput {
            stdout: Vec::new(),
            stderr: "bpftrace failed".to_string().into_bytes(),
            status: "BPFTRACE_EXIT_NONZERO".to_string(),
            duration_ms: 100,
            timed_out: false,
        };
        let evidence = parse_fs_stall_collect_output(make_test_cfg(), raw).unwrap();
        assert_eq!(evidence.collection.collection_status, "failed");
    }

    #[test]
    fn test_parse_fs_stall_healthy_window_zero_events() {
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
        let evidence = parse_fs_stall_collect_output(make_test_cfg(), raw).unwrap();
        assert_eq!(evidence.collection.collection_status, "success");
    }

    #[test]
    fn test_parse_fs_stall_timed_out_control_only_is_success() {
        let raw = CollectorRawOutput {
            stdout: b"{\"type\":\"start\"}\n{\"type\":\"stats\"}".to_vec(),
            stderr: Vec::new(),
            status: "success".to_string(),
            duration_ms: 1000,
            timed_out: true,
        };
        let evidence = parse_fs_stall_collect_output(make_test_cfg(), raw).unwrap();
        assert_eq!(evidence.collection.collection_status, "success");
        assert!(evidence.collection.errors.is_empty());
    }

    #[test]
    fn test_parse_fs_stall_no_output_status_is_failed() {
        let raw = CollectorRawOutput {
            stdout: Vec::new(),
            stderr: "no output".to_string().into_bytes(),
            status: "BPFTRACE_NO_OUTPUT".to_string(),
            duration_ms: 100,
            timed_out: false,
        };
        let evidence = parse_fs_stall_collect_output(make_test_cfg(), raw).unwrap();
        assert_eq!(evidence.collection.collection_status, "failed");
        assert!(!evidence.collection.errors.is_empty());
        assert!(evidence
            .collection
            .errors
            .iter()
            .any(|e| e.code == "BPFTRACE_NO_OUTPUT"));
    }
}
