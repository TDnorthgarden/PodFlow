//! 动态规则管理模块 - 支持热更新
//!
//! 提供诊断规则的动态加载、更新、删除功能。
//! 通过共享 RuleManager 将规则实时同步到底层 RuleEngine，
//! 触发器与条件采集到的证据会按动态规则即时评估。

use crate::diagnosis::correlation_rule::{CorrelationCondition, CorrelationRule};
use crate::diagnosis::engine::{RuleEngine, ThresholdOperator, ThresholdRule};
use crate::diagnosis::statistical_rule::{AnomalyType, StatisticalRule};
use crate::diagnosis::trend_rule::{TrendDirection, TrendRule, TrendRuleConfig, TrendType};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::RwLock;
use tracing::{info, warn};

/// 规则类型
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "lowercase")]
pub enum RuleKind {
    /// 阈值规则
    #[default]
    Threshold,
    /// 关联规则
    Correlation,
    /// 统计异常规则
    Statistical,
    /// 趋势规则
    Trend,
}

/// 统计规则参数
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StatisticalRuleParams {
    pub anomaly_type: AnomalyType,
    #[serde(default = "default_window_secs")]
    pub window_secs: u64,
}

impl Default for StatisticalRuleParams {
    fn default() -> Self {
        Self {
            anomaly_type: AnomalyType::SuddenSpike,
            window_secs: 60,
        }
    }
}

fn default_window_secs() -> u64 {
    60
}

/// 关联规则参数
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CorrelationRuleParams {
    pub conditions: CorrelationCondition,
    #[serde(default)]
    pub related_types: Vec<String>,
    #[serde(default = "default_time_window_ms")]
    pub time_window_ms: i64,
}

impl Default for CorrelationRuleParams {
    fn default() -> Self {
        Self {
            conditions: CorrelationCondition::All { conditions: vec![] },
            related_types: vec![],
            time_window_ms: 60000,
        }
    }
}

fn default_time_window_ms() -> i64 {
    60000
}

/// 趋势规则参数
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TrendRuleParams {
    pub direction: TrendDirection,
    pub trend_type: TrendType,
    pub min_slope: f64,
    pub forecast_window_secs: u64,
    pub forecast_threshold: f64,
    pub window_size: usize,
}

impl Default for TrendRuleParams {
    fn default() -> Self {
        Self {
            direction: TrendDirection::Increasing,
            trend_type: TrendType::SustainedGrowth,
            min_slope: 1.0,
            forecast_window_secs: 300,
            forecast_threshold: 100.0,
            window_size: 10,
        }
    }
}

/// 动态规则定义（用于序列化/反序列化）
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(default)]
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
    /// 规则类型
    #[serde(default)]
    pub rule_kind: RuleKind,
    /// 统计规则参数
    #[serde(skip_serializing_if = "Option::is_none")]
    pub statistical_params: Option<StatisticalRuleParams>,
    /// 关联规则参数
    #[serde(skip_serializing_if = "Option::is_none")]
    pub correlation_params: Option<CorrelationRuleParams>,
    /// 趋势规则参数
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trend_params: Option<TrendRuleParams>,
    /// 创建时间
    #[serde(skip)]
    pub created_at: Option<SystemTime>,
    /// 更新时间
    #[serde(skip)]
    pub updated_at: Option<SystemTime>,
}

impl Default for DynamicRuleDef {
    fn default() -> Self {
        Self {
            rule_id: String::new(),
            name: String::new(),
            evidence_type: String::new(),
            metric_name: String::new(),
            threshold: 0.0,
            operator: ">".to_string(),
            conclusion_title: String::new(),
            severity: 5,
            description: String::new(),
            enabled: true,
            rule_kind: RuleKind::Threshold,
            statistical_params: None,
            correlation_params: None,
            trend_params: None,
            created_at: None,
            updated_at: None,
        }
    }
}

fn default_true() -> bool {
    true
}

impl DynamicRuleDef {
    /// 比较两个规则在业务语义上是否相等（忽略创建/更新时间戳)。
    pub fn semantically_equal(&self, other: &DynamicRuleDef) -> bool {
        self.rule_id == other.rule_id
            && self.name == other.name
            && self.evidence_type == other.evidence_type
            && self.metric_name == other.metric_name
            && self.threshold == other.threshold
            && self.operator == other.operator
            && self.conclusion_title == other.conclusion_title
            && self.severity == other.severity
            && self.description == other.description
            && self.enabled == other.enabled
            && self.rule_kind == other.rule_kind
            && self.statistical_params == other.statistical_params
            && self.correlation_params == other.correlation_params
            && self.trend_params == other.trend_params
    }

    /// 将动态规则定义转换为内部 Box<dyn Rule>。
    fn into_boxed_rule(self) -> Result<Box<dyn crate::diagnosis::engine::Rule>, RuleManagerError> {
        match self.rule_kind {
            RuleKind::Threshold => {
                let operator = parse_threshold_operator(&self.operator)?;
                Ok(Box::new(ThresholdRule::new(
                    &self.rule_id,
                    &self.evidence_type,
                    &self.metric_name,
                    self.threshold,
                    operator,
                    &self.conclusion_title,
                    self.severity,
                )))
            }
            RuleKind::Statistical => {
                let params = self.statistical_params.ok_or_else(|| {
                    RuleManagerError::MissingParams("statistical_params".to_string())
                })?;
                Ok(Box::new(StatisticalRule::new(
                    &self.rule_id,
                    &self.evidence_type,
                    &self.metric_name,
                    params.anomaly_type,
                    params.window_secs,
                    self.threshold,
                    &self.conclusion_title,
                    self.severity,
                )))
            }
            RuleKind::Trend => {
                let params = self
                    .trend_params
                    .ok_or_else(|| RuleManagerError::MissingParams("trend_params".to_string()))?;
                let config = TrendRuleConfig {
                    direction: params.direction,
                    trend_type: params.trend_type,
                    min_slope: params.min_slope,
                    forecast_window_secs: params.forecast_window_secs,
                    forecast_threshold: params.forecast_threshold,
                    window_size: params.window_size,
                };
                Ok(Box::new(TrendRule::new(
                    &self.rule_id,
                    &self.evidence_type,
                    &self.metric_name,
                    config,
                    &self.conclusion_title,
                    self.severity,
                )))
            }
            RuleKind::Correlation => {
                let params = self.correlation_params.ok_or_else(|| {
                    RuleManagerError::MissingParams("correlation_params".to_string())
                })?;
                let related: Vec<&str> = params.related_types.iter().map(|s| s.as_str()).collect();
                let rule = CorrelationRule::new(
                    &self.rule_id,
                    &self.evidence_type,
                    params.conditions,
                    &self.conclusion_title,
                    self.severity,
                )
                .with_related_types(related)
                .with_time_window(params.time_window_ms);
                Ok(Box::new(rule))
            }
        }
    }
}

