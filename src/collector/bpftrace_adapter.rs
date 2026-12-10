//! BPFTrace Adapter - 标准化的bpftrace输出解析与字段映射
//!
//! 提供通用接口，将不同bpftrace脚本的输出转换为标准化的Evidence Schema。
//! 支持配置驱动的字段映射，以适应客户的自定义脚本。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// BPFTrace事件类型
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BpftraceEventType {
    /// 采集开始
    Start,
    /// 采集结束
    End,
    /// I/O完成事件
    IoComplete,
    /// I/O超时事件
    IoTimeout,
    /// TCP连接事件
    TcpConnect,
    /// TCP重置事件
    TcpReset,
    /// 网络丢包事件
    PacketDrop,
    /// 系统调用事件
    Syscall,
    /// 文件系统stall事件
    FsStall,
    /// OOM事件
    OomEvent,
    /// 聚合统计
    Stats,
    /// 软中断事件
    SoftirqLatency,
    /// 软中断 ksoftirqd 唤醒
    KsoftirqdWakeup,
    /// 软中断聚合统计
    SoftirqStats,
    /// 通用数据事件
    Data,
    /// 未知类型
    Unknown(String),
}

impl From<&str> for BpftraceEventType {
    fn from(s: &str) -> Self {
        match s {
            "start" => Self::Start,
            "end" => Self::End,
            "io_complete" => Self::IoComplete,
            "io_timeout" => Self::IoTimeout,
            "tcp_connect" => Self::TcpConnect,
            "tcp_reset" => Self::TcpReset,
            "packet_drop" => Self::PacketDrop,
            "syscall" => Self::Syscall,
            "fs_stall" => Self::FsStall,
            "oom_event" => Self::OomEvent,
            "softirq_latency" => Self::SoftirqLatency,
            "ksoftirqd_wakeup" => Self::KsoftirqdWakeup,
            "softirq_stats" => Self::SoftirqStats,
            "stats" => Self::Stats,
            "data" => Self::Data,
            _ => Self::Unknown(s.to_string()),
        }
    }
}

/// BPFTrace原始事件
#[derive(Debug, Clone)]
pub struct BpftraceRawEvent {
    pub event_type: BpftraceEventType,
    pub timestamp_ms: Option<i64>,
    pub pid: Option<u32>,
    pub comm: Option<String>,
    pub fields: HashMap<String, Value>,
}

/// 字段映射配置 - 用于适配客户脚本的字段命名差异
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FieldMappingConfig {
    /// 事件类型字段名（默认："type"）
    #[serde(default = "default_type_field")]
    pub event_type_field: String,
    /// 时间戳字段名（默认："ts_ms"）
    #[serde(default = "default_timestamp_field")]
    pub timestamp_field: String,
    /// PID字段名（默认："pid"）
    #[serde(default = "default_pid_field")]
    pub pid_field: String,
    /// 命令名字段名（默认："comm"）
    #[serde(default = "default_comm_field")]
    pub comm_field: String,
    /// 延迟字段名映射（用于网络/IO类）
    #[serde(default)]
    pub latency_field_aliases: Vec<String>,
    /// 字节数字段名映射（用于IO类）
    #[serde(default)]
    pub bytes_field_aliases: Vec<String>,
    /// 自定义字段映射：脚本字段名 -> 标准字段名
    #[serde(default)]
    pub custom_mappings: HashMap<String, String>,
}

fn default_type_field() -> String {
    "type".to_string()
}
fn default_timestamp_field() -> String {
    "ts_ms".to_string()
}
fn default_pid_field() -> String {
    "pid".to_string()
}
fn default_comm_field() -> String {
    "comm".to_string()
}

impl Default for FieldMappingConfig {
    fn default() -> Self {
        Self {
            event_type_field: default_type_field(),
            timestamp_field: default_timestamp_field(),
            pid_field: default_pid_field(),
            comm_field: default_comm_field(),
            latency_field_aliases: vec![
                "latency_us".to_string(),
                "latency_ms".to_string(),
                "latency".to_string(),
            ],
            bytes_field_aliases: vec!["bytes".to_string(), "size".to_string(), "len".to_string()],
            custom_mappings: HashMap::new(),
        }
    }
}

/// BPFTrace采集配置
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BpftraceCollectionConfig {
    /// bpftrace脚本路径
    pub script_path: String,
    /// 采集持续时间（秒）
    pub duration_sec: u64,
    /// 字段映射配置
    pub field_mapping: FieldMappingConfig,
    /// 额外的脚本参数
    #[serde(default)]
    pub extra_args: Vec<String>,
    /// 是否使用sudo
    #[serde(default = "default_use_sudo")]
    pub use_sudo: bool,
    /// 指标白名单（仅采集这些指标，空=不过滤）
    #[serde(default)]
    pub metric_whitelist: Vec<String>,
    /// 指标黑名单（不采集这些指标，空=不过滤）
    #[serde(default)]
    pub metric_blacklist: Vec<String>,
    /// 目标 PID 列表（仅采集这些进程的事件，空=不过滤）
    #[serde(default)]
    pub target_pids: Vec<u32>,
}

fn default_use_sudo() -> bool {
    true
}

impl Default for BpftraceCollectionConfig {
    fn default() -> Self {
        Self {
            script_path: String::new(),
            duration_sec: 5,
            field_mapping: FieldMappingConfig::default(),
            extra_args: Vec::new(),
            use_sudo: true,
            metric_whitelist: Vec::new(),
            metric_blacklist: Vec::new(),
            target_pids: Vec::new(),
        }
    }
}

