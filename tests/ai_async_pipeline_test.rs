//! AI 异步流水线集成测试（离线，axum mock HTTP）
//!
//! 验证 AI 适配器与 async_bridge 工作线程的通知通道在离线环境下的行为。

use axum::http::StatusCode;
use axum::{routing::post, Json, Router};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::timeout;

use podflow::ai::async_bridge::{
    start_ai_system, AiCompletionNotification, AiResultStore, AiTask, AiTaskPriority, AiTaskQueue,
    AiWorker, AiWorkerConfig,
};
use podflow::ai::{AiAdapter, AiAdapterConfig};
use podflow::types::diagnosis::AiStatus;
use podflow::types::diagnosis::{
    Conclusion, DiagnosisResult, DiagnosisStatus, EvidenceStrength, Traceability, TriggerInfo,
};
use podflow::types::evidence::{Attribution, CollectionMeta, Evidence, Scope, TimeWindow};

// ---------------------------------------------------------------------------
// 辅助函数：构造离线可用的诊断 / 证据
// ---------------------------------------------------------------------------

fn make_test_diagnosis(task_id: &str) -> DiagnosisResult {
    DiagnosisResult {
        schema_version: "diagnosis.v0.2".to_string(),
        task_id: task_id.to_string(),
        status: DiagnosisStatus::Done,
        runtime: None,
        trigger: TriggerInfo {
            trigger_type: "manual".to_string(),
            trigger_reason: "ai-async-test".to_string(),
            trigger_time_ms: 1,
            matched_condition: None,
            event_type: None,
        },
        evidence_refs: vec![],
        conclusions: vec![Conclusion {
            conclusion_id: "c1".to_string(),
            title: "I/O 延迟异常".to_string(),
            confidence: 0.5,
            evidence_strength: EvidenceStrength::Medium,
            severity: Some(7),
            details: None,
        }],
        recommendations: vec![],
        traceability: Traceability {
            references: vec![],
            engine_version: None,
        },
        ai: None,
    }
}

fn make_test_evidence(task_id: &str) -> Evidence {
    let mut metrics = HashMap::new();
    metrics.insert("io_latency_p99_ms".to_string(), 150.0);
    metrics.insert("io_throughput_iops".to_string(), 1000.0);

    Evidence {
        schema_version: "evidence.v0.2".to_string(),
        task_id: task_id.to_string(),
        evidence_id: "e1".to_string(),
        evidence_type: "block_io".to_string(),
        collection: CollectionMeta {
            collection_id: "c1".to_string(),
            collection_status: "success".to_string(),
            probe_id: "p1".to_string(),
            errors: vec![],
        },
        time_window: TimeWindow {
            start_time_ms: 0,
            end_time_ms: 1000,
            collection_interval_ms: None,
        },
        scope: Scope {
            pod: None,
            container_id: None,
            cgroup_id: None,
            pid_scope: None,
            scope_key: "scope".to_string(),
            network_target: None,
        },
        selection: None,
        metric_summary: metrics,
        events_topology: vec![],
        top_calls: None,
        attribution: Attribution {
            status: "nri_mapped".to_string(),
            confidence: Some(0.9),
            source: Some("nri".to_string()),
            mapping_version: None,
        },
    }
}

fn ai_output_json() -> String {
    serde_json::to_string(&serde_json::json!({
        "explanation": "AI 解释",
        "troubleshooting_steps": ["步骤1", "步骤2"],
        "root_cause_analysis": "根因分析",
        "ai_confidence": 0.85,
        "suggested_metrics": ["metric1"],
        "suggested_commands": ["command1"]
    }))
    .unwrap()
}

fn make_adapter_config(endpoint: String) -> AiAdapterConfig {
    AiAdapterConfig {
        endpoint,
        api_key: None,
        timeout_secs: 5,
        max_retries: 0,
        fallback_mode: podflow::ai::AiFallbackMode::KeepOriginal,
        model: "test-model".to_string(),
    }
}

// ---------------------------------------------------------------------------
// Mock HTTP 服务器
// ---------------------------------------------------------------------------

async fn start_mock_server(router: Router) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = axum::serve(listener, router);
    let handle = tokio::spawn(async move {
        let _ = server.await;
    });
    (addr, handle)
}