/// 解析阈值操作符字符串。
fn parse_threshold_operator(operator: &str) -> Result<ThresholdOperator, RuleManagerError> {
    match operator {
        ">" => Ok(ThresholdOperator::GreaterThan),
        "<" => Ok(ThresholdOperator::LessThan),
        ">=" => Ok(ThresholdOperator::GreaterThanOrEqual),
        "<=" => Ok(ThresholdOperator::LessThanOrEqual),
        _ => Err(RuleManagerError::UnsupportedOperator(operator.to_string())),
    }
}

/// 校验操作符字符串是否受支持（仅阈值比较操作符）。
fn validate_operator(operator: &str) -> Result<(), RuleManagerError> {
    parse_threshold_operator(operator).map(|_| ())
}

/// 迁移旧版操作符编码。
///
/// - STATISTICAL:{x} -> kind=Statistical + 默认窗口 + operator 改为 ">" + warn
/// - TREND:{dir} -> kind=Trend + 默认 TrendRuleConfig（direction 解析） + operator 改为 ">" + warn
/// - CORRELATION -> 返回 LegacyOperatorEncoding 错误
fn migrate_legacy_operator(rule: DynamicRuleDef) -> Result<DynamicRuleDef, RuleManagerError> {
    if rule.operator.starts_with("STATISTICAL:") {
        let anomaly = rule.operator.strip_prefix("STATISTICAL:").unwrap_or("");
        let anomaly_type = parse_anomaly_type(anomaly);
        let mut migrated = rule;
        migrated.rule_kind = RuleKind::Statistical;
        migrated.operator = ">".to_string();
        migrated.statistical_params = Some(StatisticalRuleParams {
            anomaly_type,
            window_secs: 60,
        });
        warn!(
            "Migrated legacy operator to Statistical rule: anomaly={:?}",
            anomaly_type
        );
        return Ok(migrated);
    }

    if rule.operator.starts_with("TREND:") {
        let dir = rule.operator.strip_prefix("TREND:").unwrap_or("");
        let direction = parse_trend_direction(dir);
        let mut migrated = rule;
        migrated.rule_kind = RuleKind::Trend;
        migrated.operator = ">".to_string();
        migrated.trend_params = Some(TrendRuleParams {
            direction,
            ..Default::default()
        });
        warn!(
            "Migrated legacy operator to Trend rule: direction={:?}",
            direction
        );
        return Ok(migrated);
    }

    if rule.operator == "CORRELATION" {
        return Err(RuleManagerError::LegacyOperatorEncoding(
            "CORRELATION".to_string(),
        ));
    }

    Ok(rule)
}

/// 尝试将字符串解析为异常类型；失败时返回默认值。
fn parse_anomaly_type(s: &str) -> AnomalyType {
    // 优先匹配变体名（忽略大小写）
    let variants = [
        ("SuddenSpike", AnomalyType::SuddenSpike),
        ("SuddenDrop", AnomalyType::SuddenDrop),
        ("VarianceIncrease", AnomalyType::VarianceIncrease),
        ("DistributionShift", AnomalyType::DistributionShift),
        ("OutlierDetection", AnomalyType::OutlierDetection),
    ];
    for (name, value) in variants {
        if s.eq_ignore_ascii_case(name) {
            return value;
        }
    }
    // 别名映射
    match s.to_ascii_lowercase().as_str() {
        "spike" => AnomalyType::SuddenSpike,
        "drop" => AnomalyType::SuddenDrop,
        "variance" => AnomalyType::VarianceIncrease,
        "stddev" | "sigma" => AnomalyType::OutlierDetection,
        "shift" => AnomalyType::DistributionShift,
        _ => AnomalyType::SuddenSpike,
    }
}

/// 尝试将字符串解析为趋势方向；失败时返回默认值。
fn parse_trend_direction(s: &str) -> TrendDirection {
    match s.to_ascii_lowercase().as_str() {
        "increasing" => TrendDirection::Increasing,
        "decreasing" => TrendDirection::Decreasing,
        "stable" => TrendDirection::Stable,
        "fluctuating" => TrendDirection::Fluctuating,
        _ => TrendDirection::Increasing,
    }
}

/// 递归校验关联条件是否合法。
fn validate_correlation_condition(
    condition: &CorrelationCondition,
) -> Result<(), RuleManagerError> {
    match condition {
        CorrelationCondition::All { conditions } | CorrelationCondition::Any { conditions } => {
            if conditions.is_empty() {
                return Err(RuleManagerError::ValidationError(
                    "correlation composite conditions cannot be empty".to_string(),
                ));
            }
            for c in conditions {
                validate_correlation_condition(c)?;
            }
        }
        CorrelationCondition::MetricThreshold { metric_name, .. } => {
            if metric_name.is_empty() {
                return Err(RuleManagerError::ValidationError(
                    "correlation metric_name cannot be empty".to_string(),
                ));
            }
        }
        CorrelationCondition::Ratio {
            numerator,
            denominator,
            ..
        } => {
            if numerator.is_empty() || denominator.is_empty() {
                return Err(RuleManagerError::ValidationError(
                    "correlation ratio numerator/denominator cannot be empty".to_string(),
                ));
            }
        }
    }
    Ok(())
}

