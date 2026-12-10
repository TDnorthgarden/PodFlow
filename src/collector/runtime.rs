//! CollectorRuntime - 统一的证据采集运行时
//!
//! 支持三种工作模式：
//! - InProcess：当前进程内直接执行 bpftrace（开发/测试模式）
//! - Daemon：通过 Unix Socket 连接特权采集守护进程
//! - Auto：优先 Daemon，不可用且允许开发模式时回退到 InProcess

#[cfg(feature = "collector-client")]
use crate::collector::block_io::parse_block_io_collect_output;
use crate::collector::block_io::{run_block_io_collect_poc, BlockIoCollectorConfig};
#[cfg(feature = "collector-client")]
use crate::collector::fs_stall::parse_fs_stall_collect_output;
use crate::collector::fs_stall::{run_fs_stall_collect_poc, FsStallCollectorConfig};
#[cfg(feature = "collector-client")]
use crate::collector::network::parse_network_collect_output;
use crate::collector::network::{run_network_collect_poc, NetworkCollectorConfig};
#[cfg(feature = "collector-client")]
use crate::collector::syscall_latency::parse_syscall_collect_output;
use crate::collector::syscall_latency::{run_syscall_collect_poc, SyscallCollectorConfig};
use crate::types::error::PodflowError;
use crate::types::evidence::Evidence;
#[cfg(feature = "collector-client")]
use crate::types::evidence::TimeWindow;
use std::path::Path;

/// 采集器工作模式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectorMode {
    InProcess,
    Daemon,
    Auto,
}

impl CollectorMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            CollectorMode::InProcess => "in_process",
            CollectorMode::Daemon => "daemon",
            CollectorMode::Auto => "auto",
        }
    }
}

impl std::str::FromStr for CollectorMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "in_process" | "inprocess" => Ok(CollectorMode::InProcess),
            "daemon" => Ok(CollectorMode::Daemon),
            "auto" => Ok(CollectorMode::Auto),
            _ => Err(format!("Unknown collector mode: {}", s)),
        }
    }
}

/// 当 Daemon 不可用时是否回退到 InProcess
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectorFallback {
    None,
    InProcess,
}

impl std::str::FromStr for CollectorFallback {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "none" => Ok(CollectorFallback::None),
            "in_process" | "inprocess" => Ok(CollectorFallback::InProcess),
            _ => Err(format!("Unknown collector fallback: {}", s)),
        }
    }
}

/// 采集器运行时配置
#[derive(Debug, Clone)]
pub struct CollectorRuntimeConfig {
    pub mode: CollectorMode,
    pub socket_path: String,
    pub allow_dev_mode: bool,
    pub fallback: CollectorFallback,
    pub cgroup_root: String,
}

impl Default for CollectorRuntimeConfig {
    fn default() -> Self {
        Self {
            mode: CollectorMode::InProcess,
            socket_path: "/run/podflow/collector.sock".to_string(),
            allow_dev_mode: cfg!(debug_assertions),
            fallback: CollectorFallback::InProcess,
            cgroup_root: "/sys/fs/cgroup".to_string(),
        }
    }
}

/// 采集器运行时
#[derive(Clone)]
pub struct CollectorRuntime {
    pub config: CollectorRuntimeConfig,
    #[cfg(feature = "collector-client")]
    client: Option<std::sync::Arc<crate::collector::collector_client::CollectorClientWrapper>>,
}

impl CollectorRuntime {
    /// 创建新的采集器运行时
    ///
    /// 注意：当前仅在启动时尝试连接 daemon 一次，连接失败后不会自动重连；
    /// 重连机制将在后续批次实现。若 daemon 在运行过程中恢复，需要重启服务才能使用。
    pub async fn new(config: CollectorRuntimeConfig) -> Self {
        #[cfg(feature = "collector-client")]
        let client = if matches!(config.mode, CollectorMode::Daemon | CollectorMode::Auto) {
            match crate::collector::collector_client::CollectorClientWrapper::connect(
                &config.socket_path,
            )
            .await
            {
                Ok(c) => Some(std::sync::Arc::new(c)),
                Err(e) => {
                    tracing::warn!(
                        "Collector daemon not available at {}: {}",
                        config.socket_path,
                        e
                    );
                    None
                }
            }
        } else {
            None
        };

        Self {
            config,
            #[cfg(feature = "collector-client")]
            client,
        }
    }

