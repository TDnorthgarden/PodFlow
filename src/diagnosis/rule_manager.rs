//! 动态规则管理模块 - 支持热更新
//!
//! 提供诊断规则的动态加载、更新、删除功能。
//! 通过共享 RuleManager 将规则实时同步到底层 RuleEngine，
//! 触发器与条件采集到的证据会按动态规则即时评估。
//!
//! 注意：`rebuild_engine` 会整体替换引擎实例，这会同时重置引擎内
//! 各规则（统计、趋势、关联等）持有的历史状态。这是已知行为，
//! 本批修改不解决。

use crate::diagnosis::engine::{RuleEngine, ThresholdOperator, ThresholdRule};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::RwLock;
use tracing::{info, warn};

/// 动态规则定义（用于序列化/反序列化）
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct DynamicRuleDef {
    /// 规则ID（唯一标识）
    pub rule_id: String,
    /// 规则名称
    pub name: String,
    /// 证据类型
    pub evidence_type: String,
    /// 指标名称
    pub metric_name: String,
    /// 阈值
    pub threshold: f64,
    /// 操作符 (> < >= <=)
    pub operator: String,
    /// 诊断结论标题
    pub conclusion_title: String,
    /// 严重程度 (1-10)
    pub severity: u8,
    /// 描述说明
    #[serde(default)]
    pub description: String,
    /// 是否启用
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 创建时间
    #[serde(skip)]
    pub created_at: Option<SystemTime>,
    /// 更新时间
    #[serde(skip)]
    pub updated_at: Option<SystemTime>,
}

fn default_true() -> bool {
    true
}

/// 校验操作符字符串是否受支持（仅阈值比较操作符）。
fn validate_operator(operator: &str) -> Result<(), RuleManagerError> {
    match operator {
        ">" | "<" | ">=" | "<=" => Ok(()),
        _ => Err(RuleManagerError::UnsupportedOperator(operator.to_string())),
    }
}

impl DynamicRuleDef {
    /// 将动态规则定义转换为内部 ThresholdRule。
    /// 调用方需先通过 `validate_operator` 校验操作符，
    /// 本转换保留为内部便捷方法，不再次校验。
    fn into_threshold_rule(self) -> ThresholdRule {
        let operator = match self.operator.as_str() {
            ">" => ThresholdOperator::GreaterThan,
            "<" => ThresholdOperator::LessThan,
            ">=" => ThresholdOperator::GreaterThanOrEqual,
            "<=" => ThresholdOperator::LessThanOrEqual,
            // 已在校验阶段过滤，此处不应出现
            _ => ThresholdOperator::GreaterThan,
        };

        ThresholdRule::new(
            &self.rule_id,
            &self.evidence_type,
            &self.metric_name,
            self.threshold,
            operator,
            &self.conclusion_title,
            self.severity,
        )
    }
}

impl From<&ThresholdRule> for DynamicRuleDef {
    fn from(rule: &ThresholdRule) -> Self {
        DynamicRuleDef {
            rule_id: rule.name.clone(),
            name: rule.name.clone(),
            evidence_type: rule.evidence_type.clone(),
            metric_name: rule.metric_name.clone(),
            threshold: rule.threshold,
            operator: match rule.operator {
                ThresholdOperator::GreaterThan => ">".to_string(),
                ThresholdOperator::LessThan => "<".to_string(),
                ThresholdOperator::GreaterThanOrEqual => ">=".to_string(),
                ThresholdOperator::LessThanOrEqual => "<=".to_string(),
            },
            conclusion_title: rule.conclusion_title.clone(),
            severity: rule.severity,
            description: String::new(),
            enabled: true,
            created_at: Some(SystemTime::now()),
            updated_at: Some(SystemTime::now()),
        }
    }
}

/// 规则管理器 - 支持热更新
pub struct RuleManager {
    /// 动态规则存储
    rules: Arc<RwLock<HashMap<String, DynamicRuleDef>>>,
    /// 规则引擎
    engine: Arc<RwLock<RuleEngine>>,
    /// 是否加载了默认规则
    default_rules_loaded: Arc<RwLock<bool>>,
    /// 持久化路径
    persist_path: Arc<RwLock<Option<String>>>,
}

