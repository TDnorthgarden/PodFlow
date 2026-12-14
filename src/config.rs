//! 配置管理模块
//!
//! 支持从 YAML 配置文件读取服务配置

use crate::ai::AiAdapterConfig;
use crate::api::condition::{ComparisonOperator, ConditionTriggerConfig, ThresholdRule};
use crate::publisher::alert_adapter::ChannelConfig;
use crate::publisher::AlertPlatformConfig;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

/// NRI (Node Resource Interface) 配置
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NriConfig {
    /// 是否启用 containerd NRI 插件
    #[serde(default = "default_nri_enabled")]
    pub enabled: bool,
    /// NRI 接入协议：official（官方 ttrpc）或 legacy（原 gRPC）
    #[serde(default = "default_nri_protocol")]
    pub protocol: String,
    /// 插件监听的 Unix Socket 路径（仅 legacy 使用）
    #[serde(default = "default_nri_socket_path")]
    pub socket_path: String,
    /// 插件名称
    #[serde(default = "default_nri_plugin_name")]
    pub plugin_name: String,
    /// 插件索引 (00-99)
    #[serde(default = "default_nri_plugin_idx")]
    pub plugin_idx: String,
    /// NRI 协议版本
    #[serde(default = "default_nri_version")]
    pub nri_version: String,
    /// 是否向 containerd 自动注册
    #[serde(default = "default_true")]
    pub auto_register: bool,
    /// containerd NRI Runtime Socket 路径
    #[serde(default = "default_nri_runtime_socket_path")]
    pub runtime_socket_path: String,
    /// 重试配置
    #[serde(default)]
    pub retry: NriRetryConfig,
    /// 熔断器配置
    #[serde(default)]
    pub circuit_breaker: NriCircuitBreakerConfig,
    /// NRI V3 特定配置
    #[serde(default)]
    pub v3: NriV3ConfigSection,
}

/// NRI V3 配置段
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct NriV3ConfigSection {
    /// 是否启用 V3 优化
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 持久化配置
    #[serde(default)]
    pub persistence: NriV3PersistConfig,
    /// 批量处理配置
    #[serde(default)]
    pub batch: NriV3BatchConfig,
    /// 是否启用指标收集
    #[serde(default = "default_true")]
    pub enable_metrics: bool,
    /// 预分配容量配置
    #[serde(default)]
    pub capacity: NriV3CapacityConfig,
}

impl NriV3ConfigSection {
    /// 将配置段映射到 NRI V3 运行时配置。
    ///
    /// `master_enabled` 通常传入 `config.nri.enabled`；当主开关或持久化关闭时，
    /// 强制禁用持久化，避免在 NRI 未启用时创建 DB 文件。
    pub fn to_runtime_config(&self, master_enabled: bool) -> crate::collector::nri_v3::NriV3Config {
        let enable_persistence = master_enabled && self.enabled && self.persistence.enabled;

        crate::collector::nri_v3::NriV3Config {
            persistence: crate::collector::nri_persist::PersistConfig {
                db_path: self.persistence.db_path.clone(),
                snapshot_interval_secs: self.persistence.snapshot_interval_secs,
                flush_async: true,
                cache_capacity_mb: 128,
            },
            batch: crate::collector::nri_batch::BatchProcessorConfig {
                batch_size: self.batch.batch_size,
                max_buffer_ms: self.batch.max_buffer_ms,
                max_queue_depth: self.batch.max_queue_depth,
                worker_threads: self.batch.worker_threads,
                enable_priority: self.batch.enable_priority,
                delete_priority_boost: self.batch.delete_priority_boost,
            },
            enable_persistence,
            enable_metrics: self.enable_metrics,
            capacity: crate::collector::nri_v3::CapacityConfig {
                pods: self.capacity.pods,
                containers: self.capacity.containers,
                cgroups: self.capacity.cgroups,
                pids: self.capacity.pids,
            },
        }
    }
}

/// NRI V3 持久化配置
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct NriV3PersistConfig {
    /// 是否启用持久化
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 数据库路径
    #[serde(default = "default_v3_db_path")]
    pub db_path: String,
    /// 快照间隔（秒）
    #[serde(default = "default_snapshot_interval")]
    pub snapshot_interval_secs: u64,
    /// 最大快照数量
    #[serde(default = "default_max_snapshots")]
    pub max_snapshots: u32,
    /// 是否启用压缩
    #[serde(default = "default_true")]
    pub compression: bool,
}

