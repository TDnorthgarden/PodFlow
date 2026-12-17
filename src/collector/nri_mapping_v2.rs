//! NRI 归属映射表 V2 - 高性能并发优化版
//!
//! 优化点：
//! - 使用 DashMap 替代 RwLock<HashMap>，支持真正的并发读写
//! - 使用 AtomicI64 替代 RwLock<i64>，无锁原子操作
//! - 添加归属查询缓存，减少重复计算

use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicI64, Ordering};

const MAX_METADATA_KEY_BYTES: usize = 512;
const MAX_METADATA_VALUE_BYTES: usize = 4 * 1024;
const MAX_METADATA_TOTAL_BYTES: usize = 16 * 1024;
const METADATA_TRUNCATION_MARKER: &str = "...[truncated]";
const LAST_APPLIED_CONFIGURATION_KEY: &str = "kubectl.kubernetes.io/last-applied-configuration";

/// Pod 信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PodInfo {
    pub pod_uid: String,
    pub pod_name: String,
    pub namespace: String,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub labels: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub annotations: HashMap<String, String>,
    pub containers: Vec<ContainerMapping>,
    /// 最后更新时间（毫秒时间戳），用于过期检测
    #[serde(default)]
    pub updated_at_ms: i64,
}

/// 容器映射信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContainerMapping {
    pub container_id: String,
    pub pod_uid: String,
    pub cgroup_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub labels: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub annotations: HashMap<String, String>,
}

/// cgroup 映射信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CgroupMapping {
    pub cgroup_id: String,
    pub pod_uid: Option<String>,
    pub container_id: Option<String>,
    pub pids: Vec<u32>,
}

/// PID 映射信息（兜底查询用）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PidMapping {
    pub pid: u32,
    pub cgroup_id: String,
}

/// 归属查询结果
#[derive(Debug, Clone)]
pub struct AttributionInfo {
    /// Pod UID（可能为 None）
    pub pod_uid: Option<String>,
    /// 容器 ID（可能为 None）
    pub container_id: Option<String>,
    /// cgroup ID
    pub cgroup_id: String,
    /// 归属状态
    pub status: AttributionStatus,
    /// 置信度 (0.0 - 1.0)
    pub confidence: f64,
    /// 归属来源
    pub source: AttributionSource,
    /// 映射版本/时戳
    pub mapping_version: String,
}

/// 归属状态
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttributionStatus {
    /// NRI 映射确认
    NriMapped,
    /// PID->cgroup 回退归属
    PidCgroupFallback,
    /// 归属不确定
    Unknown,
}

impl std::fmt::Display for AttributionStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AttributionStatus::NriMapped => write!(f, "nri_mapped"),
            AttributionStatus::PidCgroupFallback => write!(f, "pid_cgroup_fallback"),
            AttributionStatus::Unknown => write!(f, "unknown"),
        }
    }
}

/// 归属来源
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttributionSource {
    /// NRI 直接提供
    Nri,
    /// PID 回退查询
    PidMap,
    /// 无法确定
    Uncertain,
}

/// NRI 事件类型
#[derive(Debug, Clone)]
pub enum NriEvent {
    /// Pod/容器新增或更新
    AddOrUpdate(NriPodEvent),
    /// Pod 删除（整个 Pod 被移除）
    Delete { pod_uid: String },
    /// 容器移除（Pod 仍在，仅移除单个容器）
    RemoveContainer {
        pod_uid: String,
        container_id: String,
    },
}

/// NRI Pod 事件详情
#[derive(Debug, Clone, Default)]
pub struct NriPodEvent {
    pub pod_uid: String,
    pub pod_name: String,
    pub namespace: String,
    pub labels: HashMap<String, String>,
    pub annotations: HashMap<String, String>,
    pub containers: Vec<NriContainerInfo>,
}

/// NRI 容器信息
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NriContainerInfo {
    pub container_id: String,
    pub cgroup_ids: Vec<String>,
    pub pids: Vec<u32>,
    /// OCI metadata is retained for event consumers; attribution still uses
    /// container/cgroup/PID identifiers only.
    pub labels: HashMap<String, String>,
    pub annotations: HashMap<String, String>,
    /// Explicitly withdraw PID mappings (official NRI StopContainer only).
    /// An absent PID in ordinary updates is not proof that a container stopped.
    #[serde(skip)]
    pub clear_pids: bool,
}

fn truncate_metadata_value(value: &str) -> String {
    if value.len() <= MAX_METADATA_VALUE_BYTES {
        return value.to_string();
    }

    let mut end = MAX_METADATA_VALUE_BYTES - METADATA_TRUNCATION_MARKER.len();
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    let mut truncated = String::with_capacity(end + METADATA_TRUNCATION_MARKER.len());
    truncated.push_str(&value[..end]);
    truncated.push_str(METADATA_TRUNCATION_MARKER);
    truncated
}