impl RuleManager {
    /// 创建新的规则管理器，加载默认规则
    pub fn new() -> Self {
        let engine = RuleEngine::new();
        Self {
            rules: Arc::new(RwLock::new(HashMap::new())),
            engine: Arc::new(RwLock::new(engine)),
            default_rules_loaded: Arc::new(RwLock::new(true)),
            persist_path: Arc::new(RwLock::new(None)),
        }
    }

    /// 创建空的规则管理器（不加载默认规则）
    pub fn new_empty() -> Self {
        let engine = RuleEngine::new_empty();
        Self {
            rules: Arc::new(RwLock::new(HashMap::new())),
            engine: Arc::new(RwLock::new(engine)),
            default_rules_loaded: Arc::new(RwLock::new(false)),
            persist_path: Arc::new(RwLock::new(None)),
        }
    }

    /// 设置持久化路径
    pub async fn set_persist_path(&self, path: String) {
        let mut persist = self.persist_path.write().await;
        *persist = Some(path);
    }

    /// 添加新规则。
    ///
    /// 统一走“写 map -> 重建引擎”路径，不再直接调用 engine.add_rule，
    /// 从而消除 add 与并发 rebuild 交错导致的重复规则竞态。
    pub async fn add_rule(&self, rule: DynamicRuleDef) -> Result<(), RuleManagerError> {
        let rule_id = rule.rule_id.clone();

        // 严格校验阈值操作符
        validate_operator(&rule.operator)?;

        // 拒绝与内置规则同名的动态规则
        {
            let engine = self.engine.read().await;
            if engine.contains_rule(&rule_id) {
                return Err(RuleManagerError::BuiltinRuleConflict(rule_id));
            }
        }

        // 准备带时间戳的规则
        let mut rule_with_time = rule;
        let now = SystemTime::now();
        rule_with_time.created_at = Some(now);
        rule_with_time.updated_at = Some(now);

        // 检查规则是否已存在并原子插入（读检查与 insert 在同一个 write guard 内完成）
        {
            let mut rules = self.rules.write().await;
            if rules.contains_key(&rule_id) {
                return Err(RuleManagerError::RuleAlreadyExists(rule_id));
            }
            rules.insert(rule_id.clone(), rule_with_time);
        }

        info!("Rule added: {}", rule_id);

        // 统一重建引擎并持久化
        self.rebuild_engine().await?;
        self.persist_rules().await;

        Ok(())
    }

    /// 更新规则
    pub async fn update_rule(
        &self,
        rule_id: &str,
        updates: RuleUpdates,
    ) -> Result<(), RuleManagerError> {
        // 如果更新包含操作符，先校验
        if let Some(ref operator) = updates.operator {
            validate_operator(operator)?;
        }

        // 获取并更新规则
        {
            let mut rules = self.rules.write().await;
            let rule = rules
                .get_mut(rule_id)
                .ok_or_else(|| RuleManagerError::RuleNotFound(rule_id.to_string()))?;

            // 应用更新
            if let Some(name) = updates.name {
                rule.name = name;
            }
            if let Some(threshold) = updates.threshold {
                rule.threshold = threshold;
            }
            if let Some(operator) = updates.operator {
                rule.operator = operator;
            }
            if let Some(conclusion_title) = updates.conclusion_title {
                rule.conclusion_title = conclusion_title;
            }
            if let Some(severity) = updates.severity {
                rule.severity = severity;
            }
            if let Some(description) = updates.description {
                rule.description = description;
            }
            if let Some(enabled) = updates.enabled {
                rule.enabled = enabled;
            }

            rule.updated_at = Some(SystemTime::now());
        }

        info!("Rule updated: {}", rule_id);

        // 重新构建引擎（简化处理：重新加载所有启用的规则）
        self.rebuild_engine().await?;

        // 尝试持久化
        self.persist_rules().await;

        Ok(())
    }

    /// 删除规则
    pub async fn remove_rule(&self, rule_id: &str) -> Result<(), RuleManagerError> {
        // 从存储中删除
        {
            let mut rules = self.rules.write().await;
            if rules.remove(rule_id).is_none() {
                return Err(RuleManagerError::RuleNotFound(rule_id.to_string()));
            }
        }

        info!("Rule removed: {}", rule_id);

        // 重新构建引擎
        self.rebuild_engine().await?;

        // 尝试持久化
        self.persist_rules().await;

        Ok(())
    }