/// NRI V3 批量处理配置
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct NriV3BatchConfig {
    /// 工作线程数
    #[serde(default = "default_worker_threads")]
    pub worker_threads: usize,
    /// 最大队列深度
    #[serde(default = "default_max_queue_depth")]
    pub max_queue_depth: usize,
    /// 批量大小
    #[serde(default = "default_batch_size")]
    pub batch_size: usize,
    /// 最大缓冲时间（毫秒）
    #[serde(default = "default_max_buffer_ms")]
    pub max_buffer_ms: u64,
    /// 是否启用优先级
    #[serde(default = "default_true")]
    pub enable_priority: bool,
    /// DELETE 事件优先级加成
    #[serde(default = "default_delete_priority_boost")]
    pub delete_priority_boost: u8,
}

/// NRI V3 容量配置
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct NriV3CapacityConfig {
    /// Pod 数量
    #[serde(default = "default_capacity_pods")]
    pub pods: usize,
    /// 容器数量
    #[serde(default = "default_capacity_containers")]
    pub containers: usize,
    /// Cgroup 数量
    #[serde(default = "default_capacity_cgroups")]
    pub cgroups: usize,
    /// PID 数量
    #[serde(default = "default_capacity_pids")]
    pub pids: usize,
}

fn default_nri_enabled() -> bool {
    true
}
fn default_nri_protocol() -> String {
    "official".to_string()
}
fn default_nri_socket_path() -> String {
    "/var/run/nri/podflow.sock".to_string()
}
fn default_nri_plugin_name() -> String {
    "podflow".to_string()
}
fn default_nri_plugin_idx() -> String {
    "00".to_string()
}
fn default_nri_version() -> String {
    "1.0.0".to_string()
}
fn default_nri_runtime_socket_path() -> String {
    "/var/run/nri/nri.sock".to_string()
}
fn default_true() -> bool {
    true
}

// V3 配置默认值函数
fn default_v3_db_path() -> String {
    "/var/lib/podflow/nri_v3.db".to_string()
}
fn default_snapshot_interval() -> u64 {
    300
}
fn default_max_snapshots() -> u32 {
    10
}
fn default_worker_threads() -> usize {
    2
}
fn default_max_queue_depth() -> usize {
    10000
}
fn default_batch_size() -> usize {
    100
}
fn default_max_buffer_ms() -> u64 {
    100
}
fn default_delete_priority_boost() -> u8 {
    10
}
fn default_capacity_pods() -> usize {
    1000
}
fn default_capacity_containers() -> usize {
    2000
}
fn default_capacity_cgroups() -> usize {
    2000
}
fn default_capacity_pids() -> usize {
    10000
}

/// NRI 重试配置
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NriRetryConfig {
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,
    #[serde(default = "default_initial_delay_ms")]
    pub initial_delay_ms: u64,
    #[serde(default = "default_max_delay_ms")]
    pub max_delay_ms: u64,
    #[serde(default = "default_backoff_multiplier")]
    pub backoff_multiplier: f64,
}

fn default_max_retries() -> u32 {
    5
}
fn default_initial_delay_ms() -> u64 {
    100
}
fn default_max_delay_ms() -> u64 {
    30000
}
fn default_backoff_multiplier() -> f64 {
    2.0
}

impl Default for NriRetryConfig {
    fn default() -> Self {
        Self {
            max_retries: default_max_retries(),
            initial_delay_ms: default_initial_delay_ms(),
            max_delay_ms: default_max_delay_ms(),
            backoff_multiplier: default_backoff_multiplier(),
        }
    }
}

/// NRI 熔断器配置
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NriCircuitBreakerConfig {
    #[serde(default = "default_failure_threshold")]
    pub failure_threshold: u32,
    #[serde(default = "default_reset_timeout_secs")]
    pub reset_timeout_secs: u64,
    #[serde(default = "default_half_open_max_calls")]
    pub half_open_max_calls: u32,
}

fn default_failure_threshold() -> u32 {
    5
}
fn default_reset_timeout_secs() -> u64 {
    30
}
fn default_half_open_max_calls() -> u32 {
    3
}

impl Default for NriCircuitBreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: default_failure_threshold(),
            reset_timeout_secs: default_reset_timeout_secs(),
            half_open_max_calls: default_half_open_max_calls(),
        }
    }
}

