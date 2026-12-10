//! CollectorRuntime 集成测试（需要 collector-client feature）
#![cfg(feature = "collector-client")]

use tokio::net::UnixListener;
use tonic::{Request, Response, Status};

use podflow::collector::proto::collector_server::{Collector, CollectorServer};
use podflow::collector::proto::{
    CancelRequest, CancelResponse, CollectRequest, CollectResponse, HealthRequest, HealthResponse,
    PermissionCheckRequest, PermissionCheckResponse, ReadProcRequest, ReadProcResponse,
};
use podflow::collector::runtime::{
    CollectorFallback, CollectorMode, CollectorRuntime, CollectorRuntimeConfig,
};
use podflow::collector::CollectorRawOutput;

struct MockCollector;

#[tonic::async_trait]
impl Collector for MockCollector {
    async fn collect_bpftrace(
        &self,
        _request: Request<CollectRequest>,
    ) -> Result<Response<CollectResponse>, Status> {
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

async fn start_mock_server(socket_path: &str) {
    let path = socket_path.to_string();
    let listener = UnixListener::bind(path).unwrap();
    let incoming = tokio_stream::wrappers::UnixListenerStream::new(listener);
    let server = CollectorServer::new(MockCollector);
    tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(server)
            .serve_with_incoming(incoming)
            .await;
    });
    // 给 server 一点启动时间
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
}

#[tokio::test]
async fn test_client_connect_and_collect_bpftrace() {
    let (socket_path, _dir) = temp_socket_path();
    start_mock_server(&socket_path).await;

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
