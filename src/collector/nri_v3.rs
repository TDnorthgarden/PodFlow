//! NRI V3 集成版 - 一键启用所有优化
//!
//! 功能组合：
//! - DashMap 高性能并发存储
//! - 事件版本控制（防旧盖新）
//! - sled 持久化存储（自动恢复）
//! - 批量事件处理（背压控制）
//! - Prometheus 指标导出
//!
//! 使用方式：
//! ```rust,no_run
//! use podflow::collector::nri_v3::{NriV3, NriV3Config};
//! use podflow::types::error::PodflowError;
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     let nri = NriV3::new(NriV3Config::default())
//!         .await
//!         .map_err(|e| PodflowError::internal(&format!("{}: {}", "Failed to initialize NRI V3", e)))?;
//!     Ok(())
//! }
//! ```

use std::sync::Arc;

use tokio::sync::Mutex;

use super::nri_batch::{BatchError, BatchProcessorConfig, NriBatchProcessor};
use super::nri_mapping_v2::NriEvent;
use super::nri_mapping_v2::{NriMappingStats, NriMappingTableV2};
use super::nri_persist::{restore_from_store, NriPersistStore, PersistConfig};
use super::nri_version::EventVersionManager;
use crate::metrics::{create_metrics, UnifiedMetrics};

/// V3 配置
#[derive(Debug, Clone)]
pub struct NriV3Config {
    /// 持久化配置
    pub persistence: PersistConfig,
    /// 批量处理配置
    pub batch: BatchProcessorConfig,
    /// 是否启用持久化
    pub enable_persistence: bool,
    /// 是否启用指标
    pub enable_metrics: bool,
    /// 预分配容量
    pub capacity: CapacityConfig,
}

/// 容量配置
#[derive(Debug, Clone)]
pub struct CapacityConfig {
    pub pods: usize,
    pub containers: usize,
    pub cgroups: usize,
    pub pids: usize,
}

impl Default for NriV3Config {
    fn default() -> Self {
        Self {
            persistence: PersistConfig::default(),
            batch: BatchProcessorConfig::default(),
            enable_persistence: true,
            enable_metrics: true,
            capacity: CapacityConfig::default(),
        }
    }
}

impl Default for CapacityConfig {
    fn default() -> Self {
        Self {
            pods: 1000,
            containers: 2000,
            cgroups: 2000,
            pids: 10000,
        }
    }
}

/// NRI V3 集成结构
pub struct NriV3 {
    /// 高性能映射表
    table: Arc<NriMappingTableV2>,
    /// 版本管理器
    version_mgr: Arc<EventVersionManager>,
    /// 批量处理器
    batch_processor: NriBatchProcessor,
    /// 指标收集器
    metrics: Arc<UnifiedMetrics>,
    /// 持久化存储（可选）
    persist_store: Option<Arc<NriPersistStore>>,
    /// 后台任务句柄
    handles: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
}