impl Default for NriConfig {
    fn default() -> Self {
        Self {
            enabled: default_nri_enabled(),
            protocol: default_nri_protocol(),
            socket_path: default_nri_socket_path(),
            plugin_name: default_nri_plugin_name(),
            plugin_idx: default_nri_plugin_idx(),
            nri_version: default_nri_version(),
            auto_register: default_true(),
            runtime_socket_path: default_nri_runtime_socket_path(),
            retry: NriRetryConfig::default(),
            circuit_breaker: NriCircuitBreakerConfig::default(),
            v3: NriV3ConfigSection::default(),
        }
    }
}

/// 规则配置
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct RulesConfig {
    /// 规则持久化文件路径
    #[serde(default)]
    pub persist_path: Option<String>,
}

/// 主配置结构
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Config {
    /// 服务配置
    #[serde(default)]
    pub server: ServerConfig,
    /// AI 适配器配置
    #[serde(default)]
    pub ai: AiConfig,
    /// 告警平台配置
    #[serde(default)]
    pub alert: AlertConfig,
    /// 条件触发器配置列表
    #[serde(default)]
    pub condition_triggers: Vec<ConditionTriggerConfigDef>,
    /// 输出目录
    #[serde(default = "default_output_dir")]
    pub output_dir: String,
    /// 日志级别
    #[serde(default = "default_log_level")]
    pub log_level: String,
    /// 采集器运行时配置
    #[serde(default)]
    pub collector: CollectorConfig,
    /// NRI 配置
    #[serde(default)]
    pub nri: NriConfig,
    /// 规则管理配置
    #[serde(default)]
    pub rules: RulesConfig,
}

fn default_output_dir() -> String {
    "/var/log/podflow".to_string()
}

fn default_log_level() -> String {
    "info".to_string()
}

impl Default for Config {
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            ai: AiConfig::default(),
            alert: AlertConfig::default(),
            condition_triggers: vec![],
            output_dir: default_output_dir(),
            log_level: default_log_level(),
            collector: CollectorConfig::default(),
            nri: NriConfig::default(),
            rules: RulesConfig::default(),
        }
    }
}

/// 服务器配置
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ServerConfig {
    /// 监听地址
    #[serde(default = "default_bind_address")]
    pub bind_address: String,
    /// 监听端口
    #[serde(default = "default_port")]
    pub port: u16,
    /// API Key 认证（None 表示不启用认证）
    #[serde(default)]
    pub api_key: Option<String>,
    /// API Key 请求头名称
    #[serde(default = "default_api_key_header")]
    pub api_key_header: String,
}

fn default_api_key_header() -> String {
    "X-API-Key".to_string()
}

fn default_bind_address() -> String {
    "0.0.0.0".to_string()
}

fn default_port() -> u16 {
    8080
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind_address: default_bind_address(),
            port: default_port(),
            api_key: None,
            api_key_header: default_api_key_header(),
        }
    }
}

/// AI 配置
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AiConfig {
    /// 是否启用 AI
    #[serde(default)]
    pub enabled: bool,
    /// AI 服务端点
    #[serde(default = "default_ai_endpoint")]
    pub endpoint: String,
    /// API 密钥
    pub api_key: Option<String>,
    /// 模型名称
    #[serde(default = "default_ai_model")]
    pub model: String,
    /// 请求超时（秒）
    #[serde(default = "default_ai_timeout")]
    pub timeout_secs: u64,
    /// 降级模式
    #[serde(default)]
    pub fallback_mode: String,
    /// AI 异步任务队列容量
    #[serde(default = "default_ai_queue_capacity")]
    pub queue_capacity: usize,
}

fn default_ai_queue_capacity() -> usize {
    1000
}

fn default_ai_endpoint() -> String {
    "http://localhost:8080/v1/chat/completions".to_string()
}

fn default_ai_model() -> String {
    "podflow-ai-diagnosis".to_string()
}

fn default_ai_timeout() -> u64 {
    60
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: default_ai_endpoint(),
            api_key: None,
            model: default_ai_model(),
            timeout_secs: default_ai_timeout(),
            fallback_mode: "keep_original".to_string(),
            queue_capacity: default_ai_queue_capacity(),
        }
    }
}

impl From<AiConfig> for AiAdapterConfig {
    fn from(config: AiConfig) -> Self {
        AiAdapterConfig {
            endpoint: config.endpoint,
            api_key: config.api_key.filter(|k| !k.is_empty()),
            timeout_secs: config.timeout_secs,
            max_retries: 2,
            fallback_mode: match config.fallback_mode.as_str() {
                "reduce_confidence" => crate::ai::AiFallbackMode::ReduceConfidence,
                "mark_for_review" => crate::ai::AiFallbackMode::MarkForReview,
                "skip_ai" => crate::ai::AiFallbackMode::SkipAi,
                _ => crate::ai::AiFallbackMode::KeepOriginal,
            },
            model: config.model,
        }
    }
}