/// 校验动态规则定义是否合法。
fn validate_dynamic_rule(rule: &DynamicRuleDef) -> Result<(), RuleManagerError> {
    match rule.rule_kind {
        RuleKind::Threshold => validate_operator(&rule.operator),
        RuleKind::Statistical => {
            let params = rule
                .statistical_params
                .as_ref()
                .ok_or_else(|| RuleManagerError::MissingParams("statistical_params".to_string()))?;
            if params.window_secs == 0 {
                return Err(RuleManagerError::ValidationError(
                    "statistical window_secs must be > 0".to_string(),
                ));
            }
            Ok(())
        }
        RuleKind::Trend => {
            let params = rule
                .trend_params
                .as_ref()
                .ok_or_else(|| RuleManagerError::MissingParams("trend_params".to_string()))?;
            if params.window_size == 0 {
                return Err(RuleManagerError::ValidationError(
                    "trend window_size must be > 0".to_string(),
                ));
            }
            if params.min_slope <= 0.0 {
                return Err(RuleManagerError::ValidationError(
                    "trend min_slope must be > 0".to_string(),
                ));
            }
            Ok(())
        }
        RuleKind::Correlation => {
            let params = rule
                .correlation_params
                .as_ref()
                .ok_or_else(|| RuleManagerError::MissingParams("correlation_params".to_string()))?;
            validate_correlation_condition(&params.conditions)?;
            if params.time_window_ms <= 0 {
                return Err(RuleManagerError::ValidationError(
                    "correlation time_window_ms must be > 0".to_string(),
                ));
            }
            Ok(())
        }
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
            rule_kind: RuleKind::Threshold,
            statistical_params: None,
            correlation_params: None,
            trend_params: None,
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
    /// 校验通过后原子写入 map；若规则启用则增量添加到引擎。
    pub async fn add_rule(&self, rule: DynamicRuleDef) -> Result<(), RuleManagerError> {
        let mut rule = migrate_legacy_operator(rule)?;
        validate_dynamic_rule(&rule)?;

        let rule_id = rule.rule_id.clone();

        // 拒绝与内置规则同名的动态规则
        {
            let engine = self.engine.read().await;
            if engine.contains_rule(&rule_id) {
                return Err(RuleManagerError::BuiltinRuleConflict(rule_id));
            }
        }

        // 准备带时间戳的规则
        let now = SystemTime::now();
        rule.created_at = Some(now);
        rule.updated_at = Some(now);

        // 检查规则是否已存在并原子插入（读检查与 insert 在同一个 write guard 内完成）
        {
            let mut rules = self.rules.write().await;
            if rules.contains_key(&rule_id) {
                return Err(RuleManagerError::RuleAlreadyExists(rule_id.clone()));
            }
            rules.insert(rule_id.clone(), rule.clone());
        }

        // 若启用则增量添加到引擎；在 engine.write 内二次校验规则仍存在且启用，
        // 避免并发删除/禁用导致引擎残留孤儿规则。
        if rule.enabled {
            let rule_id_for_engine = rule_id.clone();
            let mut engine = self.engine.write().await;
            {
                let rules = self.rules.read().await;
                if !rules.get(&rule_id_for_engine).is_some_and(|r| r.enabled) {
                    tracing::warn!(
                        "Rule {} was disabled or removed before engine insertion, skipping",
                        rule_id_for_engine
                    );
                    return Ok(());
                }
            }
            // 同时再次确认没有与内置规则冲突（防御性检查）
            if engine.contains_rule(&rule_id_for_engine) {
                return Err(RuleManagerError::BuiltinRuleConflict(rule_id_for_engine));
            }
            let boxed = rule.into_boxed_rule()?;
            engine.add_rule(boxed);
        }

        info!("Rule added: {}", rule_id);

        // 持久化
        self.persist_rules().await;

        Ok(())
    }

    /// 更新规则
    pub async fn update_rule(
        &self,
        rule_id: &str,
        updates: RuleUpdates,
    ) -> Result<(), RuleManagerError> {
        // 不可变字段检查：仅当提供的新值与原值不同时才拒绝
        {
            let rules = self.rules.read().await;
            let existing = rules
                .get(rule_id)
                .ok_or_else(|| RuleManagerError::RuleNotFound(rule_id.to_string()))?;

            if let Some(rule_kind) = updates.rule_kind {
                if rule_kind != existing.rule_kind {
                    return Err(RuleManagerError::ImmutableFieldChanged);
                }
            }
            if let Some(ref evidence_type) = updates.evidence_type {
                if evidence_type != &existing.evidence_type {
                    return Err(RuleManagerError::ImmutableFieldChanged);
                }
            }
            if let Some(ref metric_name) = updates.metric_name {
                if metric_name != &existing.metric_name {
                    return Err(RuleManagerError::ImmutableFieldChanged);
                }
            }
        }

        // 如果更新包含操作符，先校验
        if let Some(ref operator) = updates.operator {
            validate_operator(operator)?;
        }

        // 仅阈值规则允许更新操作符
        if updates.operator.is_some() {
            let rules = self.rules.read().await;
            if let Some(existing) = rules.get(rule_id) {
                if existing.rule_kind != RuleKind::Threshold {
                    return Err(RuleManagerError::ValidationError(
                        "operator can only be updated for threshold rules".to_string(),
                    ));
                }
            }
        }

        // 获取并更新规则：先在候选副本上应用更新并校验，通过后再写入 map
        {
            let mut rules = self.rules.write().await;
            let mut candidate = rules
                .get(rule_id)
                .ok_or_else(|| RuleManagerError::RuleNotFound(rule_id.to_string()))?
                .clone();

            // 应用更新
            if let Some(name) = updates.name {
                candidate.name = name;
            }
            if let Some(threshold) = updates.threshold {
                candidate.threshold = threshold;
            }
            if let Some(operator) = updates.operator {
                candidate.operator = operator;
            }
            if let Some(conclusion_title) = updates.conclusion_title {
                candidate.conclusion_title = conclusion_title;
            }
            if let Some(severity) = updates.severity {
                candidate.severity = severity;
            }
            if let Some(description) = updates.description {
                candidate.description = description;
            }
            if let Some(enabled) = updates.enabled {
                candidate.enabled = enabled;
            }
            if let Some(params) = updates.statistical_params {
                candidate.statistical_params = Some(params);
            }
            if let Some(params) = updates.correlation_params {
                candidate.correlation_params = Some(params);
            }
            if let Some(params) = updates.trend_params {
                candidate.trend_params = Some(params);
            }

            candidate.updated_at = Some(SystemTime::now());

            // 对更新后的候选规则做参数校验，失败不会污染 map
            validate_dynamic_rule(&candidate)?;

            rules.insert(rule_id.to_string(), candidate);
        }

        info!("Rule updated: {}", rule_id);

        // 对该规则做 remove -> add，仅重置该规则的历史
        // engine.write 内复查 map 中该规则仍存在且启用，避免并发删除留下孤儿规则
        {
            let mut engine = self.engine.write().await;
            let rules = self.rules.read().await;
            if let Some(rule) = rules.get(rule_id) {
                if rule.enabled {
                    let boxed = rule.clone().into_boxed_rule()?;
                    engine.remove_rule(rule_id);
                    engine.add_rule(boxed);
                } else {
                    engine.remove_rule(rule_id);
                }
            }
        }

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

        // 从引擎中删除
        {
            let mut engine = self.engine.write().await;
            engine.remove_rule(rule_id);
        }

        info!("Rule removed: {}", rule_id);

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

        // 强制重建引擎：恢复基线默认规则并叠加当前的空动态规则 map
        self.set_default_rules_enabled(true, true).await;

        info!("Default rules reloaded");

        // 尝试持久化
        self.persist_rules().await;

        Ok(())
    }

    /// 清空所有规则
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
        let default_rules_loaded = *self.default_rules_loaded.read().await;
        let rules_def = RulesFileDef {
            default_rules_loaded,
            rules,
        };

        serde_yaml::to_string(&rules_def)
            .map_err(|e| RuleManagerError::SerializeError(e.to_string()))
    }

    /// 从 YAML 导入规则。
    ///
    /// 先根据文件中的 default_rules_loaded 设置标志，再增量同步引擎。
    pub async fn import_yaml(&self, yaml: &str) -> Result<ImportResult, RuleManagerError> {
        let def: RulesFileDef = serde_yaml::from_str(yaml)
            .map_err(|e| RuleManagerError::DeserializeError(e.to_string()))?;

        let mut added = 0;
        let mut updated = 0;
        let mut errors = Vec::new();

        // 先读取一次当前规则，用于后续字段变化检测
        let existing_rules = { self.rules.read().await.clone() };

        // 设置默认规则加载标志
        self.set_default_rules_enabled(def.default_rules_loaded, false)
            .await;

        // 预校验并收集接受的规则
        let mut accepted_rules = Vec::new();
        for mut rule in def.rules {
            let rule_id = rule.rule_id.clone();

            // 迁移旧版操作符
            rule = match migrate_legacy_operator(rule) {
                Ok(r) => r,
                Err(e) => {
                    errors.push(format!("{}: {:?}", rule_id, e));
                    continue;
                }
            };

            if let Err(e) = validate_dynamic_rule(&rule) {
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

        // 原子批量写入 map
        {
            let mut rules = self.rules.write().await;
            for rule in accepted_rules {
                rules.insert(rule.rule_id.clone(), rule);
            }
        }

        // 增量同步引擎
        self.sync_engine(existing_rules).await;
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
    pub async fn load_from_file(&self, path: &str) -> Result<(), RuleManagerError> {
        let yaml = tokio::fs::read_to_string(path)
            .await
            .map_err(|e| RuleManagerError::PersistenceError(e.to_string()))?;

        let def: RulesFileDef = serde_yaml::from_str(&yaml)
            .map_err(|e| RuleManagerError::DeserializeError(e.to_string()))?;

        // 设置默认规则加载标志
        self.set_default_rules_enabled(def.default_rules_loaded, false)
            .await;

        let existing_rules = { self.rules.read().await.clone() };

        // 预校验所有规则
        let mut validated = Vec::with_capacity(def.rules.len());
        for rule in def.rules {
            let rule = match migrate_legacy_operator(rule) {
                Ok(r) => r,
                Err(e) => return Err(e),
            };
            validate_dynamic_rule(&rule)?;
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

        // 增量同步引擎
        self.sync_engine(existing_rules).await;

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
                            tracing::error!(
                                "Failed to create parent dir for rules persistence: {}",
                                e
                            );
                            return;
                        }
                    }

                    if let Err(e) = tokio::fs::write(&tmp_path, yaml).await {
                        tracing::error!(
                            "Failed to write rules temp file {}: {}",
                            tmp_path.display(),
                            e
                        );
                        return;
                    }

                    if let Err(e) = tokio::fs::rename(&tmp_path, &path).await {
                        tracing::error!("Failed to rename rules temp file to {}: {}", path, e);
                    } else {
                        info!("Rules persisted to {}", path);
                    }
                }
                Err(e) => {
                    tracing::error!("Failed to export rules for persistence: {:?}", e);
                }
            }
        }
    }

    /// 设置默认规则加载标志。仅在标志变化时重建基础引擎并重新叠加动态规则。
    async fn set_default_rules_enabled(&self, want: bool, force: bool) {
        let current = *self.default_rules_loaded.read().await;
        if !force && current == want {
            return;
        }

        *self.default_rules_loaded.write().await = want;

        // 在 engine.write 的同一临界区内读取最新规则 map，
        // 避免重建引擎时与动态规则 map 发生竞态。
        let mut engine = self.engine.write().await;
        let enabled_rules: Vec<DynamicRuleDef> = {
            let rules = self.rules.read().await;
            rules.values().filter(|r| r.enabled).cloned().collect()
        };

        *engine = if want {
            RuleEngine::new()
        } else {
            RuleEngine::new_empty()
        };

        for rule in enabled_rules {
            if let Ok(boxed) = rule.into_boxed_rule() {
                engine.add_rule(boxed);
            }
        }
    }

    /// 增量同步引擎与规则 map。
    ///
    /// 根据 old_map 与当前 map 的差异：
    /// - 旧 enabled 新不存在/disabled -> remove
    /// - 新增或语义变化 -> remove + add
    /// - 语义未变 -> 保留实例
    async fn sync_engine(&self, old_map: HashMap<String, DynamicRuleDef>) {
        // 在 engine.write 内读取最新规则 map，保持 engine→rules 的锁顺序，
        // 避免与 add_rule 等路径产生死锁。
        let mut engine = self.engine.write().await;
        let current_rules = { self.rules.read().await.clone() };

        // 1. 移除已不存在或已禁用的规则
        for (id, old_rule) in &old_map {
            let should_remove = match current_rules.get(id) {
                None => true,
                Some(r) => !r.enabled,
            };
            if should_remove && old_rule.enabled {
                engine.remove_rule(id);
            }
        }

        // 2. 添加新增、已启用或语义变化的规则
        for (id, rule) in &current_rules {
            if !rule.enabled {
                continue;
            }
            let old_rule = old_map.get(id);
            let need_add = match old_rule {
                None => true,
                Some(old) => !old.semantically_equal(rule),
            };
            if need_add {
                engine.remove_rule(id);
                if let Ok(boxed) = rule.clone().into_boxed_rule() {
                    engine.add_rule(boxed);
                }
            }
        }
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
    pub rule_kind: Option<RuleKind>,
    pub statistical_params: Option<StatisticalRuleParams>,
    pub correlation_params: Option<CorrelationRuleParams>,
    pub trend_params: Option<TrendRuleParams>,
    pub evidence_type: Option<String>,
    pub metric_name: Option<String>,
}

