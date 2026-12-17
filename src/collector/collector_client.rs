//! Collector Client - 连接到特权采集守护进程
//!
//! 为非特权的 podflow 提供访问 collector daemon 的接口。
//! 使用 gRPC over Unix Socket 进行通信。

use std::path::Path;
use tonic::transport::{Channel, Endpoint};
use tracing::{debug, error, info, warn};

// 引入生成的 protobuf 代码用于类型定义
use crate::collector::proto::collector_client::CollectorClient;
use crate::collector::proto::{
    CancelRequest, CancelResponse, CollectRequest, CollectResponse, HealthRequest, HealthResponse,
    PermissionCheckRequest, PermissionCheckResponse, ReadProcRequest, ReadProcResponse,
};

/// 采集器客户端错误
#[derive(Debug)]
pub enum CollectorClientError {
    /// 连接失败
    ConnectionError(String),
    /// 请求被拒绝（权限不足）
    PermissionDenied(String),
    /// 采集超时
    Timeout,
    /// 守护进程不可用
    DaemonUnavailable,
    /// 其他错误
    Other(String),
}

impl std::fmt::Display for CollectorClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ConnectionError(msg) => write!(f, "Connection error: {}", msg),
            Self::PermissionDenied(msg) => write!(f, "Permission denied: {}", msg),
            Self::Timeout => write!(f, "Collection timed out"),
            Self::DaemonUnavailable => write!(f, "Collector daemon not available"),
            Self::Other(msg) => write!(f, "{}", msg),
        }
    }
}

impl std::error::Error for CollectorClientError {}

impl CollectorClientError {
    /// 是否需要丢弃当前 channel 并在后续请求中重连。
    ///
    /// NotFound、PermissionDenied 和 Timeout 都是请求级结果，不能让一个
    /// 业务错误把仍健康的 daemon 连接标记为失效。tonic 对部分传输错误
    /// 使用 Unknown/Internal，因此保留 Other 的传输错误文本识别。
    pub fn is_transport_error(&self) -> bool {
        match self {
            Self::ConnectionError(_) | Self::DaemonUnavailable => true,
            Self::Other(message) => {
                let message = message.to_ascii_lowercase();
                [
                    "transport error",
                    "error trying to connect",
                    "connection closed",
                    "connection reset",
                    "broken pipe",
                    "h2 protocol error",
                    "connection error",
                ]
                .iter()
                .any(|needle| message.contains(needle))
            }
            Self::PermissionDenied(_) | Self::Timeout => false,
        }
    }

    /// Unknown/Internal may be either an application status or an HTTP/2
    /// transport failure. Without a known transport message, the runtime uses
    /// consecutive failures instead of discarding a healthy channel at once.
    pub fn is_ambiguous_transport_error(&self) -> bool {
        if self.is_transport_error() {
            return false;
        }
        match self {
            Self::Other(message) => message
                .strip_prefix("gRPC error: status: ")
                .and_then(|status| status.split(',').next())
                .is_some_and(|code| matches!(code, "Unknown" | "Internal")),
            _ => false,
        }
    }
}

impl From<tonic::Status> for CollectorClientError {
    fn from(status: tonic::Status) -> Self {
        match status.code() {
            tonic::Code::DeadlineExceeded => CollectorClientError::Timeout,
            tonic::Code::Unavailable => CollectorClientError::DaemonUnavailable,
            // 服务已可达时，NotFound 通常表示脚本等资源不存在，不应误报 daemon 不可用。
            tonic::Code::NotFound => CollectorClientError::Other(status.message().to_string()),
            tonic::Code::PermissionDenied => {
                CollectorClientError::PermissionDenied(status.message().to_string())
            }
            _ => CollectorClientError::Other(format!("gRPC error: {}", status)),
        }
    }
}

/// 采集器客户端
pub struct CollectorClientWrapper {
    socket_path: String,
    client: CollectorClient<Channel>,
}