/// 告警配置
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AlertConfig {
    /// 是否启用告警推送
    #[serde(default)]
    pub enabled: bool,
    /// 告警平台端点
    #[serde(default = "default_alert_endpoint")]
    pub endpoint: String,
    /// API 密钥
    pub api_key: Option<String>,
    /// 请求超时（秒）
    #[serde(default = "default_alert_timeout")]
    pub timeout_secs: u64,
    /// 最大重试次数
    #[serde(default = "default_alert_retries")]
    pub max_retries: u32,
    /// 重试间隔（毫秒）
    #[serde(default = "default_alert_retry_interval")]
    pub retry_interval_ms: u64,
    /// 多渠道配置
    #[serde(default)]
    pub channels: Vec<ChannelConfig>,
    /// 内联告警规则（与 rules_file 互斥，rules_file 优先）
    #[serde(default)]
    pub rules: Vec<crate::types::alert::AlertRule>,
    /// 外部告警规则文件路径（优先于内联 rules）
    #[serde(default)]
    pub rules_file: Option<String>,
}

fn default_alert_endpoint() -> String {
    "http://localhost:8080/api/v1/alerts".to_string()
}

fn default_alert_timeout() -> u64 {
    30
}

fn default_alert_retries() -> u32 {
    3
}

fn default_alert_retry_interval() -> u64 {
    1000
}

/// 采集器运行时配置
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CollectorConfig {
    /// 采集器模式：in_process、daemon、auto
    #[serde(default = "default_collector_mode")]
    pub mode: String,
    /// Unix socket 路径
    #[serde(default = "default_collector_socket_path")]
    pub socket_path: String,
    /// 是否允许开发模式（sudo）
    #[serde(default = "default_allow_dev_mode")]
    pub allow_dev_mode: bool,
    /// Daemon 不可用时回退策略：none、in_process
    #[serde(default = "default_collector_fallback")]
    pub fallback: String,
    /// cgroup 文件系统根目录
    #[serde(default = "default_cgroup_root")]
    pub cgroup_root: String,
}

fn default_cgroup_root() -> String {
    "/sys/fs/cgroup".to_string()
}

fn default_collector_mode() -> String {
    "in_process".to_string()
}

fn default_collector_socket_path() -> String {
    "/run/podflow/collector.sock".to_string()
}

fn default_allow_dev_mode() -> bool {
    cfg!(debug_assertions) // 仅在debug模式默认允许
}

fn default_collector_fallback() -> String {
    "in_process".to_string()
}

impl Default for CollectorConfig {
    fn default() -> Self {
        Self {
            mode: default_collector_mode(),
            socket_path: default_collector_socket_path(),
            allow_dev_mode: default_allow_dev_mode(),
            fallback: default_collector_fallback(),
            cgroup_root: default_cgroup_root(),
        }
    }
}

impl Default for AlertConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: default_alert_endpoint(),
            api_key: None,
            timeout_secs: default_alert_timeout(),
            max_retries: default_alert_retries(),
            retry_interval_ms: default_alert_retry_interval(),
            channels: Vec::new(),
            rules: Vec::new(),
            rules_file: None,
        }
    }
}

impl AlertConfig {
    /// 如果启用告警且没有配置 channels，则使用旧字段构造默认的 webhook channel
    pub fn fallback_webhook_channel(&self) -> Option<ChannelConfig> {
        if !self.enabled {
            return None;
        }
        if !self.channels.is_empty() {
            return None;
        }
        let mut config = std::collections::HashMap::new();
        config.insert("url".to_string(), self.endpoint.clone());
        if let Some(api_key) = self.api_key.as_ref().filter(|k| !k.is_empty()) {
            config.insert("authorization".to_string(), format!("Bearer {}", api_key));
        }
        config.insert("timeout_secs".to_string(), self.timeout_secs.to_string());
        config.insert("retry_count".to_string(), self.max_retries.to_string());
        config.insert(
            "retry_interval_ms".to_string(),
            self.retry_interval_ms.to_string(),
        );

        Some(ChannelConfig {
            name: "webhook".to_string(),
            channel_type: crate::publisher::alert_adapter::AlertChannelType::Webhook,
            enabled: true,
            config,
        })
    }