/// 采集结果
#[derive(Debug, Clone)]
pub struct BpftraceCollectionResult {
    /// 原始事件列表
    pub events: Vec<BpftraceRawEvent>,
    /// 指标聚合结果
    pub metrics: HashMap<String, f64>,
    /// 错误列表
    pub errors: Vec<BpftraceAdapterError>,
    /// 采集状态
    pub status: CollectionStatus,
    /// 统计信息
    pub stats: CollectionStats,
}

/// 采集状态
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CollectionStatus {
    Success,
    Partial,
    Failed,
}

/// 采集统计
#[derive(Debug, Clone, Default)]
pub struct CollectionStats {
    pub total_events: u64,
    pub parsed_events: u64,
    pub dropped_lines: u64,
    pub duration_ms: u64,
}

/// BPFTrace Adapter错误
#[derive(Debug, Clone)]
pub enum BpftraceAdapterError {
    ScriptLoadFailed { message: String },
    ParseError { line: String, reason: String },
    Timeout,
    ProcessError { code: Option<i32>, message: String },
}

impl std::fmt::Display for BpftraceAdapterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ScriptLoadFailed { message } => write!(f, "Script load failed: {}", message),
            Self::ParseError { line, reason } => {
                write!(f, "Parse error: {} (line: {})", reason, line)
            }
            Self::Timeout => write!(f, "Collection timeout"),
            Self::ProcessError { code, message } => {
                write!(f, "Process error: {} (code: {:?})", message, code)
            }
        }
    }
}

impl std::error::Error for BpftraceAdapterError {}

/// BPFTrace Adapter - 标准化的bpftrace采集接口
pub struct BpftraceAdapter {
    config: BpftraceCollectionConfig,
}

impl BpftraceAdapter {
    /// 创建新的Adapter
    pub fn new(config: BpftraceCollectionConfig) -> Self {
        Self { config }
    }

    /// 执行采集并解析结果
    pub fn collect(&self) -> BpftraceCollectionResult {
        let start_time = Instant::now();
        let mut result = BpftraceCollectionResult {
            events: Vec::new(),
            metrics: HashMap::new(),
            errors: Vec::new(),
            status: CollectionStatus::Success,
            stats: CollectionStats::default(),
        };

        // 启动bpftrace进程
        let mut child = match self.spawn_bpftrace() {
            Ok(c) => c,
            Err(e) => {
                result.errors.push(e);
                result.status = CollectionStatus::Failed;
                return result;
            }
        };

        let stdout = match child.stdout.take() {
            Some(stdout) => stdout,
            None => {
                result.errors.push(BpftraceAdapterError::ProcessError {
                    code: None,
                    message: "Failed to capture stdout".into(),
                });
                result.status = CollectionStatus::Failed;
                return result;
            }
        };
        let reader = BufReader::new(stdout);

        // 解析输出
        let timeout = Duration::from_secs(self.config.duration_sec);
        let mut saw_control_line = false;
        let mut timed_out = false;
        for line in reader.lines() {
            if start_time.elapsed() > timeout {
                timed_out = true;
                break;
            }

            let line_str = match line {
                Ok(l) => l,
                Err(e) => {
                    result.stats.dropped_lines += 1;
                    result.errors.push(BpftraceAdapterError::ParseError {
                        line: String::new(),
                        reason: format!("Read error: {}", e),
                    });
                    continue;
                }
            };

            result.stats.total_events += 1;

            // 解析事件
            match self.parse_line(&line_str) {
                Ok((Some(event), is_control)) => {
                    if is_control {
                        saw_control_line = true;
                    } else {
                        result.events.push(event);
                        result.stats.parsed_events += 1;
                    }
                }
                Ok((None, is_control)) => {
                    // 忽略非数据事件（start/end等）
                    if is_control {
                        saw_control_line = true;
                    }
                }
                Err(e) => {
                    result.stats.dropped_lines += 1;
                    result.errors.push(e);
                }
            }
        }

        // 停止进程并校验退出状态（仅因到达窗口 deadline 而 break 时视为预期停止）
        let parsed = result.events.len();
        match finalize_bpftrace_child(child, parsed, saw_control_line, timed_out) {
            Ok(_stderr_lines) => {}
            Err(e) => {
                result.errors.push(BpftraceAdapterError::ProcessError {
                    code: None,
                    message: format!("{}: {}", e.code, e.message),
                });
            }
        }

        // 计算聚合指标
        result.metrics = self.aggregate_metrics(&result.events);
        result.stats.duration_ms = start_time.elapsed().as_millis() as u64;

        // 确定状态
        let has_bpftrace_fatal = result.errors.iter().any(|e| {
            matches!(e, BpftraceAdapterError::ProcessError { message, .. }
                if message.starts_with("BPFTRACE_EXIT_NONZERO")
                    || message.starts_with("BPFTRACE_NO_OUTPUT")
                    || message.starts_with("BPFTRACE_WAIT_FAILED")
                    || message.starts_with("DAEMON_ERROR")
                    || message.starts_with("DAEMON_CANCELLED"))
        });
        result.status = if result.errors.is_empty() {
            CollectionStatus::Success
        } else if has_bpftrace_fatal || result.events.is_empty() {
            CollectionStatus::Failed
        } else {
            CollectionStatus::Partial
        };

        result
    }