impl CollectorClientWrapper {
    /// 连接到 collector daemon
    ///
    /// # Arguments
    /// * `socket_path` - Unix Socket 路径，默认为 "/run/podflow/collector.sock"
    pub async fn connect(socket_path: &str) -> Result<Self, CollectorClientError> {
        // 检查 socket 文件是否存在
        if !Path::new(socket_path).exists() {
            return Err(CollectorClientError::DaemonUnavailable);
        }

        let path = socket_path.to_string();
        let endpoint = Endpoint::try_from("http://[::]:50051")
            .map_err(|e| CollectorClientError::ConnectionError(e.to_string()))?
            .connect_timeout(std::time::Duration::from_secs(5));

        let channel = endpoint
            .connect_with_connector(tower::service_fn(move |_| {
                let path = path.clone();
                async move {
                    let stream = tokio::net::UnixStream::connect(path).await?;
                    Ok::<_, std::io::Error>(hyper_util::rt::tokio::TokioIo::new(stream))
                }
            }))
            .await
            .map_err(|e| {
                CollectorClientError::ConnectionError(format!(
                    "Failed to connect to Unix socket: {}",
                    e
                ))
            })?;

        let client = CollectorClient::new(channel)
            .max_decoding_message_size(64 * 1024 * 1024)
            .max_encoding_message_size(64 * 1024 * 1024);

        info!("Connected to collector daemon at {}", socket_path);

        Ok(Self {
            socket_path: socket_path.to_string(),
            client,
        })
    }

    /// 尝试连接，如果失败则返回 None（用于检测 daemon 是否可用）
    pub async fn try_connect(socket_path: &str) -> Option<Self> {
        match Self::connect(socket_path).await {
            Ok(client) => Some(client),
            Err(e) => {
                warn!("Failed to connect to collector daemon: {}", e);
                None
            }
        }
    }

    /// 执行 bpftrace 采集
    pub async fn collect_bpftrace(
        &self,
        task_id: &str,
        script_path: &str,
        duration_secs: u64,
        target_pids: Option<&[u32]>,
        evidence_type: &str,
    ) -> Result<CollectResponse, CollectorClientError> {
        let scope_pid = target_pids.and_then(|pids| pids.first().copied());
        let scope_pids = target_pids.unwrap_or(&[]).to_vec();
        let mut request = tonic::Request::new(CollectRequest {
            task_id: task_id.to_string(),
            script_path: script_path.to_string(),
            script_content: String::new(),
            duration_secs,
            scope_pid,
            cgroup_id: None,
            evidence_type: evidence_type.to_string(),
            params: std::collections::HashMap::new(),
            scope_pids,
        });
        request.set_timeout(std::time::Duration::from_secs(duration_secs + 10));

        debug!(
            "Sending collect_bpftrace request: task_id={}, script={}",
            task_id, script_path
        );

        // Clone tonic client internally is cheap; methods take &self.
        let mut client = self.client.clone();

        match client.collect_bpftrace(request).await {
            Ok(response) => {
                let resp = response.into_inner();
                info!(
                    "Collection completed: id={}, status={}",
                    resp.collection_id, resp.status
                );
                Ok(resp)
            }
            Err(status) => {
                error!("Collection failed: {}", status);
                Err(CollectorClientError::from(status))
            }
        }
    }

    /// 读取 /proc 文件
    pub async fn read_proc(
        &self,
        task_id: &str,
        path: &str,
        pid: Option<u32>,
    ) -> Result<ReadProcResponse, CollectorClientError> {
        let request = tonic::Request::new(ReadProcRequest {
            task_id: task_id.to_string(),
            path: path.to_string(),
            pid,
            follow_symlink: false,
        });

        debug!(
            "Sending read_proc request: task_id={}, path={}",
            task_id, path
        );

        let mut client = self.client.clone();

        match client.read_proc(request).await {
            Ok(response) => {
                let resp = response.into_inner();
                info!("Read proc completed: path={}, exists={}", path, resp.exists);
                Ok(resp)
            }
            Err(status) => {
                error!("Read proc failed: {}", status);
                Err(CollectorClientError::from(status))
            }
        }
    }

    /// 取消正在进行的采集
    pub async fn cancel_collection(
        &self,
        collection_id: &str,
        reason: &str,
    ) -> Result<CancelResponse, CollectorClientError> {
        let request = tonic::Request::new(CancelRequest {
            collection_id: collection_id.to_string(),
            reason: reason.to_string(),
        });

        debug!(
            "Sending cancel_collection request: collection_id={}",
            collection_id
        );

        let mut client = self.client.clone();

        match client.cancel_collection(request).await {
            Ok(response) => {
                let resp = response.into_inner();
                info!(
                    "Collection cancelled: id={}, success={}",
                    collection_id, resp.success
                );
                Ok(resp)
            }
            Err(status) => {
                error!("Cancel collection failed: {}", status);
                Err(CollectorClientError::from(status))
            }
        }
    }