    /// 从配置快速创建默认 InProcess 运行时
    pub fn new_in_process() -> Self {
        Self {
            config: CollectorRuntimeConfig::default(),
            #[cfg(feature = "collector-client")]
            client: None,
        }
    }

    /// 采集 network 证据
    pub async fn collect_network(
        &self,
        cfg: NetworkCollectorConfig,
    ) -> Result<Evidence, PodflowError> {
        match self.config.mode {
            CollectorMode::InProcess => {
                tokio::task::spawn_blocking(move || run_network_collect_poc(cfg))
                    .await
                    .map_err(|_| PodflowError::internal("spawn_blocking failed"))?
            }
            CollectorMode::Daemon | CollectorMode::Auto => {
                self.collect_network_daemon_or_auto(cfg).await
            }
        }
    }

    /// 采集 block_io 证据
    pub async fn collect_block_io(
        &self,
        cfg: BlockIoCollectorConfig,
    ) -> Result<Evidence, PodflowError> {
        match self.config.mode {
            CollectorMode::InProcess => {
                tokio::task::spawn_blocking(move || run_block_io_collect_poc(cfg))
                    .await
                    .map_err(|_| PodflowError::internal("spawn_blocking failed"))?
            }
            CollectorMode::Daemon | CollectorMode::Auto => {
                self.collect_block_io_daemon_or_auto(cfg).await
            }
        }
    }

    /// 采集 syscall_latency 证据
    pub async fn collect_syscall_latency(
        &self,
        cfg: SyscallCollectorConfig,
    ) -> Result<Evidence, PodflowError> {
        match self.config.mode {
            CollectorMode::InProcess => {
                tokio::task::spawn_blocking(move || run_syscall_collect_poc(cfg))
                    .await
                    .map_err(|_| PodflowError::internal("spawn_blocking failed"))?
            }
            CollectorMode::Daemon | CollectorMode::Auto => {
                self.collect_syscall_latency_daemon_or_auto(cfg).await
            }
        }
    }

    /// 采集 fs_stall 证据
    pub async fn collect_fs_stall(
        &self,
        cfg: FsStallCollectorConfig,
    ) -> Result<Evidence, PodflowError> {
        match self.config.mode {
            CollectorMode::InProcess => {
                tokio::task::spawn_blocking(move || run_fs_stall_collect_poc(cfg))
                    .await
                    .map_err(|_| PodflowError::internal("spawn_blocking failed"))?
            }
            CollectorMode::Daemon | CollectorMode::Auto => {
                self.collect_fs_stall_daemon_or_auto(cfg).await
            }
        }
    }

    #[cfg(feature = "collector-client")]
    async fn collect_network_daemon_or_auto(
        &self,
        cfg: NetworkCollectorConfig,
    ) -> Result<Evidence, PodflowError> {
        if let Some(client) = &self.client {
            let raw = self
                .collect_via_daemon_with_client(
                    client,
                    "network",
                    cfg.target_pids.as_deref(),
                    &cfg.time_window,
                )
                .await?;
            tokio::task::spawn_blocking(move || parse_network_collect_output(cfg, raw))
                .await
                .map_err(|_| PodflowError::internal("spawn_blocking failed"))?
        } else if self.config.mode == CollectorMode::Auto
            && self.config.fallback == CollectorFallback::InProcess
            && self.config.allow_dev_mode
        {
            tokio::task::spawn_blocking(move || run_network_collect_poc(cfg))
                .await
                .map_err(|_| PodflowError::internal("spawn_blocking failed"))?
        } else {
            Err(PodflowError::PermissionError(
                "Collector daemon unavailable and fallback not allowed".to_string(),
            ))
        }
    }