    /// 获取规则
    pub async fn get_rule(&self, rule_id: &str) -> Option<DynamicRuleDef> {
        let rules = self.rules.read().await;
        rules.get(rule_id).cloned()
    }

    /// 列出所有规则
    pub async fn list_rules(&self) -> Vec<DynamicRuleDef> {
        let rules = self.rules.read().await;
        rules.values().cloned().collect()
    }

    /// 按证据类型过滤规则
    pub async fn list_rules_by_type(&self, evidence_type: &str) -> Vec<DynamicRuleDef> {
        let rules = self.rules.read().await;
        rules
            .values()
            .filter(|r| r.evidence_type == evidence_type)
            .cloned()
            .collect()
    }

    /// 重新加载默认规则
    pub async fn reload_defaults(&self) -> Result<(), RuleManagerError> {
        // 清空当前动态规则
        {
            let mut rules = self.rules.write().await;
            rules.clear();
        }

        // 创建新的引擎并加载默认规则
        {
            let mut engine = self.engine.write().await;
            *engine = RuleEngine::new();
        }

        {
            let mut loaded = self.default_rules_loaded.write().await;
            *loaded = true;
        }

        info!("Default rules reloaded");

        // 尝试持久化
        self.persist_rules().await;

        Ok(())
    }

    /// 清空所有规则
    ///
    /// 注意：清空后 default_rules_loaded=false，但持久化文件不会被删除，
    /// 重启后默认规则会重新加载。这是已知限制。
    pub async fn clear_all(&self) -> Result<(), RuleManagerError> {
        {
            let mut rules = self.rules.write().await;
            rules.clear();
        }

        {
            let mut engine = self.engine.write().await;
            *engine = RuleEngine::new_empty();
        }

        {
            let mut loaded = self.default_rules_loaded.write().await;
            *loaded = false;
        }

        info!("All rules cleared");

        // 尝试持久化
        self.persist_rules().await;

        Ok(())
    }

    /// 导出规则到 YAML
    pub async fn export_yaml(&self) -> Result<String, RuleManagerError> {
        let rules = self.list_rules().await;
        let rules_def = RulesFileDef { rules };

        serde_yaml::to_string(&rules_def)
            .map_err(|e| RuleManagerError::SerializeError(e.to_string()))
    }

    /// 从 YAML 导入规则。
    ///
    /// 所有规则先批量校验，合法规则一次性写入 map，然后只执行一次
    /// rebuild_engine 和一次 persist_rules，避免 O(N²) 的重复重建/持久化。
    pub async fn import_yaml(&self, yaml: &str) -> Result<ImportResult, RuleManagerError> {
        let def: RulesFileDef = serde_yaml::from_str(yaml)
            .map_err(|e| RuleManagerError::DeserializeError(e.to_string()))?;

        let mut added = 0;
        let mut updated = 0;
        let mut errors = Vec::new();

        // 先读取一次当前规则，用于后续字段变化检测
        let existing_rules = { self.rules.read().await.clone() };

        // 预校验：操作符、内置规则冲突、不可变字段变化
        let mut accepted_rules = Vec::new();
        for mut rule in def.rules {
            let rule_id = rule.rule_id.clone();

            if let Err(e) = validate_operator(&rule.operator) {
                errors.push(format!("{}: {:?}", rule_id, e));
                continue;
            }

            {
                let engine = self.engine.read().await;
                if engine.contains_rule(&rule_id) {
                    errors.push(format!("{}: rule_id conflicts with builtin rule", rule_id));
                    continue;
                }
            }

            if let Some(existing) = existing_rules.get(&rule_id) {
                if existing.evidence_type != rule.evidence_type
                    || existing.metric_name != rule.metric_name
                {
                    errors.push(format!(
                        "{}: evidence_type/metric_name cannot be changed for existing rule",
                        rule_id
                    ));
                    continue;
                }
            }

            // 标记为新增或更新
            if existing_rules.contains_key(&rule_id) {
                updated += 1;
            } else {
                added += 1;
            }

            let now = SystemTime::now();
            rule.created_at = Some(now);
            rule.updated_at = Some(now);
            accepted_rules.push(rule);
        }

        // 若存在错误，仍继续应用已接受的规则（保持与原有行为一致），
        // 但一次 rebuild/persist 即可。
        {
            let mut rules = self.rules.write().await;
            for rule in accepted_rules {
                rules.insert(rule.rule_id.clone(), rule);
            }
        }

        self.rebuild_engine().await?;
        self.persist_rules().await;

        info!(
            "Import complete: {} added, {} updated, {} errors",
            added,
            updated,
            errors.len()
        );

        Ok(ImportResult {
            added,
            updated,
            errors,
        })
    }

