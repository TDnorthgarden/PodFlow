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

#[cfg(feature = "collector-client")]
type SharedCollectorClient =
    std::sync::Arc<crate::collector::collector_client::CollectorClientWrapper>;

#[cfg(feature = "collector-client")]
struct CollectorClientState {
    client: Option<SharedCollectorClient>,
    last_failure: Option<std::time::Instant>,
    ambiguous_failure_count: u8,
}

/// 持有可替换的 daemon client。正常 RPC 不持有状态锁，只有重连本身会被串行化。
#[cfg(feature = "collector-client")]
struct ReconnectableCollectorClient {
    socket_path: String,
    state: std::sync::Mutex<CollectorClientState>,
    reconnect_lock: tokio::sync::Mutex<()>,
}

#[cfg(feature = "collector-client")]
impl ReconnectableCollectorClient {
    const RECONNECT_BACKOFF: std::time::Duration = std::time::Duration::from_secs(2);
    const AMBIGUOUS_FAILURE_LIMIT: u8 = 3;

    fn new(socket_path: String, client: Option<SharedCollectorClient>) -> Self {
        Self {
            socket_path,
            state: std::sync::Mutex::new(CollectorClientState {
                client,
                // A startup probe is not a reconnect failure. The first request
                // must still be allowed to connect immediately.
                last_failure: None,
                ambiguous_failure_count: 0,
            }),
            reconnect_lock: tokio::sync::Mutex::new(()),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, CollectorClientState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// 获取当前 client；缺失时按需重连，失败后的退避窗口内不发起新连接。
    async fn get_or_reconnect(
        &self,
    ) -> Result<SharedCollectorClient, crate::collector::collector_client::CollectorClientError>
    {
        use crate::collector::collector_client::{CollectorClientError, CollectorClientWrapper};

        if let Some(client) = self.lock_state().client.clone() {
            return Ok(client);
        }

        // 此锁只覆盖重连，不覆盖任何业务 RPC。并发调用中只有一个会真正连接，
        // 其余调用拿到前一个调用建立的 client，或遵循同一个退避窗口。
        let _reconnect_guard = self.reconnect_lock.lock().await;
        {
            let state = self.lock_state();
            if let Some(client) = state.client.clone() {
                return Ok(client);
            }
            if let Some(last_failure) = state.last_failure {
                let elapsed = last_failure.elapsed();
                if elapsed < Self::RECONNECT_BACKOFF {
                    tracing::debug!(
                        "Collector daemon reconnect throttled for {} (elapsed {:?})",
                        self.socket_path,
                        elapsed
                    );
                    return Err(CollectorClientError::DaemonUnavailable);
                }
            }
        }

        match CollectorClientWrapper::connect(&self.socket_path).await {
            Ok(client) => {
                let client = std::sync::Arc::new(client);
                let mut state = self.lock_state();
                state.client = Some(std::sync::Arc::clone(&client));
                state.last_failure = None;
                state.ambiguous_failure_count = 0;
                tracing::info!("Reconnected to collector daemon at {}", self.socket_path);
                Ok(client)
            }
            Err(error) => {
                self.lock_state().last_failure = Some(std::time::Instant::now());
                tracing::warn!(
                    "Failed to reconnect to collector daemon at {}: {}",
                    self.socket_path,
                    error
                );
                Err(error)
            }
        }
    }

    /// 仅当状态仍指向本次失败的 client 时将其失效，避免旧 RPC 清除新连接。
    fn invalidate(&self, failed_client: &SharedCollectorClient) {
        let mut state = self.lock_state();
        let is_current = state
            .client
            .as_ref()
            .is_some_and(|client| std::sync::Arc::ptr_eq(client, failed_client));
        if is_current {
            state.client = None;
            state.last_failure = Some(std::time::Instant::now());
            state.ambiguous_failure_count = 0;
            tracing::warn!(
                "Collector daemon connection at {} marked unavailable; reconnect will be lazy",
                self.socket_path
            );
        }
    }

    fn record_rpc_success(&self, client: &SharedCollectorClient) {
        let mut state = self.lock_state();
        if state
            .client
            .as_ref()
            .is_some_and(|current| std::sync::Arc::ptr_eq(current, client))
        {
            state.ambiguous_failure_count = 0;
        }
    }

    /// Record an RPC failure and return whether it is transport-level. Explicit
    /// transport failures invalidate immediately; opaque Unknown/Internal
    /// statuses require three consecutive failures on the same connection.
    fn record_rpc_failure(
        &self,
        client: &SharedCollectorClient,
        error: &crate::collector::collector_client::CollectorClientError,
    ) -> bool {
        if error.is_transport_error() {
            self.invalidate(client);
            return true;
        }

        let mut state = self.lock_state();
        let is_current = state
            .client
            .as_ref()
            .is_some_and(|current| std::sync::Arc::ptr_eq(current, client));
        if !is_current {
            return false;
        }
        if !error.is_ambiguous_transport_error() {
            // A request-level response proves that the daemon is reachable.
            state.ambiguous_failure_count = 0;
            return false;
        }

        state.ambiguous_failure_count = state.ambiguous_failure_count.saturating_add(1);
        if state.ambiguous_failure_count < Self::AMBIGUOUS_FAILURE_LIMIT {
            return false;
        }

        state.client = None;
        state.last_failure = Some(std::time::Instant::now());
        state.ambiguous_failure_count = 0;
        tracing::warn!(
            "Collector daemon connection at {} invalidated after {} consecutive Unknown/Internal failures",
            self.socket_path,
            Self::AMBIGUOUS_FAILURE_LIMIT
        );
        true
    }
}

#[cfg(feature = "collector-client")]
enum DaemonCollectError {
    Transport(PodflowError),
    Request(PodflowError),
}

#[cfg(feature = "collector-client")]
impl DaemonCollectError {
    fn into_error(self) -> PodflowError {
        match self {
            Self::Transport(error) | Self::Request(error) => error,
        }
    }
}

/// 采集器运行时
#[derive(Clone)]
pub struct CollectorRuntime {
    pub config: CollectorRuntimeConfig,
    #[cfg(feature = "collector-client")]
    client: Option<std::sync::Arc<ReconnectableCollectorClient>>,
}

impl CollectorRuntime {
    /// 创建新的采集器运行时。
    ///
    /// 启动时仍会尝试连接一次；首次 collect 可立即重试，只有实际请求或
    /// 懒重连失败后才进入退避窗口。
    pub async fn new(config: CollectorRuntimeConfig) -> Self {
        #[cfg(feature = "collector-client")]
        let client = if matches!(config.mode, CollectorMode::Daemon | CollectorMode::Auto) {
            let initial_client =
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
                };
            Some(std::sync::Arc::new(ReconnectableCollectorClient::new(
                config.socket_path.clone(),
                initial_client,
            )))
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
        let manager = self.client.as_ref().ok_or_else(|| {
            PodflowError::internal("collector client is not initialized for daemon mode")
        })?;
        let client = match manager.get_or_reconnect().await {
            Ok(client) => client,
            Err(_) if self.can_fallback_to_in_process() => {
                return tokio::task::spawn_blocking(move || run_network_collect_poc(cfg))
                    .await
                    .map_err(|_| PodflowError::internal("spawn_blocking failed"))?;
            }
            Err(_) => return Err(Self::daemon_unavailable_error()),
        };
        let raw = match self
            .collect_via_daemon_with_client(
                &client,
                "network",
                cfg.target_pids.as_deref(),
                &cfg.time_window,
            )
            .await
        {
            Ok(raw) => raw,
            Err(DaemonCollectError::Transport(_)) if self.can_fallback_to_in_process() => {
                return tokio::task::spawn_blocking(move || run_network_collect_poc(cfg))
                    .await
                    .map_err(|_| PodflowError::internal("spawn_blocking failed"))?;
            }
            Err(error) => return Err(error.into_error()),
        };
        tokio::task::spawn_blocking(move || parse_network_collect_output(cfg, raw))
            .await
            .map_err(|_| PodflowError::internal("spawn_blocking failed"))?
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
        let manager = self.client.as_ref().ok_or_else(|| {
            PodflowError::internal("collector client is not initialized for daemon mode")
        })?;
        let client = match manager.get_or_reconnect().await {
            Ok(client) => client,
            Err(_) if self.can_fallback_to_in_process() => {
                return tokio::task::spawn_blocking(move || run_block_io_collect_poc(cfg))
                    .await
                    .map_err(|_| PodflowError::internal("spawn_blocking failed"))?;
            }
            Err(_) => return Err(Self::daemon_unavailable_error()),
        };
        let raw = match self
            .collect_via_daemon_with_client(
                &client,
                "block_io",
                cfg.target_pids.as_deref(),
                &cfg.time_window,
            )
            .await
        {
            Ok(raw) => raw,
            Err(DaemonCollectError::Transport(_)) if self.can_fallback_to_in_process() => {
                return tokio::task::spawn_blocking(move || run_block_io_collect_poc(cfg))
                    .await
                    .map_err(|_| PodflowError::internal("spawn_blocking failed"))?;
            }
            Err(error) => return Err(error.into_error()),
        };
        tokio::task::spawn_blocking(move || parse_block_io_collect_output(cfg, raw))
            .await
            .map_err(|_| PodflowError::internal("spawn_blocking failed"))?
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
        let manager = self.client.as_ref().ok_or_else(|| {
            PodflowError::internal("collector client is not initialized for daemon mode")
        })?;
        let client = match manager.get_or_reconnect().await {
            Ok(client) => client,
            Err(_) if self.can_fallback_to_in_process() => {
                return tokio::task::spawn_blocking(move || run_syscall_collect_poc(cfg))
                    .await
                    .map_err(|_| PodflowError::internal("spawn_blocking failed"))?;
            }
            Err(_) => return Err(Self::daemon_unavailable_error()),
        };
        let raw = match self
            .collect_via_daemon_with_client(&client, "syscall_latency", None, &cfg.time_window)
            .await
        {
            Ok(raw) => raw,
            Err(DaemonCollectError::Transport(_)) if self.can_fallback_to_in_process() => {
                return tokio::task::spawn_blocking(move || run_syscall_collect_poc(cfg))
                    .await
                    .map_err(|_| PodflowError::internal("spawn_blocking failed"))?;
            }
            Err(error) => return Err(error.into_error()),
        };
        tokio::task::spawn_blocking(move || parse_syscall_collect_output(cfg, raw))
            .await
            .map_err(|_| PodflowError::internal("spawn_blocking failed"))?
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
        let manager = self.client.as_ref().ok_or_else(|| {
            PodflowError::internal("collector client is not initialized for daemon mode")
        })?;
        let client = match manager.get_or_reconnect().await {
            Ok(client) => client,
            Err(_) if self.can_fallback_to_in_process() => {
                return tokio::task::spawn_blocking(move || run_fs_stall_collect_poc(cfg))
                    .await
                    .map_err(|_| PodflowError::internal("spawn_blocking failed"))?;
            }
            Err(_) => return Err(Self::daemon_unavailable_error()),
        };
        let raw = match self
            .collect_via_daemon_with_client(&client, "fs_stall", None, &cfg.time_window)
            .await
        {
            Ok(raw) => raw,
            Err(DaemonCollectError::Transport(_)) if self.can_fallback_to_in_process() => {
                return tokio::task::spawn_blocking(move || run_fs_stall_collect_poc(cfg))
                    .await
                    .map_err(|_| PodflowError::internal("spawn_blocking failed"))?;
            }
            Err(error) => return Err(error.into_error()),
        };
        tokio::task::spawn_blocking(move || parse_fs_stall_collect_output(cfg, raw))
            .await
            .map_err(|_| PodflowError::internal("spawn_blocking failed"))?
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
    fn can_fallback_to_in_process(&self) -> bool {
        self.config.mode == CollectorMode::Auto
            && self.config.fallback == CollectorFallback::InProcess
            && self.config.allow_dev_mode
    }

    #[cfg(feature = "collector-client")]
    fn daemon_unavailable_error() -> PodflowError {
        PodflowError::NetworkError(
            "Collector daemon unavailable and fallback not allowed".to_string(),
        )
    }

    #[cfg(feature = "collector-client")]
    async fn collect_via_daemon_with_client(
        &self,
        client: &SharedCollectorClient,
        evidence_type: &str,
        target_pids: Option<&[u32]>,
        time_window: &TimeWindow,
    ) -> Result<crate::collector::CollectorRawOutput, DaemonCollectError> {
        let script_path =
            script_path_for_evidence_type(evidence_type).map_err(DaemonCollectError::Request)?;
        let duration_secs = duration_secs_from_window(time_window);
        let task_id = uuid::Uuid::new_v4().to_string();
        use crate::collector::collector_client::CollectorClientError;
        let response = match client
            .collect_bpftrace(
                task_id.as_str(),
                &script_path,
                duration_secs,
                target_pids,
                evidence_type,
            )
            .await
        {
            Ok(response) => {
                if let Some(manager) = &self.client {
                    manager.record_rpc_success(client);
                }
                response
            }
            Err(error) => {
                let transport = self
                    .client
                    .as_ref()
                    .is_some_and(|manager| manager.record_rpc_failure(client, &error));
                let error = match error {
                    CollectorClientError::Timeout => {
                        PodflowError::NetworkError(format!("daemon collect timed out: {}", error))
                    }
                    CollectorClientError::DaemonUnavailable
                    | CollectorClientError::ConnectionError(_) => PodflowError::NetworkError(
                        format!("collector daemon unavailable: {}", error),
                    ),
                    CollectorClientError::PermissionDenied(msg) => {
                        PodflowError::PermissionError(format!("daemon collect denied: {}", msg))
                    }
                    _ if transport => PodflowError::NetworkError(format!(
                        "collector daemon transport failed: {}",
                        error
                    )),
                    _ => PodflowError::InternalError(format!("daemon collect failed: {}", error)),
                };
                return Err(if transport {
                    DaemonCollectError::Transport(error)
                } else {
                    DaemonCollectError::Request(error)
                });
            }
        };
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

#[cfg(all(test, feature = "collector-client"))]
mod tests {
    use super::*;
    use crate::collector::collector_client::CollectorClientWrapper;

    fn lazy_client() -> SharedCollectorClient {
        std::sync::Arc::new(CollectorClientWrapper::new_lazy_for_test())
    }

    #[tokio::test]
    async fn stale_invalidation_cannot_remove_replacement_client() {
        let old_client = lazy_client();
        let replacement = lazy_client();
        let manager = ReconnectableCollectorClient::new(
            "test.sock".to_string(),
            Some(std::sync::Arc::clone(&old_client)),
        );
        manager.lock_state().client = Some(std::sync::Arc::clone(&replacement));

        manager.invalidate(&old_client);
        {
            let state = manager.lock_state();
            assert!(state
                .client
                .as_ref()
                .is_some_and(|current| std::sync::Arc::ptr_eq(current, &replacement)));
            assert!(state.last_failure.is_none());
        }

        manager.invalidate(&replacement);
        let state = manager.lock_state();
        assert!(state.client.is_none());
        assert!(state.last_failure.is_some());
    }
}