    #[cfg(not(feature = "collector-client"))]
    async fn collect_network_daemon_or_auto(
        &self,
        _cfg: NetworkCollectorConfig,
    ) -> Result<Evidence, PodflowError> {
        Err(PodflowError::internal(
            "collector-client feature not enabled",
        ))
    }

    #[cfg(feature = "collector-client")]
    async fn collect_block_io_daemon_or_auto(
        &self,
        cfg: BlockIoCollectorConfig,
    ) -> Result<Evidence, PodflowError> {
        if let Some(client) = &self.client {
            let raw = self
                .collect_via_daemon_with_client(
                    client,
                    "block_io",
                    cfg.target_pids.as_deref(),
                    &cfg.time_window,
                )
                .await?;
            tokio::task::spawn_blocking(move || parse_block_io_collect_output(cfg, raw))
                .await
                .map_err(|_| PodflowError::internal("spawn_blocking failed"))?
        } else if self.config.mode == CollectorMode::Auto
            && self.config.fallback == CollectorFallback::InProcess
            && self.config.allow_dev_mode
        {
            tokio::task::spawn_blocking(move || run_block_io_collect_poc(cfg))
                .await
                .map_err(|_| PodflowError::internal("spawn_blocking failed"))?
        } else {
            Err(PodflowError::PermissionError(
                "Collector daemon unavailable and fallback not allowed".to_string(),
            ))
        }
    }

    #[cfg(not(feature = "collector-client"))]
    async fn collect_block_io_daemon_or_auto(
        &self,
        _cfg: BlockIoCollectorConfig,
    ) -> Result<Evidence, PodflowError> {
        Err(PodflowError::internal(
            "collector-client feature not enabled",
        ))
    }

    #[cfg(feature = "collector-client")]
    async fn collect_syscall_latency_daemon_or_auto(
        &self,
        cfg: SyscallCollectorConfig,
    ) -> Result<Evidence, PodflowError> {
        if let Some(client) = &self.client {
            let raw = self
                .collect_via_daemon_with_client(client, "syscall_latency", None, &cfg.time_window)
                .await?;
            tokio::task::spawn_blocking(move || parse_syscall_collect_output(cfg, raw))
                .await
                .map_err(|_| PodflowError::internal("spawn_blocking failed"))?
        } else if self.config.mode == CollectorMode::Auto
            && self.config.fallback == CollectorFallback::InProcess
            && self.config.allow_dev_mode
        {
            tokio::task::spawn_blocking(move || run_syscall_collect_poc(cfg))
                .await
                .map_err(|_| PodflowError::internal("spawn_blocking failed"))?
        } else {
            Err(PodflowError::PermissionError(
                "Collector daemon unavailable and fallback not allowed".to_string(),
            ))
        }
    }

    #[cfg(not(feature = "collector-client"))]
    async fn collect_syscall_latency_daemon_or_auto(
        &self,
        _cfg: SyscallCollectorConfig,
    ) -> Result<Evidence, PodflowError> {
        Err(PodflowError::internal(
            "collector-client feature not enabled",
        ))
    }

    #[cfg(feature = "collector-client")]
    async fn collect_fs_stall_daemon_or_auto(
        &self,
        cfg: FsStallCollectorConfig,
    ) -> Result<Evidence, PodflowError> {
        if let Some(client) = &self.client {
            let raw = self
                .collect_via_daemon_with_client(client, "fs_stall", None, &cfg.time_window)
                .await?;
            tokio::task::spawn_blocking(move || parse_fs_stall_collect_output(cfg, raw))
                .await
                .map_err(|_| PodflowError::internal("spawn_blocking failed"))?
        } else if self.config.mode == CollectorMode::Auto
            && self.config.fallback == CollectorFallback::InProcess
            && self.config.allow_dev_mode
        {
            tokio::task::spawn_blocking(move || run_fs_stall_collect_poc(cfg))
                .await
                .map_err(|_| PodflowError::internal("spawn_blocking failed"))?
        } else {
            Err(PodflowError::PermissionError(
                "Collector daemon unavailable and fallback not allowed".to_string(),
            ))
        }
    }