impl NriV3 {
    /// 创建并初始化 NRI V3
    pub async fn new(config: NriV3Config) -> Result<Self, NriV3Error> {
        tracing::info!("[NriV3] Initializing NRI V3 with full optimizations...");

        // 1. 按需打开持久化存储，并尝试恢复或创建新表。
        //    持久化存储只打开一次，避免 init_table 与后续快照任务双开。
        let (table, persist_store): (NriMappingTableV2, Option<Arc<NriPersistStore>>) =
            if config.enable_persistence {
                let store = Arc::new(NriPersistStore::open(config.persistence.clone())?);
                tracing::info!(
                    "[NriV3] Persistence enabled at {}",
                    config.persistence.db_path
                );
                let table = Self::init_table(&config, Some(&store)).await?;
                (table, Some(store))
            } else {
                tracing::info!("[NriV3] Persistence disabled");
                let table = Self::init_table(&config, None).await?;
                (table, None)
            };
        let table = Arc::new(table);

        // 2. 创建版本管理器
        let version_mgr = Arc::new(EventVersionManager::new());
        tracing::info!("[NriV3] Event version manager initialized");

        // 3. 创建指标收集器
        let metrics = if config.enable_metrics {
            let m = create_metrics();
            tracing::info!("[NriV3] Metrics collection enabled");
            Arc::new(m)
        } else {
            Arc::new(create_metrics()) // 空实现
        };

        // 4. → 已在上文完成

        // 5. 创建批量处理器
        let (batch_processor, batch_handles) = NriBatchProcessor::new(
            config.batch.clone(),
            Arc::clone(&table),
            Arc::clone(&version_mgr),
        );

        // 6. 启动后台任务
        let handles = Arc::new(Mutex::new(batch_handles));

        // 启动快照任务
        if let Some(store) = &persist_store {
            let table_clone = Arc::clone(&table);
            let store_clone = Arc::clone(store);
            let interval = config.persistence.snapshot_interval_secs;

            let snapshot_handle = tokio::spawn(async move {
                let mut ticker = tokio::time::interval(tokio::time::Duration::from_secs(interval));

                loop {
                    ticker.tick().await;

                    let start = std::time::Instant::now();
                    match store_clone.snapshot_table(
                        &table_clone.pod_map,
                        &table_clone.container_map,
                        &table_clone.cgroup_map,
                        &table_clone.pid_map,
                    ) {
                        Ok(info) => {
                            let elapsed = start.elapsed().as_millis() as u64;
                            tracing::info!(
                                "[NriV3] Auto snapshot completed: {} pods in {}ms",
                                info.pod_count,
                                elapsed
                            );
                        }
                        Err(e) => {
                            tracing::error!("[NriV3] Auto snapshot failed: {}", e);
                        }
                    }
                }
            });
            handles.lock().await.push(snapshot_handle);
        }

        // 启动指标更新任务
        let metrics_clone = Arc::clone(&metrics);
        let table_clone = Arc::clone(&table);
        let metrics_handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(tokio::time::Duration::from_secs(10));

            loop {
                ticker.tick().await;

                // 更新映射表大小指标
                metrics_clone.update_mapping_table_size(
                    table_clone.pod_count() as u64,
                    table_clone.container_count() as u64,
                    table_clone.cgroup_count() as u64,
                    table_clone.pid_count() as u64,
                );
            }
        });
        handles.lock().await.push(metrics_handle);

        // 启动对账任务：定期清理过期 Pod 条目
        let table_clone = Arc::clone(&table);
        let version_mgr_clone = Arc::clone(&version_mgr);
        let reconciliation_handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(tokio::time::Duration::from_secs(60));
            let stale_ttl_ms: i64 = 5 * 60 * 1000; // 5 分钟过期

            loop {
                ticker.tick().await;

                let now = chrono::Utc::now().timestamp_millis();
                let mut stale_pods = Vec::new();

                // 检测过期 Pod
                for entry in table_clone.pod_map.iter() {
                    let pod = entry.value();
                    if now - pod.updated_at_ms > stale_ttl_ms && pod.updated_at_ms > 0 {
                        stale_pods.push(pod.pod_uid.clone());
                    }
                }

                // 清理过期 Pod
                for pod_uid in &stale_pods {
                    if let Err(e) = table_clone.handle_delete(pod_uid) {
                        tracing::warn!(
                            "[NriV3] Reconciliation: failed to delete stale pod {}: {}",
                            pod_uid,
                            e
                        );
                    } else {
                        tracing::info!("[NriV3] Reconciliation: removed stale pod {}", pod_uid);
                    }
                }

                // 清理版本管理器中的已删除 Pod 记录
                let active_pods: Vec<String> = table_clone
                    .pod_map
                    .iter()
                    .map(|e| e.key().clone())
                    .collect();
                version_mgr_clone.cleanup_deleted_pods(&active_pods);

                if !stale_pods.is_empty() {
                    tracing::info!(
                        "[NriV3] Reconciliation completed: removed {} stale pods, {} active pods remain",
                        stale_pods.len(),
                        active_pods.len()
                    );
                }
            }
        });
        handles.lock().await.push(reconciliation_handle);

        tracing::info!("[NriV3] Initialization completed successfully");

        Ok(Self {
            table,
            version_mgr,
            batch_processor,
            metrics,
            persist_store,
            handles,
        })
    }

    /// 初始化映射表（尝试恢复或创建新表）
    async fn init_table(
        config: &NriV3Config,
        store: Option<&NriPersistStore>,
    ) -> Result<NriMappingTableV2, NriV3Error> {
        if config.enable_persistence {
            if let Some(store) = store {
                // 复用已打开的持久化存储恢复，避免双开
                match restore_from_store(store) {
                    Ok((table, meta)) => {
                        tracing::info!(
                        "[NriV3] Restored from persistence: {} pods, {} containers, {} cgroups, {} pids",
                        table.pod_count(),
                        table.container_count(),
                        table.cgroup_count(),
                        table.pid_count()
                    );
                        if let Some(m) = meta {
                            tracing::info!(
                                "[NriV3] Last snapshot at {}",
                                chrono::DateTime::from_timestamp_millis(m.last_snapshot_ms)
                                    .map(|d| d.to_rfc3339())
                                    .unwrap_or_else(|| "unknown".to_string())
                            );
                        }
                        return Ok(table);
                    }
                    Err(e) => {
                        tracing::warn!(
                            "[NriV3] Failed to restore from persistence: {}. Creating fresh table.",
                            e
                        );
                    }
                }
            }
        }

        // 创建新表
        let table = NriMappingTableV2::with_capacity(
            config.capacity.pods * 2,
            config.capacity.containers * 2,
            config.capacity.cgroups * 2,
            config.capacity.pids * 2,
        );

        tracing::info!(
            "[NriV3] Created fresh mapping table with capacity: {} pods, {} containers",
            config.capacity.pods,
            config.capacity.containers
        );

        Ok(table)
    }

    /// 提交事件到处理队列
    pub async fn submit_event(&self, event: NriEvent) -> Result<(), NriV3Error> {
        let start = std::time::Instant::now();

        // DELETE 事件即时持久化（在提交到批处理器前记录 pod_uid）
        let delete_pod_uid = match &event {
            NriEvent::Delete { pod_uid } => Some(pod_uid.clone()),
            _ => None,
        };

        // 通过批量处理器提交
        self.batch_processor
            .submit(event)
            .await
            .map_err(|e| NriV3Error::BatchError(e.to_string()))?;
        self.metrics
            .update_batch_queue_depth(self.batch_processor.queue_depth() as u64);

        // DELETE 事件即时从持久化存储中删除
        if let (Some(pod_uid), Some(store)) = (delete_pod_uid, &self.persist_store) {
            if let Err(e) = store.delete_pod(&pod_uid) {
                tracing::warn!(
                    "[NriV3] Failed to delete pod {} from persistence: {}",
                    pod_uid,
                    e
                );
            }
        }

        // 记录指标
        let _duration_us = start.elapsed().as_micros() as u64;
        self.metrics.record_containerd_event(true);

        Ok(())
    }

    /// 尝试非阻塞提交
    pub fn try_submit_event(&self, event: NriEvent) -> Result<(), NriV3Error> {
        self.batch_processor
            .try_submit(event)
            .map_err(|e| NriV3Error::BatchError(e.to_string()))?;
        self.metrics
            .update_batch_queue_depth(self.batch_processor.queue_depth() as u64);
        Ok(())
    }

    /// 获取映射表引用
    pub fn table(&self) -> Arc<NriMappingTableV2> {
        Arc::clone(&self.table)
    }

    /// 获取指标收集器
    pub fn metrics(&self) -> Arc<UnifiedMetrics> {
        Arc::clone(&self.metrics)
    }

    /// 获取统计信息
    pub fn stats(&self) -> NriV3Stats {
        let table_stats = self.table.stats();
        let version_stats = self.version_mgr.stats();

        NriV3Stats {
            mapping_table: table_stats,
            version_control: version_stats,
            batch_queue_depth: self.batch_processor.queue_depth(),
            metrics: self.metrics.export_json(),
        }
    }

    /// 强制持久化快照
    pub fn force_snapshot(&self) -> Result<(), NriV3Error> {
        if let Some(ref store) = self.persist_store {
            let info = store.snapshot_table(
                &self.table.pod_map,
                &self.table.container_map,
                &self.table.cgroup_map,
                &self.table.pid_map,
            )?;

            tracing::info!(
                "[NriV3] Manual snapshot completed: {} pods, {} containers in {}ms",
                info.pod_count,
                info.container_count,
                info.elapsed_ms
            );

            Ok(())
        } else {
            Err(NriV3Error::PersistenceDisabled)
        }
    }

    /// 强制刷新批量处理器
    pub async fn flush(&self) {
        self.batch_processor.flush().await;
    }

    /// Flush buffered events and report whether the queue drained before the deadline.
    pub async fn flush_with_timeout(
        &self,
        duration: tokio::time::Duration,
    ) -> Result<(), BatchError> {
        self.batch_processor.flush_with_timeout(duration).await
    }

    /// 优雅关闭
    pub async fn shutdown(&self) {
        tracing::info!("[NriV3] Shutting down...");

        // 1. 先刷新批量处理器，确保队列事件被处理
        self.batch_processor.flush().await;

        // 2. 执行最终快照（flush 后的状态）
        if let Some(store) = &self.persist_store {
            match store.snapshot_table(
                &self.table.pod_map,
                &self.table.container_map,
                &self.table.cgroup_map,
                &self.table.pid_map,
            ) {
                Ok(info) => tracing::info!("[NriV3] Final snapshot: {} pods", info.pod_count),
                Err(e) => tracing::warn!("[NriV3] Final snapshot failed: {}", e),
            }
        }

        // 3. 取消后台任务并等待其释放资源（忽略取消导致的 JoinError）
        let handles = {
            let mut guard = self.handles.lock().await;
            std::mem::take(&mut *guard)
        };
        for handle in &handles {
            handle.abort();
        }
        for handle in handles {
            let _ = handle.await;
        }

        tracing::info!("[NriV3] Shutdown completed");
    }
}