    /// 启动bpftrace进程
    fn spawn_bpftrace(&self) -> Result<Child, BpftraceAdapterError> {
        let mut cmd = if self.config.use_sudo {
            let mut c = Command::new("sudo");
            c.arg("bpftrace");
            c
        } else {
            Command::new("bpftrace")
        };

        cmd.arg(&self.config.script_path)
            .args(&self.config.extra_args);

        // 添加目标 PID 过滤（如果指定了 target_pids）
        // bpftrace 支持 -p PID 参数进行进程过滤
        for pid in &self.config.target_pids {
            cmd.arg("-p").arg(pid.to_string());
        }

        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

        cmd.spawn()
            .map_err(|e| BpftraceAdapterError::ScriptLoadFailed {
                message: format!("Failed to spawn bpftrace: {}", e),
            })
    }

    /// 解析单行输出。
    ///
    /// 返回 `(event, is_control_line)`：
    /// - 控制行（start/stats/end）返回 `(None, true)`；
    /// - 空行或无法识别为非控制行时返回 `(None, false)`；
    /// - 数据事件返回 `(Some(event), false)`。
    fn parse_line(
        &self,
        line: &str,
    ) -> Result<(Option<BpftraceRawEvent>, bool), BpftraceAdapterError> {
        // 跳过空行
        if line.trim().is_empty() {
            return Ok((None, false));
        }

        // 解析JSON
        let json: Value =
            serde_json::from_str(line).map_err(|e| BpftraceAdapterError::ParseError {
                line: line.to_string(),
                reason: format!("JSON parse error: {}", e),
            })?;

        // 确保是对象
        let obj = json
            .as_object()
            .ok_or_else(|| BpftraceAdapterError::ParseError {
                line: line.to_string(),
                reason: "Expected JSON object".to_string(),
            })?;

        // 提取事件类型
        let event_type = obj
            .get(&self.config.field_mapping.event_type_field)
            .and_then(|v| v.as_str())
            .map(BpftraceEventType::from)
            .unwrap_or_else(|| BpftraceEventType::Unknown("missing".to_string()));

        // 跳过控制事件
        match event_type {
            BpftraceEventType::Start
            | BpftraceEventType::End
            | BpftraceEventType::Stats
            | BpftraceEventType::SoftirqStats => {
                return Ok((None, true));
            }
            _ => {}
        }

        // 提取时间戳
        let timestamp_ms = obj
            .get(&self.config.field_mapping.timestamp_field)
            .and_then(|v| v.as_i64())
            .or_else(|| {
                // 尝试从其他常见字段提取
                obj.get("timestamp").and_then(|v| v.as_i64())
            });

        // 提取PID
        let pid = obj
            .get(&self.config.field_mapping.pid_field)
            .and_then(|v| v.as_u64())
            .map(|v| v as u32);

        // 提取comm
        let comm = obj
            .get(&self.config.field_mapping.comm_field)
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        // 构建字段map（排除已提取的标准字段）
        let mut fields = HashMap::new();
        for (key, value) in obj {
            let standard_key = match key.as_str() {
                k if k == self.config.field_mapping.event_type_field => continue,
                k if k == self.config.field_mapping.timestamp_field => continue,
                k if k == self.config.field_mapping.pid_field => continue,
                k if k == self.config.field_mapping.comm_field => continue,
                _ => key.clone(),
            };
            fields.insert(standard_key, value.clone());
        }

        // 应用自定义映射
        for (script_field, standard_field) in &self.config.field_mapping.custom_mappings {
            if let Some(value) = obj.get(script_field) {
                fields.insert(standard_field.clone(), value.clone());
            }
        }

        Ok((
            Some(BpftraceRawEvent {
                event_type,
                timestamp_ms,
                pid,
                comm,
                fields,
            }),
            false,
        ))
    }

    /// 检查指标是否允许通过过滤（白名单优先）
    fn is_metric_allowed(&self, metric_name: &str) -> bool {
        // 如果白名单非空，只允许白名单中的指标
        if !self.config.metric_whitelist.is_empty() {
            return self
                .config
                .metric_whitelist
                .iter()
                .any(|pattern| Self::match_pattern(metric_name, pattern));
        }

        // 如果黑名单非空，不允许黑名单中的指标
        if !self.config.metric_blacklist.is_empty() {
            return !self
                .config
                .metric_blacklist
                .iter()
                .any(|pattern| Self::match_pattern(metric_name, pattern));
        }

        // 无过滤，允许所有
        true
    }

    /// 简单的通配符匹配（支持*通配符）
    fn match_pattern(name: &str, pattern: &str) -> bool {
        if pattern == "*" || pattern == name {
            return true;
        }
        if let Some(prefix) = pattern.strip_suffix("*") {
            return name.starts_with(prefix);
        }
        if let Some(suffix) = pattern.strip_prefix("*") {
            return name.ends_with(suffix);
        }
        name == pattern
    }