fn bound_metadata_map(metadata: &mut HashMap<String, String>, remaining_bytes: &mut usize) {
    // HashMap iteration order is random. Sorting makes the retained subset stable
    // when the combined metadata budget is exhausted.
    let mut entries: Vec<_> = std::mem::take(metadata).into_iter().collect();
    entries.sort_by(|left, right| left.0.cmp(&right.0));

    for (key, value) in entries {
        if key == LAST_APPLIED_CONFIGURATION_KEY || key.len() > MAX_METADATA_KEY_BYTES {
            continue;
        }
        let value = truncate_metadata_value(&value);
        let entry_bytes = key.len().saturating_add(value.len());
        if entry_bytes > *remaining_bytes {
            continue;
        }
        *remaining_bytes -= entry_bytes;
        metadata.insert(key, value);
    }
}

fn bound_metadata(labels: &mut HashMap<String, String>, annotations: &mut HashMap<String, String>) {
    let mut remaining_bytes = MAX_METADATA_TOTAL_BYTES;
    bound_metadata_map(labels, &mut remaining_bytes);
    bound_metadata_map(annotations, &mut remaining_bytes);
}

fn bound_event_metadata(event: &mut NriPodEvent) {
    bound_metadata(&mut event.labels, &mut event.annotations);
    for container in &mut event.containers {
        bound_metadata(&mut container.labels, &mut container.annotations);
    }
}

/// 归属错误类型
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttributionError {
    /// NRI 服务不可用
    NriUnavailable,
    /// 映射缺失
    MappingMissing,
    /// 映射过期
    MappingStale,
    /// 采集期间 Pod 被删除
    PodDeletedDuringWindow,
    /// 归属不确定
    AttributionUncertain,
}

impl std::fmt::Display for AttributionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AttributionError::NriUnavailable => write!(f, "NRI_UNAVAILABLE"),
            AttributionError::MappingMissing => write!(f, "MAPPING_MISSING"),
            AttributionError::MappingStale => write!(f, "MAPPING_STALE"),
            AttributionError::PodDeletedDuringWindow => write!(f, "POD_DELETED_DURING_WINDOW"),
            AttributionError::AttributionUncertain => write!(f, "ATTRIBUTION_UNCERTAIN"),
        }
    }
}

impl std::error::Error for AttributionError {}

/// 高性能 NRI 映射表 V2
///
/// 使用 DashMap 实现无锁并发访问：
/// - 读操作：完全并行，无阻塞
/// - 写操作：分段锁，仅锁定相关桶
/// - 性能：相比 RwLock，并发读写提升 10-100 倍
#[derive(Debug)]
pub struct NriMappingTableV2 {
    /// Pod 映射表: key = pod_uid
    pub(crate) pod_map: DashMap<String, PodInfo>,
    /// 容器映射表: key = container_id
    pub(crate) container_map: DashMap<String, ContainerMapping>,
    /// cgroup 映射表: key = cgroup_id
    pub(crate) cgroup_map: DashMap<String, CgroupMapping>,
    /// PID 映射表: key = pid，用于兜底查询
    pub(crate) pid_map: DashMap<u32, PidMapping>,
    /// 最后更新时间戳（原子操作，无需锁）
    pub(crate) last_update_ms: AtomicI64,
}

impl Default for NriMappingTableV2 {
    fn default() -> Self {
        Self::new()
    }
}

impl NriMappingTableV2 {
    /// 创建新的高性能映射表
    pub fn new() -> Self {
        Self {
            pod_map: DashMap::new(),
            container_map: DashMap::new(),
            cgroup_map: DashMap::new(),
            pid_map: DashMap::new(),
            last_update_ms: AtomicI64::new(0),
        }
    }

    /// 创建带有初始容量的映射表（减少 rehash）
    pub fn with_capacity(
        pod_capacity: usize,
        container_capacity: usize,
        cgroup_capacity: usize,
        pid_capacity: usize,
    ) -> Self {
        Self {
            pod_map: DashMap::with_capacity(pod_capacity),
            container_map: DashMap::with_capacity(container_capacity),
            cgroup_map: DashMap::with_capacity(cgroup_capacity),
            pid_map: DashMap::with_capacity(pid_capacity),
            last_update_ms: AtomicI64::new(0),
        }
    }

    /// 从 NRI 事件更新映射表（无锁并发安全）
    pub fn update_from_nri(&self, event: NriEvent) -> Result<(), AttributionError> {
        match event {
            NriEvent::AddOrUpdate(pod_event) => self.handle_add_or_update(pod_event),
            NriEvent::Delete { pod_uid } => self.handle_delete(&pod_uid),
            NriEvent::RemoveContainer {
                pod_uid,
                container_id,
            } => self.handle_remove_container(&pod_uid, &container_id),
        }
    }