impl RuleUpdates {}

/// 规则文件定义（用于 YAML 序列化）
#[derive(Debug, Clone, Deserialize, Serialize)]
struct RulesFileDef {
    #[serde(default = "default_true")]
    pub default_rules_loaded: bool,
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
    /// 内部持久化路径，不再通过 API 序列化返回
    #[serde(skip)]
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
    /// 旧版操作符编码，无法可靠还原条件
    LegacyOperatorEncoding(String),
    /// 缺少参数
    MissingParams(String),
    /// 不可变字段被修改
    ImmutableFieldChanged,
    /// 规则参数校验失败
    ValidationError(String),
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
            Self::LegacyOperatorEncoding(op) => write!(
                f,
                "Legacy operator encoding not supported: {}. Use rule_kind instead.",
                op
            ),
            Self::MissingParams(field) => write!(f, "Missing params: {}", field),
            Self::ImmutableFieldChanged => write!(f, "Immutable field cannot be changed"),
            Self::ValidationError(msg) => write!(f, "Validation error: {}", msg),
        }
    }
}

impl std::error::Error for RuleManagerError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_threshold_rule() -> DynamicRuleDef {
        DynamicRuleDef {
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
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn test_add_and_get_rule() {
        let manager = RuleManager::new_empty();

        let rule = sample_threshold_rule();
        manager.add_rule(rule.clone()).await.unwrap();

        let retrieved = manager.get_rule("test-rule").await;
        assert!(retrieved.is_some());
        assert_eq!(retrieved.unwrap().rule_id, "test-rule");
    }

    #[tokio::test]
    async fn test_duplicate_rule_error() {
        let manager = RuleManager::new_empty();

        let rule = sample_threshold_rule();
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
                let rule = sample_threshold_rule();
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

        let rule = sample_threshold_rule();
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

        let rule = sample_threshold_rule();
        manager.add_rule(rule).await.unwrap();
        manager.remove_rule("test-rule").await.unwrap();

        assert!(manager.get_rule("test-rule").await.is_none());
    }

    #[tokio::test]
    async fn test_yaml_export_import() {
        let manager = RuleManager::new_empty();

        let rule = sample_threshold_rule();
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

        let invalid_operators = vec!["==", "!="];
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
                ..Default::default()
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
    async fn test_legacy_statistical_operator_migrated() {
        let manager = RuleManager::new_empty();
        let rule = DynamicRuleDef {
            rule_id: "legacy-stat".to_string(),
            name: "Legacy Stat".to_string(),
            evidence_type: "network".to_string(),
            metric_name: "latency_ms".to_string(),
            threshold: 3.0,
            operator: "STATISTICAL:stddev".to_string(),
            conclusion_title: "Legacy".to_string(),
            severity: 7,
            ..Default::default()
        };
        manager.add_rule(rule).await.unwrap();
        let retrieved = manager.get_rule("legacy-stat").await.unwrap();
        assert_eq!(retrieved.rule_kind, RuleKind::Statistical);
        assert_eq!(retrieved.operator, ">");
        assert!(retrieved.statistical_params.is_some());
    }

    #[tokio::test]
    async fn test_legacy_trend_operator_migrated() {
        let manager = RuleManager::new_empty();
        let rule = DynamicRuleDef {
            rule_id: "legacy-trend".to_string(),
            name: "Legacy Trend".to_string(),
            evidence_type: "network".to_string(),
            metric_name: "latency_ms".to_string(),
            threshold: 1.0,
            operator: "TREND:increasing".to_string(),
            conclusion_title: "Legacy".to_string(),
            severity: 7,
            ..Default::default()
        };
        manager.add_rule(rule).await.unwrap();
        let retrieved = manager.get_rule("legacy-trend").await.unwrap();
        assert_eq!(retrieved.rule_kind, RuleKind::Trend);
        assert_eq!(retrieved.operator, ">");
        assert!(retrieved.trend_params.is_some());
    }

    #[tokio::test]
    async fn test_legacy_correlation_operator_rejected() {
        let manager = RuleManager::new_empty();
        let rule = DynamicRuleDef {
            rule_id: "legacy-corr".to_string(),
            name: "Legacy Corr".to_string(),
            evidence_type: "network".to_string(),
            metric_name: "latency_ms".to_string(),
            threshold: 1.0,
            operator: "CORRELATION".to_string(),
            conclusion_title: "Legacy".to_string(),
            severity: 7,
            ..Default::default()
        };
        let result = manager.add_rule(rule).await;
        assert!(matches!(
            result,
            Err(RuleManagerError::LegacyOperatorEncoding(_))
        ));
    }

    #[tokio::test]
    async fn test_default_rules_preserved_after_rebuild() {
        let manager = RuleManager::new();
        let initial_status = manager.status_report().await;
        assert!(initial_status.default_rules_loaded);
        assert!(initial_status.engine_rules > 0);

        let rule = sample_threshold_rule();
        manager.add_rule(rule).await.unwrap();

        let after_add = manager.status_report().await;
        assert_eq!(after_add.total_rules, 1);
        assert_eq!(after_add.engine_rules, initial_status.engine_rules + 1);
        assert_eq!(after_add.builtin_rules, initial_status.engine_rules);

        manager.remove_rule("test-rule").await.unwrap();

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

        let rule = sample_threshold_rule();
        manager.add_rule(rule).await.unwrap();

        // 通过 load_from_file 读取持久化文件
        let new_manager = RuleManager::new_empty();
        new_manager.load_from_file(&path_str).await.unwrap();

        let loaded = new_manager.get_rule("test-rule").await;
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
    operator: "!="
    conclusion_title: Invalid
    severity: 7
    enabled: true
"#;

        let manager = RuleManager::new_empty();
        let result = manager.import_yaml(yaml).await.unwrap();
        assert_eq!(result.added, 1);
        assert_eq!(result.errors.len(), 1);
        assert!(result.errors[0].contains("!="));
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
            ..Default::default()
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

        let rule = sample_threshold_rule();
        manager.add_rule(rule).await.unwrap();

        let yaml = r#"
rules:
  - rule_id: test-rule
    name: Test Rule
    evidence_type: block_io
    metric_name: latency_ms
    threshold: 100.0
    operator: ">"
    conclusion_title: High latency detected
    severity: 7
    enabled: true
"#;

        let result = manager.import_yaml(yaml).await.unwrap();
        assert_eq!(result.added, 0);
        assert_eq!(result.updated, 0);
        assert_eq!(result.errors.len(), 1);
        assert!(result.errors[0].contains("evidence_type/metric_name"));
    }

    #[tokio::test]
    async fn test_clear_all_persists_default_rules_loaded_false() {
        let temp_dir = std::env::temp_dir();
        let path = temp_dir.join(format!("podflow_clear_{}.yaml", uuid::Uuid::new_v4()));
        let path_str = path.to_str().unwrap().to_string();

        let manager = RuleManager::new();
        manager.set_persist_path(path_str.clone()).await;
        manager.clear_all().await.unwrap();

        let yaml = tokio::fs::read_to_string(&path_str).await.unwrap();
        assert!(yaml.contains("default_rules_loaded: false"));

        let new_manager = RuleManager::new_empty();
        new_manager.load_from_file(&path_str).await.unwrap();
        assert!(!new_manager.status_report().await.default_rules_loaded);

        let _ = tokio::fs::remove_file(&path_str).await;
    }

    #[tokio::test]
    async fn test_correlation_rule_yaml_roundtrip_and_persist() {
        use crate::diagnosis::correlation_rule::{ComparisonOperator, CorrelationCondition};

        let temp_dir = std::env::temp_dir();
        let path = temp_dir.join(format!("podflow_corr_{}.yaml", uuid::Uuid::new_v4()));
        let path_str = path.to_str().unwrap().to_string();

        let manager = RuleManager::new_empty();
        manager.set_persist_path(path_str.clone()).await;

        let rule = DynamicRuleDef {
            rule_id: "corr-yaml".to_string(),
            name: "Correlation YAML".to_string(),
            evidence_type: "network".to_string(),
            metric_name: String::new(),
            threshold: 0.0,
            operator: ">".to_string(),
            conclusion_title: "Network issue".to_string(),
            severity: 8,
            enabled: true,
            rule_kind: RuleKind::Correlation,
            correlation_params: Some(CorrelationRuleParams {
                conditions: CorrelationCondition::All {
                    conditions: vec![
                        CorrelationCondition::MetricThreshold {
                            metric_name: "latency_ms".to_string(),
                            threshold: 100.0,
                            operator: ComparisonOperator::GreaterThan,
                        },
                        CorrelationCondition::MetricThreshold {
                            metric_name: "packet_loss_rate".to_string(),
                            threshold: 0.01,
                            operator: ComparisonOperator::GreaterThan,
                        },
                    ],
                },
                related_types: vec!["network".to_string()],
                time_window_ms: 60000,
            }),
            ..Default::default()
        };
        manager.add_rule(rule).await.unwrap();

        // 触发持久化
        manager.persist_rules().await;

        let yaml = tokio::fs::read_to_string(&path_str).await.unwrap();
        assert!(yaml.contains("corr-yaml"));
        assert!(yaml.contains("all"));

        let new_manager = RuleManager::new_empty();
        new_manager.load_from_file(&path_str).await.unwrap();
        let loaded = new_manager.get_rule("corr-yaml").await.unwrap();
        assert_eq!(loaded.rule_kind, RuleKind::Correlation);
        assert!(loaded.correlation_params.is_some());
        let params = loaded.correlation_params.unwrap();
        assert_eq!(params.time_window_ms, 60000);
        match params.conditions {
            CorrelationCondition::All { conditions } => assert_eq!(conditions.len(), 2),
            _ => panic!("expected All"),
        }

        let _ = tokio::fs::remove_file(&path_str).await;
    }

    #[tokio::test]
    async fn test_reload_defaults_clears_dynamic_rules_and_engine_matches_builtin() {
        let manager = RuleManager::new();
        let builtin_count = manager.status_report().await.engine_rules;
        assert!(
            builtin_count > 0,
            "default rules should be loaded initially"
        );

        // 添加动态规则
        let rule = DynamicRuleDef {
            rule_id: "dynamic-to-be-removed".to_string(),
            name: "Dynamic Rule".to_string(),
            evidence_type: "network".to_string(),
            metric_name: "latency_ms".to_string(),
            threshold: 100.0,
            operator: ">".to_string(),
            conclusion_title: "Dynamic".to_string(),
            severity: 5,
            enabled: true,
            ..Default::default()
        };
        manager.add_rule(rule).await.unwrap();

        let after_add = manager.status_report().await;
        assert_eq!(after_add.total_rules, 1);
        assert_eq!(after_add.engine_rules, builtin_count + 1);

        // 重载默认规则：动态规则应被清空，引擎规则数回到内置数量
        manager.reload_defaults().await.unwrap();

        let status = manager.status_report().await;
        assert_eq!(status.total_rules, 0);
        assert_eq!(status.engine_rules, builtin_count);
        assert!(status.default_rules_loaded);

        // 原动态规则不再触发诊断
        let engine = manager.get_engine();
        use crate::types::evidence::{Attribution, CollectionMeta, Evidence, Scope, TimeWindow};
        use std::collections::HashMap;
        let mut metrics = HashMap::new();
        metrics.insert("latency_ms".to_string(), 200.0);
        let evidence = Evidence {
            schema_version: "evidence.v0.2".to_string(),
            task_id: "reload-test".to_string(),
            evidence_id: "ev-1".to_string(),
            evidence_type: "network".to_string(),
            collection: CollectionMeta {
                collection_id: "c1".to_string(),
                collection_status: "completed".to_string(),
                probe_id: "test".to_string(),
                errors: vec![],
            },
            time_window: TimeWindow {
                start_time_ms: 0,
                end_time_ms: 1000,
                collection_interval_ms: None,
            },
            scope: Scope {
                scope_key: "scope-1".to_string(),
                ..Default::default()
            },
            selection: None,
            metric_summary: metrics,
            events_topology: vec![],
            top_calls: None,
            attribution: Attribution::default(),
        };
        let result = engine
            .read()
            .await
            .diagnose(std::slice::from_ref(&evidence));
        assert!(
            !result.conclusions.iter().any(|c| c.title == "Dynamic"),
            "dynamic rule should not trigger after reload_defaults"
        );
    }

    #[tokio::test]
    async fn test_validation_rejects_zero_window_secs() {
        let manager = RuleManager::new_empty();
        let rule = DynamicRuleDef {
            rule_id: "stat-zero".to_string(),
            name: "Stat zero".to_string(),
            evidence_type: "network".to_string(),
            metric_name: "latency_ms".to_string(),
            threshold: 3.0,
            operator: ">".to_string(),
            conclusion_title: "Zero".to_string(),
            severity: 7,
            rule_kind: RuleKind::Statistical,
            statistical_params: Some(StatisticalRuleParams {
                anomaly_type: AnomalyType::SuddenSpike,
                window_secs: 0,
            }),
            ..Default::default()
        };
        let result = manager.add_rule(rule).await;
        assert!(matches!(result, Err(RuleManagerError::ValidationError(_))));
    }

    #[tokio::test]
    async fn test_validation_rejects_empty_correlation_conditions() {
        let manager = RuleManager::new_empty();
        let rule = DynamicRuleDef {
            rule_id: "corr-empty".to_string(),
            name: "Corr empty".to_string(),
            evidence_type: "network".to_string(),
            metric_name: String::new(),
            threshold: 0.0,
            operator: ">".to_string(),
            conclusion_title: "Empty".to_string(),
            severity: 7,
            rule_kind: RuleKind::Correlation,
            correlation_params: Some(CorrelationRuleParams {
                conditions: CorrelationCondition::All { conditions: vec![] },
                related_types: vec![],
                time_window_ms: 60000,
            }),
            ..Default::default()
        };
        let result = manager.add_rule(rule).await;
        assert!(matches!(result, Err(RuleManagerError::ValidationError(_))));
    }

    #[tokio::test]
    async fn test_validation_rejects_negative_time_window_ms() {
        let manager = RuleManager::new_empty();
        let rule = DynamicRuleDef {
            rule_id: "corr-neg".to_string(),
            name: "Corr neg".to_string(),
            evidence_type: "network".to_string(),
            metric_name: String::new(),
            threshold: 0.0,
            operator: ">".to_string(),
            conclusion_title: "Neg".to_string(),
            severity: 7,
            rule_kind: RuleKind::Correlation,
            correlation_params: Some(CorrelationRuleParams {
                conditions: CorrelationCondition::All {
                    conditions: vec![CorrelationCondition::MetricThreshold {
                        metric_name: "x".to_string(),
                        threshold: 1.0,
                        operator:
                            crate::diagnosis::correlation_rule::ComparisonOperator::GreaterThan,
                    }],
                },
                related_types: vec![],
                time_window_ms: -1,
            }),
            ..Default::default()
        };
        let result = manager.add_rule(rule).await;
        assert!(matches!(result, Err(RuleManagerError::ValidationError(_))));
    }

    #[tokio::test]
    async fn test_update_rejects_operator_for_non_threshold_rule() {
        let manager = RuleManager::new_empty();
        let rule = DynamicRuleDef {
            rule_id: "stat-op".to_string(),
            name: "Stat op".to_string(),
            evidence_type: "network".to_string(),
            metric_name: "latency_ms".to_string(),
            threshold: 3.0,
            operator: ">".to_string(),
            conclusion_title: "Stat".to_string(),
            severity: 7,
            rule_kind: RuleKind::Statistical,
            statistical_params: Some(StatisticalRuleParams {
                anomaly_type: AnomalyType::SuddenSpike,
                window_secs: 60,
            }),
            ..Default::default()
        };
        manager.add_rule(rule).await.unwrap();

        let result = manager
            .update_rule(
                "stat-op",
                RuleUpdates {
                    operator: Some("<".to_string()),
                    ..Default::default()
                },
            )
            .await;
        assert!(matches!(result, Err(RuleManagerError::ValidationError(_))));
    }

    #[tokio::test]
    async fn test_update_validates_on_candidate_and_preserves_original() {
        let temp_dir = std::env::temp_dir();
        let path = temp_dir.join(format!(
            "podflow_update_validate_{}.yaml",
            uuid::Uuid::new_v4()
        ));
        let path_str = path.to_str().unwrap().to_string();

        let manager = RuleManager::new_empty();
        manager.set_persist_path(path_str.clone()).await;

        let rule = DynamicRuleDef {
            rule_id: "stat-update".to_string(),
            name: "Stat update".to_string(),
            evidence_type: "network".to_string(),
            metric_name: "latency_ms".to_string(),
            threshold: 3.0,
            operator: ">".to_string(),
            conclusion_title: "Stat".to_string(),
            severity: 7,
            rule_kind: RuleKind::Statistical,
            statistical_params: Some(StatisticalRuleParams {
                anomaly_type: AnomalyType::SuddenSpike,
                window_secs: 60,
            }),
            ..Default::default()
        };
        manager.add_rule(rule).await.unwrap();

        // 尝试写入非法的 window_secs=0，应当失败
        let result = manager
            .update_rule(
                "stat-update",
                RuleUpdates {
                    statistical_params: Some(StatisticalRuleParams {
                        anomaly_type: AnomalyType::SuddenSpike,
                        window_secs: 0,
                    }),
                    ..Default::default()
                },
            )
            .await;
        assert!(matches!(result, Err(RuleManagerError::ValidationError(_))));

        // map 中规则保持原值
        let rule = manager.get_rule("stat-update").await.unwrap();
        assert_eq!(rule.statistical_params.unwrap().window_secs, 60);

        // 持久化文件不应包含非法值
        manager.persist_rules().await;
        let yaml = tokio::fs::read_to_string(&path_str).await.unwrap();
        assert!(!yaml.contains("window_secs: 0"));

        let _ = tokio::fs::remove_file(&path_str).await;
    }

    #[tokio::test]
    async fn test_update_allows_same_immutable_field_value() {
        let manager = RuleManager::new_empty();
        let rule = sample_threshold_rule();
        manager.add_rule(rule).await.unwrap();

        // 原值回传应当放行
        let result = manager
            .update_rule(
                "test-rule",
                RuleUpdates {
                    evidence_type: Some("network".to_string()),
                    metric_name: Some("latency_ms".to_string()),
                    ..Default::default()
                },
            )
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_validation_rejects_nested_empty_correlation() {
        let manager = RuleManager::new_empty();
        let rule = DynamicRuleDef {
            rule_id: "corr-nested-empty".to_string(),
            name: "Corr nested empty".to_string(),
            evidence_type: "network".to_string(),
            metric_name: String::new(),
            threshold: 0.0,
            operator: ">".to_string(),
            conclusion_title: "Empty".to_string(),
            severity: 7,
            rule_kind: RuleKind::Correlation,
            correlation_params: Some(CorrelationRuleParams {
                conditions: CorrelationCondition::All {
                    conditions: vec![CorrelationCondition::Any { conditions: vec![] }],
                },
                related_types: vec![],
                time_window_ms: 60000,
            }),
            ..Default::default()
        };
        let result = manager.add_rule(rule).await;
        assert!(matches!(result, Err(RuleManagerError::ValidationError(_))));
    }

    #[tokio::test]
    async fn test_validation_rejects_empty_metric_name_correlation() {
        let manager = RuleManager::new_empty();
        let rule = DynamicRuleDef {
            rule_id: "corr-empty-metric".to_string(),
            name: "Corr empty metric".to_string(),
            evidence_type: "network".to_string(),
            metric_name: String::new(),
            threshold: 0.0,
            operator: ">".to_string(),
            conclusion_title: "Empty metric".to_string(),
            severity: 7,
            rule_kind: RuleKind::Correlation,
            correlation_params: Some(CorrelationRuleParams {
                conditions: CorrelationCondition::All {
                    conditions: vec![CorrelationCondition::MetricThreshold {
                        metric_name: "".to_string(),
                        threshold: 1.0,
                        operator:
                            crate::diagnosis::correlation_rule::ComparisonOperator::GreaterThan,
                    }],
                },
                related_types: vec![],
                time_window_ms: 60000,
            }),
            ..Default::default()
        };
        let result = manager.add_rule(rule).await;
        assert!(matches!(result, Err(RuleManagerError::ValidationError(_))));
    }

    #[tokio::test]
    async fn test_status_report_serializes_without_persist_path() {
        let manager = RuleManager::new_empty();
        manager
            .set_persist_path("/var/lib/podflow/rules.yaml".to_string())
            .await;

        let status = manager.status_report().await;
        assert!(status.persist_path.is_some());

        let json = serde_json::to_value(&status).unwrap();
        assert!(
            json.get("persist_path").is_none(),
            "persist_path should not appear in serialized status"
        );
        assert!(json.get("total_rules").is_some());
    }
}
