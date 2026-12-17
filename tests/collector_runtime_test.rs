//! CollectorRuntime 集成测试（需要 collector-client feature）
#![cfg(feature = "collector-client")]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UnixListener;
use tokio_stream::StreamExt;
use tonic::{Code, Request, Response, Status};

use podflow::collector::proto::collector_server::{Collector, CollectorServer};
use podflow::collector::proto::{
    CancelRequest, CancelResponse, CollectRequest, CollectResponse, HealthRequest, HealthResponse,
    PermissionCheckRequest, PermissionCheckResponse, ReadProcRequest, ReadProcResponse,
};
use podflow::collector::runtime::{
    CollectorFallback, CollectorMode, CollectorRuntime, CollectorRuntimeConfig,
};
use podflow::collector::CollectorRawOutput;

#[derive(Clone, Default)]
struct MockCollector {
    failures: Arc<std::sync::Mutex<VecDeque<Code>>>,
}

impl MockCollector {
    fn with_failures(failures: Vec<Code>) -> Self {
        Self {
            failures: Arc::new(std::sync::Mutex::new(failures.into())),
        }
    }
}

#[tonic::async_trait]
impl Collector for MockCollector {
    async fn collect_bpftrace(
        &self,
        _request: Request<CollectRequest>,
    ) -> Result<Response<CollectResponse>, Status> {
        if let Some(code) = self.failures.lock().unwrap().pop_front() {
            // Code::Ok is a test-only sentinel for a successful RPC between
            // failures; an empty queue also means success.
            if code != Code::Ok {
                return Err(Status::new(code, format!("mock {:?} failure", code)));
            }
        }
        Ok(Response::new(CollectResponse {
            collection_id: "mock-collection-id".to_string(),
            raw_output: b"{\"type\":\"start\"}\n{\"type\":\"tcp_connect\",\"latency_us\":1200}\n"
                .to_vec(),
            duration_ms: 100,
            status: "success".to_string(),
            error_msg: None,
            event_count: 1,
            bytes_collected: 64,
        }))
    }

    async fn read_proc(
        &self,
        _request: Request<ReadProcRequest>,
    ) -> Result<Response<ReadProcResponse>, Status> {
        unimplemented!()
    }

    async fn cancel_collection(
        &self,
        _request: Request<CancelRequest>,
    ) -> Result<Response<CancelResponse>, Status> {
        unimplemented!()
    }

    async fn health(
        &self,
        _request: Request<HealthRequest>,
    ) -> Result<Response<HealthResponse>, Status> {
        unimplemented!()
    }

    async fn check_permission(
        &self,
        _request: Request<PermissionCheckRequest>,
    ) -> Result<Response<PermissionCheckResponse>, Status> {
        unimplemented!()
    }
}

fn temp_socket_path() -> (String, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("collector.sock");
    (path.to_string_lossy().to_string(), dir)
}