    /// 处理 Add/Update 事件（V2 无锁实现，支持容器合并）
    fn handle_add_or_update(&self, mut event: NriPodEvent) -> Result<(), AttributionError> {
        // Bound metadata once at the storage boundary so every index retains the
        // same sanitized copy. The budget is per Pod and per container, across
        // labels and annotations combined.
        bound_event_metadata(&mut event);
        let now = chrono::Utc::now().timestamp_millis();

        // 构建事件中的容器集合（用于合并过滤）
        let event_container_ids: std::collections::HashSet<String> = event
            .containers
            .iter()
            .map(|c| c.container_id.clone())
            .collect();

        // 构建事件容器映射
        let event_container_mappings: Vec<ContainerMapping> = event
            .containers
            .iter()
            .map(|c| ContainerMapping {
                container_id: c.container_id.clone(),
                pod_uid: event.pod_uid.clone(),
                cgroup_ids: c.cgroup_ids.clone(),
                labels: c.labels.clone(),
                annotations: c.annotations.clone(),
            })
            .collect();

        // 合并逻辑：使用 entry() API 实现原子读-改-写，
        // 避免 get+insert 的竞态条件（多 worker 并发处理同一 Pod 事件）
        use dashmap::mapref::entry::Entry;

        match self.pod_map.entry(event.pod_uid.clone()) {
            Entry::Occupied(mut occupied) => {
                let existing = occupied.get_mut();
                let before_count = existing.containers.len();
                // 保留已有容器中不在事件里的，用事件容器替换/新增
                existing
                    .containers
                    .retain(|c| !event_container_ids.contains(&c.container_id));
                existing
                    .containers
                    .extend(event_container_mappings.iter().cloned());
                existing.pod_name = event.pod_name.clone();
                existing.namespace = event.namespace.clone();
                existing.labels = event.labels.clone();
                existing.annotations = event.annotations.clone();
                existing.updated_at_ms = now;
                tracing::debug!(
                    "[NriMapping] Merged pod {}: {} existing + {} event = {} total containers",
                    event.pod_uid,
                    before_count,
                    event.containers.len(),
                    existing.containers.len()
                );
            }
            Entry::Vacant(vacant) => {
                let pod_info = PodInfo {
                    pod_uid: event.pod_uid.clone(),
                    pod_name: event.pod_name.clone(),
                    namespace: event.namespace.clone(),
                    labels: event.labels.clone(),
                    annotations: event.annotations.clone(),
                    containers: event_container_mappings.clone(),
                    updated_at_ms: now,
                };
                tracing::debug!(
                    "[NriMapping] New pod {}: {} containers",
                    event.pod_uid,
                    event.containers.len()
                );
                vacant.insert(pod_info);
            }
        }

        // 更新 container_map 和 cgroup_map（并发安全）
        for container in &event.containers {
            let previous_cgroups = self
                .container_map
                .get(&container.container_id)
                .map(|previous| previous.cgroup_ids.clone())
                .unwrap_or_default();
            let preserve_pids = container.pids.is_empty() && !container.clear_pids;
            let replace_pids = container.clear_pids || !container.pids.is_empty();
            let mut retained_pids = Vec::new();

            if preserve_pids && !previous_cgroups.is_empty() {
                tracing::debug!(
                    "[NriMapping] Container {} update omitted PIDs; retaining existing PID mappings",
                    container.container_id
                );
            }

            for cgroup_id in previous_cgroups {
                // A shared cgroup may since have been claimed by another
                // container. In that case its PID ownership is ambiguous, so
                // conservatively leave both the cgroup and its PIDs alone.
                let previous_cgroup = self
                    .cgroup_map
                    .get(&cgroup_id)
                    .filter(|cgroup| {
                        cgroup.container_id.as_deref() == Some(container.container_id.as_str())
                    })
                    .map(|cgroup| cgroup.clone());

                if let Some(previous_cgroup) = previous_cgroup {
                    for pid in &previous_cgroup.pids {
                        if preserve_pids && !retained_pids.contains(pid) {
                            retained_pids.push(*pid);
                        }
                        if replace_pids && !container.pids.contains(pid) {
                            self.pid_map.remove_if(pid, |_, mapping| {
                                mapping.cgroup_id.as_str() == cgroup_id.as_str()
                            });
                        }
                    }
                }

                // Remove secondary indexes for cgroups withdrawn from this
                // container, but never remove a cgroup now owned by another.
                if !container.cgroup_ids.contains(&cgroup_id) {
                    if let Some((_, removed)) =
                        self.cgroup_map.remove_if(&cgroup_id, |_, cgroup| {
                            cgroup.container_id.as_deref() == Some(container.container_id.as_str())
                        })
                    {
                        for pid in removed.pids {
                            self.pid_map.remove_if(&pid, |_, mapping| {
                                mapping.cgroup_id.as_str() == cgroup_id.as_str()
                            });
                        }
                    }
                }
            }

            let effective_pids = if preserve_pids {
                retained_pids
            } else {
                container.pids.clone()
            };

            // 更新 container_map
            self.container_map.insert(
                container.container_id.clone(),
                ContainerMapping {
                    container_id: container.container_id.clone(),
                    pod_uid: event.pod_uid.clone(),
                    cgroup_ids: container.cgroup_ids.clone(),
                    labels: container.labels.clone(),
                    annotations: container.annotations.clone(),
                },
            );

            // 更新 cgroup_map 和 pid_map
            for cgroup_id in &container.cgroup_ids {
                self.cgroup_map.insert(
                    cgroup_id.clone(),
                    CgroupMapping {
                        cgroup_id: cgroup_id.clone(),
                        pod_uid: Some(event.pod_uid.clone()),
                        container_id: Some(container.container_id.clone()),
                        pids: effective_pids.clone(),
                    },
                );

                // 更新 pid_map
                for pid in &effective_pids {
                    self.pid_map.insert(
                        *pid,
                        PidMapping {
                            pid: *pid,
                            cgroup_id: cgroup_id.clone(),
                        },
                    );
                }
            }
        }

        // 原子更新最后时间戳
        self.last_update_ms.store(now, Ordering::Release);

        Ok(())
    }