    /// 解析最终生效的告警规则。
    ///
    /// 返回值为 `(rules, configured)`：
    /// - 如果配置了 `rules_file`，从文件加载并返回 `configured=true`；
    /// - 否则使用内联 `rules`，仅当 `rules_file` 存在或内联规则非空时 `configured=true`；
    /// - 解析失败返回 `Err`。
    pub fn resolved_alert_rules(
        &self,
    ) -> Result<(Vec<crate::types::alert::AlertRule>, bool), ConfigError> {
        if let Some(ref path) = self.rules_file {
            let content = std::fs::read_to_string(path)?;
            let rule_config = crate::types::alert::AlertRuleConfig::from_yaml(&content)?;
            return Ok((rule_config.rules, true));
        }

        let configured = !self.rules.is_empty();
        Ok((self.rules.clone(), configured))
    }
}

#[allow(deprecated)]
impl From<AlertConfig> for AlertPlatformConfig {
    fn from(config: AlertConfig) -> Self {
        AlertPlatformConfig {
            endpoint: config.endpoint,
            api_key: config.api_key,
            timeout_secs: config.timeout_secs,
            max_retries: config.max_retries,
            retry_interval_ms: config.retry_interval_ms,
        }
    }
}

/// 阈值规则定义（配置文件格式）
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ThresholdRuleDef {
    /// 指标名称
    pub metric_name: String,
    /// 证据类型
    pub evidence_type: String,
    /// 操作符字符串
    pub operator: String,
    /// 阈值
    pub threshold: f64,
    /// 描述
    #[serde(default)]
    pub description: String,
}

impl From<ThresholdRuleDef> for ThresholdRule {
    fn from(def: ThresholdRuleDef) -> Self {
        ThresholdRule {
            metric_name: def.metric_name,
            evidence_type: def.evidence_type,
            operator: ComparisonOperator::from_str(&def.operator)
                .unwrap_or(ComparisonOperator::GreaterThan),
            threshold: def.threshold,
            description: def.description,
        }
    }
}

/// 条件触发器配置定义（配置文件格式）
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ConditionTriggerConfigDef {
    /// 触发器 ID
    pub trigger_id: String,
    /// 条件名称
    pub name: String,
    /// 目标 Pod UID
    pub pod_uid: String,
    /// 目标 cgroup ID（可选）
    pub cgroup_id: Option<String>,
    /// 目标命名空间
    pub namespace: String,
    /// Pod 名称
    pub pod_name: String,
    /// 需要监控的证据类型
    pub evidence_types: Vec<String>,
    /// 阈值规则列表
    pub thresholds: Vec<ThresholdRuleDef>,
    /// 检查间隔（秒）
    #[serde(default = "default_check_interval")]
    pub check_interval_sec: u64,
    /// 采集时间窗长度（毫秒）
    #[serde(default = "default_collection_window")]
    pub collection_window_ms: i64,
    /// 幂等键前缀
    #[serde(default = "default_idempotency_prefix")]
    pub idempotency_prefix: String,
    /// 冷却期（毫秒）
    #[serde(default = "default_cooldown")]
    pub cooldown_ms: i64,
}

fn default_check_interval() -> u64 {
    30
}

fn default_collection_window() -> i64 {
    5000
}

fn default_idempotency_prefix() -> String {
    "condition".to_string()
}

fn default_cooldown() -> i64 {
    60000
}

impl From<ConditionTriggerConfigDef> for ConditionTriggerConfig {
    fn from(def: ConditionTriggerConfigDef) -> Self {
        ConditionTriggerConfig {
            trigger_id: def.trigger_id,
            name: def.name,
            pod_uid: def.pod_uid,
            cgroup_id: def.cgroup_id,
            namespace: def.namespace,
            pod_name: def.pod_name,
            evidence_types: def.evidence_types,
            thresholds: def.thresholds.into_iter().map(Into::into).collect(),
            check_interval_sec: def.check_interval_sec,
            collection_window_ms: def.collection_window_ms,
            idempotency_prefix: def.idempotency_prefix,
        }
    }
}

impl Config {
    /// 从 YAML 文件加载配置
    pub fn from_file<P: AsRef<Path>>(path: P) -> Result<Self, ConfigError> {
        let content = fs::read_to_string(path)?;
        let config: Config = serde_yaml::from_str(&content)?;
        Ok(config)
    }