    #[cfg(not(feature = "collector-client"))]
    async fn collect_fs_stall_daemon_or_auto(
        &self,
        _cfg: FsStallCollectorConfig,
    ) -> Result<Evidence, PodflowError> {
        Err(PodflowError::internal(
            "collector-client feature not enabled",
        ))
    }

    #[cfg(feature = "collector-client")]
    async fn collect_via_daemon_with_client(
        &self,
        client: &std::sync::Arc<crate::collector::collector_client::CollectorClientWrapper>,
        evidence_type: &str,
        target_pids: Option<&[u32]>,
        time_window: &TimeWindow,
    ) -> Result<crate::collector::CollectorRawOutput, PodflowError> {
        let script_path = script_path_for_evidence_type(evidence_type)?;
        let duration_secs = duration_secs_from_window(time_window);
        let task_id = uuid::Uuid::new_v4().to_string();
        use crate::collector::collector_client::CollectorClientError;
        let response = client
            .collect_bpftrace(
                task_id.as_str(),
                &script_path,
                duration_secs,
                target_pids,
                evidence_type,
            )
            .await
            .map_err(|e| match e {
                CollectorClientError::Timeout => {
                    PodflowError::NetworkError(format!("daemon collect timed out: {}", e))
                }
                CollectorClientError::DaemonUnavailable => {
                    PodflowError::NotFound(format!("collector daemon unavailable: {}", e))
                }
                CollectorClientError::PermissionDenied(msg) => {
                    PodflowError::PermissionError(format!("daemon collect denied: {}", msg))
                }
                _ => PodflowError::InternalError(format!("daemon collect failed: {}", e)),
            })?;
        Ok(crate::collector::collector_client::map_response_to_raw(
            response,
        ))
    }
}

/// 根据证据类型返回对应的 bpftrace 脚本路径。
/// 使用与进程内一致的 `resolve_script_path`，部署时回退到 /usr/share/podflow/bpftrace。
#[cfg(feature = "collector-client")]
fn script_path_for_evidence_type(evidence_type: &str) -> Result<String, PodflowError> {
    use std::path::Path;

    let relative = match evidence_type {
        "network" => "scripts/bpftrace/network/tcp_connect.bt",
        "block_io" => "scripts/bpftrace/block_io/io_latency.bt",
        "syscall_latency" => "scripts/bpftrace/templates/syscall_latency.bt",
        "fs_stall" => "scripts/bpftrace/templates/fs_stall.bt",
        _ => "scripts/bpftrace/templates/syscall_latency.bt",
    };
    let script_path = crate::collector::bpftrace_adapter::resolve_script_path(relative);

    // daemon 模式要求脚本路径已解析为绝对路径；若仍为相对路径则说明脚本不存在。
    let path = Path::new(&script_path);
    if !path.is_absolute() || !path.exists() {
        return Err(PodflowError::NotFound(format!(
            "bpftrace script not resolved for evidence type '{}': {}",
            evidence_type, script_path
        )));
    }

    Ok(script_path)
}

/// 从 TimeWindow 计算下发给 daemon 的采集时长，与进程内一致为 (window_ms/1000).clamp(1,60)。
#[cfg(feature = "collector-client")]
fn duration_secs_from_window(time_window: &TimeWindow) -> u64 {
    let window_ms = (time_window.end_time_ms - time_window.start_time_ms).max(0) as u64;
    (window_ms / 1000).clamp(1, 60)
}

/// 检查 daemon socket 是否存在
pub fn daemon_socket_exists(socket_path: &str) -> bool {
    Path::new(socket_path).exists()
}