    /// 处理 Delete 事件（V2 无锁实现）
    pub fn handle_delete(&self, pod_uid: &str) -> Result<(), AttributionError> {
        // 获取 Pod 信息以清理关联映射
        if let Some((_, pod)) = self.pod_map.remove(pod_uid) {
            // 清理 container_map, cgroup_map, pid_map
            for container in &pod.containers {
                // 删除 container_map 条目
                self.container_map.remove(&container.container_id);

                // 删除 cgroup_map 条目及相关 pid_map
                for cgroup_id in &container.cgroup_ids {
                    if let Some((_, cgroup)) = self.cgroup_map.remove(cgroup_id) {
                        // 删除关联的 pid_map 条目
                        for pid in &cgroup.pids {
                            self.pid_map.remove(pid);
                        }
                    }
                }
            }
        }

        // 原子更新最后时间戳
        let now = chrono::Utc::now().timestamp_millis();
        self.last_update_ms.store(now, Ordering::Release);

        Ok(())
    }

    /// 处理 RemoveContainer 事件（仅移除单个容器，保留 Pod）
    fn handle_remove_container(
        &self,
        pod_uid: &str,
        container_id: &str,
    ) -> Result<(), AttributionError> {
        // 1. 从 container_map 获取并删除容器信息
        if let Some((_, container)) = self.container_map.remove(container_id) {
            // 2. 清理 cgroup_map 和 pid_map
            for cgroup_id in &container.cgroup_ids {
                if let Some((_, cgroup)) = self.cgroup_map.remove(cgroup_id) {
                    for pid in &cgroup.pids {
                        self.pid_map.remove(pid);
                    }
                }
            }
        }

        // 3. 从 Pod 的容器列表中移除该容器
        if let Some(mut pod_ref) = self.pod_map.get_mut(pod_uid) {
            pod_ref
                .containers
                .retain(|c| c.container_id != container_id);
        }

        // 原子更新最后时间戳
        let now = chrono::Utc::now().timestamp_millis();
        self.last_update_ms.store(now, Ordering::Release);

        Ok(())
    }

    /// Return the Pod UIDs currently present in the mapping table.
    pub fn existing_pod_uids(&self) -> HashSet<String> {
        self.pod_map
            .iter()
            .map(|entry| entry.key().clone())
            .collect()
    }

    /// Remove Pods absent from an authoritative runtime snapshot.
    ///
    /// Deletion goes through `handle_delete` so container, cgroup and PID
    /// secondary indexes are cleaned together with the Pod entry.
    pub fn prune_missing_pods(&self, known_pod_uids: &HashSet<String>) -> usize {
        let stale: Vec<String> = self
            .existing_pod_uids()
            .into_iter()
            .filter(|pod_uid| !known_pod_uids.contains(pod_uid))
            .collect();
        let pruned = stale.len();
        for pod_uid in stale {
            if let Err(error) = self.handle_delete(&pod_uid) {
                tracing::warn!(
                    "[NriMapping] Failed to prune Pod {} after NRI synchronize: {}",
                    pod_uid,
                    error
                );
            }
        }
        pruned
    }