    /// 从文件加载规则并加载到引擎。
    ///
    /// 全部校验通过后原子批量写入 map，然后统一重建引擎。
    pub async fn load_from_file(&self, path: &str) -> Result<(), RuleManagerError> {
        let yaml = tokio::fs::read_to_string(path)
            .await
            .map_err(|e| RuleManagerError::PersistenceError(e.to_string()))?;

        let def: RulesFileDef = serde_yaml::from_str(&yaml)
            .map_err(|e| RuleManagerError::DeserializeError(e.to_string()))?;

        // 预校验所有规则：操作符与内置冲突
        let mut validated = Vec::with_capacity(def.rules.len());
        for rule in def.rules {
            validate_operator(&rule.operator)?;
            {
                let engine = self.engine.read().await;
                if engine.contains_rule(&rule.rule_id) {
                    return Err(RuleManagerError::BuiltinRuleConflict(rule.rule_id));
                }
            }
            validated.push(rule);
        }

        // 批量写入 map
        {
            let mut rules = self.rules.write().await;
            for mut rule in validated {
                let now = SystemTime::now();
                rule.created_at = Some(now);
                rule.updated_at = Some(now);
                rules.insert(rule.rule_id.clone(), rule);
            }
        }

        // 统一重建引擎
        self.rebuild_engine().await?;

        info!("Rules loaded from file: {}", path);
        Ok(())
    }

    /// 获取规则引擎（用于诊断）
    pub fn get_engine(&self) -> Arc<RwLock<RuleEngine>> {
        self.engine.clone()
    }

    /// 获取规则数量
    pub async fn rule_count(&self) -> usize {
        let rules = self.rules.read().await;
        rules.len()
    }

    /// 获取状态报告
    pub async fn status_report(&self) -> RuleManagerStatus {
        let rules = self.list_rules().await;
        let enabled_count = rules.iter().filter(|r| r.enabled).count();
        let default_loaded = *self.default_rules_loaded.read().await;
        let persist_path = self.persist_path.read().await.clone();
        let engine = self.engine.read().await;
        let engine_rules = engine.rule_count();

        // 内置规则数 = 引擎中实际规则数 - 已启用的动态规则数
        let builtin_rules = engine_rules.saturating_sub(enabled_count);

        RuleManagerStatus {
            total_rules: rules.len(),
            enabled_rules: enabled_count,
            default_rules_loaded: default_loaded,
            persist_path,
            engine_rules,
            builtin_rules,
        }
    }

    /// 持久化规则（内部方法）。
    ///
    /// 使用“写临时文件 + rename”实现原子替换，降低崩溃时文件损坏概率。
    async fn persist_rules(&self) {
        let path_opt = self.persist_path.read().await.clone();

        if let Some(path) = path_opt {
            match self.export_yaml().await {
                Ok(yaml) => {
                    let path_obj = Path::new(&path);
                    let tmp_path = path_obj.with_extension("tmp");

                    // 确保目标目录存在
                    if let Some(parent) = path_obj.parent() {
                        if let Err(e) = tokio::fs::create_dir_all(parent).await {
                            warn!("Failed to create parent dir for rules persistence: {}", e);
                            return;
                        }
                    }

                    if let Err(e) = tokio::fs::write(&tmp_path, yaml).await {
                        warn!(
                            "Failed to write rules temp file {}: {}",
                            tmp_path.display(),
                            e
                        );
                        return;
                    }

                    if let Err(e) = tokio::fs::rename(&tmp_path, &path).await {
                        warn!("Failed to rename rules temp file to {}: {}", path, e);
                    } else {
                        info!("Rules persisted to {}", path);
                    }
                }
                Err(e) => {
                    warn!("Failed to export rules for persistence: {:?}", e);
                }
            }
        }
    }