    /// 从 YAML 字符串加载配置
    // Intentional named constructor that returns our ConfigError; FromStr would not
    // match this error type ergonomically for callers.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(content: &str) -> Result<Self, ConfigError> {
        let config: Config = serde_yaml::from_str(content)?;
        Ok(config)
    }

    /// 保存配置到 YAML 文件
    pub fn save_to_file<P: AsRef<Path>>(&self, path: P) -> Result<(), ConfigError> {
        let yaml = serde_yaml::to_string(self)?;
        fs::write(path, yaml)?;
        Ok(())
    }

    /// 创建默认配置文件示例
    pub fn create_example_config() -> Self {
        Config {
            server: ServerConfig::default(),
            ai: AiConfig {
                enabled: true,
                endpoint: "http://localhost:8080/v1/chat/completions".to_string(),
                api_key: Some("your-api-key-here".to_string()),
                model: "podflow-ai-diagnosis".to_string(),
                timeout_secs: 60,
                fallback_mode: "keep_original".to_string(),
                queue_capacity: default_ai_queue_capacity(),
            },
            alert: AlertConfig {
                enabled: true,
                endpoint: "http://localhost:8080/api/v1/alerts".to_string(),
                api_key: Some("your-alert-api-key".to_string()),
                timeout_secs: 30,
                max_retries: 3,
                retry_interval_ms: 1000,
                channels: vec![],
                rules: Vec::new(),
                rules_file: None,
            },
            condition_triggers: vec![ConditionTriggerConfigDef {
                trigger_id: "io-latency-trigger".to_string(),
                name: "I/O 延迟异常检测".to_string(),
                pod_uid: "example-pod-001".to_string(),
                cgroup_id: Some("example-cgroup-001".to_string()),
                namespace: "default".to_string(),
                pod_name: "example-pod".to_string(),
                evidence_types: vec!["block_io".to_string(), "syscall_latency".to_string()],
                thresholds: vec![ThresholdRuleDef {
                    metric_name: "io_latency_p99_ms".to_string(),
                    evidence_type: "block_io".to_string(),
                    operator: ">".to_string(),
                    threshold: 100.0,
                    description: "I/O 延迟 P99 超过 100ms".to_string(),
                }],
                check_interval_sec: 30,
                collection_window_ms: 5000,
                idempotency_prefix: "condition".to_string(),
                cooldown_ms: 60000,
            }],
            output_dir: default_output_dir(),
            log_level: "info".to_string(),
            collector: CollectorConfig::default(),
            nri: NriConfig::default(),
            rules: RulesConfig::default(),
        }
    }
}

/// 配置错误
#[derive(Debug)]
pub enum ConfigError {
    Io(std::io::Error),
    Yaml(serde_yaml::Error),
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConfigError::Io(e) => write!(f, "IO error: {}", e),
            ConfigError::Yaml(e) => write!(f, "YAML error: {}", e),
        }
    }
}

impl std::error::Error for ConfigError {}

impl From<std::io::Error> for ConfigError {
    fn from(e: std::io::Error) -> Self {
        ConfigError::Io(e)
    }
}

impl From<serde_yaml::Error> for ConfigError {
    fn from(e: serde_yaml::Error) -> Self {
        ConfigError::Yaml(e)
    }
}