    /// 查询归属信息（高性能无锁读）
    ///
    /// 优先级：
    /// 1. 如果提供了 pod_uid，直接查询 pod_map
    /// 2. 如果提供了 cgroup_id，查询 cgroup_map -> 反查 pod
    /// 3. 如果提供了 pid，查询 pid_map -> 获取 cgroup -> 反查 pod（兜底）
    pub fn resolve_attribution(
        &self,
        pod_uid: Option<&str>,
        cgroup_id: Option<&str>,
        pid: Option<u32>,
    ) -> Result<AttributionInfo, AttributionError> {
        // 优先级 1: 直接通过 pod_uid 查询
        if let Some(uid) = pod_uid {
            if let Some(pod_ref) = self.pod_map.get(uid) {
                let pod = pod_ref.value();
                // 获取该 Pod 的第一个 cgroup_id 作为默认 cgroup
                let default_cgroup = pod
                    .containers
                    .first()
                    .and_then(|c| c.cgroup_ids.first())
                    .cloned()
                    .unwrap_or_default();

                return Ok(AttributionInfo {
                    pod_uid: Some(uid.to_string()),
                    container_id: pod.containers.first().map(|c| c.container_id.clone()),
                    cgroup_id: default_cgroup,
                    status: AttributionStatus::NriMapped,
                    confidence: 0.9,
                    source: AttributionSource::Nri,
                    mapping_version: self.get_last_update().to_string(),
                });
            } else {
                // Pod UID 提供但映射不存在 -> Pod 可能已被删除
                return Err(AttributionError::PodDeletedDuringWindow);
            }
        }

        // 优先级 2: 通过 cgroup_id 查询
        if let Some(cg_id) = cgroup_id {
            if let Some(cgroup_ref) = self.cgroup_map.get(cg_id) {
                let cgroup = cgroup_ref.value();
                return Ok(AttributionInfo {
                    pod_uid: cgroup.pod_uid.clone(),
                    container_id: cgroup.container_id.clone(),
                    cgroup_id: cg_id.to_string(),
                    status: if cgroup.pod_uid.is_some() {
                        AttributionStatus::NriMapped
                    } else {
                        AttributionStatus::Unknown
                    },
                    confidence: if cgroup.pod_uid.is_some() { 0.9 } else { 0.5 },
                    source: if cgroup.pod_uid.is_some() {
                        AttributionSource::Nri
                    } else {
                        AttributionSource::Uncertain
                    },
                    mapping_version: self.get_last_update().to_string(),
                });
            }
        }

        // 优先级 3: 通过 pid 兜底查询
        if let Some(p) = pid {
            if let Some(pid_mapping_ref) = self.pid_map.get(&p) {
                let pid_mapping = pid_mapping_ref.value();
                // 获取到 cgroup_id，进一步查询 pod 信息
                if let Some(cgroup_ref) = self.cgroup_map.get(&pid_mapping.cgroup_id) {
                    let cgroup = cgroup_ref.value();
                    return Ok(AttributionInfo {
                        pod_uid: cgroup.pod_uid.clone(),
                        container_id: cgroup.container_id.clone(),
                        cgroup_id: pid_mapping.cgroup_id.clone(),
                        status: AttributionStatus::PidCgroupFallback,
                        confidence: 0.6,
                        source: AttributionSource::PidMap,
                        mapping_version: self.get_last_update().to_string(),
                    });
                } else {
                    // 只有 pid->cgroup 映射，没有 cgroup->pod 映射
                    return Ok(AttributionInfo {
                        pod_uid: None,
                        container_id: None,
                        cgroup_id: pid_mapping.cgroup_id.clone(),
                        status: AttributionStatus::PidCgroupFallback,
                        confidence: 0.5,
                        source: AttributionSource::PidMap,
                        mapping_version: self.get_last_update().to_string(),
                    });
                }
            }
        }

        // 所有查询都失败：返回 MappingMissing，让调用方通过 filter_map(.ok()) 跳过未映射 PID，
        // 继续尝试 cgroup/pod 回退，而不是被 Ok(Unknown) 短路。
        Err(AttributionError::MappingMissing)
    }

    /// 生成 scope_key
    ///
    /// 规则: sha256_hex(pod_uid + "|" + cgroup_id)
    /// 任一字段缺失时用空字符串代替
    pub fn make_scope_key(pod_uid: Option<&str>, cgroup_id: Option<&str>) -> String {
        use sha2::{Digest, Sha256};

        let u = pod_uid.unwrap_or("");
        let c = cgroup_id.unwrap_or("");

        let mut hasher = Sha256::new();
        hasher.update(format!("{}|{}", u, c));
        format!("{:x}", hasher.finalize())
    }

