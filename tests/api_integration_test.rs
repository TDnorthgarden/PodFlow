//! 集成测试 - API 端点测试
//!
//! 测试内容：
//! 1. 手动触发诊断端点 (/v1/diagnostics:trigger)
//! 2. NRI Webhook 端点 (/v1/nri/events)
//! 3. 完整链路：NRI 事件 -> 触发诊断 -> 验证输出

use axum::body::Body;
use axum::http::{Request, StatusCode};
use std::sync::Arc;
use tower::util::ServiceExt;

/// 在 deadline 内轮询条件，替代固定 sleep。
async fn wait_for<F: FnMut() -> bool>(mut f: F) {
    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(2);
    while !f() {
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
    }
}

// 引入被测模块
use podflow::api::nri::router as nri_router;
use podflow::api::rule_management::{router as rule_router, RuleApiState};
use podflow::api::trigger::router as trigger_router;
use podflow::api::trigger::TriggerState;
use podflow::collector::nri_mapping_v2::{
    NriContainerInfo, NriEvent, NriMappingTableV2, NriPodEvent,
};
use podflow::collector::nri_v3::{NriV3, NriV3Config};
use podflow::collector::runtime::CollectorRuntime;
use podflow::diagnosis::rule_manager::RuleManager;
use podflow::publisher::ResultPublisher;