fn mock_chat_completion_router() -> Router {
    Router::new().route(
        "/v1/chat/completions",
        post(|_body: Json<serde_json::Value>| async move {
            let content = ai_output_json();
            Json(serde_json::json!({
                "model": "test-model",
                "choices": [{"message": {"content": content}}]
            }))
        }),
    )
}

fn mock_error_router() -> Router {
    Router::new().route(
        "/v1/chat/completions",
        post(|_body: Json<serde_json::Value>| async move {
            (StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
        }),
    )
}

// ---------------------------------------------------------------------------
// 测试用例
// ---------------------------------------------------------------------------

/// ① mock /v1/chat/completions 返回合法 AI 输出，断言解析成功
#[tokio::test]
async fn test_call_ai_success_with_mock_http() {
    let (addr, _handle) = start_mock_server(mock_chat_completion_router()).await;
    let config = make_adapter_config(format!("http://{}/v1/chat/completions", addr));
    let adapter = AiAdapter::new(config);

    let task_id = "task-success-001";
    let diagnosis = make_test_diagnosis(task_id);
    let evidences = vec![make_test_evidence(task_id)];

    let input = adapter.build_input(&diagnosis, &evidences);
    let result = adapter.call_ai(&input).await;

    assert!(result.is_ok(), "mock AI 调用应成功: {:?}", result.err());
    let output = result.unwrap();
    assert!((output.ai_confidence - 0.85).abs() < f64::EPSILON);
    assert_eq!(output.explanation, "AI 解释");
    assert_eq!(output.troubleshooting_steps.len(), 2);
}

/// ② mock 返回 500，断言错误
#[tokio::test]
async fn test_call_ai_http_error() {
    let (addr, _handle) = start_mock_server(mock_error_router()).await;
    let config = make_adapter_config(format!("http://{}/v1/chat/completions", addr));
    let adapter = AiAdapter::new(config);

    let task_id = "task-error-001";
    let diagnosis = make_test_diagnosis(task_id);
    let evidences = vec![make_test_evidence(task_id)];

    let input = adapter.build_input(&diagnosis, &evidences);
    let result = adapter.call_ai(&input).await;

    assert!(result.is_err(), "500 响应应返回错误");
    let err = result.unwrap_err();
    assert!(
        err.to_string().contains("500"),
        "错误信息应包含 500: {}",
        err
    );
}

/// ③ endpoint 不可达时 process 走降级，AiStatus 非 Ok 且原诊断保留
#[tokio::test]
async fn test_process_fallback_on_ai_failure() {
    let config = make_adapter_config("http://127.0.0.1:1/v1/chat/completions".to_string());
    let adapter = AiAdapter::new(config);

    let task_id = "task-fallback-001";
    let diagnosis = make_test_diagnosis(task_id);
    let evidences = vec![make_test_evidence(task_id)];

    let result = adapter.process(&diagnosis, &evidences).await;

    assert_ne!(result.ai_status, AiStatus::Ok, "AI 失败时应返回非 Ok 状态");
    assert_eq!(result.original.task_id, task_id);
    assert_eq!(result.enhanced.task_id, task_id);
    assert!(result.ai_output.is_none(), "失败时无 AI 输出");
}

/// ④ 外部 notif channel + AiTaskQueue + AiResultStore + AiWorker 端到端
#[tokio::test]
async fn test_queue_worker_store_notification_e2e() {
    let (addr, _handle) = start_mock_server(mock_chat_completion_router()).await;

    let config = AiWorkerConfig {
        adapter_config: make_adapter_config(format!("http://{}/v1/chat/completions", addr)),
        max_concurrent: 1,
        queue_timeout_ms: 30_000,
        retry_limit: 0,
        poll_interval_ms: 50,
        cleanup_interval_secs: 3600,
        queue_capacity: 100,
    };

    let (notif_tx, mut notif_rx) = mpsc::channel::<AiCompletionNotification>(100);
    let (queue, rx) = AiTaskQueue::new(100);
    let queue = Arc::new(queue);
    let store = Arc::new(AiResultStore::new());

    let worker = AiWorker::new(
        config,
        rx,
        Arc::clone(&store),
        queue.get_pending_tasks(),
        Some(notif_tx),
    );
    tokio::spawn(worker.run());

    let task_id = "task-e2e-001";
    let diagnosis = make_test_diagnosis(task_id);
    let evidences = vec![make_test_evidence(task_id)];

    queue
        .submit(AiTask::new(
            task_id.to_string(),
            diagnosis,
            evidences,
            AiTaskPriority::High,
        ))
        .await
        .expect("提交 AI 任务失败");

    let deadline = Duration::from_secs(5);
    let received = timeout(deadline, notif_rx.recv()).await;
    assert!(received.is_ok(), "应在 {deadline:?} 内收到完成通知");
    let notification = received.unwrap().expect("通知通道不应关闭");
    assert_eq!(notification.task_id, task_id);
    assert_eq!(notification.status, "completed");

    let stored = timeout(deadline, store.get(task_id))
        .await
        .expect("等待 store 结果超时")
        .expect("store 中应存在结果");
    assert_eq!(stored.ai_status, AiStatus::Ok);
}

/// ⑤ mock 返回 500 时 worker 发送 failed 通知，store 中状态非 Ok
#[tokio::test]
async fn test_queue_worker_notifies_failed_path_on_http_500() {
    let (addr, _handle) = start_mock_server(mock_error_router()).await;

    let config = AiWorkerConfig {
        adapter_config: make_adapter_config(format!("http://{}/v1/chat/completions", addr)),
        max_concurrent: 1,
        queue_timeout_ms: 30_000,
        retry_limit: 0,
        poll_interval_ms: 50,
        cleanup_interval_secs: 3600,
        queue_capacity: 100,
    };

    let (notif_tx, mut notif_rx) = mpsc::channel::<AiCompletionNotification>(100);
    let (queue, rx) = AiTaskQueue::new(100);
    let queue = Arc::new(queue);
    let store = Arc::new(AiResultStore::new());

    let worker = AiWorker::new(
        config,
        rx,
        Arc::clone(&store),
        queue.get_pending_tasks(),
        Some(notif_tx),
    );
    tokio::spawn(worker.run());

    let task_id = "task-failed-001";
    let diagnosis = make_test_diagnosis(task_id);
    let evidences = vec![make_test_evidence(task_id)];

    queue
        .submit(AiTask::new(
            task_id.to_string(),
            diagnosis,
            evidences,
            AiTaskPriority::High,
        ))
        .await
        .expect("提交 AI 任务失败");

    let deadline = Duration::from_secs(5);
    let received = timeout(deadline, notif_rx.recv()).await;
    assert!(received.is_ok(), "应在 {deadline:?} 内收到完成通知");
    let notification = received.unwrap().expect("通知通道不应关闭");
    assert_eq!(notification.task_id, task_id);
    assert_eq!(notification.status, "failed");

    let stored = timeout(deadline, store.get(task_id))
        .await
        .expect("等待 store 结果超时")
        .expect("store 中应存在结果");
    assert_ne!(stored.ai_status, AiStatus::Ok);
}

/// ⑥ start_ai_system 新签名冒烟测试：返回的 rx 可用、无内部即关闭通道
#[tokio::test]
async fn test_start_ai_system_new_signature_smoke() {
    let config = AiWorkerConfig {
        adapter_config: make_adapter_config("http://127.0.0.1:1/v1/chat/completions".to_string()),
        max_concurrent: 1,
        queue_timeout_ms: 30_000,
        retry_limit: 0,
        poll_interval_ms: 50,
        cleanup_interval_secs: 3600,
        queue_capacity: 100,
    };

    let (queue, _store, mut rx) = start_ai_system(config);

    let task_id = "task-smoke-001";
    let diagnosis = make_test_diagnosis(task_id);
    let task = AiTask::new(
        task_id.to_string(),
        diagnosis,
        vec![make_test_evidence(task_id)],
        AiTaskPriority::Normal,
    );

    queue.submit(task).await.expect("提交任务失败");

    let received = timeout(Duration::from_secs(2), rx.recv()).await;
    assert!(received.is_ok(), "返回的 Receiver 应能正常接收任务");
    let task = received.unwrap().expect("任务通道不应关闭");
    assert_eq!(task.task_id, task_id);
}