    /// 健康检查
    pub async fn health(
        &self,
        include_stats: bool,
    ) -> Result<HealthResponse, CollectorClientError> {
        let request = tonic::Request::new(HealthRequest { include_stats });

        debug!("Sending health request: include_stats={}", include_stats);

        let mut client = self.client.clone();

        match client.health(request).await {
            Ok(response) => {
                let resp = response.into_inner();
                info!("Health check completed: healthy={}", resp.healthy);
                Ok(resp)
            }
            Err(status) => {
                error!("Health check failed: {}", status);
                Err(CollectorClientError::from(status))
            }
        }
    }

    /// 检查当前 UID 的权限
    pub async fn check_permission(
        &self,
        uid: u32,
    ) -> Result<PermissionCheckResponse, CollectorClientError> {
        let request = tonic::Request::new(PermissionCheckRequest { uid });

        debug!("Sending check_permission request: uid={}", uid);

        let mut client = self.client.clone();

        match client.check_permission(request).await {
            Ok(response) => {
                let resp = response.into_inner();
                info!("Permission check completed: allowed={}", resp.allowed);
                Ok(resp)
            }
            Err(status) => {
                error!("Permission check failed: {}", status);
                Err(CollectorClientError::from(status))
            }
        }
    }

    /// 获取 socket 路径
    pub fn socket_path(&self) -> &str {
        &self.socket_path
    }

    /// Construct a lazy channel for runtime state-machine unit tests. No socket
    /// connection is made until an RPC is attempted.
    #[cfg(test)]
    pub(crate) fn new_lazy_for_test() -> Self {
        let channel = Endpoint::from_static("http://[::]:50051").connect_lazy();
        Self {
            socket_path: "test.sock".to_string(),
            client: CollectorClient::new(channel),
        }
    }
}