/// V3 统计信息
#[derive(Debug, Clone)]
pub struct NriV3Stats {
    pub mapping_table: NriMappingStats,
    pub version_control: super::nri_version::VersionStats,
    pub batch_queue_depth: usize,
    pub metrics: serde_json::Value,
}

/// V3 错误类型
#[derive(Debug)]
pub enum NriV3Error {
    Persistence(super::nri_persist::PersistError),
    BatchError(String),
    PersistenceDisabled,
}

impl From<super::nri_persist::PersistError> for NriV3Error {
    fn from(e: super::nri_persist::PersistError) -> Self {
        NriV3Error::Persistence(e)
    }
}

impl std::fmt::Display for NriV3Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NriV3Error::Persistence(e) => write!(f, "Persistence error: {}", e),
            NriV3Error::BatchError(msg) => write!(f, "Batch error: {}", msg),
            NriV3Error::PersistenceDisabled => write!(f, "Persistence is disabled"),
        }
    }
}

impl std::error::Error for NriV3Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            NriV3Error::Persistence(e) => Some(e),
            _ => None,
        }
    }
}

/// 便捷函数：快速启动 NRI V3
pub async fn create_nri_v3() -> Result<NriV3, NriV3Error> {
    NriV3::new(NriV3Config::default()).await
}