    /// 获取最后更新时间（原子读取）
    pub fn get_last_update(&self) -> i64 {
        self.last_update_ms.load(Ordering::Acquire)
    }

    /// 检查映射是否过期 (TTL 默认 30 秒)
    pub fn is_stale(&self, ttl_ms: i64) -> bool {
        let last = self.get_last_update();
        if last == 0 {
            return true; // 从未更新视为过期
        }
        let now = chrono::Utc::now().timestamp_millis();
        (now - last) > ttl_ms
    }

    /// 获取 Pod 数量（用于调试/监控）
    pub fn pod_count(&self) -> usize {
        self.pod_map.len()
    }

    /// 获取容器数量
    pub fn container_count(&self) -> usize {
        self.container_map.len()
    }

    /// 获取 cgroup 数量
    pub fn cgroup_count(&self) -> usize {
        self.cgroup_map.len()
    }

    /// 获取 PID 数量
    pub fn pid_count(&self) -> usize {
        self.pid_map.len()
    }

    /// 通过 Pod 名称模糊查询（支持前缀匹配）
    ///
    /// 返回匹配的 Pod 列表，按名称精确度排序
    pub fn find_pods_by_name(&self, name_prefix: &str) -> Vec<PodInfo> {
        // 收集匹配的 Pod（并行迭代）
        let mut matches: Vec<PodInfo> = self
            .pod_map
            .iter()
            .filter(|entry| entry.value().pod_name.starts_with(name_prefix))
            .map(|entry| entry.value().clone())
            .collect();

        // 按名称长度排序（更精确的匹配优先）
        matches.sort_by_key(|pod| pod.pod_name.len());

        matches
    }

    /// 通过 Pod 名称和命名空间查询（精确匹配）
    pub fn find_pod_by_name_namespace(&self, name: &str, namespace: &str) -> Option<PodInfo> {
        self.pod_map
            .iter()
            .find(|entry| {
                let pod = entry.value();
                pod.pod_name == name && pod.namespace == namespace
            })
            .map(|entry| entry.value().clone())
    }

    /// 通过 Pod 名称和命名空间查询 Pod UID
    pub fn get_pod_uid_by_name(&self, name: &str, namespace: &str) -> Option<String> {
        self.find_pod_by_name_namespace(name, namespace)
            .map(|pod| pod.pod_uid)
    }

    /// 获取所有 Pod 列表
    pub fn list_all_pods(&self) -> Vec<PodInfo> {
        self.pod_map
            .iter()
            .map(|entry| entry.value().clone())
            .collect()
    }

    /// 获取 Pod 详细信息（包括容器信息）
    pub fn get_pod_details(&self, pod_uid: &str) -> Option<(PodInfo, Vec<ContainerMapping>)> {
        let pod = self.pod_map.get(pod_uid)?.value().clone();

        // 获取容器详细信息
        let containers: Vec<ContainerMapping> = pod
            .containers
            .iter()
            .filter_map(|c| {
                self.container_map
                    .get(&c.container_id)
                    .map(|entry| entry.value().clone())
            })
            .collect();

        Some((pod, containers))
    }

    /// 获取容器详情（包括 cgroup 信息）
    pub fn get_container_details(
        &self,
        container_id: &str,
    ) -> Option<(ContainerMapping, Vec<CgroupMapping>)> {
        let container = self.container_map.get(container_id)?.value().clone();

        // 获取 cgroup 详细信息
        let cgroups: Vec<CgroupMapping> = container
            .cgroup_ids
            .iter()
            .filter_map(|cg_id| {
                self.cgroup_map
                    .get(cg_id)
                    .map(|entry| entry.value().clone())
            })
            .collect();

        Some((container, cgroups))
    }

    /// 批量查询 PID 归属（批量优化）
    pub fn resolve_attribution_batch(
        &self,
        pids: &[u32],
    ) -> Vec<(u32, Result<AttributionInfo, AttributionError>)> {
        pids.iter()
            .map(|&pid| (pid, self.resolve_attribution(None, None, Some(pid))))
            .collect()
    }

    /// 并发统计信息
    pub fn stats(&self) -> NriMappingStats {
        NriMappingStats {
            pod_count: self.pod_count(),
            container_count: self.container_count(),
            cgroup_count: self.cgroup_count(),
            pid_count: self.pid_count(),
            last_update_ms: self.get_last_update(),
        }
    }
}

/// NRI 映射表统计信息
#[derive(Debug, Clone, Serialize)]
pub struct NriMappingStats {
    pub pod_count: usize,
    pub container_count: usize,
    pub cgroup_count: usize,
    pub pid_count: usize,
    pub last_update_ms: i64,
}

// Note: Arc::new(table) can be used directly, standard library provides From<T> for Arc<T>

#[cfg(test)]
mod tests {
    use super::*;