    /// 聚合指标
    fn aggregate_metrics(&self, events: &[BpftraceRawEvent]) -> HashMap<String, f64> {
        let mut metrics = HashMap::new();

        if events.is_empty() {
            return metrics;
        }

        // 计数
        metrics.insert("event_count".to_string(), events.len() as f64);

        // 提取延迟指标
        let latencies: Vec<f64> = events
            .iter()
            .filter_map(|e| {
                for alias in &self.config.field_mapping.latency_field_aliases {
                    if let Some(Value::Number(n)) = e.fields.get(alias) {
                        if let Some(v) = n.as_f64() {
                            return Some(v);
                        }
                    }
                }
                None
            })
            .collect();

        if !latencies.is_empty() {
            let sum: f64 = latencies.iter().sum();
            let avg = sum / latencies.len() as f64;
            let min = latencies.iter().cloned().fold(f64::INFINITY, f64::min);
            let max = latencies.iter().cloned().fold(0f64, f64::max);

            metrics.insert("latency_avg".to_string(), avg);
            metrics.insert("latency_min".to_string(), min);
            metrics.insert("latency_max".to_string(), max);
            metrics.insert("latency_p50".to_string(), percentile(&latencies, 50.0));
            metrics.insert("latency_p99".to_string(), percentile(&latencies, 99.0));
        }

        // 提取字节指标
        let bytes: Vec<f64> = events
            .iter()
            .filter_map(|e| {
                for alias in &self.config.field_mapping.bytes_field_aliases {
                    if let Some(Value::Number(n)) = e.fields.get(alias) {
                        if let Some(v) = n.as_f64() {
                            return Some(v);
                        }
                    }
                }
                None
            })
            .collect();

        if !bytes.is_empty() {
            let total: f64 = bytes.iter().sum();
            metrics.insert("bytes_total".to_string(), total);
            metrics.insert("bytes_avg".to_string(), total / bytes.len() as f64);
        }

        // 应用指标过滤
        if !self.config.metric_whitelist.is_empty() || !self.config.metric_blacklist.is_empty() {
            metrics.retain(|name, _| self.is_metric_allowed(name));
        }

        metrics
    }
}

/// 解析 bpftrace 脚本路径
///
/// 按优先级搜索：源码相对路径（开发模式） → 系统路径 `/usr/share/podflow/bpftrace/`
/// 确保部署环境下优先使用系统安装的脚本，开发环境回退到源码目录。
/// 返回的脚本路径为绝对路径，避免拼接时产生双前缀。
pub fn resolve_script_path(relative_path: &str) -> String {
    // 开发模式：直接使用源码相对路径
    let relative = std::path::Path::new(relative_path);
    if relative.exists() {
        if let Ok(absolute) = relative.canonicalize() {
            return absolute.to_string_lossy().to_string();
        }
        return relative_path.to_string();
    }

    // 从相对路径提取文件名部分，如 "scripts/bpftrace/block_io/io_latency.bt" -> "block_io/io_latency.bt"
    let trimmed = relative_path.trim_start_matches("scripts/bpftrace/");

    // 回退到系统路径（部署模式）
    let system_path = format!("/usr/share/podflow/bpftrace/{}", trimmed);
    let system = std::path::Path::new(&system_path);
    if system.exists() {
        if let Ok(absolute) = system.canonicalize() {
            return absolute.to_string_lossy().to_string();
        }
        return system_path;
    }

    // 都不存在时回退到相对路径并告警；daemon 模式下调用方应检查绝对路径。
    tracing::warn!(
        "bpftrace script not found as absolute path, falling back to relative path: {}",
        relative_path
    );
    relative_path.to_string()
}

use crate::types::evidence::CollectionError;

/// 结束 bpftrace 子进程：读 stderr、等待退出码，并统一校验输出。
///
/// * `child`    – 已启动的 bpftrace 子进程
/// * `parsed`   – 已解析出的数据行/事件数
///
/// 返回 stderr 文本行；失败时返回 `CollectionError`，
/// 错误码分别为 `BPFTRACE_EXIT_NONZERO` 或 `BPFTRACE_NO_OUTPUT`。
/// 判断事件类型是否为控制行（start/stats/end）。
///
/// 控制行不携带业务数据，但证明 bpftrace 已正常启动/运行，用于在健康窗口内
/// 0 数据事件时区分“合法无数据”与“完全没有输出”。
pub fn is_control_event_type(event_type: &str) -> bool {
    matches!(event_type, "start" | "stats" | "end")
}

/// 根据退出码、已解析行数、是否见过控制行和 stderr 内容统一校验结果。
///
/// * `expected_stop` 为 true 时表示这是由采集器主动终止的窗口：信号终止
///   （exit_code 为 None）或退出码 0 均属正常，只有遇到非零退出码才报错。
fn check_bpftrace_result(
    exit_code: Option<i32>,
    parsed: usize,
    saw_control_line: bool,
    expected_stop: bool,
    stderr_lines: Vec<String>,
) -> Result<Vec<String>, CollectionError> {
    let success = if expected_stop {
        // 主动停止场景：收到信号（None）或 0 都正常
        exit_code.is_none_or(|c| c == 0)
    } else {
        // 非主动停止：必须有明确 0 退出码
        exit_code == Some(0)
    };

    if !success {
        return Err(CollectionError {
            code: "BPFTRACE_EXIT_NONZERO".into(),
            message: if stderr_lines.is_empty() {
                if exit_code.is_none() {
                    "bpftrace terminated by signal".to_string()
                } else {
                    format!("bpftrace exited with non-zero status: {:?}", exit_code)
                }
            } else {
                stderr_lines.join("\n")
            },
            retryable: Some(false),
            detail: Some(serde_json::json!({ "exit_code": exit_code })),
        });
    }

    // NO_OUTPUT：只有在既没有解析到数据、也没有收到任何控制行时才报错。
    // 阈值型/健康窗口内 0 数据事件是合法结果。
    if parsed == 0 && !saw_control_line {
        return Err(CollectionError {
            code: "BPFTRACE_NO_OUTPUT".into(),
            message: "bpftrace produced no usable output".into(),
            retryable: Some(false),
            detail: None,
        });
    }

    Ok(stderr_lines)
}