/// 将 daemon 的 CollectResponse 映射为进程内统一的 CollectorRawOutput。
///
/// 语义对齐：
/// - daemon status `success` 且 bytes_collected > 0 → `success`。
/// - daemon status `success` 但 bytes_collected == 0 → `BPFTRACE_NO_OUTPUT`（失败）。
/// - daemon status `truncated` → 保留截断输出及 `truncated` 状态（部分结果）。
/// - daemon status `error` → `DAEMON_ERROR`（失败）。
/// - daemon status `cancelled` → `DAEMON_CANCELLED`（失败）。
/// - daemon status `timeout` → `timeout`。
pub fn map_response_to_raw(response: CollectResponse) -> crate::collector::CollectorRawOutput {
    let daemon_status = response.status.as_str();
    let (status, stdout, stderr, timed_out) = match daemon_status {
        "success" => {
            if response.bytes_collected == 0 {
                (
                    "BPFTRACE_NO_OUTPUT".to_string(),
                    Vec::new(),
                    response.error_msg.unwrap_or_default().into_bytes(),
                    false,
                )
            } else {
                (
                    "success".to_string(),
                    response.raw_output,
                    response.error_msg.unwrap_or_default().into_bytes(),
                    false,
                )
            }
        }
        "truncated" => (
            "truncated".to_string(),
            response.raw_output,
            response.error_msg.unwrap_or_default().into_bytes(),
            false,
        ),
        "error" => (
            "DAEMON_ERROR".to_string(),
            Vec::new(),
            response.error_msg.unwrap_or_default().into_bytes(),
            false,
        ),
        "cancelled" => (
            "DAEMON_CANCELLED".to_string(),
            Vec::new(),
            response.error_msg.unwrap_or_default().into_bytes(),
            false,
        ),
        "timeout" => (
            "timeout".to_string(),
            response.raw_output,
            response.error_msg.unwrap_or_default().into_bytes(),
            true,
        ),
        _ => (
            response.status,
            response.raw_output,
            response.error_msg.unwrap_or_default().into_bytes(),
            false,
        ),
    };
    crate::collector::CollectorRawOutput {
        stdout,
        stderr,
        status,
        duration_ms: response.duration_ms,
        timed_out,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_collector_error_display() {
        let err = CollectorClientError::PermissionDenied("test".to_string());
        assert_eq!(err.to_string(), "Permission denied: test");
    }

    #[test]
    fn test_not_found_preserves_resource_error_message() {
        let error = CollectorClientError::from(tonic::Status::not_found(
            "Script not found under scripts_dir",
        ));
        match error {
            CollectorClientError::Other(message) => {
                assert_eq!(message, "Script not found under scripts_dir")
            }
            other => panic!("NotFound should be a resource error, got {:?}", other),
        }
    }

    #[test]
    fn test_transport_error_classification_excludes_request_errors() {
        assert!(CollectorClientError::DaemonUnavailable.is_transport_error());
        assert!(CollectorClientError::ConnectionError("closed".to_string()).is_transport_error());
        assert!(
            CollectorClientError::from(tonic::Status::unknown("transport error"))
                .is_transport_error()
        );
        assert!(!CollectorClientError::Timeout.is_transport_error());
        assert!(!CollectorClientError::PermissionDenied("denied".to_string()).is_transport_error());
        assert!(
            !CollectorClientError::from(tonic::Status::not_found("missing")).is_transport_error()
        );
        assert!(
            CollectorClientError::from(tonic::Status::unknown("ambiguous"))
                .is_ambiguous_transport_error()
        );
        assert!(
            CollectorClientError::from(tonic::Status::internal("ambiguous"))
                .is_ambiguous_transport_error()
        );
        assert!(
            !CollectorClientError::from(tonic::Status::unknown("transport error"))
                .is_ambiguous_transport_error()
        );
        assert!(
            !CollectorClientError::from(tonic::Status::not_found("missing"))
                .is_ambiguous_transport_error()
        );
    }

    fn make_response(
        status: &str,
        bytes_collected: u64,
        error_msg: Option<&str>,
    ) -> CollectResponse {
        CollectResponse {
            collection_id: "cid".to_string(),
            raw_output: b"line".to_vec(),
            duration_ms: 100,
            status: status.to_string(),
            error_msg: error_msg.map(|s| s.to_string()),
            event_count: 0,
            bytes_collected,
        }
    }

    #[test]
    fn test_map_response_to_raw_success_with_output() {
        let resp = make_response("success", 10, None);
        let raw = map_response_to_raw(resp);
        assert_eq!(raw.status, "success");
        assert!(!raw.timed_out);
    }

    #[test]
    fn test_map_response_to_raw_zero_bytes() {
        let resp = make_response("success", 0, None);
        let raw = map_response_to_raw(resp);
        assert_eq!(raw.status, "BPFTRACE_NO_OUTPUT");
        assert!(!raw.timed_out);
    }

    #[test]
    fn test_map_response_to_raw_truncated_preserves_output() {
        let resp = make_response("truncated", 4, Some("stdout limit reached"));
        let raw = map_response_to_raw(resp);
        assert_eq!(raw.status, "truncated");
        assert_eq!(raw.stdout, b"line");
        assert_eq!(raw.stderr, b"stdout limit reached");
        assert!(!raw.timed_out);
    }

    #[test]
    fn test_map_response_to_raw_error() {
        let resp = make_response("error", 0, Some("daemon crashed"));
        let raw = map_response_to_raw(resp);
        assert_eq!(raw.status, "DAEMON_ERROR");
        assert!(
            raw.stdout.is_empty(),
            "daemon error 的 error_msg 不应放入 stdout"
        );
        assert_eq!(raw.stderr, b"daemon crashed");
    }

    #[test]
    fn test_map_response_to_raw_cancelled() {
        let resp = make_response("cancelled", 0, Some("user cancelled"));
        let raw = map_response_to_raw(resp);
        assert_eq!(raw.status, "DAEMON_CANCELLED");
        assert!(
            raw.stdout.is_empty(),
            "daemon cancelled 的 error_msg 不应放入 stdout"
        );
        assert_eq!(raw.stderr, b"user cancelled");
    }

    #[test]
    fn test_map_response_to_raw_timeout() {
        let resp = make_response("timeout", 0, None);
        let raw = map_response_to_raw(resp);
        assert_eq!(raw.status, "timeout");
        assert!(raw.timed_out);
    }
}