    /// 重新构建引擎（内部方法）。
    ///
    /// 注意：该方法会整体替换引擎实例，从而重置统计/趋势/关联规则的
    /// 历史状态。这是当前设计的已知行为。
    async fn rebuild_engine(&self) -> Result<(), RuleManagerError> {
        let default_loaded = *self.default_rules_loaded.read().await;

        // 根据是否保留默认规则创建引擎
        let mut new_engine = if default_loaded {
            RuleEngine::new()
        } else {
            RuleEngine::new_empty()
        };

        // 收集所有启用的动态规则
        let enabled_rules: Vec<DynamicRuleDef> = {
            let rules = self.rules.read().await;
            rules.values().filter(|r| r.enabled).cloned().collect()
        };

        // 添加动态规则到新引擎
        for rule in enabled_rules {
            let threshold_rule = rule.into_threshold_rule();
            new_engine.add_rule(Box::new(threshold_rule));
        }

        // 替换引擎
        let mut engine = self.engine.write().await;
        *engine = new_engine;

        Ok(())
    }
}

impl Default for RuleManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for RuleManager {
    fn clone(&self) -> Self {
        Self {
            rules: Arc::clone(&self.rules),
            engine: Arc::clone(&self.engine),
            default_rules_loaded: Arc::clone(&self.default_rules_loaded),
            persist_path: Arc::clone(&self.persist_path),
        }
    }
}

/// 规则更新请求
#[derive(Debug, Clone, Default)]
pub struct RuleUpdates {
    pub name: Option<String>,
    pub threshold: Option<f64>,
    pub operator: Option<String>,
    pub conclusion_title: Option<String>,
    pub severity: Option<u8>,
    pub description: Option<String>,
    pub enabled: Option<bool>,
}

impl RuleUpdates {}

/// 规则文件定义（用于 YAML 序列化）
#[derive(Debug, Clone, Deserialize, Serialize)]
struct RulesFileDef {
    pub rules: Vec<DynamicRuleDef>,
}

/// 导入结果
#[derive(Debug, Clone)]
pub struct ImportResult {
    pub added: usize,
    pub updated: usize,
    pub errors: Vec<String>,
}

/// 规则管理器状态
#[derive(Debug, Clone, Serialize)]
pub struct RuleManagerStatus {
    pub total_rules: usize,
    pub enabled_rules: usize,
    pub default_rules_loaded: bool,
    pub persist_path: Option<String>,
    /// 当前引擎中实际生效的规则总数（含默认规则与动态规则）
    pub engine_rules: usize,
    /// 引擎中内置默认规则数量
    pub builtin_rules: usize,
}

/// 规则管理器错误
#[derive(Debug, Clone)]
pub enum RuleManagerError {
    RuleAlreadyExists(String),
    RuleNotFound(String),
    SerializeError(String),
    DeserializeError(String),
    PersistenceError(String),
    /// 不支持的操作符
    UnsupportedOperator(String),
    /// 与内置规则同名冲突
    BuiltinRuleConflict(String),
}

impl std::fmt::Display for RuleManagerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RuleAlreadyExists(id) => write!(f, "Rule already exists: {}", id),
            Self::RuleNotFound(id) => write!(f, "Rule not found: {}", id),
            Self::SerializeError(msg) => write!(f, "Serialization error: {}", msg),
            Self::DeserializeError(msg) => write!(f, "Deserialization error: {}", msg),
            Self::PersistenceError(msg) => write!(f, "Persistence error: {}", msg),
            Self::UnsupportedOperator(op) => write!(f, "Unsupported operator: {}", op),
            Self::BuiltinRuleConflict(id) => write!(f, "Rule conflicts with builtin rule: {}", id),
        }
    }
}

impl std::error::Error for RuleManagerError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_add_and_get_rule() {
        let manager = RuleManager::new_empty();