/// 结束 bpftrace 子进程：优雅 SIGINT、强制 SIGKILL、有界读取 stderr 并校验结果。
///
/// * `child`         – 已启动的 bpftrace 子进程
/// * `parsed`        – 已解析出的数据行/事件数
/// * `saw_control_line` – 本次窗口中是否收到过 start/stats/end 控制行
/// * `expected_stop` – 是否由我方主动结束（超时 break 后调用应为 true）
///
/// 返回 stderr 文本行；失败时返回 `CollectionError`，
/// 错误码分别为 `BPFTRACE_EXIT_NONZERO`、`BPFTRACE_NO_OUTPUT` 或 `BPFTRACE_WAIT_FAILED`。
///
/// # 终止策略说明
/// 采用 SIGINT（而非 SIGKILL）作为首选终止信号：
/// - 当启动形式为 `sudo bpftrace ...` 时，sudo 会把 SIGINT 转发给实际 bpftrace 进程，
///   bpftrace 收到 SIGINT 后执行 END 探针并正常退出，避免产生持有 stderr 写端的孤儿进程。
/// - 当不使用 sudo 直接启动 bpftrace 时，SIGINT 同样会触发 END 正常退出。
/// - 若 SIGINT 未在 deadline 内结束，再降级为 SIGKILL 强制回收。
pub fn finalize_bpftrace_child(
    mut child: std::process::Child,
    parsed: usize,
    saw_control_line: bool,
    expected_stop: bool,
) -> Result<Vec<String>, CollectionError> {
    use std::thread;

    // 1) 先尝试优雅 SIGINT，仅在进程仍在运行且尚未退出时发送。
    let pid = child.id() as i32;
    if let Ok(None) = child.try_wait() {
        unsafe {
            // sudo 会转发 SIGINT 给 bpftrace；bpftrace 收到 SIGINT 后执行 END 正常退出。
            libc::kill(pid, libc::SIGINT);
        }
    }

    // 2) 等待进程退出，带 deadline，避免无限阻塞。
    let mut last_status: Option<std::process::ExitStatus> = None;
    let wait_deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < wait_deadline {
        if let Ok(Some(status)) = child.try_wait() {
            last_status = Some(status);
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }

    // 3) 如果仍未退出，发送 SIGKILL 强制终止并继续等待。
    if last_status.is_none() {
        let _ = child.kill();
        let kill_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < kill_deadline {
            if let Ok(Some(status)) = child.try_wait() {
                last_status = Some(status);
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    // 4) 若仍无法获取状态，说明 wait 异常。
    let status = match last_status {
        Some(s) => s,
        None => {
            return Err(CollectionError {
                code: "BPFTRACE_WAIT_FAILED".into(),
                message: "bpftrace process did not exit after SIGINT/SIGKILL".into(),
                retryable: Some(false),
                detail: None,
            });
        }
    };

    // 5) 带 deadline 读取 stderr。先确保进程已停止，再用非阻塞 IO  drain 残留。
    let stderr_lines = if let Some(stderr) = child.stderr.take() {
        drain_stderr_with_deadline(stderr, Duration::from_millis(500))
    } else {
        Vec::new()
    };

    check_bpftrace_result(
        status.code(),
        parsed,
        saw_control_line,
        expected_stop,
        stderr_lines,
    )
}

/// 将 stderr 管道设为非阻塞，在 deadline 内 drain 所有残留行。
fn drain_stderr_with_deadline(
    stderr: std::process::ChildStderr,
    deadline: Duration,
) -> Vec<String> {
    use std::io::Read;
    use std::os::unix::io::AsRawFd;

    // 设为非阻塞模式，避免孤儿进程持有写端时 read 无限挂起。
    // fcntl 失败时无法保证非阻塞，直接跳过 drain 并记录，避免退回到无界阻塞读。
    let fd = stderr.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
    if flags < 0 {
        eprintln!("bpftrace stderr fcntl(F_GETFL) failed, skipping drain");
        return Vec::new();
    }
    unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };

    let start = Instant::now();
    let mut output = String::new();

    let mut stderr = stderr;
    while start.elapsed() < deadline {
        let mut buf = [0u8; 4096];
        match stderr.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                output.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::Interrupted =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => break,
        }
    }

    output
        .lines()
        .map(|s| s.to_string())
        .filter(|s| !s.trim().is_empty())
        .collect()
}

/// 计算百分位数
fn percentile(sorted_data: &[f64], p: f64) -> f64 {
    if sorted_data.is_empty() {
        return 0.0;
    }
    let mut sorted = sorted_data.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

    let index = (p / 100.0) * (sorted.len() as f64 - 1.0);
    let lower = index.floor() as usize;
    let upper = index.ceil() as usize;

    if lower == upper {
        sorted[lower]
    } else {
        let weight = index - lower as f64;
        sorted[lower] * (1.0 - weight) + sorted[upper] * weight
    }
}

/// 便捷函数：执行标准block_io采集
pub fn collect_block_io(script_path: &str, duration_sec: u64) -> BpftraceCollectionResult {
    let config = BpftraceCollectionConfig {
        script_path: script_path.to_string(),
        duration_sec,
        field_mapping: FieldMappingConfig {
            latency_field_aliases: vec!["latency_us".to_string()],
            bytes_field_aliases: vec!["bytes".to_string()],
            ..Default::default()
        },
        ..Default::default()
    };
    let adapter = BpftraceAdapter::new(config);
    adapter.collect()
}

/// 便捷函数：执行标准network采集
pub fn collect_network(script_path: &str, duration_sec: u64) -> BpftraceCollectionResult {
    let config = BpftraceCollectionConfig {
        script_path: script_path.to_string(),
        duration_sec,
        field_mapping: FieldMappingConfig {
            latency_field_aliases: vec!["latency_us".to_string(), "latency_ms".to_string()],
            ..Default::default()
        },
        ..Default::default()
    };
    let adapter = BpftraceAdapter::new(config);
    adapter.collect()
}

/// 便捷函数：执行标准 softirq 采集
pub fn collect_softirq(script_path: &str, duration_sec: u64) -> BpftraceCollectionResult {
    let config = BpftraceCollectionConfig {
        script_path: script_path.to_string(),
        duration_sec,
        field_mapping: FieldMappingConfig {
            latency_field_aliases: vec!["latency_us".to_string(), "wait_us".to_string()],
            ..Default::default()
        },
        ..Default::default()
    };
    let mut result = {
        let adapter = BpftraceAdapter::new(config);
        adapter.collect()
    };
    // 注入 softirq 特有指标
    let softirq_metrics = aggregate_softirq_metrics(&result.events);
    result.metrics.extend(softirq_metrics);
    result
}

/// 聚合软中断特有指标
///
/// 从 raw events 中提取 softirq 维度指标：
/// - net_rx_softirq_rate: NET_RX 软中断速率（次/秒）
/// - net_tx_softirq_rate: NET_TX 软中断速率（次/秒）
/// - softirq_latency_p99_us: 软中断处理延迟 P99
/// - softirq_latency_max_us: 软中断处理延迟最大值
/// - ksoftirqd_wakeup_rate: ksoftirqd 唤醒频率
/// - cpu_imbalance_ratio: CPU 软中断分布不均衡度
/// - skb_drop_count: skb 丢包总数
fn aggregate_softirq_metrics(events: &[BpftraceRawEvent]) -> HashMap<String, f64> {
    let mut metrics = HashMap::new();

    if events.is_empty() {
        return metrics;
    }

    // 收集延迟数据
    let mut latencies: Vec<f64> = Vec::new();
    let mut net_rx_count: u64 = 0;
    let mut net_tx_count: u64 = 0;
    let mut ksoftirqd_wakeups: u64 = 0;
    let mut vec_counts: HashMap<String, u64> = HashMap::new();

    // 计算时间跨度（用于计算速率）
    let first_ts = events.first().and_then(|e| e.timestamp_ms).unwrap_or(0);
    let last_ts = events.last().and_then(|e| e.timestamp_ms).unwrap_or(0);
    let duration_secs = if last_ts > first_ts {
        ((last_ts - first_ts) as f64 / 1000.0).max(1.0)
    } else {
        5.0 // 默认 5 秒
    };

    for event in events {
        match event.event_type {
            BpftraceEventType::SoftirqLatency => {
                // 提取延迟
                if let Some(serde_json::Value::Number(n)) = event.fields.get("latency_us") {
                    if let Some(v) = n.as_f64() {
                        latencies.push(v);
                    }
                }
                // 按 vec 类型计数
                if let Some(serde_json::Value::String(vec_name)) = event.fields.get("vec_name") {
                    *vec_counts.entry(vec_name.clone()).or_insert(0) += 1;
                }
                if let Some(serde_json::Value::Number(v)) = event.fields.get("vec") {
                    if let Some(vec_num) = v.as_u64() {
                        match vec_num {
                            3 => net_rx_count += 1,
                            4 => net_tx_count += 1,
                            _ => {}
                        }
                    }
                }
            }
            BpftraceEventType::KsoftirqdWakeup => {
                ksoftirqd_wakeups += 1;
                // 也提取等待时间
                if let Some(serde_json::Value::Number(n)) = event.fields.get("wait_us") {
                    if let Some(v) = n.as_f64() {
                        latencies.push(v);
                    }
                }
            }
            _ => {}
        }
    }

    // 软中断速率
    metrics.insert(
        "net_rx_softirq_rate".to_string(),
        net_rx_count as f64 / duration_secs,
    );
    metrics.insert(
        "net_tx_softirq_rate".to_string(),
        net_tx_count as f64 / duration_secs,
    );
    metrics.insert(
        "total_softirq_rate".to_string(),
        (net_rx_count + net_tx_count) as f64 / duration_secs,
    );

    // 软中断延迟统计
    if !latencies.is_empty() {
        latencies.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let sum: f64 = latencies.iter().sum();
        let avg = sum / latencies.len() as f64;
        let max = latencies.last().copied().unwrap_or(0.0);
        let p99 = percentile(&latencies, 99.0);
        let p95 = percentile(&latencies, 95.0);
        let p50 = percentile(&latencies, 50.0);

        metrics.insert("softirq_latency_avg_us".to_string(), avg);
        metrics.insert("softirq_latency_max_us".to_string(), max);
        metrics.insert("softirq_latency_p99_us".to_string(), p99);
        metrics.insert("softirq_latency_p95_us".to_string(), p95);
        metrics.insert("softirq_latency_p50_us".to_string(), p50);

        // 超过 1ms 的延迟事件占比
        let high_latency_count = latencies.iter().filter(|&&v| v > 1000.0).count();
        metrics.insert(
            "softirq_high_latency_ratio".to_string(),
            high_latency_count as f64 / latencies.len() as f64,
        );
    }

    // ksoftirqd 活动指标
    metrics.insert(
        "ksoftirqd_wakeup_rate".to_string(),
        ksoftirqd_wakeups as f64 / duration_secs,
    );

    // 按 vec 类型的事件计数
    for (vec_name, count) in &vec_counts {
        metrics.insert(
            format!("softirq_vec_{}_count", vec_name.to_lowercase()),
            *count as f64,
        );
    }

    metrics
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_field_mapping_default() {
        let config = FieldMappingConfig::default();
        assert_eq!(config.event_type_field, "type");
        assert_eq!(config.timestamp_field, "ts_ms");
        assert_eq!(config.pid_field, "pid");
        assert_eq!(config.comm_field, "comm");
    }

    #[test]
    fn test_parse_event_type() {
        assert_eq!(
            BpftraceEventType::from("io_complete"),
            BpftraceEventType::IoComplete
        );
        assert_eq!(
            BpftraceEventType::from("tcp_connect"),
            BpftraceEventType::TcpConnect
        );
        assert_eq!(
            BpftraceEventType::from("softirq_latency"),
            BpftraceEventType::SoftirqLatency
        );
        assert_eq!(
            BpftraceEventType::from("ksoftirqd_wakeup"),
            BpftraceEventType::KsoftirqdWakeup
        );
        assert_eq!(
            BpftraceEventType::from("softirq_stats"),
            BpftraceEventType::SoftirqStats
        );
        assert_eq!(
            BpftraceEventType::from("unknown"),
            BpftraceEventType::Unknown("unknown".to_string())
        );
    }

    #[test]
    fn test_percentile() {
        let data = vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0];
        assert_eq!(percentile(&data, 50.0), 5.5);
        assert_eq!(percentile(&data, 0.0), 1.0);
        assert_eq!(percentile(&data, 100.0), 10.0);
    }

    #[test]
    fn test_aggregate_metrics() {
        let config = BpftraceCollectionConfig::default();
        let adapter = BpftraceAdapter::new(config);

        let events = vec![
            BpftraceRawEvent {
                event_type: BpftraceEventType::IoComplete,
                timestamp_ms: Some(1000),
                pid: Some(1234),
                comm: Some("test".to_string()),
                fields: {
                    let mut m = HashMap::new();
                    m.insert("latency_us".to_string(), json!(100.0));
                    m.insert("bytes".to_string(), json!(4096));
                    m
                },
            },
            BpftraceRawEvent {
                event_type: BpftraceEventType::IoComplete,
                timestamp_ms: Some(1001),
                pid: Some(1234),
                comm: Some("test".to_string()),
                fields: {
                    let mut m = HashMap::new();
                    m.insert("latency_us".to_string(), json!(200.0));
                    m.insert("bytes".to_string(), json!(8192));
                    m
                },
            },
        ];

        let metrics = adapter.aggregate_metrics(&events);
        assert_eq!(metrics.get("event_count"), Some(&2.0));
        assert_eq!(metrics.get("bytes_total"), Some(&12288.0));
        assert_eq!(metrics.get("latency_avg"), Some(&150.0));
    }

    #[test]
    fn test_aggregate_softirq_metrics() {
        let events = vec![
            BpftraceRawEvent {
                event_type: BpftraceEventType::SoftirqLatency,
                timestamp_ms: Some(1000),
                pid: Some(0),
                comm: Some("swapper/0".to_string()),
                fields: {
                    let mut m = HashMap::new();
                    m.insert("latency_us".to_string(), json!(500.0));
                    m.insert("vec".to_string(), json!(3));
                    m.insert("vec_name".to_string(), json!("NET_RX"));
                    m.insert("cpu".to_string(), json!(0));
                    m
                },
            },
            BpftraceRawEvent {
                event_type: BpftraceEventType::SoftirqLatency,
                timestamp_ms: Some(2000),
                pid: Some(0),
                comm: Some("swapper/1".to_string()),
                fields: {
                    let mut m = HashMap::new();
                    m.insert("latency_us".to_string(), json!(1500.0));
                    m.insert("vec".to_string(), json!(3));
                    m.insert("vec_name".to_string(), json!("NET_RX"));
                    m.insert("cpu".to_string(), json!(1));
                    m
                },
            },
            BpftraceRawEvent {
                event_type: BpftraceEventType::SoftirqLatency,
                timestamp_ms: Some(3000),
                pid: Some(0),
                comm: Some("swapper/0".to_string()),
                fields: {
                    let mut m = HashMap::new();
                    m.insert("latency_us".to_string(), json!(200.0));
                    m.insert("vec".to_string(), json!(4));
                    m.insert("vec_name".to_string(), json!("NET_TX"));
                    m.insert("cpu".to_string(), json!(0));
                    m
                },
            },
            BpftraceRawEvent {
                event_type: BpftraceEventType::KsoftirqdWakeup,
                timestamp_ms: Some(4000),
                pid: Some(45),
                comm: Some("ksoftirqd/0".to_string()),
                fields: {
                    let mut m = HashMap::new();
                    m.insert("wait_us".to_string(), json!(800.0));
                    m
                },
            },
        ];

        let metrics = aggregate_softirq_metrics(&events);

        // 速率检查 (时间跨度 3 秒)
        assert!(metrics.get("net_rx_softirq_rate").unwrap() > &0.0);
        assert!(metrics.get("net_tx_softirq_rate").unwrap() > &0.0);
        assert!(metrics.get("total_softirq_rate").unwrap() > &0.0);

        // 延迟统计
        assert_eq!(metrics.get("softirq_latency_max_us"), Some(&1500.0));
        // p99 线性插值，4 个元素 [200,500,800,1500] 的 p99 约 1479
        assert!(metrics.get("softirq_latency_p99_us").unwrap() >= &1400.0);
        assert!(metrics.get("softirq_high_latency_ratio").unwrap() > &0.0);

        // ksoftirqd 指标
        assert!(metrics.get("ksoftirqd_wakeup_rate").unwrap() > &0.0);

        // vec 类型计数
        assert_eq!(metrics.get("softirq_vec_net_rx_count"), Some(&2.0));
        assert_eq!(metrics.get("softirq_vec_net_tx_count"), Some(&1.0));
    }

    #[test]
    fn test_resolve_script_path_dev_mode() {
        // 开发模式下源码相对路径存在则直接返回
        let path = resolve_script_path("scripts/bpftrace/templates/syscall_latency.bt");
        assert!(path.ends_with("scripts/bpftrace/templates/syscall_latency.bt"));
        // 返回的脚本路径应为绝对路径
        assert!(std::path::Path::new(&path).is_absolute());
    }

    #[test]
    fn test_resolve_script_path_system_fallback() {
        // 不存在的脚本应仍返回相对路径（让上层报错），而不是 panic
        let path = resolve_script_path("scripts/bpftrace/nonexistent.bt");
        assert!(path.ends_with("scripts/bpftrace/nonexistent.bt"));
    }

    #[test]
    fn test_check_bpftrace_result_nonzero() {
        let result = check_bpftrace_result(Some(1), 0, false, true, vec!["bpftrace failed".into()]);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert_eq!(err.code, "BPFTRACE_EXIT_NONZERO");
        assert!(err.message.contains("bpftrace failed"));
    }

    #[test]
    fn test_check_bpftrace_result_no_output() {
        let result = check_bpftrace_result(Some(0), 0, false, true, vec![]);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().code, "BPFTRACE_NO_OUTPUT");
    }

    #[test]
    fn test_check_bpftrace_result_control_line_no_data_is_success() {
        // 收到控制行但 0 数据事件：健康窗口内的合法结果
        let result = check_bpftrace_result(Some(0), 0, true, true, vec![]);
        assert!(result.is_ok());
    }

    #[test]
    fn test_finalize_bpftrace_child_expected_stop() {
        // 模拟 bpftrace 输出控制行后长时间 sleep，采集器主动停止。
        // 用 sh 代替真实 bpftrace/sudo，验证 finalize 不会误报并能在限定时间内返回。
        let child = std::process::Command::new("sh")
            .arg("-c")
            .arg("echo '{\"type\":\"start\"}'; sleep 30")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("failed to spawn sh");

        // 让控制行有机会输出
        std::thread::sleep(std::time::Duration::from_millis(100));

        let result = std::panic::catch_unwind(|| finalize_bpftrace_child(child, 0, true, true));

        assert!(result.is_ok(), "finalize_bpftrace_child should not panic");
        let inner = result.unwrap();
        assert!(
            inner.is_ok(),
            "expected stop with control line should return Ok: {:?}",
            inner
        );
    }

    #[test]
    fn test_finalize_bpftrace_child_unexpected_nonzero_exit() {
        // 模拟 bpftrace 意外非零退出
        let child = std::process::Command::new("sh")
            .arg("-c")
            .arg("echo '{\"type\":\"start\"}'; exit 1")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("failed to spawn sh");

        // 等待子进程自然退出
        std::thread::sleep(std::time::Duration::from_millis(200));

        let result = finalize_bpftrace_child(child, 0, false, false);
        assert!(
            result.is_err(),
            "unexpected non-zero exit should return Err"
        );
        assert_eq!(result.unwrap_err().code, "BPFTRACE_EXIT_NONZERO");
    }

    #[test]
    fn test_finalize_bpftrace_child_signal_death_is_failure() {
        // 模拟 bpftrace 在窗口内被 OOM killer 或 SIGSEGV 崩溃提前退出：
        // 输出 start 控制行后自杀，EOF 提前退出且非预期停止，应判为失败。
        let child = std::process::Command::new("sh")
            .arg("-c")
            .arg("echo '{\"type\":\"start\"}'; sleep 0.2; kill -SEGV $$")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("failed to spawn sh");

        // 让子进程有时间输出 start 并自杀
        std::thread::sleep(std::time::Duration::from_millis(500));

        let result = finalize_bpftrace_child(child, 0, true, false);
        assert!(
            result.is_err(),
            "signal death before expected stop should return Err"
        );
        assert_eq!(result.unwrap_err().code, "BPFTRACE_EXIT_NONZERO");
    }

    #[test]
    fn test_finalize_bpftrace_child_no_output_any_line() {
        // 没有任何输出行，0 数据，应返回 NO_OUTPUT
        let child = std::process::Command::new("sh")
            .arg("-c")
            .arg("exit 0")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("failed to spawn sh");

        std::thread::sleep(std::time::Duration::from_millis(50));

        let result = finalize_bpftrace_child(child, 0, false, true);
        assert!(result.is_err(), "no output should return Err");
        assert_eq!(result.unwrap_err().code, "BPFTRACE_NO_OUTPUT");
    }

    #[test]
    fn test_finalize_bpftrace_child_control_line_no_data_is_success() {
        // 有控制行无数据：应返回 success（不挂起）
        let child = std::process::Command::new("sh")
            .arg("-c")
            .arg("echo '{\"type\":\"start\"}'; sleep 30")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("failed to spawn sh");

        std::thread::sleep(std::time::Duration::from_millis(100));

        let result = finalize_bpftrace_child(child, 0, true, true);
        assert!(result.is_ok(), "control line + no data should be success");
    }
}