/// 便捷函数：带配置的 NRI V3
pub async fn create_nri_v3_with_config(config: NriV3Config) -> Result<NriV3, NriV3Error> {
    NriV3::new(config).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collector::nri_mapping_v2::{NriContainerInfo, NriPodEvent};
    use crate::types::error::PodflowError;

    #[tokio::test]
    async fn test_nri_v3_creation() -> Result<(), Box<dyn std::error::Error>> {
        let config = NriV3Config {
            enable_persistence: false, // 测试时禁用持久化
            enable_metrics: true,
            ..Default::default()
        };

        let nri = NriV3::new(config).await.map_err(|e| {
            PodflowError::internal(&format!("{}: {}", "Failed to create NRI V3", e))
        })?;

        // 提交事件
        let event = NriEvent::AddOrUpdate(NriPodEvent {
            pod_uid: "test-uid".to_string(),
            pod_name: "test-pod".to_string(),
            namespace: "default".to_string(),
            containers: vec![NriContainerInfo {
                container_id: "container-1".to_string(),
                cgroup_ids: vec!["cg-1".to_string()],
                pids: vec![1234],
                ..Default::default()
            }],
            ..Default::default()
        });

        nri.submit_event(event)
            .await
            .map_err(|e| PodflowError::internal(&format!("{}: {}", "Failed to submit event", e)))?;

        // 等待处理
        nri.flush().await;

        // 等待事件处理完成
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;

        // 验证
        assert_eq!(nri.table().pod_count(), 1);

        // 获取指标
        let export = nri.metrics().export_prometheus();
        assert!(export.contains("nri_events_total"));

        // 关闭
        nri.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn test_nri_v3_disabled_does_not_create_db() {
        let temp_dir = tempfile::tempdir().unwrap();
        let db_path = temp_dir.path().join("nri_v3_disabled.db");

        let config = NriV3Config {
            enable_persistence: false,
            enable_metrics: true,
            persistence: PersistConfig {
                db_path: db_path.to_string_lossy().to_string(),
                ..Default::default()
            },
            ..Default::default()
        };

        let nri = NriV3::new(config).await.expect("NRI V3 should initialize");

        // 持久化被禁用时，即使指定了 db_path 也不应创建数据库目录/文件
        assert!(
            !db_path.exists(),
            "DB file should not be created when persistence is disabled"
        );

        nri.shutdown().await;
    }

    #[test]
    fn test_nri_v3_stats() {
        let config = NriV3Config {
            enable_persistence: false,
            enable_metrics: true,
            ..Default::default()
        };

        // 需要运行时环境
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let nri = NriV3::new(config).await.unwrap();

            let stats = nri.stats();
            assert!(stats.metrics.get("mapping_table").is_some());

            nri.shutdown().await;
        });
    }

    /// 验证 shutdown 顺序：flush -> 最终快照，未处理事件不丢失
    #[tokio::test]
    async fn test_shutdown_flushes_before_snapshot() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let db_path = temp_dir.path().join("shutdown_test.db");

        let config = NriV3Config {
            persistence: PersistConfig {
                db_path: db_path.to_string_lossy().to_string(),
                snapshot_interval_secs: 60,
                flush_async: true,
                cache_capacity_mb: 128,
            },
            batch: BatchProcessorConfig {
                batch_size: 100,
                max_buffer_ms: 1000,
                max_queue_depth: 100,
                worker_threads: 1,
                enable_priority: false,
                delete_priority_boost: 0,
            },
            enable_persistence: true,
            enable_metrics: false,
            capacity: CapacityConfig::default(),
        };

        let nri = NriV3::new(config.clone()).await.unwrap();

        // 提交事件但不显式 flush，依赖 shutdown 顺序保证入快照
        let event = NriEvent::AddOrUpdate(NriPodEvent {
            pod_uid: "shutdown-test-pod".to_string(),
            pod_name: "shutdown-test".to_string(),
            namespace: "default".to_string(),
            containers: vec![],
            ..Default::default()
        });
        nri.submit_event(event).await.unwrap();

        // shutdown 会先 flush 再快照
        nri.shutdown().await;
        // 关闭后释放 sled 锁，确保新实例可以重新打开同一数据库
        drop(nri);

        // 新实例从持久化恢复，应包含该事件
        let nri2 = NriV3::new(config).await.unwrap();
        assert_eq!(nri2.table().pod_count(), 1);
        nri2.shutdown().await;
    }
}