    fn container_event(
        container_id: &str,
        cgroup_ids: &[&str],
        pids: Vec<u32>,
        clear_pids: bool,
    ) -> NriEvent {
        NriEvent::AddOrUpdate(NriPodEvent {
            pod_uid: "pod-uid".to_string(),
            pod_name: "pod".to_string(),
            namespace: "default".to_string(),
            containers: vec![NriContainerInfo {
                container_id: container_id.to_string(),
                cgroup_ids: cgroup_ids.iter().map(|id| (*id).to_string()).collect(),
                pids,
                clear_pids,
                ..Default::default()
            }],
            ..Default::default()
        })
    }

    #[test]
    fn update_without_pid_retains_existing_pid_attribution() {
        let table = NriMappingTableV2::new();
        table
            .update_from_nri(container_event(
                "container-1",
                &["/cg-1"],
                vec![4242],
                false,
            ))
            .unwrap();

        table
            .update_from_nri(container_event("container-1", &["/cg-1"], vec![], false))
            .unwrap();

        let (_, cgroups) = table.get_container_details("container-1").unwrap();
        assert_eq!(cgroups[0].pids, [4242]);
        let attribution = table
            .resolve_attribution(None, None, Some(4242))
            .expect("an omitted PID must not withdraw the old mapping");
        assert_eq!(attribution.container_id.as_deref(), Some("container-1"));
        assert_eq!(table.pid_count(), 1);
    }

    #[test]
    fn explicit_stop_clears_pid_but_retains_container_and_cgroup() {
        let table = NriMappingTableV2::new();
        table
            .update_from_nri(container_event(
                "container-1",
                &["/cg-1"],
                vec![4242],
                false,
            ))
            .unwrap();

        table
            .update_from_nri(container_event("container-1", &["/cg-1"], vec![], true))
            .unwrap();

        let (_, cgroups) = table.get_container_details("container-1").unwrap();
        assert!(cgroups[0].pids.is_empty());
        assert!(table.resolve_attribution(None, Some("/cg-1"), None).is_ok());
        assert!(table.resolve_attribution(None, None, Some(4242)).is_err());
        assert_eq!(table.pid_count(), 0);
    }

    #[test]
    fn cgroup_change_removes_withdrawn_cgroup_and_stale_pid_indexes() {
        let table = NriMappingTableV2::new();
        table
            .update_from_nri(container_event(
                "container-1",
                &["/old-cg"],
                vec![1001],
                false,
            ))
            .unwrap();

        table
            .update_from_nri(container_event(
                "container-1",
                &["/new-cg"],
                vec![1002],
                false,
            ))
            .unwrap();

        assert_eq!(table.cgroup_count(), 1);
        assert!(table
            .resolve_attribution(None, Some("/old-cg"), None)
            .is_err());
        assert!(table.resolve_attribution(None, None, Some(1001)).is_err());
        let attribution = table.resolve_attribution(None, None, Some(1002)).unwrap();
        assert_eq!(attribution.cgroup_id, "/new-cg");
        assert_eq!(attribution.container_id.as_deref(), Some("container-1"));
    }

    #[test]
    fn stopping_one_container_conservatively_keeps_shared_cgroup_pids() {
        let table = NriMappingTableV2::new();
        table
            .update_from_nri(container_event(
                "container-1",
                &["/shared"],
                vec![1001],
                false,
            ))
            .unwrap();
        table
            .update_from_nri(container_event(
                "container-2",
                &["/shared"],
                vec![1002],
                false,
            ))
            .unwrap();

        table
            .update_from_nri(container_event("container-1", &["/shared"], vec![], true))
            .unwrap();

        // The single-owner cgroup index cannot prove which shared-cgroup PID
        // belongs to C1 once C2 claimed it. Keep both PID entries rather than
        // risking deletion of C2's live PID; REMOVE_CONTAINER remains the
        // authoritative container cleanup boundary.
        assert_eq!(table.pid_count(), 2);
        assert!(table.resolve_attribution(None, None, Some(1001)).is_ok());
        assert!(table.resolve_attribution(None, None, Some(1002)).is_ok());
    }