/// 构造测试用的 TriggerState
fn create_trigger_state(nri_table: Arc<NriMappingTableV2>) -> TriggerState {
    let temp_dir = std::env::temp_dir().join(format!("podflow_test_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir).unwrap();
    TriggerState {
        nri_table,
        rule_manager: Arc::new(RuleManager::new()),
        ai_queue: None,
        ai_adapter: None,
        publisher: Arc::new(ResultPublisher::new(temp_dir.to_str().unwrap())),
        collector: Arc::new(CollectorRuntime::new_in_process()),
    }
}

/// 测试手动触发诊断端点
/// 忽略原因：需要 root 权限和真实 bpftrace 工具，否则会挂起。
#[tokio::test]
#[ignore = "requires root/bpftrace"]
async fn test_trigger_endpoint() {
    // 创建共享的 NRI 映射表
    let nri_table = Arc::new(NriMappingTableV2::new());
    // 构建应用路由（传入 NRI 映射表、AI 队列和 AI 适配器）
    let app = trigger_router(create_trigger_state(Arc::clone(&nri_table)));

    // 构建触发请求
    let request_body = serde_json::json!({
        "trigger_type": "manual",
        "target": {
            "pod_uid": "test-pod-001",
            "namespace": "default",
            "pod_name": "test-pod",
            "cgroup_id": "cgroup-test-001"
        },
        "time_window": {
            "start_time_ms": 1700000000000_i64,
            "end_time_ms": 1700000050000_i64
        },
        "collection_options": {
            "requested_evidence_types": ["block_io", "network"],
            "requested_metrics_by_type": {
                "block_io": {
                    "requested_metrics": ["io_latency_p99_ms", "io_ops_per_s"]
                }
            }
        },
        "idempotency_key": "test-key-001"
    });

    let request = Request::builder()
        .method("POST")
        .uri("/v1/diagnostics:trigger")
        .header("Content-Type", "application/json")
        .body(Body::from(request_body.to_string()))
        .unwrap();

    // 发送请求
    let response = app.oneshot(request).await.unwrap();

    // 验证响应
    assert_eq!(response.status(), StatusCode::OK);

    // 解析响应体
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

    // 验证响应结构
    assert!(json.get("task_id").is_some());
    assert!(json.get("status").is_some());
    assert_eq!(json["status"], "done");
    assert!(json.get("evidence_count").is_some());
    assert!(json.get("diagnosis_preview").is_some());
}

/// 测试 NRI Webhook 端点 - ADD 事件
#[tokio::test]
async fn test_nri_webhook_add_event() {
    // 创建 NriV3 实例
    let nri_v3 = Arc::new(
        NriV3::new(NriV3Config {
            enable_persistence: false,
            ..Default::default()
        })
        .await
        .unwrap(),
    );
    let app = nri_router(Arc::clone(&nri_v3));

    // 构建 NRI 事件请求
    let request_body = serde_json::json!({
        "event_type": "ADD",
        "pod_uid": "nri-test-pod-001",
        "pod_name": "nri-test-pod",
        "namespace": "default",
        "containers": [
            {
                "container_id": "container-nri-001",
                "container_name": "main",
                "cgroup_ids": ["cgroup-nri-001"],
                "pids": [1001, 1002],
                "runtime": "runc",
                "labels": {
                    "app": "test-app",
                    "tier": "backend"
                },
                "annotations": {
                    "example.io/container-owner": "podflow"
                }
            }
        ],
        "node_name": "node-1",
        "labels": {
            "app": "test-app"
        },
        "annotations": {
            "example.io/pod-owner": "podflow"
        }
    });

    let request = Request::builder()
        .method("POST")
        .uri("/v1/nri/events")
        .header("Content-Type", "application/json")
        .body(Body::from(request_body.to_string()))
        .unwrap();

    // 发送请求
    let response = app.clone().oneshot(request).await.unwrap();

    // 验证响应
    assert_eq!(response.status(), StatusCode::OK);

    // 解析响应体
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

    // 验证响应结构
    assert_eq!(json["status"], "success");
    assert!(json.get("stats").is_some());

    // 等待事件处理完成并校验 NriV3 映射表
    nri_v3.flush().await;
    wait_for(|| nri_v3.table().pod_count() == 1 && nri_v3.table().container_count() == 1).await;
    assert_eq!(nri_v3.table().pod_count(), 1);
    assert_eq!(nri_v3.table().container_count(), 1);

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/nri/pods/nri-test-pod-001")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["labels"]["app"], "test-app");
    assert_eq!(json["annotations"]["example.io/pod-owner"], "podflow");
    assert_eq!(json["containers"][0]["labels"]["tier"], "backend");
    assert_eq!(
        json["containers"][0]["annotations"]["example.io/container-owner"],
        "podflow"
    );

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/nri/pods")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(json["pods"][0].get("labels").is_none());
    assert!(json["pods"][0].get("annotations").is_none());

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/nri/pods?include_metadata=true")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["pods"][0]["labels"]["app"], "test-app");
    assert_eq!(
        json["pods"][0]["annotations"]["example.io/pod-owner"],
        "podflow"
    );
}

#[tokio::test]
async fn test_nri_webhook_omits_empty_metadata_from_api_response() {
    let nri_v3 = Arc::new(
        NriV3::new(NriV3Config {
            enable_persistence: false,
            ..Default::default()
        })
        .await
        .unwrap(),
    );
    let app = nri_router(Arc::clone(&nri_v3));
    let request_body = serde_json::json!({
        "event_type": "ADD",
        "pod_uid": "pod-without-metadata",
        "pod_name": "plain-pod",
        "namespace": "default",
        "containers": [{
            "container_id": "plain-container",
            "cgroup_ids": ["plain-cgroup"],
            "pids": []
        }]
    });
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/v1/nri/events")
                .header("Content-Type", "application/json")
                .body(Body::from(request_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    nri_v3.flush().await;
    wait_for(|| nri_v3.table().pod_count() == 1).await;

    let response = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/nri/pods/pod-without-metadata")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(json.get("labels").is_none());
    assert!(json.get("annotations").is_none());
    assert!(json["containers"][0].get("labels").is_none());
    assert!(json["containers"][0].get("annotations").is_none());
}

/// 测试 NRI Webhook 端点 - DELETE 事件
#[tokio::test]
async fn test_nri_webhook_delete_event() {
    // 创建 NriV3 实例（用于路由）
    let nri_v3 = Arc::new(
        NriV3::new(NriV3Config {
            enable_persistence: false,
            ..Default::default()
        })
        .await
        .unwrap(),
    );
    let nri_table = nri_v3.table();

    // 先添加一个 Pod
    let add_event = NriPodEvent {
        pod_uid: "pod-to-delete".to_string(),
        pod_name: "delete-me".to_string(),
        namespace: "default".to_string(),
        containers: vec![NriContainerInfo {
            container_id: "container-del".to_string(),
            cgroup_ids: vec!["cgroup-del".to_string()],
            pids: vec![2001],
            ..Default::default()
        }],
        ..Default::default()
    };
    nri_table
        .update_from_nri(NriEvent::AddOrUpdate(add_event))
        .unwrap();

    assert_eq!(nri_table.pod_count(), 1);

    // 然后删除它
    let app = nri_router(Arc::clone(&nri_v3));
    let request_body = serde_json::json!({
        "event_type": "DELETE",
        "pod_uid": "pod-to-delete",
        "pod_name": "delete-me",
        "namespace": "default",
        "containers": []
    });

    let request = Request::builder()
        .method("POST")
        .uri("/v1/nri/events")
        .header("Content-Type", "application/json")
        .body(Body::from(request_body.to_string()))
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // 等待批量处理器处理完 DELETE 事件
    nri_v3.flush().await;
    wait_for(|| nri_table.pod_count() == 0 && nri_table.container_count() == 0).await;

    // 验证映射表已删除
    assert_eq!(nri_table.pod_count(), 0);
    assert_eq!(nri_table.container_count(), 0);
}

/// 测试 NRI Webhook 端点 - 未知事件类型
#[tokio::test]
async fn test_nri_webhook_unknown_event() {
    let nri_v3 = Arc::new(
        NriV3::new(NriV3Config {
            enable_persistence: false,
            ..Default::default()
        })
        .await
        .unwrap(),
    );
    let app = nri_router(nri_v3);

    let request_body = serde_json::json!({
        "event_type": "UNKNOWN_EVENT",
        "pod_uid": "test-pod",
        "pod_name": "test",
        "namespace": "default",
        "containers": []
    });

    let request = Request::builder()
        .method("POST")
        .uri("/v1/nri/events")
        .header("Content-Type", "application/json")
        .body(Body::from(request_body.to_string()))
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

    assert_eq!(json["status"], "error");
    assert!(json["message"]
        .as_str()
        .unwrap()
        .contains("Unknown event type"));
}

/// 测试完整链路：NRI 事件 -> 归属查询 -> 触发诊断
/// 忽略原因：触发诊断依赖 bpftrace 采集，需要 root/bpftrace。
#[tokio::test]
#[ignore = "requires root/bpftrace"]
async fn test_full_pipeline_nri_to_diagnosis() {
    // 步骤 1: 通过 NRI Webhook 添加 Pod 信息
    let nri_v3 = Arc::new(
        NriV3::new(NriV3Config {
            enable_persistence: false,
            ..Default::default()
        })
        .await
        .unwrap(),
    );
    let nri_app = nri_router(Arc::clone(&nri_v3));

    let nri_request = serde_json::json!({
        "event_type": "ADD",
        "pod_uid": "pipeline-test-pod",
        "pod_name": "pipeline-pod",
        "namespace": "default",
        "containers": [
            {
                "container_id": "pipeline-container",
                "cgroup_ids": ["pipeline-cgroup"],
                "pids": [3001]
            }
        ]
    });

    let request = Request::builder()
        .method("POST")
        .uri("/v1/nri/events")
        .header("Content-Type", "application/json")
        .body(Body::from(nri_request.to_string()))
        .unwrap();

    let response = nri_app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // 等待事件写入映射表
    nri_v3.flush().await;
    wait_for(|| nri_v3.table().pod_count() == 1).await;
    assert_eq!(nri_v3.table().pod_count(), 1);

    // 步骤 2: 触发诊断（使用相同的 cgroup_id）
    // 使用 NriV3 的映射表，确保诊断能访问到之前添加的 Pod 信息
    let trigger_app = trigger_router(create_trigger_state(nri_v3.table()));
    let trigger_request = serde_json::json!({
        "trigger_type": "manual",
        "target": {
            "pod_uid": "pipeline-test-pod",
            "namespace": "default",
            "pod_name": "pipeline-pod",
            "cgroup_id": "pipeline-cgroup"  // 与 NRI 事件中的 cgroup 匹配
        },
        "time_window": {
            "start_time_ms": 1700000000000_i64,
            "end_time_ms": 1700000050000_i64
        },
        "collection_options": {
            "requested_evidence_types": ["block_io"]
        },
        "idempotency_key": "pipeline-test-001"
    });

    let request = Request::builder()
        .method("POST")
        .uri("/v1/diagnostics:trigger")
        .header("Content-Type", "application/json")
        .body(Body::from(trigger_request.to_string()))
        .unwrap();

    let response = trigger_app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // 解析诊断响应
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

    // 验证诊断结果结构
    assert!(json.get("task_id").is_some());
    assert!(json.get("diagnosis_preview").is_some());

    let diagnosis = &json["diagnosis_preview"];
    assert!(diagnosis.get("conclusions").is_some());
    assert!(diagnosis.get("evidence_refs").is_some());
}

/// 测试 NRI 映射表查询功能
#[tokio::test]
async fn test_nri_mapping_query() {
    let nri_table = Arc::new(NriMappingTableV2::new());

    // 添加多个 Pod
    let pod1 = NriPodEvent {
        pod_uid: "pod-001".to_string(),
        pod_name: "web-server".to_string(),
        namespace: "production".to_string(),
        containers: vec![NriContainerInfo {
            container_id: "ctr-web".to_string(),
            cgroup_ids: vec!["/kubepods/pod-001/ctr-web".to_string()],
            pids: vec![1001, 1002],
            ..Default::default()
        }],
        ..Default::default()
    };

    let pod2 = NriPodEvent {
        pod_uid: "pod-002".to_string(),
        pod_name: "db-server".to_string(),
        namespace: "production".to_string(),
        containers: vec![NriContainerInfo {
            container_id: "ctr-db".to_string(),
            cgroup_ids: vec!["/kubepods/pod-002/ctr-db".to_string()],
            pids: vec![2001, 2002],
            ..Default::default()
        }],
        ..Default::default()
    };

    nri_table
        .update_from_nri(NriEvent::AddOrUpdate(pod1))
        .unwrap();
    nri_table
        .update_from_nri(NriEvent::AddOrUpdate(pod2))
        .unwrap();

    // 验证列表查询
    let all_pods = nri_table.list_all_pods();
    assert_eq!(all_pods.len(), 2);

    // 验证通过 UID 查询
    let (pod, containers) = nri_table.get_pod_details("pod-001").unwrap();
    assert_eq!(pod.pod_name, "web-server");
    assert_eq!(containers.len(), 1);

    // 验证通过 cgroup 归属查询
    let info = nri_table
        .resolve_attribution(None, Some("/kubepods/pod-002/ctr-db"), None)
        .unwrap();
    assert_eq!(info.pod_uid, Some("pod-002".to_string()));

    // 验证通过 PID 归属查询
    let info_by_pid = nri_table
        .resolve_attribution(None, None, Some(1001))
        .unwrap();
    assert_eq!(info_by_pid.pod_uid, Some("pod-001".to_string()));

    // 验证统计
    assert_eq!(nri_table.pod_count(), 2);
    assert_eq!(nri_table.container_count(), 2);
    assert_eq!(nri_table.cgroup_count(), 2);
    assert_eq!(nri_table.pid_count(), 4);
}

/// 测试 NRI 映射表在诊断触发中的使用
/// 忽略原因：触发诊断依赖 bpftrace 采集，需要 root/bpftrace。
#[tokio::test]
#[ignore = "requires root/bpftrace"]
async fn test_nri_mapping_in_diagnosis() {
    // 创建 NRI 映射表并添加 Pod
    let nri_table = Arc::new(NriMappingTableV2::new());

    let pod = NriPodEvent {
        pod_uid: "diagnosis-test-pod".to_string(),
        pod_name: "test-app".to_string(),
        namespace: "default".to_string(),
        containers: vec![NriContainerInfo {
            container_id: "test-container".to_string(),
            cgroup_ids: vec!["test-cgroup-123".to_string()],
            pids: vec![1234],
            ..Default::default()
        }],
        ..Default::default()
    };
    nri_table
        .update_from_nri(NriEvent::AddOrUpdate(pod))
        .unwrap();

    // 使用相同的 nri_table 创建触发路由
    let trigger_app = trigger_router(create_trigger_state(Arc::clone(&nri_table)));

    // 触发诊断请求，引用已存在的 cgroup
    let request_body = serde_json::json!({
        "trigger_type": "manual",
        "target": {
            "pod_uid": "diagnosis-test-pod",
            "namespace": "default",
            "pod_name": "test-app",
            "cgroup_id": "test-cgroup-123"  // NRI 表中已存在
        },
        "time_window": {
            "start_time_ms": 1700000000000_i64,
            "end_time_ms": 1700000050000_i64
        },
        "collection_options": {
            "requested_evidence_types": ["network"]
        },
        "idempotency_key": "nri-diagnosis-test-001"
    });

    let request = Request::builder()
        .method("POST")
        .uri("/v1/diagnostics:trigger")
        .header("Content-Type", "application/json")
        .body(Body::from(request_body.to_string()))
        .unwrap();

    let response = trigger_app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

    // 验证响应
    assert!(json.get("task_id").is_some());
    assert_eq!(json["status"], "done");

    // 验证诊断预览包含证据引用
    let preview = &json["diagnosis_preview"];
    assert!(preview.get("evidence_refs").is_some());
}

/// 测试通过 RuleManager 动态添加/删除规则后，诊断引擎能即时生效。
/// 该测试不依赖 root/bpftrace，仅使用合成 Evidence 验证规则闭环。
#[tokio::test]
async fn test_dynamic_rule_affects_diagnosis() {
    use podflow::diagnosis::rule_manager::{DynamicRuleDef, RuleManager};
    use podflow::types::evidence::{Attribution, CollectionMeta, Evidence, Scope, TimeWindow};
    use std::collections::HashMap;

    let rule_manager = Arc::new(RuleManager::new_empty());

    // 合成一条命中自定义规则的证据
    let mut metric_summary = HashMap::new();
    metric_summary.insert("custom_metric".to_string(), 150.0);

    let evidence = Evidence {
        schema_version: "evidence.v0.2".to_string(),
        task_id: "rule-closed-loop".to_string(),
        evidence_id: "ev-001".to_string(),
        evidence_type: "custom_type".to_string(),
        collection: CollectionMeta {
            collection_id: "col-001".to_string(),
            collection_status: "ok".to_string(),
            probe_id: String::new(),
            errors: vec![],
        },
        time_window: TimeWindow {
            start_time_ms: 1700000000000_i64,
            end_time_ms: 1700000050000_i64,
            collection_interval_ms: None,
        },
        scope: Scope::default(),
        selection: None,
        metric_summary,
        events_topology: vec![],
        top_calls: None,
        attribution: Attribution::default(),
    };

    // 添加规则：custom_metric > 100 即触发
    let rule = DynamicRuleDef {
        rule_id: "custom-high".to_string(),
        name: "Custom metric high".to_string(),
        evidence_type: "custom_type".to_string(),
        metric_name: "custom_metric".to_string(),
        threshold: 100.0,
        operator: ">".to_string(),
        conclusion_title: "Custom metric is too high".to_string(),
        severity: 7,
        description: "Test dynamic rule".to_string(),
        enabled: true,
        ..Default::default()
    };

    rule_manager.add_rule(rule).await.unwrap();

    // 规则生效后，诊断应产生目标结论
    let conclusions_with_rule = {
        let engine_arc = rule_manager.get_engine();
        let engine = engine_arc.read().await;
        engine.diagnose(std::slice::from_ref(&evidence)).conclusions
    };
    assert!(conclusions_with_rule
        .iter()
        .any(|c| c.title == "Custom metric is too high"));

    // 删除规则
    rule_manager.remove_rule("custom-high").await.unwrap();

    // 规则删除后，同一证据不再产生该结论
    let conclusions_without_rule = {
        let engine_arc = rule_manager.get_engine();
        let engine = engine_arc.read().await;
        engine.diagnose(std::slice::from_ref(&evidence)).conclusions
    };
    assert!(!conclusions_without_rule
        .iter()
        .any(|c| c.title == "Custom metric is too high"));
}

#[tokio::test]
async fn test_update_rule_status_codes() {
    use podflow::diagnosis::rule_manager::{DynamicRuleDef, RuleManager};

    let manager = Arc::new(RuleManager::new_empty());
    let rule = DynamicRuleDef {
        rule_id: "api-test-rule".to_string(),
        name: "API Test Rule".to_string(),
        evidence_type: "network".to_string(),
        metric_name: "latency_ms".to_string(),
        threshold: 100.0,
        operator: ">".to_string(),
        conclusion_title: "High latency".to_string(),
        severity: 7,
        enabled: true,
        ..Default::default()
    };
    manager.add_rule(rule).await.unwrap();

    let state = Arc::new(RuleApiState::new(manager));
    let app = rule_router(state);

    // 1. 修改不可变字段 evidence_type -> 400
    let request_body = serde_json::json!({
        "evidence_type": "block_io",
        "metric_name": "latency_ms"
    });
    let request = Request::builder()
        .method("PUT")
        .uri("/v1/rules/api-test-rule")
        .header("Content-Type", "application/json")
        .body(Body::from(request_body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    // 2. 原值回传 -> 200
    let request_body = serde_json::json!({
        "evidence_type": "network",
        "metric_name": "latency_ms"
    });
    let request = Request::builder()
        .method("PUT")
        .uri("/v1/rules/api-test-rule")
        .header("Content-Type", "application/json")
        .body(Body::from(request_body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // 3. 不存在的规则 -> 404
    let request_body = serde_json::json!({
        "threshold": 200.0
    });
    let request = Request::builder()
        .method("PUT")
        .uri("/v1/rules/non-existent-rule")
        .header("Content-Type", "application/json")
        .body(Body::from(request_body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}