impl Config {
    /// 从文件重新加载配置（用于 SIGHUP 热重载）
    pub fn reload(&mut self) -> Result<(), ConfigError> {
        // 尝试从多个路径加载配置文件
        let config_paths = vec![
            "podflow.yaml",
            "/etc/podflow/config.yaml",
            "config/podflow.yaml",
        ];

        for path in &config_paths {
            if std::path::Path::new(path).exists() {
                let content = std::fs::read_to_string(path)?;
                let new_config: Config = serde_yaml::from_str(&content)?;

                // 更新当前配置（保留一些运行时状态）
                *self = new_config;

                tracing::info!("Configuration reloaded from: {}", path);
                return Ok(());
            }
        }

        // 如果没有找到配置文件，检查环境变量（新名 PODFLOW_CONFIG，兼容旧名 NUTS_CONFIG）
        if let Some(config_path) = crate::utils::env::var_legacy("PODFLOW_CONFIG", "NUTS_CONFIG") {
            if std::path::Path::new(&config_path).exists() {
                let content = std::fs::read_to_string(&config_path)?;
                let new_config: Config = serde_yaml::from_str(&content)?;

                *self = new_config;

                tracing::info!(
                    "Configuration reloaded from PODFLOW_CONFIG: {}",
                    config_path
                );
                return Ok(());
            }
        }

        Err(ConfigError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "No config file found for reload",
        )))
    }

    /// 获取可热重载的配置摘要
    pub fn reload_summary(&self) -> String {
        format!(
            "Server port: {}, AI enabled: {}, Alert enabled: {}, {} condition triggers",
            self.server.port,
            self.ai.enabled,
            self.alert.enabled,
            self.condition_triggers.len()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::publisher::alert_adapter::AlertChannelType;

    #[test]
    fn test_default_config() {
        let config = Config::default();
        assert_eq!(config.server.port, 8080);
        assert!(!config.ai.enabled);
        assert!(!config.alert.enabled);
        assert_eq!(config.nri.protocol, "official");
    }

    #[test]
    fn test_yaml_roundtrip() {
        let config = Config::create_example_config();
        let yaml = serde_yaml::to_string(&config).unwrap();
        let parsed = Config::from_str(&yaml).unwrap();
        assert_eq!(parsed.server.port, config.server.port);
        assert_eq!(parsed.ai.enabled, config.ai.enabled);
    }

    #[test]
    fn test_yaml_roundtrip_with_alert_channels() {
        use crate::publisher::alert_adapter::AlertChannelType;

        let alert_config = AlertConfig {
            enabled: true,
            channels: vec![
                crate::publisher::alert_adapter::ChannelConfig {
                    name: "webhook".to_string(),
                    channel_type: AlertChannelType::Webhook,
                    enabled: true,
                    config: [(
                        "url".to_string(),
                        "http://localhost:8080/api/v1/alerts".to_string(),
                    )]
                    .into_iter()
                    .collect(),
                },
                crate::publisher::alert_adapter::ChannelConfig {
                    name: "dingtalk".to_string(),
                    channel_type: AlertChannelType::DingTalk,
                    enabled: true,
                    config: [
                        (
                            "url".to_string(),
                            "https://oapi.dingtalk.com/robot/send?access_token=xxx".to_string(),
                        ),
                        ("msg_type".to_string(), "text".to_string()),
                    ]
                    .into_iter()
                    .collect(),
                },
                crate::publisher::alert_adapter::ChannelConfig {
                    name: "wechat".to_string(),
                    channel_type: AlertChannelType::WeChat,
                    enabled: true,
                    config: [
                        (
                            "url".to_string(),
                            "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=xxx".to_string(),
                        ),
                        ("msg_type".to_string(), "text".to_string()),
                    ]
                    .into_iter()
                    .collect(),
                },
            ],
            ..Default::default()
        };

        let config = Config {
            alert: alert_config,
            ..Default::default()
        };

        let yaml = serde_yaml::to_string(&config).unwrap();
        let parsed = Config::from_str(&yaml).unwrap();

        assert_eq!(parsed.alert.channels.len(), 3);
        assert!(parsed
            .alert
            .channels
            .iter()
            .any(|c| c.name == "webhook" && c.channel_type == AlertChannelType::Webhook));
        assert!(parsed
            .alert
            .channels
            .iter()
            .any(|c| c.name == "dingtalk" && c.channel_type == AlertChannelType::DingTalk));
        assert!(parsed
            .alert
            .channels
            .iter()
            .any(|c| c.name == "wechat" && c.channel_type == AlertChannelType::WeChat));
    }

    #[test]
    fn test_threshold_rule_conversion() {
        let def = ThresholdRuleDef {
            metric_name: "io_latency_p99_ms".to_string(),
            evidence_type: "block_io".to_string(),
            operator: ">=".to_string(),
            threshold: 100.0,
            description: "Test".to_string(),
        };
        let rule: ThresholdRule = def.into();
        assert_eq!(rule.metric_name, "io_latency_p99_ms");
        assert!(matches!(
            rule.operator,
            ComparisonOperator::GreaterThanOrEqual
        ));
    }

    #[test]
    fn test_lowercase_channel_type_yaml() {
        let yaml = r#"
alert:
  enabled: true
  channels:
    - name: webhook-channel
      type: webhook
      enabled: true
      url: "https://example.com"
    - name: dingtalk-channel
      type: dingtalk
      enabled: true
      url: "https://example.com"
    - name: wechat-channel
      type: wechat
      enabled: true
      url: "https://example.com"
"#;
        let config = Config::from_str(yaml).expect("lowercase YAML should parse");
        let types: Vec<_> = config
            .alert
            .channels
            .iter()
            .map(|c| c.channel_type)
            .collect();
        assert!(types.contains(&AlertChannelType::Webhook));
        assert!(types.contains(&AlertChannelType::DingTalk));
        assert!(types.contains(&AlertChannelType::WeChat));
    }

    #[test]
    fn test_channel_config_numeric_values_quoted() {
        let yaml = r#"
alert:
  enabled: true
  channels:
    - name: "dingtalk"
      type: dingtalk
      enabled: true
      url: "https://example.com"
      timeout_secs: "30"
      retry_count: "3"
"#;
        let config = Config::from_str(yaml).expect("channel config should parse");
        let channel = config
            .alert
            .channels
            .iter()
            .find(|c| c.name == "dingtalk")
            .unwrap();
        assert_eq!(channel.config.get("timeout_secs"), Some(&"30".to_string()));
        assert_eq!(channel.config.get("retry_count"), Some(&"3".to_string()));
    }

    #[test]
    fn test_alert_rules_docs13_yaml_parsing() {
        use crate::types::alert::{AlertCondition, AlertSeverity};

        let yaml = r#"
alert:
  enabled: true
  rules:
    - rule_id: "cpu-contention-p0"
      name: "CPU资源争抢严重"
      enabled: true
      condition:
        type: "conclusion_match"
        conclusion_pattern: "CPU*"
        min_confidence: 0.8
      severity: "critical"
      channels: ["webhook", "email"]
      suppress_window_secs: 300
"#;
        let config = Config::from_str(yaml).unwrap();
        let (rules, configured) = config.alert.resolved_alert_rules().unwrap();
        assert!(configured);
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].rule_id, "cpu-contention-p0");
        assert_eq!(rules[0].severity, AlertSeverity::Critical);
        assert!(matches!(
            rules[0].condition,
            AlertCondition::ConclusionMatch { .. }
        ));
        assert_eq!(rules[0].channels, vec!["webhook", "email"]);
    }

    #[test]
    fn test_alert_rule_metric_threshold_serde() {
        use crate::types::alert::{AlertCondition, ThresholdOperator};

        let yaml = r#"
alert:
  rules:
    - rule_id: "memory-leak-p1"
      name: "内存泄漏检测"
      enabled: true
      condition:
        type: "metric_threshold"
        evidence_type: "memory"
        metric_name: "growth_rate"
        operator: "greater_than"
        threshold: 10.0
        duration_secs: 60
      severity: "high"
      channels: ["webhook"]
"#;
        let config = Config::from_str(yaml).unwrap();
        let (rules, _) = config.alert.resolved_alert_rules().unwrap();
        assert_eq!(rules.len(), 1);
        match &rules[0].condition {
            AlertCondition::MetricThreshold { operator, .. } => {
                assert_eq!(*operator, ThresholdOperator::GreaterThan);
            }
            _ => panic!("expected metric threshold condition"),
        }
    }

    #[test]
    fn test_resolved_alert_rules_file_priority() {
        use std::io::Write;
        use tempfile::NamedTempFile;

        let mut file = NamedTempFile::new().unwrap();
        writeln!(
            file,
            r#"rules:
  - rule_id: "file-rule"
    name: "From File"
    enabled: true
    condition:
      type: "conclusion_match"
      conclusion_pattern: "CPU*"
      min_confidence: 0.8
    severity: "critical"
    channels: ["webhook"]
"#
        )
        .unwrap();

        let yaml = format!(
            r#"
alert:
  rules_file: "{}"
  rules:
    - rule_id: "inline-rule"
      name: "Inline"
      enabled: true
      condition:
        type: "conclusion_match"
        conclusion_pattern: "CPU*"
        min_confidence: 0.8
      severity: "critical"
      channels: ["webhook"]
"#,
            file.path().display()
        );

        let config = Config::from_str(&yaml).unwrap();
        let (rules, configured) = config.alert.resolved_alert_rules().unwrap();
        assert!(configured);
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].rule_id, "file-rule");
    }

    #[test]
    fn test_resolved_alert_rules_broken_file_returns_err() {
        use std::io::Write;
        use tempfile::NamedTempFile;

        let mut file = NamedTempFile::new().unwrap();
        write!(file, "not valid yaml: [").unwrap();

        let yaml = format!(
            r#"alert:
  rules_file: "{}"
"#,
            file.path().display()
        );

        let config = Config::from_str(&yaml).unwrap();
        assert!(config.alert.resolved_alert_rules().is_err());
    }

    #[test]
    fn test_fallback_webhook_channel_name_is_webhook() {
        let config = AlertConfig {
            enabled: true,
            endpoint: "http://example.com/alerts".to_string(),
            ..Default::default()
        };
        let fallback = config.fallback_webhook_channel().unwrap();
        assert_eq!(fallback.name, "webhook");
    }
}