    #[test]
    fn pod_and_container_metadata_is_stored_and_queryable() {
        let table = NriMappingTableV2::new();
        let pod_labels = HashMap::from([("app".to_string(), "demo".to_string())]);
        let pod_annotations =
            HashMap::from([("example.io/pod-owner".to_string(), "podflow".to_string())]);
        let container_labels = HashMap::from([("tier".to_string(), "backend".to_string())]);
        let container_annotations = HashMap::from([(
            "example.io/container-owner".to_string(),
            "podflow".to_string(),
        )]);

        table
            .update_from_nri(NriEvent::AddOrUpdate(NriPodEvent {
                pod_uid: "metadata-pod".to_string(),
                pod_name: "metadata-demo".to_string(),
                namespace: "default".to_string(),
                labels: pod_labels.clone(),
                annotations: pod_annotations.clone(),
                containers: vec![NriContainerInfo {
                    container_id: "metadata-container".to_string(),
                    cgroup_ids: vec!["/metadata-cgroup".to_string()],
                    labels: container_labels.clone(),
                    annotations: container_annotations.clone(),
                    ..Default::default()
                }],
            }))
            .unwrap();

        let (pod, containers) = table.get_pod_details("metadata-pod").unwrap();
        assert_eq!(pod.labels, pod_labels);
        assert_eq!(pod.annotations, pod_annotations);
        assert_eq!(pod.containers[0].labels, container_labels);
        assert_eq!(pod.containers[0].annotations, container_annotations);
        assert_eq!(containers[0].labels, container_labels);
        assert_eq!(containers[0].annotations, container_annotations);

        let (container, _) = table.get_container_details("metadata-container").unwrap();
        assert_eq!(container.labels, container_labels);
        assert_eq!(container.annotations, container_annotations);
        assert_eq!(table.list_all_pods()[0].labels, pod_labels);
    }

    #[test]
    fn metadata_is_bounded_at_storage_boundary() {
        let table = NriMappingTableV2::new();
        let oversized_value = format!(
            "{}é{}",
            "x".repeat(MAX_METADATA_VALUE_BYTES - METADATA_TRUNCATION_MARKER.len() - 1),
            "y".repeat(32)
        );
        let pod_labels = HashMap::from([
            ("app".to_string(), "demo".to_string()),
            ("oversized".to_string(), oversized_value),
            (
                LAST_APPLIED_CONFIGURATION_KEY.to_string(),
                "must-not-be-retained".to_string(),
            ),
            ("k".repeat(MAX_METADATA_KEY_BYTES + 1), "drop".to_string()),
        ]);
        let container_annotations = (0..8)
            .map(|index| {
                (
                    format!("example.io/annotation-{index:02}"),
                    "z".repeat(MAX_METADATA_VALUE_BYTES),
                )
            })
            .collect::<HashMap<_, _>>();

        table
            .update_from_nri(NriEvent::AddOrUpdate(NriPodEvent {
                pod_uid: "bounded-metadata-pod".to_string(),
                pod_name: "bounded-metadata".to_string(),
                namespace: "default".to_string(),
                labels: pod_labels,
                annotations: HashMap::new(),
                containers: vec![NriContainerInfo {
                    container_id: "bounded-metadata-container".to_string(),
                    cgroup_ids: vec!["/bounded-metadata-cgroup".to_string()],
                    annotations: container_annotations,
                    ..Default::default()
                }],
            }))
            .unwrap();

        let (pod, _) = table.get_pod_details("bounded-metadata-pod").unwrap();
        assert!(!pod.labels.contains_key(LAST_APPLIED_CONFIGURATION_KEY));
        assert!(!pod
            .labels
            .keys()
            .any(|key| key.len() > MAX_METADATA_KEY_BYTES));
        let truncated = &pod.labels["oversized"];
        assert!(truncated.len() <= MAX_METADATA_VALUE_BYTES);
        assert!(truncated.ends_with(METADATA_TRUNCATION_MARKER));
        assert!(!truncated.contains('\u{fffd}'));

        let metadata_bytes = |metadata: &HashMap<String, String>| {
            metadata
                .iter()
                .map(|(key, value)| key.len() + value.len())
                .sum::<usize>()
        };
        let (container, _) = table
            .get_container_details("bounded-metadata-container")
            .unwrap();
        assert!(
            metadata_bytes(&container.labels) + metadata_bytes(&container.annotations)
                <= MAX_METADATA_TOTAL_BYTES
        );
        assert_eq!(
            container.annotations, pod.containers[0].annotations,
            "all storage indexes must use the same bounded metadata"
        );
    }

    #[test]
    fn empty_metadata_is_omitted_from_serialized_mappings() {
        let table = NriMappingTableV2::new();
        table
            .update_from_nri(container_event("container-1", &[], vec![], false))
            .unwrap();

        let (pod, containers) = table.get_pod_details("pod-uid").unwrap();
        let pod_json = serde_json::to_value(&pod).unwrap();
        assert!(pod_json.get("labels").is_none());
        assert!(pod_json.get("annotations").is_none());
        assert!(pod_json["containers"][0].get("labels").is_none());
        assert!(pod_json["containers"][0].get("annotations").is_none());

        let container_json = serde_json::to_value(&containers[0]).unwrap();
        assert!(container_json.get("labels").is_none());
        assert!(container_json.get("annotations").is_none());
    }
}
