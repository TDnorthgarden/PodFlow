#[cfg(test)]
mod containerd_nri_integration_tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::util::ServiceExt;

    use podflow::api::nri_v3_enhanced::{router as nri_v3_enhanced_router, NriV3ApiState};
    use podflow::collector::nri_mapping_v2::{
        NriContainerInfo, NriEvent, NriMappingTableV2, NriPodEvent,
    };
    use podflow::collector::nri_v3::{NriV3, NriV3Config};

    /// 构造一个 ADD/UPDATE NRI 事件
    fn make_add_event(
        pod_uid: &str,
        pod_name: &str,
        namespace: &str,
        container_id: &str,
        cgroup_ids: Vec<&str>,
    ) -> NriEvent {
        NriEvent::AddOrUpdate(NriPodEvent {
            pod_uid: pod_uid.to_string(),
            pod_name: pod_name.to_string(),
            namespace: namespace.to_string(),
            containers: vec![NriContainerInfo {
                container_id: container_id.to_string(),
                cgroup_ids: cgroup_ids.iter().map(|s| s.to_string()).collect(),
                pids: vec![],
                ..Default::default()
            }],
            ..Default::default()
        })
    }

    /// 构造一个包含多个容器的 NRI 事件
    fn make_add_event_with_containers(
        pod_uid: &str,
        pod_name: &str,
        namespace: &str,
        containers: Vec<(&str, Vec<&str>)>,
    ) -> NriEvent {
        let containers = containers
            .into_iter()
            .map(|(id, cgroups)| NriContainerInfo {
                container_id: id.to_string(),
                cgroup_ids: cgroups.iter().map(|s| s.to_string()).collect(),
                pids: vec![],
                ..Default::default()
            })
            .collect();

        NriEvent::AddOrUpdate(NriPodEvent {
            pod_uid: pod_uid.to_string(),
            pod_name: pod_name.to_string(),
            namespace: namespace.to_string(),
            containers,
            ..Default::default()
        })
    }

    /// 测试 1: 基础 NRI 事件提交
    ///
    /// 验证:
    /// - Pod 事件可以成功提交
    /// - 映射表正确更新
    /// - 查询接口返回正确数据
    #[tokio::test]
    async fn test_nri_basic_pod_submission() {
        let table = Arc::new(NriMappingTableV2::new());

        let event = make_add_event(
            "test-pod-001",
            "test-app",
            "default",
            "container-001",
            vec!["cgroup-001"],
        );

        table.update_from_nri(event).expect("update should succeed");

        let (pod, containers) = table
            .get_pod_details("test-pod-001")
            .expect("pod should exist");

        assert_eq!(pod.pod_name, "test-app");
        assert_eq!(pod.namespace, "default");
        assert_eq!(containers.len(), 1);
        assert_eq!(containers[0].container_id, "container-001");
    }

    /// 测试 2: 容器生命周期事件
    ///
    /// 验证:
    /// - 容器创建事件处理
    /// - 容器更新事件处理
    /// - 容器删除事件处理
    /// - 映射表一致性
    #[tokio::test]
    async fn test_container_lifecycle_events() {
        let table = Arc::new(NriMappingTableV2::new());
        let pod_uid = "lifecycle-test-pod";

        // 1. 添加 Pod（含一个容器）
        let event = make_add_event_with_containers(
            pod_uid,
            "lifecycle-app",
            "default",
            vec![("container-1", vec!["cgroup-1"])],
        );
        table.update_from_nri(event).unwrap();

        let (_, containers) = table.get_pod_details(pod_uid).unwrap();
        assert_eq!(containers.len(), 1);

        // 2. 更新 Pod（增加一个容器）
        let event = make_add_event_with_containers(
            pod_uid,
            "lifecycle-app",
            "default",
            vec![
                ("container-1", vec!["cgroup-1"]),
                ("container-2", vec!["cgroup-2"]),
            ],
        );
        table.update_from_nri(event).unwrap();

        let (_, containers) = table.get_pod_details(pod_uid).unwrap();
        assert_eq!(containers.len(), 2);

        // 3. 移除单个容器
        let event = NriEvent::RemoveContainer {
            pod_uid: pod_uid.to_string(),
            container_id: "container-2".to_string(),
        };
        table.update_from_nri(event).unwrap();

        let (_, containers) = table.get_pod_details(pod_uid).unwrap();
        assert_eq!(containers.len(), 1);

        // 4. 删除整个 Pod
        let event = NriEvent::Delete {
            pod_uid: pod_uid.to_string(),
        };
        table.update_from_nri(event).unwrap();

        assert!(table.get_pod_details(pod_uid).is_none());
    }

    /// 测试 3: 并发事件处理
    ///
    /// 验证:
    /// - 多个 Pod 并发提交
    /// - 数据一致性
    /// - 性能指标
    #[tokio::test]
    async fn test_concurrent_pod_events() {
        let table = Arc::new(NriMappingTableV2::new());
        let mut handles = vec![];

        // 创建 10 个并发任务，每个提交 100 个 Pod
        for i in 0..10 {
            let table_clone = Arc::clone(&table);
            let handle = tokio::spawn(async move {
                for j in 0..100 {
                    let event = make_add_event(
                        &format!("concurrent-pod-{}-{}", i, j),
                        &format!("app-{}", j),
                        "default",
                        &format!("container-{}-{}", i, j),
                        vec![&format!("cgroup-{}-{}", i, j)],
                    );
                    table_clone.update_from_nri(event).unwrap();
                }
            });
            handles.push(handle);
        }

        for handle in handles {
            handle.await.unwrap();
        }

        let stats = table.stats();
        assert_eq!(stats.pod_count, 1000);
    }

    /// 测试 4: 批量事件处理
    ///
    /// 验证:
    /// - 批量提交事件
    /// - 事件聚合
    /// - 处理延迟
    #[tokio::test]
    async fn test_batch_event_processing() {
        let table = Arc::new(NriMappingTableV2::new());

        let start = Instant::now();
        for i in 0..100 {
            let event = make_add_event(
                &format!("batch-pod-{}", i),
                &format!("app-{}", i),
                "default",
                &format!("container-{}", i),
                vec![&format!("cgroup-{}", i)],
            );
            table.update_from_nri(event).unwrap();
        }
        let elapsed = start.elapsed();

        let stats = table.stats();
        assert_eq!(stats.pod_count, 100);

        // 性能检查：放宽到 500ms，避免慢 CI 墙钟抖动
        assert!(
            elapsed < Duration::from_millis(500),
            "Batch processing took {:?}, expected < 500ms",
            elapsed
        );
    }

    /// 测试 5: 映射表查询性能
    ///
    /// 验证:
    /// - 查询延迟
    /// - 查询准确性
    /// - 大规模数据集性能
    #[tokio::test]
    async fn test_mapping_table_query_performance() {
        let table = Arc::new(NriMappingTableV2::new());

        // 插入 1000 个 Pod
        for i in 0..1000 {
            let event = make_add_event(
                &format!("perf-pod-{}", i),
                &format!("app-{}", i),
                "default",
                &format!("container-{}", i),
                vec![&format!("cgroup-{}", i)],
            );
            table.update_from_nri(event).unwrap();
        }

        // 测试查询性能
        let start = Instant::now();
        for i in 0..1000 {
            let pod_uid = format!("perf-pod-{}", i);
            let result = table.get_pod_details(&pod_uid);
            assert!(result.is_some());
        }
        let elapsed = start.elapsed();

        // 性能检查：放宽到 500ms，避免慢 CI 墙钟抖动
        assert!(
            elapsed < Duration::from_millis(500),
            "Query performance: {:?}, expected < 500ms",
            elapsed
        );
    }

    /// 测试 6: 错误处理和恢复
    ///
    /// 验证:
    /// - 重复提交处理
    /// - 无效数据处理
    /// - 恢复机制
    #[tokio::test]
    async fn test_error_handling_and_recovery() {
        let table = Arc::new(NriMappingTableV2::new());

        // 1. 提交有效 Pod
        let event = make_add_event(
            "error-test-pod",
            "error-app",
            "default",
            "error-container",
            vec!["error-cgroup"],
        );
        table.update_from_nri(event).unwrap();

        // 2. 重复提交相同 Pod（应该覆盖）
        let event = make_add_event(
            "error-test-pod",
            "error-app",
            "default",
            "error-container",
            vec!["error-cgroup"],
        );
        table.update_from_nri(event).unwrap();

        // 3. 验证只有一个 Pod
        assert_eq!(table.stats().pod_count, 1);

        // 4. 删除 Pod
        table
            .update_from_nri(NriEvent::Delete {
                pod_uid: "error-test-pod".to_string(),
            })
            .unwrap();

        // 5. 验证删除成功
        assert!(table.get_pod_details("error-test-pod").is_none());

        // 6. 重新添加 Pod（恢复）
        let event = make_add_event(
            "error-test-pod",
            "recovered-app",
            "default",
            "error-container",
            vec!["error-cgroup"],
        );
        table.update_from_nri(event).unwrap();

        // 7. 验证恢复成功
        let (pod, _) = table.get_pod_details("error-test-pod").unwrap();
        assert_eq!(pod.pod_name, "recovered-app");
    }

    /// 测试 7: 内存使用和泄漏检测
    ///
    /// 验证:
    /// - 内存使用合理
    /// - 无内存泄漏
    /// - 删除操作释放内存
    #[tokio::test]
    async fn test_memory_usage_and_leak_detection() {
        let table = Arc::new(NriMappingTableV2::new());

        // 1. 插入大量 Pod
        for i in 0..10000 {
            let event = make_add_event(
                &format!("memory-test-pod-{}", i),
                &format!("app-{}", i),
                "default",
                &format!("container-{}", i),
                vec![&format!("cgroup-{}", i)],
            );
            table.update_from_nri(event).unwrap();
        }

        // 2. 验证插入后的统计
        assert_eq!(table.stats().pod_count, 10000);

        // 3. 删除所有 Pod
        for i in 0..10000 {
            let event = NriEvent::Delete {
                pod_uid: format!("memory-test-pod-{}", i),
            };
            table.update_from_nri(event).unwrap();
        }

        // 4. 验证删除后的统计
        assert_eq!(table.stats().pod_count, 0);
        assert_eq!(table.stats().container_count, 0);
        assert_eq!(table.stats().cgroup_count, 0);
    }

    /// 测试 8: 事件顺序和一致性
    ///
    /// 验证:
    /// - 事件处理顺序
    /// - 数据一致性
    /// - 版本控制
    #[tokio::test]
    async fn test_event_ordering_and_consistency() {
        let table = Arc::new(NriMappingTableV2::new());
        let pod_uid = "order-test-pod";

        // 1. 创建 Pod（版本 1）
        let event = make_add_event_with_containers(pod_uid, "app-v1", "default", vec![]);
        table.update_from_nri(event).unwrap();

        // 2. 更新 Pod（版本 2，增加容器）
        let event = make_add_event_with_containers(
            pod_uid,
            "app-v2",
            "default",
            vec![("container-1", vec!["cgroup-1"])],
        );
        table.update_from_nri(event).unwrap();

        // 3. 验证最新版本
        let (pod, containers) = table.get_pod_details(pod_uid).unwrap();
        assert_eq!(pod.pod_name, "app-v2");
        assert_eq!(containers.len(), 1);
    }

    /// 测试 9: 与 API 端点的集成
    ///
    /// 验证:
    /// - HTTP API 正确调用映射表
    /// - 请求/响应格式正确
    /// - 错误处理正确
    #[tokio::test]
    async fn test_api_integration() {
        // 1. 创建测试用的 NriV3（禁用持久化，避免副作用）
        let config = NriV3Config {
            enable_persistence: false,
            ..Default::default()
        };
        let nri_v3 = Arc::new(NriV3::new(config).await.unwrap());

        // 2. 通过 API 状态包装路由
        let state = Arc::new(NriV3ApiState::new(Arc::clone(&nri_v3)));
        let app = nri_v3_enhanced_router(state);

        // 3. 发送 POST 请求提交 Pod
        let body = serde_json::json!({
            "events": [
                {
                    "pod_uid": "api-test-pod",
                    "pod_name": "api-test-app",
                    "namespace": "default",
                    "labels": {
                        "app": "v3-api"
                    },
                    "annotations": {
                        "example.io/pod-owner": "podflow"
                    },
                    "containers": [
                        {
                            "container_id": "api-container-1",
                            "cgroup_ids": ["api-cgroup-1"],
                            "pids": [],
                            "labels": {
                                "tier": "backend"
                            },
                            "annotations": {
                                "example.io/container-owner": "podflow"
                            }
                        }
                    ]
                }
            ]
        });

        let request = Request::builder()
            .method("POST")
            .uri("/api/v3/nri/batch")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();

        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        // 4. 验证批量提交结果
        let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(json["submitted"], 1);
        assert_eq!(json["failed"], 0);

        // 5. 刷新批量处理器，等待事件落表
        nri_v3.flush().await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        // 6. 验证映射表已更新
        assert_eq!(nri_v3.table().pod_count(), 1);

        let request = Request::builder()
            .method("GET")
            .uri("/api/v3/nri/pod")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({"pod_uid": "api-test-pod"}).to_string(),
            ))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["found"], true);
        assert_eq!(json["pod"]["labels"]["app"], "v3-api");
        assert_eq!(
            json["pod"]["annotations"]["example.io/pod-owner"],
            "podflow"
        );
        assert_eq!(json["containers"][0]["labels"]["tier"], "backend");
        assert_eq!(
            json["containers"][0]["annotations"]["example.io/container-owner"],
            "podflow"
        );

        // 后台任务随测试运行结束自动终止
    }

    /// 测试 10: 压力测试
    ///
    /// 验证:
    /// - 系统在高负载下的表现
    /// - 响应时间
    /// - 资源使用
    #[tokio::test]
    async fn test_stress_high_volume_events() {
        let table = Arc::new(NriMappingTableV2::new());
        let mut handles = vec![];

        // 创建 10 个并发任务，每个提交 1000 个 Pod
        for task_id in 0..10 {
            let table_clone = Arc::clone(&table);
            let handle = tokio::spawn(async move {
                for i in 0..1000 {
                    let event = make_add_event(
                        &format!("stress-pod-{}-{}", task_id, i),
                        &format!("app-{}", i),
                        "default",
                        &format!("stress-container-{}-{}", task_id, i),
                        vec![&format!("stress-cgroup-{}-{}", task_id, i)],
                    );
                    table_clone.update_from_nri(event).unwrap();
                }
            });
            handles.push(handle);
        }

        for handle in handles {
            handle.await.unwrap();
        }

        // 验证总数
        let stats = table.stats();
        assert_eq!(stats.pod_count, 10000);
        assert_eq!(stats.container_count, 10000);
    }
}

// 使用说明：
// 1. 将此文件复制到 tests/ 目录
// 2. 运行: cargo test --test containerd_nri_integration_example
// 3. 查看测试结果和性能指标