        let rule = DynamicRuleDef {
            rule_id: "test-rule".to_string(),
            name: "Test Rule".to_string(),
            evidence_type: "network".to_string(),
            metric_name: "latency_ms".to_string(),
            threshold: 100.0,
            operator: ">".to_string(),
            conclusion_title: "High latency detected".to_string(),
            severity: 7,
            description: "Test description".to_string(),
            enabled: true,
            created_at: None,
            updated_at: None,
        };

        manager.add_rule(rule.clone()).await.unwrap();

        let retrieved = manager.get_rule("test-rule").await;
        assert!(retrieved.is_some());
        assert_eq!(retrieved.unwrap().rule_id, "test-rule");
    }

    #[tokio::test]
    async fn test_duplicate_rule_error() {
        let manager = RuleManager::new_empty();

        let rule = DynamicRuleDef {
            rule_id: "test-rule".to_string(),
            name: "Test Rule".to_string(),
            evidence_type: "network".to_string(),
            metric_name: "latency_ms".to_string(),
            threshold: 100.0,
            operator: ">".to_string(),
            conclusion_title: "High latency detected".to_string(),
            severity: 7,
            description: String::new(),
            enabled: true,
            created_at: None,
            updated_at: None,
        };

        manager.add_rule(rule.clone()).await.unwrap();
        let result = manager.add_rule(rule).await;

        assert!(matches!(
            result,
            Err(RuleManagerError::RuleAlreadyExists(_))
        ));
    }

    #[tokio::test]
    async fn test_concurrent_add_rule_atomicity() {
        let manager = Arc::new(RuleManager::new_empty());
        let mut handles = Vec::new();

        for _ in 0..2 {
            let manager = Arc::clone(&manager);
            let handle = tokio::spawn(async move {
                let rule = DynamicRuleDef {
                    rule_id: "concurrent-rule".to_string(),
                    name: "Concurrent Rule".to_string(),
                    evidence_type: "network".to_string(),
                    metric_name: "latency_ms".to_string(),
                    threshold: 100.0,
                    operator: ">".to_string(),
                    conclusion_title: "High latency detected".to_string(),
                    severity: 7,
                    description: String::new(),
                    enabled: true,
                    created_at: None,
                    updated_at: None,
                };
                manager.add_rule(rule).await
            });
            handles.push(handle);
        }

        let mut results = Vec::new();
        for handle in handles {
            results.push(handle.await.unwrap());
        }

        let successes = results.iter().filter(|r| r.is_ok()).count();
        let errors = results.iter().filter(|r| r.is_err()).count();
        assert_eq!(successes, 1, "exactly one concurrent add should succeed");
        assert_eq!(
            errors, 1,
            "the other concurrent add should fail with RuleAlreadyExists"
        );
    }

    #[tokio::test]
    async fn test_update_rule() {
        let manager = RuleManager::new_empty();

        let rule = DynamicRuleDef {
            rule_id: "test-rule".to_string(),
            name: "Test Rule".to_string(),
            evidence_type: "network".to_string(),
            metric_name: "latency_ms".to_string(),
            threshold: 100.0,
            operator: ">".to_string(),
            conclusion_title: "High latency detected".to_string(),
            severity: 7,
            description: String::new(),
            enabled: true,
            created_at: None,
            updated_at: None,
        };

        manager.add_rule(rule).await.unwrap();

        let updates = RuleUpdates {
            threshold: Some(200.0),
            ..Default::default()
        };

        manager.update_rule("test-rule", updates).await.unwrap();

        let updated = manager.get_rule("test-rule").await.unwrap();
        assert_eq!(updated.threshold, 200.0);
    }

    #[tokio::test]
    async fn test_remove_rule() {
        let manager = RuleManager::new_empty();

        let rule = DynamicRuleDef {
            rule_id: "test-rule".to_string(),
            name: "Test Rule".to_string(),
            evidence_type: "network".to_string(),
            metric_name: "latency_ms".to_string(),
            threshold: 100.0,
            operator: ">".to_string(),
            conclusion_title: "High latency detected".to_string(),
            severity: 7,
            description: String::new(),
            enabled: true,
            created_at: None,
            updated_at: None,
        };

        manager.add_rule(rule).await.unwrap();
        manager.remove_rule("test-rule").await.unwrap();

        assert!(manager.get_rule("test-rule").await.is_none());
    }

    #[tokio::test]
    async fn test_yaml_export_import() {
        let manager = RuleManager::new_empty();

        let rule = DynamicRuleDef {
            rule_id: "test-rule".to_string(),
            name: "Test Rule".to_string(),
            evidence_type: "network".to_string(),
            metric_name: "latency_ms".to_string(),
            threshold: 100.0,
            operator: ">".to_string(),
            conclusion_title: "High latency detected".to_string(),
            severity: 7,
            description: "Test".to_string(),
            enabled: true,
            created_at: None,
            updated_at: None,
        };

        manager.add_rule(rule).await.unwrap();

        let yaml = manager.export_yaml().await.unwrap();
        assert!(yaml.contains("test-rule"));

        // 测试导入
        let result = manager.import_yaml(&yaml).await.unwrap();
        assert_eq!(result.updated, 1); // 已存在则更新
    }

    #[tokio::test]
    async fn test_unsupported_operator_rejected() {
        let manager = RuleManager::new_empty();

        let invalid_operators = vec![
            "==",
            "!=",
            "CORRELATION",
            "STATISTICAL:stddev",
            "TREND:increasing",
        ];
        for op in invalid_operators {
            let rule = DynamicRuleDef {
                rule_id: format!("rule-{}", op),
                name: "Test".to_string(),
                evidence_type: "network".to_string(),
                metric_name: "latency_ms".to_string(),
                threshold: 100.0,
                operator: op.to_string(),
                conclusion_title: "Test".to_string(),
                severity: 7,
                description: String::new(),
                enabled: true,
                created_at: None,
                updated_at: None,
            };

            let result = manager.add_rule(rule).await;
            assert!(
                matches!(result, Err(RuleManagerError::UnsupportedOperator(_))),
                "operator {} should be rejected",
                op
            );
        }
    }

    #[tokio::test]
    async fn test_default_rules_preserved_after_rebuild() {
        let manager = RuleManager::new();
        let initial_status = manager.status_report().await;
        assert!(initial_status.default_rules_loaded);
        assert!(initial_status.engine_rules > 0);

        let rule = DynamicRuleDef {
            rule_id: "dynamic-test".to_string(),
            name: "Dynamic Test".to_string(),
            evidence_type: "network".to_string(),
            metric_name: "latency_ms".to_string(),
            threshold: 100.0,
            operator: ">".to_string(),
            conclusion_title: "Dynamic".to_string(),
            severity: 7,
            description: String::new(),
            enabled: true,
            created_at: None,
            updated_at: None,
        };

        manager.add_rule(rule).await.unwrap();

        let after_add = manager.status_report().await;
        assert_eq!(after_add.total_rules, 1);
        assert_eq!(after_add.engine_rules, initial_status.engine_rules + 1);
        assert_eq!(after_add.builtin_rules, initial_status.engine_rules);

        manager.remove_rule("dynamic-test").await.unwrap();

        let after_remove = manager.status_report().await;
        assert_eq!(after_remove.total_rules, 0);
        assert_eq!(after_remove.engine_rules, initial_status.engine_rules);
        assert_eq!(after_remove.builtin_rules, initial_status.engine_rules);
    }

    #[tokio::test]
    async fn test_persist_and_load_from_file() {
        let temp_dir = std::env::temp_dir();
        let path = temp_dir.join(format!("podflow_rules_{}.yaml", uuid::Uuid::new_v4()));
        let path_str = path.to_str().unwrap().to_string();

        let manager = RuleManager::new_empty();
        manager.set_persist_path(path_str.clone()).await;

        let rule = DynamicRuleDef {
            rule_id: "persist-rule".to_string(),
            name: "Persist Rule".to_string(),
            evidence_type: "block_io".to_string(),
            metric_name: "io_latency_p99_ms".to_string(),
            threshold: 100.0,
            operator: ">".to_string(),
            conclusion_title: "High IO latency".to_string(),
            severity: 8,
            description: "Persist test".to_string(),
            enabled: true,
            created_at: None,
            updated_at: None,
        };

        manager.add_rule(rule).await.unwrap();

        // 通过 load_from_file 读取持久化文件
        let new_manager = RuleManager::new_empty();
        new_manager.load_from_file(&path_str).await.unwrap();

        let loaded = new_manager.get_rule("persist-rule").await;
        assert!(loaded.is_some());
        assert_eq!(loaded.unwrap().threshold, 100.0);

        // 清理
        let _ = tokio::fs::remove_file(&path_str).await;
    }

    #[tokio::test]
    async fn test_import_yaml_rejects_unsupported_operator() {
        let yaml = r#"
rules:
  - rule_id: valid-rule
    name: Valid Rule
    evidence_type: network
    metric_name: latency_ms
    threshold: 100.0
    operator: ">"
    conclusion_title: Valid
    severity: 7
    enabled: true
  - rule_id: invalid-rule
    name: Invalid Rule
    evidence_type: network
    metric_name: latency_ms
    threshold: 100.0
    operator: "CORRELATION"
    conclusion_title: Invalid
    severity: 7
    enabled: true
"#;

        let manager = RuleManager::new_empty();
        let result = manager.import_yaml(yaml).await.unwrap();
        assert_eq!(result.added, 1);
        assert_eq!(result.errors.len(), 1);
        assert!(result.errors[0].contains("CORRELATION"));
    }

    #[tokio::test]
    async fn test_builtin_rule_conflict_rejected() {
        let manager = RuleManager::new();

        // 尝试添加一个与内置规则同名的动态规则
        let rule = DynamicRuleDef {
            rule_id: "network_latency_p99_high".to_string(),
            name: "Conflict Rule".to_string(),
            evidence_type: "network".to_string(),
            metric_name: "latency_ms".to_string(),
            threshold: 50.0,
            operator: ">".to_string(),
            conclusion_title: "Conflict".to_string(),
            severity: 5,
            description: String::new(),
            enabled: true,
            created_at: None,
            updated_at: None,
        };

        let result = manager.add_rule(rule).await;
        assert!(matches!(
            result,
            Err(RuleManagerError::BuiltinRuleConflict(_))
        ));
    }

    #[tokio::test]
    async fn test_load_from_file_rejects_builtin_conflict() {
        let temp_dir = std::env::temp_dir();
        let path = temp_dir.join(format!(
            "podflow_builtin_conflict_{}.yaml",
            uuid::Uuid::new_v4()
        ));
        let path_str = path.to_str().unwrap().to_string();

        // 写入一条与内置规则同名的规则
        let yaml = r#"
rules:
  - rule_id: network_latency_p99_high
    name: Conflict Builtin
    evidence_type: network
    metric_name: latency_p99_ms
    threshold: 50.0
    operator: ">"
    conclusion_title: Conflict
    severity: 7
    enabled: true
"#;
        tokio::fs::write(&path_str, yaml).await.unwrap();

        let manager = RuleManager::new();
        let result = manager.load_from_file(&path_str).await;
        assert!(matches!(
            result,
            Err(RuleManagerError::BuiltinRuleConflict(_))
        ));

        let _ = tokio::fs::remove_file(&path_str).await;
    }

    #[tokio::test]
    async fn test_import_yaml_rejects_evidence_type_change() {
        let manager = RuleManager::new_empty();

        let rule = DynamicRuleDef {
            rule_id: "immutable".to_string(),
            name: "Immutable".to_string(),
            evidence_type: "network".to_string(),
            metric_name: "latency_ms".to_string(),
            threshold: 100.0,
            operator: ">".to_string(),
            conclusion_title: "Immutable".to_string(),
            severity: 5,
            description: String::new(),
            enabled: true,
            created_at: None,
            updated_at: None,
        };
        manager.add_rule(rule).await.unwrap();

        let yaml = r#"
rules:
  - rule_id: immutable
    name: Immutable
    evidence_type: block_io
    metric_name: latency_ms
    threshold: 100.0
    operator: ">"
    conclusion_title: Immutable
    severity: 5
    enabled: true
"#;

        let result = manager.import_yaml(yaml).await.unwrap();
        assert_eq!(result.added, 0);
        assert_eq!(result.updated, 0);
        assert_eq!(result.errors.len(), 1);
        assert!(result.errors[0].contains("evidence_type/metric_name"));
    }
}