struct MockServerHandle {
    socket_path: String,
    accepted_connections: Arc<AtomicUsize>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl MockServerHandle {
    fn accepted_connections(&self) -> usize {
        self.accepted_connections.load(Ordering::SeqCst)
    }

    async fn stop(mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if tokio::time::timeout(Duration::from_secs(2), &mut self.task)
            .await
            .is_err()
        {
            self.task.abort();
            let _ = self.task.await;
        }
        let _ = tokio::fs::remove_file(&self.socket_path).await;
        // 等待旧连接的任务退出，确保下一次 RPC 能观察到断线。
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn start_mock_server(socket_path: &str) -> MockServerHandle {
    start_mock_server_with_failures(socket_path, Vec::new()).await
}

async fn start_mock_server_with_failures(
    socket_path: &str,
    failures: Vec<Code>,
) -> MockServerHandle {
    let listener = UnixListener::bind(socket_path).unwrap();
    let accepted_connections = Arc::new(AtomicUsize::new(0));
    let accepted = Arc::clone(&accepted_connections);
    let incoming = tokio_stream::wrappers::UnixListenerStream::new(listener).map(move |stream| {
        if stream.is_ok() {
            accepted.fetch_add(1, Ordering::SeqCst);
        }
        stream
    });
    let server = CollectorServer::new(MockCollector::with_failures(failures));
    let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(server)
            .serve_with_incoming_shutdown(incoming, async {
                let _ = shutdown_rx.await;
            })
            .await;
    });
    // 给 server 一点启动时间
    tokio::time::sleep(Duration::from_millis(50)).await;
    MockServerHandle {
        socket_path: socket_path.to_string(),
        accepted_connections,
        shutdown: Some(shutdown),
        task,
    }
}

fn network_config() -> podflow::collector::network::NetworkCollectorConfig {
    podflow::collector::network::NetworkCollectorConfig {
        task_id: "test-task".to_string(),
        time_window: podflow::types::evidence::TimeWindow {
            start_time_ms: 0,
            end_time_ms: 1000,
            collection_interval_ms: None,
        },
        pod: None,
        container_id: None,
        cgroup_id: None,
        network_target: None,
        requested_metrics: vec![],
        requested_events: vec![],
        nri_table: None,
        target_pids: None,
    }
}

fn runtime_config(
    mode: CollectorMode,
    socket_path: String,
    fallback: CollectorFallback,
    allow_dev_mode: bool,
) -> CollectorRuntimeConfig {
    CollectorRuntimeConfig {
        mode,
        socket_path,
        allow_dev_mode,
        fallback,
        cgroup_root: "/sys/fs/cgroup".to_string(),
    }
}

#[tokio::test]
async fn test_client_connect_and_collect_bpftrace() {
    let (socket_path, _dir) = temp_socket_path();
    let _server = start_mock_server(&socket_path).await;

    let client =
        podflow::collector::collector_client::CollectorClientWrapper::connect(&socket_path)
            .await
            .expect("connect to mock server");
    let response = client
        .collect_bpftrace("task-001", "scripts/test.bt", 1, None, "network")
        .await
        .expect("collect_bpftrace");

    assert_eq!(response.collection_id, "mock-collection-id");
    assert_eq!(response.status, "success");

    let raw = podflow::collector::collector_client::map_response_to_raw(response);
    assert_eq!(raw.status, "success");
    assert!(!raw.stdout.is_empty());
    assert!(!raw.timed_out);
}

#[tokio::test]
async fn test_runtime_auto_socket_missing_fallback_none() {
    let dir = tempfile::tempdir().unwrap();
    let socket_path = dir
        .path()
        .join("missing.sock")
        .to_string_lossy()
        .to_string();

    let config = CollectorRuntimeConfig {
        mode: CollectorMode::Auto,
        socket_path,
        allow_dev_mode: false,
        fallback: CollectorFallback::None,
        cgroup_root: "/sys/fs/cgroup".to_string(),
    };
    let runtime = CollectorRuntime::new(config).await;

    use podflow::collector::network::NetworkCollectorConfig;
    use podflow::types::evidence::TimeWindow;

    let cfg = NetworkCollectorConfig {
        task_id: "test-task".to_string(),
        time_window: TimeWindow {
            start_time_ms: 0,
            end_time_ms: 1000,
            collection_interval_ms: None,
        },
        pod: None,
        container_id: None,
        cgroup_id: None,
        network_target: None,
        requested_metrics: vec![],
        requested_events: vec![],
        nri_table: None,
        target_pids: None,
    };

    let result = runtime.collect_network(cfg).await;
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(err.contains("Collector daemon unavailable") || err.contains("fallback not allowed"));
}

#[tokio::test]
async fn test_runtime_auto_fallback_in_process_not_allowed() {
    let dir = tempfile::tempdir().unwrap();
    let socket_path = dir
        .path()
        .join("missing.sock")
        .to_string_lossy()
        .to_string();

    let config = CollectorRuntimeConfig {
        mode: CollectorMode::Auto,
        socket_path,
        allow_dev_mode: false,
        fallback: CollectorFallback::InProcess,
        cgroup_root: "/sys/fs/cgroup".to_string(),
    };
    let runtime = CollectorRuntime::new(config).await;

    use podflow::collector::network::NetworkCollectorConfig;
    use podflow::types::evidence::TimeWindow;

    let cfg = NetworkCollectorConfig {
        task_id: "test-task".to_string(),
        time_window: TimeWindow {
            start_time_ms: 0,
            end_time_ms: 1000,
            collection_interval_ms: None,
        },
        pod: None,
        container_id: None,
        cgroup_id: None,
        network_target: None,
        requested_metrics: vec![],
        requested_events: vec![],
        nri_table: None,
        target_pids: None,
    };

    let result = runtime.collect_network(cfg).await;
    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(err.contains("Collector daemon unavailable") || err.contains("fallback not allowed"));
}

#[tokio::test]
async fn test_first_request_connects_without_startup_backoff() {
    let (socket_path, _dir) = temp_socket_path();
    let runtime = CollectorRuntime::new(runtime_config(
        CollectorMode::Daemon,
        socket_path.clone(),
        CollectorFallback::None,
        false,
    ))
    .await;

    // The startup probe failed because the socket did not exist. A daemon that
    // appears before the first request must still be tried immediately.
    let server = start_mock_server(&socket_path).await;
    runtime
        .collect_network(network_config())
        .await
        .expect("first request must not inherit startup backoff");
    assert_eq!(server.accepted_connections(), 1);
    server.stop().await;
}

#[tokio::test]
async fn test_request_level_errors_do_not_invalidate_runtime_connection() {
    let (socket_path, _dir) = temp_socket_path();
    let server = start_mock_server_with_failures(
        &socket_path,
        vec![
            Code::NotFound,
            Code::PermissionDenied,
            Code::DeadlineExceeded,
        ],
    )
    .await;
    let runtime = CollectorRuntime::new(runtime_config(
        CollectorMode::Daemon,
        socket_path,
        CollectorFallback::None,
        false,
    ))
    .await;

    assert!(matches!(
        runtime.collect_network(network_config()).await,
        Err(podflow::types::error::PodflowError::InternalError(_))
    ));
    assert!(matches!(
        runtime.collect_network(network_config()).await,
        Err(podflow::types::error::PodflowError::PermissionError(_))
    ));
    assert!(matches!(
        runtime.collect_network(network_config()).await,
        Err(podflow::types::error::PodflowError::NetworkError(_))
    ));
    runtime
        .collect_network(network_config())
        .await
        .expect("request-level errors must retain the healthy channel");
    assert_eq!(server.accepted_connections(), 1);
    server.stop().await;
}

#[tokio::test]
async fn test_unknown_and_internal_failures_invalidate_after_three() {
    let (socket_path, _dir) = temp_socket_path();
    let server = start_mock_server_with_failures(
        &socket_path,
        vec![Code::Unknown, Code::Internal, Code::Unknown],
    )
    .await;
    let runtime = CollectorRuntime::new(runtime_config(
        CollectorMode::Daemon,
        socket_path,
        CollectorFallback::None,
        false,
    ))
    .await;

    for _ in 0..2 {
        assert!(matches!(
            runtime.collect_network(network_config()).await,
            Err(podflow::types::error::PodflowError::InternalError(_))
        ));
    }
    assert!(matches!(
        runtime.collect_network(network_config()).await,
        Err(podflow::types::error::PodflowError::NetworkError(_))
    ));
    assert!(matches!(
        runtime.collect_network(network_config()).await,
        Err(podflow::types::error::PodflowError::NetworkError(_))
    ));
    assert_eq!(
        server.accepted_connections(),
        1,
        "the throttled request after the third failure must not reconnect"
    );
    server.stop().await;
}

#[tokio::test]
async fn test_two_ambiguous_failures_keep_connection_and_success_resets_count() {
    let (socket_path, _dir) = temp_socket_path();
    let server = start_mock_server_with_failures(
        &socket_path,
        vec![
            Code::Unknown,
            Code::Internal,
            Code::Ok,
            Code::Unknown,
            Code::Internal,
            Code::Ok,
        ],
    )
    .await;
    let runtime = CollectorRuntime::new(runtime_config(
        CollectorMode::Daemon,
        socket_path,
        CollectorFallback::None,
        false,
    ))
    .await;

    for expected_internal in [true, true, false, true, true, false] {
        let result = runtime.collect_network(network_config()).await;
        if expected_internal {
            assert!(matches!(
                result,
                Err(podflow::types::error::PodflowError::InternalError(_))
            ));
        } else {
            result.expect("two failures followed by success must retain the channel");
        }
    }
    assert_eq!(server.accepted_connections(), 1);
    server.stop().await;
}

#[tokio::test]
async fn test_runtime_daemon_reconnects_after_mock_server_restart() {
    let (socket_path, _dir) = temp_socket_path();
    let first_server = start_mock_server(&socket_path).await;
    let runtime = CollectorRuntime::new(runtime_config(
        CollectorMode::Daemon,
        socket_path.clone(),
        CollectorFallback::None,
        false,
    ))
    .await;

    runtime
        .collect_network(network_config())
        .await
        .expect("initial daemon collection should succeed");
    assert!(first_server.accepted_connections() >= 1);
    first_server.stop().await;

    let disconnected = runtime.collect_network(network_config()).await;
    assert!(
        disconnected.is_err(),
        "RPC should report the stopped daemon before reconnecting"
    );

    let second_server = start_mock_server(&socket_path).await;
    let throttled = runtime.collect_network(network_config()).await;
    assert!(
        throttled.is_err(),
        "reconnect inside the two-second backoff window must be throttled"
    );
    assert_eq!(
        second_server.accepted_connections(),
        0,
        "throttled calls must not open another socket connection"
    );

    tokio::time::sleep(Duration::from_millis(2100)).await;
    let recovered = runtime
        .collect_network(network_config())
        .await
        .expect("collection should reconnect after the backoff window");
    assert_eq!(recovered.collection.collection_status, "success");
    assert_eq!(
        second_server.accepted_connections(),
        1,
        "recovery should establish exactly one new connection"
    );
    second_server.stop().await;
}

#[tokio::test]
async fn test_runtime_auto_disconnect_uses_configured_in_process_fallback() {
    let (socket_path, _dir) = temp_socket_path();
    let server = start_mock_server(&socket_path).await;
    let runtime = CollectorRuntime::new(runtime_config(
        CollectorMode::Auto,
        socket_path,
        CollectorFallback::InProcess,
        true,
    ))
    .await;

    runtime
        .collect_network(network_config())
        .await
        .expect("initial daemon collection should succeed");
    server.stop().await;

    // 不依赖宿主机 bpftrace/sudo 权限：假 sudo 只产生合法控制行后立即退出。
    let fake_bin = tempfile::tempdir().unwrap();
    let fake_sudo = fake_bin.path().join("sudo");
    std::fs::write(&fake_sudo, "#!/bin/sh\nprintf '{\"type\":\"start\"}\\n'\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(&fake_sudo).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_sudo, permissions).unwrap();
    }
    let original_path = std::env::var_os("PATH");
    std::env::set_var("PATH", fake_bin.path());
    let fallback = runtime.collect_network(network_config()).await;
    if let Some(path) = original_path {
        std::env::set_var("PATH", path);
    } else {
        std::env::remove_var("PATH");
    }

    let evidence = fallback
        .expect("Auto should fall back on the first RPC transport failure without real sudo");
    assert_eq!(evidence.collection.collection_status, "success");
}

#[test]
fn test_collector_raw_output_fields() {
    let raw = CollectorRawOutput {
        stdout: vec![1, 2, 3],
        stderr: vec![4, 5, 6],
        status: "success".to_string(),
        duration_ms: 100,
        timed_out: false,
    };
    let cloned = raw.clone();
    assert_eq!(cloned.stdout, vec![1, 2, 3]);
    assert_eq!(cloned.status, "success");
}
