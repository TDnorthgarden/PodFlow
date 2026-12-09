//! 告警规则引擎
//!
//! 基于诊断结果评估告警规则，生成告警实例

use crate::types::alert::*;
use crate::types::diagnosis::{DiagnosisResult, DiagnosisStatus};
use crate::types::error::Result;
use crate::types::evidence::Evidence;
use crate::utils::error_handling::{read_rwlock, write_rwlock};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use tracing::{debug, info, warn};
use uuid::Uuid;

/// 判断 scope 是否为空（节点级 / 无 pod/cgroup 维度）。
///
/// 当所有证据的 `scope.pod.uid` 与 `scope.cgroup_id` 均为 None 时，
/// 认为没有可用于精确去重的容器维度，需要避免塌缩到同一个 dedup_key。
fn is_empty_scope(evidences: &[Evidence]) -> bool {
    if evidences.is_empty() {
        return false;
    }
    evidences.iter().all(|e| {
        let pod_uid_empty = e.scope.pod.as_ref().and_then(|p| p.uid.as_ref()).is_none();
        let cgroup_empty = e.scope.cgroup_id.as_ref().is_none();
        pod_uid_empty && cgroup_empty
    })
}

/// 解析诊断结果与证据中的 scope 维度，用于生成稳定的去重键。
///
/// 优先顺序：
/// 1. `diagnosis.evidence_refs` 中 `role == "primary"` 的 `scope_key`；
/// 2. `evidences` 中第一条非空 `scope.scope_key`；
/// 3. 如果 scope 维度为空（pod_uid/cgroup_id 全 None），回退到 `diagnosis.task_id`
///    并记录 warn，返回 None 表示不进行抑制（节点级语义）。
/// 4. 否则回退到 `diagnosis.task_id` 并返回 Some。
fn resolve_scope_key(diagnosis: &DiagnosisResult, evidences: &[Evidence]) -> Option<String> {
    // 1. 空 scope：节点级诊断，不抑制
    if is_empty_scope(evidences) {
        warn!(
            "Empty scope for diagnosis {}, falling back to task_id without suppression",
            diagnosis.task_id
        );
        return None;
    }

    // 2. 优先使用 primary 证据的 scope_key
    if let Some(primary_key) = diagnosis
        .evidence_refs
        .iter()
        .find(|e| e.role.as_deref() == Some("primary"))
        .and_then(|e| e.scope_key.as_ref())
        .filter(|s| !s.is_empty())
    {
        return Some(primary_key.clone());
    }

    // 3. 否则取 evidences 中第一条非空 scope_key
    if let Some(scope_key) = evidences
        .iter()
        .map(|e| &e.scope.scope_key)
        .find(|s| !s.is_empty())
    {
        return Some(scope_key.clone());
    }

    // 4. 回退到 task_id
    warn!(
        "No primary scope_key found for diagnosis {}, falling back to task_id for dedup",
        diagnosis.task_id
    );
    Some(diagnosis.task_id.clone())
}

/// 告警规则引擎
pub struct AlertRuleEngine {
    /// 规则配置
    rules: Vec<AlertRule>,
    /// 是否显式配置了规则（用于区分默认空状态与显式空规则文件）
    configured: bool,
    /// 活跃告警缓存（用于去重和抑制）
    active_alerts: Arc<RwLock<HashMap<String, AlertInstance>>>,
    /// 告警历史（用于恢复检测）
    alert_history: Arc<RwLock<Vec<AlertInstance>>>,
    /// 最大历史记录数
    max_history_size: usize,
}

impl AlertRuleEngine {
    /// 创建新的规则引擎
    pub fn new(rules: Vec<AlertRule>) -> Self {
        Self {
            rules,
            configured: false,
            active_alerts: Arc::new(RwLock::new(HashMap::new())),
            alert_history: Arc::new(RwLock::new(Vec::new())),
            max_history_size: 1000,
        }
    }

    /// 创建带显式配置标志的规则引擎
    pub fn new_with_configured(rules: Vec<AlertRule>, configured: bool) -> Self {
        Self {
            rules,
            configured,
            active_alerts: Arc::new(RwLock::new(HashMap::new())),
            alert_history: Arc::new(RwLock::new(Vec::new())),
            max_history_size: 1000,
        }
    }

    /// 从配置创建引擎
    pub fn from_config(config: AlertRuleConfig) -> Self {
        Self::new(config.rules)
    }

    /// 从配置创建引擎，并保留是否显式配置的标志
    pub fn from_config_with_configured(config: AlertRuleConfig, configured: bool) -> Self {
        Self::new_with_configured(config.rules, configured)
    }

    /// 返回规则引擎是否配置了可评估的规则。
    ///
    /// 规则非空，或者构造时显式标记为已配置（如空规则文件），均视为已配置。
    pub fn rules_configured(&self) -> bool {
        self.configured || !self.rules.is_empty()
    }

    /// 更新规则（热更新支持）
    pub fn update_rules(&mut self, rules: Vec<AlertRule>) {
        self.rules = rules;
        info!("Alert rules updated: {} rules", self.rules.len());
    }

    /// 更新规则并同步更新 configured 标志。
    ///
    /// 用于 SIGHUP 热重载，避免显式空规则文件热更后 `configured` 被丢弃。
    pub fn update_rules_with_configured(&mut self, rules: Vec<AlertRule>, configured: bool) {
        self.rules = rules;
        self.configured = configured;
        info!(
            "Alert rules updated: {} rules, configured={}",
            self.rules.len(),
            self.configured
        );
    }

    /// 评估诊断结果，生成告警
    pub fn evaluate(
        &self,
        diagnosis: &DiagnosisResult,
        evidences: &[Evidence],
    ) -> Result<Vec<AlertEvaluationResult>> {
        let mut results = Vec::new();

        // 获取启用的规则
        let enabled_rules: Vec<&AlertRule> = self.rules.iter().filter(|r| r.enabled).collect();

        debug!(
            "Evaluating diagnosis {} against {} rules",
            diagnosis.task_id,
            enabled_rules.len()
        );

        for rule in enabled_rules {
            match self.evaluate_rule(rule, diagnosis, evidences)? {
                AlertEvaluationResult::Firing(alert) => {
                    info!(
                        "Alert firing: {} for task {}",
                        alert.alert_id, diagnosis.task_id
                    );
                    results.push(AlertEvaluationResult::Firing(alert));
                }
                AlertEvaluationResult::Suppressed(key) => {
                    debug!("Alert suppressed: {} for task {}", key, diagnosis.task_id);
                    results.push(AlertEvaluationResult::Suppressed(key));
                }
                AlertEvaluationResult::Error(e) => {
                    warn!("Alert evaluation error: {}", e);
                    results.push(AlertEvaluationResult::Error(e));
                }
                AlertEvaluationResult::NotFiring => {
                    // 不触发，不添加到结果
                }
            }
        }

        Ok(results)
    }

    /// 评估单个规则
    fn evaluate_rule(
        &self,
        rule: &AlertRule,
        diagnosis: &DiagnosisResult,
        evidences: &[Evidence],
    ) -> Result<AlertEvaluationResult> {
        // 检查条件是否满足
        let condition_met = self.evaluate_condition(&rule.condition, diagnosis, evidences);

        if !condition_met {
            return Ok(AlertEvaluationResult::NotFiring);
        }

        // 生成基于 scope 的去重键
        let scope_key = resolve_scope_key(diagnosis, evidences);
        let (dedup_key, suppressible) = match scope_key {
            Some(ref key) => (
                AlertInstance::generate_scoped_dedup_key(&rule.rule_id, key),
                true,
            ),
            None => (
                AlertInstance::generate_scoped_dedup_key(&rule.rule_id, &diagnosis.task_id),
                false,
            ),
        };

        // 检查是否已有活跃告警（抑制）。空 scope 不抑制。
        if suppressible {
            let active = read_rwlock(self.active_alerts.read(), "Failed to read active alerts")?;
            if let Some(existing) = active.get(&dedup_key) {
                if existing.is_in_suppress_window(rule.suppress_window_secs) {
                    return Ok(AlertEvaluationResult::Suppressed(dedup_key));
                }
            }
        }

        // 生成告警实例
        let alert = self.create_alert_instance(rule, diagnosis, evidences, &dedup_key);

        // 添加到活跃告警缓存（仅在有明确 scope 时抑制）
        if suppressible {
            let mut active =
                write_rwlock(self.active_alerts.write(), "Failed to write active alerts")?;
            active.insert(dedup_key.clone(), alert.clone());
        }

        // 添加到历史
        self.add_to_history(alert.clone())?;

        Ok(AlertEvaluationResult::Firing(alert))
    }

    /// 评估条件
    fn evaluate_condition(
        &self,
        condition: &AlertCondition,
        diagnosis: &DiagnosisResult,
        evidences: &[Evidence],
    ) -> bool {
        match condition {
            AlertCondition::ConclusionMatch {
                conclusion_pattern,
                min_confidence,
            } => self.evaluate_conclusion_match(diagnosis, conclusion_pattern, *min_confidence),
            AlertCondition::MetricThreshold {
                evidence_type,
                metric_name,
                operator,
                threshold,
                duration_secs: _,
            } => self.evaluate_metric_threshold(
                evidences,
                evidence_type,
                metric_name,
                *operator,
                *threshold,
            ),
            AlertCondition::DiagnosisStatus {
                status,
                min_evidence_count,
            } => self.evaluate_diagnosis_status(diagnosis, status, *min_evidence_count),
            AlertCondition::And { conditions } => conditions
                .iter()
                .all(|c| self.evaluate_condition(c, diagnosis, evidences)),
            AlertCondition::Or { conditions } => conditions
                .iter()
                .any(|c| self.evaluate_condition(c, diagnosis, evidences)),
        }
    }

    /// 评估结论匹配
    fn evaluate_conclusion_match(
        &self,
        diagnosis: &DiagnosisResult,
        pattern: &str,
        min_confidence: f64,
    ) -> bool {
        // 简单的通配符匹配
        let pattern_lower = pattern.to_lowercase();

        diagnosis.conclusions.iter().any(|c| {
            let matches_pattern = if pattern.contains('*') {
                // 通配符匹配
                let parts: Vec<&str> = pattern.split('*').collect();
                let title_lower = c.title.to_lowercase();
                if parts.len() == 2 {
                    // 处理前缀和后缀通配符
                    let prefix = parts[0].to_lowercase();
                    let suffix = parts[1].to_lowercase();
                    title_lower.starts_with(&prefix) && title_lower.ends_with(&suffix)
                } else {
                    title_lower.contains(&pattern_lower.replace('*', ""))
                }
            } else {
                c.title.to_lowercase().contains(&pattern_lower)
            };

            let confidence_ok = c.confidence >= min_confidence;

            matches_pattern && confidence_ok
        })
    }

    /// 评估指标阈值
    fn evaluate_metric_threshold(
        &self,
        evidences: &[Evidence],
        evidence_type: &str,
        metric_name: &str,
        operator: ThresholdOperator,
        threshold: f64,
    ) -> bool {
        evidences.iter().any(|e| {
            if e.evidence_type != evidence_type {
                return false;
            }

            e.metric_summary
                .get(metric_name)
                .is_some_and(|value| operator.evaluate(*value, threshold))
        })
    }

    /// 评估诊断状态
    fn evaluate_diagnosis_status(
        &self,
        diagnosis: &DiagnosisResult,
        status: &str,
        _min_evidence_count: usize,
    ) -> bool {
        let status_matches = match status.to_lowercase().as_str() {
            "done" => matches!(diagnosis.status, DiagnosisStatus::Done),
            "failed" => matches!(diagnosis.status, DiagnosisStatus::Failed),
            "partial" => matches!(diagnosis.status, DiagnosisStatus::Partial),
            "running" => matches!(diagnosis.status, DiagnosisStatus::Running),
            _ => false,
        };

        status_matches && diagnosis.evidence_refs.len() >= _min_evidence_count
    }

    /// 创建告警实例
    fn create_alert_instance(
        &self,
        rule: &AlertRule,
        diagnosis: &DiagnosisResult,
        evidences: &[Evidence],
        dedup_key: &str,
    ) -> AlertInstance {
        let now = chrono::Utc::now().timestamp();
        let alert_id = format!(
            "alert-{}-{}-{}-{}",
            Uuid::new_v4(),
            &rule.rule_id,
            &diagnosis.task_id,
            now
        );

        // 生成告警标题和描述
        let title = self.generate_alert_title(rule, diagnosis);
        let description = self.generate_alert_description(rule, diagnosis, evidences);
        let root_cause = self.generate_root_cause(diagnosis);
        let suggestion = self.generate_suggestion(rule, diagnosis);

        // 提取 pod 信息（从第一个结论的 references 中）
        let _pod_info = diagnosis
            .traceability
            .references
            .first()
            .and_then(|r| r.reasoning_summary.as_ref())
            .cloned()
            .unwrap_or_else(|| "unknown".to_string());

        // 收集关联证据
        let evidence_refs: Vec<String> = diagnosis
            .evidence_refs
            .iter()
            .map(|e| e.evidence_id.clone())
            .collect();

        // 合并标签
        let mut labels = rule.labels.clone();
        labels.insert("rule_id".to_string(), rule.rule_id.clone());
        labels.insert("task_id".to_string(), diagnosis.task_id.clone());
        labels.insert("severity".to_string(), rule.severity.to_string());

        AlertInstance {
            alert_id,
            rule_id: rule.rule_id.clone(),
            task_id: diagnosis.task_id.clone(),
            severity: rule.severity,
            status: AlertStatus::Firing,
            title,
            description,
            root_cause,
            suggestion,
            triggered_at: now,
            resolved_at: None,
            acknowledged_at: None,
            labels,
            evidence_refs,
            dedup_key: dedup_key.to_string(),
            channels: rule.channels.clone(),
        }
    }

    /// 生成告警标题
    fn generate_alert_title(&self, rule: &AlertRule, diagnosis: &DiagnosisResult) -> String {
        // 如果有主要结论，使用结论信息
        if let Some(top_conclusion) = diagnosis.conclusions.first() {
            format!(
                "[{}] {}: {}",
                rule.severity.to_string().to_uppercase(),
                rule.name,
                &top_conclusion.title[..top_conclusion.title.len().min(50)]
            )
        } else {
            format!(
                "[{}] {}",
                rule.severity.to_string().to_uppercase(),
                rule.name
            )
        }
    }

    /// 生成告警描述
    fn generate_alert_description(
        &self,
        rule: &AlertRule,
        diagnosis: &DiagnosisResult,
        _evidences: &[Evidence],
    ) -> String {
        let mut desc = rule.description.clone();
        desc.push_str("\n\n诊断详情:\n");
        desc.push_str(&format!("- 任务ID: {}\n", diagnosis.task_id));
        let pod_info = diagnosis
            .traceability
            .references
            .first()
            .and_then(|r| r.reasoning_summary.as_ref())
            .cloned()
            .unwrap_or_else(|| "unknown".to_string());
        desc.push_str(&format!("- 目标Pod: {}\n", pod_info));
        desc.push_str(&format!("- 证据数量: {}\n", diagnosis.evidence_refs.len()));

        if !diagnosis.conclusions.is_empty() {
            desc.push_str("\n诊断结论:\n");
            for (i, c) in diagnosis.conclusions.iter().enumerate() {
                desc.push_str(&format!(
                    "{}. {} (置信度: {:.0}%)\n",
                    i + 1,
                    c.title,
                    c.confidence * 100.0
                ));
            }
        }

        desc
    }

    /// 生成根因分析
    fn generate_root_cause(&self, diagnosis: &DiagnosisResult) -> String {
        diagnosis
            .conclusions
            .first()
            .map(|c| c.title.clone())
            .unwrap_or_else(|| "根因分析进行中".to_string())
    }

    /// 生成处理建议
    fn generate_suggestion(&self, rule: &AlertRule, _diagnosis: &DiagnosisResult) -> String {
        // 优先使用规则注释中的建议
        if let Some(playbook) = rule.annotations.get("playbook") {
            return format!("参考处理手册: {}", playbook);
        }
        if let Some(runbook) = rule.annotations.get("runbook") {
            return format!("参考运维手册: {}", runbook);
        }

        // 默认建议
        match rule.severity {
            AlertSeverity::Critical => "立即处理：检查资源使用情况，可能需要扩容或重启服务",
            AlertSeverity::High => "尽快处理：分析趋势，准备应对措施",
            AlertSeverity::Medium => "计划处理：持续观察，排查潜在问题",
            AlertSeverity::Low => "观察处理：记录异常，分析模式",
            AlertSeverity::Info => "仅记录：无需处理",
        }
        .to_string()
    }

    /// 添加到历史
    fn add_to_history(&self, alert: AlertInstance) -> Result<()> {
        let mut history =
            write_rwlock(self.alert_history.write(), "Failed to write alert history")?;
        history.push(alert);

        // 限制历史大小
        if history.len() > self.max_history_size {
            history.remove(0);
        }

        Ok(())
    }

    /// 获取活跃告警
    pub fn get_active_alerts(&self) -> Result<Vec<AlertInstance>> {
        let active = read_rwlock(self.active_alerts.read(), "Failed to read active alerts")?;
        Ok(active.values().cloned().collect())
    }

    /// 获取告警历史
    pub fn get_alert_history(&self) -> Result<Vec<AlertInstance>> {
        let history = read_rwlock(self.alert_history.read(), "Failed to read alert history")?;
        Ok(history.clone())
    }

    /// 解决告警
    pub fn resolve_alert(&self, dedup_key: &str) -> Result<bool> {
        let mut active = write_rwlock(self.active_alerts.write(), "Failed to write active alerts")?;
        if let Some(alert) = active.get_mut(dedup_key) {
            alert.resolve();
            info!("Alert resolved: {}", dedup_key);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// 确认告警
    pub fn acknowledge_alert(&self, dedup_key: &str) -> Result<bool> {
        let mut active = write_rwlock(self.active_alerts.write(), "Failed to write active alerts")?;
        if let Some(alert) = active.get_mut(dedup_key) {
            alert.acknowledge();
            info!("Alert acknowledged: {}", dedup_key);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// 释放指定 dedup_key 的抑制窗口。
    ///
    /// 当所有推送渠道都失败时调用，避免全渠道失败仍占用抑制窗口导致告警丢失。
    pub fn release_suppression(&self, dedup_key: &str) -> Result<bool> {
        let mut active = write_rwlock(self.active_alerts.write(), "Failed to write active alerts")?;
        if active.remove(dedup_key).is_some() {
            info!("Released suppression for {}", dedup_key);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// 清理过期告警
    pub fn cleanup_expired_alerts(&self, max_age_secs: u64) -> Result<usize> {
        let now = chrono::Utc::now().timestamp();
        let mut active = write_rwlock(self.active_alerts.write(), "Failed to write active alerts")?;
        let initial_count = active.len();

        active.retain(|_, alert| {
            let age = now - alert.triggered_at;
            age < max_age_secs as i64
        });

        let removed = initial_count - active.len();
        if removed > 0 {
            info!("Cleaned up {} expired alerts", removed);
        }
        Ok(removed)
    }
}

/// 解析诊断结果与证据中的 scope 维度，用于生成稳定的去重键。
pub fn default_alert_rules() -> AlertRuleConfig {
    let mut config = AlertRuleConfig::new();

    // CPU 资源争抢告警
    config.add_rule(
        AlertRule::new(
            "cpu-contention-p0",
            "CPU资源争抢严重",
            AlertCondition::ConclusionMatch {
                conclusion_pattern: "CPU*".to_string(),
                min_confidence: 0.8,
            },
            AlertSeverity::Critical,
        )
        .with_label("category", "resource")
        .with_label("team", "platform")
        .with_annotation(
            "runbook",
            "https://wiki.example.com/runbooks/cpu-contention",
        )
        .with_annotation(
            "playbook",
            "https://wiki.example.com/playbooks/cpu-throttling",
        ),
    );

    // 内存泄漏告警
    config.add_rule(
        AlertRule::new(
            "memory-leak-p1",
            "内存泄漏检测",
            AlertCondition::MetricThreshold {
                evidence_type: "memory".to_string(),
                metric_name: "growth_rate".to_string(),
                operator: ThresholdOperator::GreaterThan,
                threshold: 10.0,
                duration_secs: 300,
            },
            AlertSeverity::High,
        )
        .with_label("category", "memory")
        .with_annotation("runbook", "https://wiki.example.com/runbooks/memory-leak"),
    );

    // 网络延迟告警
    config.add_rule(
        AlertRule::new(
            "network-latency-p2",
            "网络延迟异常",
            AlertCondition::MetricThreshold {
                evidence_type: "network".to_string(),
                metric_name: "latency_p99".to_string(),
                operator: ThresholdOperator::GreaterThan,
                threshold: 100.0,
                duration_secs: 60,
            },
            AlertSeverity::Medium,
        )
        .with_label("category", "network"),
    );

    // I/O 延迟告警
    config.add_rule(
        AlertRule::new(
            "io-latency-p2",
            "I/O延迟过高",
            AlertCondition::MetricThreshold {
                evidence_type: "block_io".to_string(),
                metric_name: "io_latency".to_string(),
                operator: ThresholdOperator::GreaterThan,
                threshold: 50.0,
                duration_secs: 120,
            },
            AlertSeverity::Medium,
        )
        .with_label("category", "storage"),
    );

    config
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::diagnosis::{Conclusion, DiagnosisResult, DiagnosisStatus};

    fn create_test_diagnosis() -> DiagnosisResult {
        DiagnosisResult {
            schema_version: "diagnosis.v0.2".to_string(),
            task_id: "task-123".to_string(),
            status: DiagnosisStatus::Done,
            runtime: None,
            trigger: crate::types::diagnosis::TriggerInfo {
                trigger_type: "manual".to_string(),
                trigger_reason: "test".to_string(),
                trigger_time_ms: 1000,
                matched_condition: None,
                event_type: None,
            },
            evidence_refs: vec![crate::types::diagnosis::EvidenceRef {
                evidence_id: "e1".to_string(),
                evidence_type: Some("cpu".to_string()),
                scope_key: None,
                role: Some("primary".to_string()),
            }],
            conclusions: vec![Conclusion {
                conclusion_id: "c1".to_string(),
                title: "CPU资源争抢严重".to_string(),
                confidence: 0.92,
                evidence_strength: crate::types::diagnosis::EvidenceStrength::High,
                severity: Some(2),
                details: Some(serde_json::json!({
                    "description": "CPU资源争抢严重",
                    "conclusion_type": "manual"
                })),
            }],
            recommendations: vec![],
            traceability: crate::types::diagnosis::Traceability {
                references: vec![],
                engine_version: None,
            },
            ai: None,
        }
    }

    #[test]
    fn test_alert_engine_evaluation() {
        let rules = default_alert_rules();
        let engine = AlertRuleEngine::from_config(rules);

        let diagnosis = create_test_diagnosis();
        let evidences = vec![];

        let results = engine
            .evaluate(&diagnosis, &evidences)
            .expect("Evaluation should succeed");

        // 应该触发 CPU 告警
        assert!(!results.is_empty());
        let firing_count = results
            .iter()
            .filter(|r| matches!(r, AlertEvaluationResult::Firing(_)))
            .count();
        assert!(firing_count >= 1);
    }

    #[test]
    fn test_conclusion_match() {
        let rule = AlertRule::new(
            "test",
            "Test",
            AlertCondition::ConclusionMatch {
                conclusion_pattern: "CPU*".to_string(),
                min_confidence: 0.8,
            },
            AlertSeverity::High,
        );

        let engine = AlertRuleEngine::new(vec![rule]);
        let diagnosis = create_test_diagnosis();
        let evidences = vec![];

        let results = engine
            .evaluate(&diagnosis, &evidences)
            .expect("Evaluation should succeed");

        assert!(results
            .iter()
            .any(|r| matches!(r, AlertEvaluationResult::Firing(_))));
    }

    #[test]
    fn test_case_insensitive_wildcard_match() {
        // 测试跨大小写通配符匹配：MySQL* 应该匹配 mysql-xxx
        let rule = AlertRule::new(
            "mysql-test",
            "MySQL Test",
            AlertCondition::ConclusionMatch {
                conclusion_pattern: "MySQL*".to_string(),
                min_confidence: 0.5,
            },
            AlertSeverity::Medium,
        );

        let engine = AlertRuleEngine::new(vec![rule]);

        // 测试用例1：小写标题应该匹配大写模式
        let diagnosis1 = DiagnosisResult {
            schema_version: "diagnosis.v0.2".to_string(),
            task_id: "task-456".to_string(),
            status: DiagnosisStatus::Done,
            runtime: None,
            trigger: crate::types::diagnosis::TriggerInfo {
                trigger_type: "manual".to_string(),
                trigger_reason: "test".to_string(),
                trigger_time_ms: 2000,
                matched_condition: None,
                event_type: None,
            },
            evidence_refs: vec![],
            conclusions: vec![Conclusion {
                conclusion_id: "c2".to_string(),
                title: "mysql-connection-failed".to_string(), // 小写标题
                confidence: 0.9,
                evidence_strength: crate::types::diagnosis::EvidenceStrength::High,
                severity: Some(2),
                details: Some(serde_json::json!({
                    "description": "MySQL连接失败",
                    "conclusion_type": "manual"
                })),
            }],
            recommendations: vec![],
            traceability: crate::types::diagnosis::Traceability {
                references: vec![],
                engine_version: None,
            },
            ai: None,
        };

        let evidences = vec![];
        let results1 = engine
            .evaluate(&diagnosis1, &evidences)
            .expect("Evaluation should succeed");
        assert!(results1
            .iter()
            .any(|r| matches!(r, AlertEvaluationResult::Firing(_))));

        // 测试用例2：大写标题应该匹配大写模式
        let diagnosis2 = DiagnosisResult {
            schema_version: "diagnosis.v0.2".to_string(),
            task_id: "task-457".to_string(),
            status: DiagnosisStatus::Done,
            runtime: None,
            trigger: crate::types::diagnosis::TriggerInfo {
                trigger_type: "manual".to_string(),
                trigger_reason: "test".to_string(),
                trigger_time_ms: 2000,
                matched_condition: None,
                event_type: None,
            },
            evidence_refs: vec![],
            conclusions: vec![Conclusion {
                conclusion_id: "c2".to_string(),
                title: "MySQL-Connection-Error".to_string(), // 大写标题
                confidence: 0.9,
                evidence_strength: crate::types::diagnosis::EvidenceStrength::High,
                severity: Some(2),
                details: Some(serde_json::json!({
                    "description": "MySQL连接错误",
                    "conclusion_type": "manual"
                })),
            }],
            recommendations: vec![],
            traceability: crate::types::diagnosis::Traceability {
                references: vec![],
                engine_version: None,
            },
            ai: None,
        };

        let results2 = engine
            .evaluate(&diagnosis2, &evidences)
            .expect("Evaluation should succeed");
        assert!(results2
            .iter()
            .any(|r| matches!(r, AlertEvaluationResult::Firing(_))));

        // 测试用例3：不匹配的标题不应该触发
        let diagnosis3 = DiagnosisResult {
            schema_version: "diagnosis.v0.2".to_string(),
            task_id: "task-458".to_string(),
            status: DiagnosisStatus::Done,
            runtime: None,
            trigger: crate::types::diagnosis::TriggerInfo {
                trigger_type: "manual".to_string(),
                trigger_reason: "test".to_string(),
                trigger_time_ms: 2000,
                matched_condition: None,
                event_type: None,
            },
            evidence_refs: vec![],
            conclusions: vec![Conclusion {
                conclusion_id: "c2".to_string(),
                title: "postgresql-connection-failed".to_string(), // 不匹配的标题
                confidence: 0.9,
                evidence_strength: crate::types::diagnosis::EvidenceStrength::High,
                severity: Some(2),
                details: Some(serde_json::json!({
                    "description": "PostgreSQL连接失败",
                    "conclusion_type": "manual"
                })),
            }],
            recommendations: vec![],
            traceability: crate::types::diagnosis::Traceability {
                references: vec![],
                engine_version: None,
            },
            ai: None,
        };

        let results3 = engine
            .evaluate(&diagnosis3, &evidences)
            .expect("Evaluation should succeed");
        assert!(results3.is_empty()); // 不应该触发告警
    }

    #[test]
    fn test_wildcard_prefix_suffix_match() {
        // 测试通配符前缀和后缀匹配
        let rule = AlertRule::new(
            "prefix-suffix-test",
            "Prefix Suffix Test",
            AlertCondition::ConclusionMatch {
                conclusion_pattern: "Error*Exception".to_string(),
                min_confidence: 0.6,
            },
            AlertSeverity::Medium,
        );

        let engine = AlertRuleEngine::new(vec![rule]);

        // 测试用例：应该匹配前缀和后缀
        let diagnosis = DiagnosisResult {
            schema_version: "diagnosis.v0.2".to_string(),
            task_id: "task-459".to_string(),
            status: DiagnosisStatus::Done,
            runtime: None,
            trigger: crate::types::diagnosis::TriggerInfo {
                trigger_type: "manual".to_string(),
                trigger_reason: "test".to_string(),
                trigger_time_ms: 2000,
                matched_condition: None,
                event_type: None,
            },
            evidence_refs: vec![],
            conclusions: vec![Conclusion {
                conclusion_id: "c2".to_string(),
                title: "Error-Connection-Exception".to_string(), // 匹配前缀和后缀
                confidence: 0.9,
                evidence_strength: crate::types::diagnosis::EvidenceStrength::High,
                severity: Some(2),
                details: Some(serde_json::json!({
                    "description": "连接异常",
                    "conclusion_type": "manual"
                })),
            }],
            recommendations: vec![],
            traceability: crate::types::diagnosis::Traceability {
                references: vec![],
                engine_version: None,
            },
            ai: None,
        };

        let evidences = vec![];
        let results = engine
            .evaluate(&diagnosis, &evidences)
            .expect("Evaluation should succeed");
        assert!(results
            .iter()
            .any(|r| matches!(r, AlertEvaluationResult::Firing(_))));
    }

    fn scope_diagnosis(task_id: &str, scope_key: Option<&str>) -> DiagnosisResult {
        DiagnosisResult {
            schema_version: "diagnosis.v0.2".to_string(),
            task_id: task_id.to_string(),
            status: DiagnosisStatus::Done,
            runtime: None,
            trigger: crate::types::diagnosis::TriggerInfo {
                trigger_type: "manual".to_string(),
                trigger_reason: "test".to_string(),
                trigger_time_ms: 1000,
                matched_condition: None,
                event_type: None,
            },
            evidence_refs: vec![crate::types::diagnosis::EvidenceRef {
                evidence_id: "e1".to_string(),
                evidence_type: Some("cpu".to_string()),
                scope_key: scope_key.map(|s| s.to_string()),
                role: Some("primary".to_string()),
            }],
            conclusions: vec![Conclusion {
                conclusion_id: "c1".to_string(),
                title: "CPU资源争抢严重".to_string(),
                confidence: 0.92,
                evidence_strength: crate::types::diagnosis::EvidenceStrength::High,
                severity: Some(9),
                details: None,
            }],
            recommendations: vec![],
            traceability: crate::types::diagnosis::Traceability {
                references: vec![],
                engine_version: None,
            },
            ai: None,
        }
    }

    #[test]
    fn test_same_scope_suppresses_second_alert() {
        let rule = AlertRule::new(
            "cpu-rule",
            "CPU Alert",
            AlertCondition::ConclusionMatch {
                conclusion_pattern: "CPU*".to_string(),
                min_confidence: 0.8,
            },
            AlertSeverity::Critical,
        )
        .with_channels(vec!["webhook".to_string()]);
        let engine = AlertRuleEngine::new(vec![rule]);

        let diagnosis1 = scope_diagnosis("task-1", Some("scope-a"));
        let diagnosis2 = scope_diagnosis("task-2", Some("scope-a"));

        let r1 = engine.evaluate(&diagnosis1, &[]).unwrap();
        assert!(r1
            .iter()
            .any(|r| matches!(r, AlertEvaluationResult::Firing(_))));

        let r2 = engine.evaluate(&diagnosis2, &[]).unwrap();
        assert!(r2
            .iter()
            .any(|r| matches!(r, AlertEvaluationResult::Suppressed(_))));
    }

    #[test]
    fn test_window_expires_then_firing_again() {
        // 使用 0 秒抑制窗口模拟窗口外再次触发
        let mut zero_rule = AlertRule::new(
            "cpu-rule",
            "CPU Alert",
            AlertCondition::ConclusionMatch {
                conclusion_pattern: "CPU*".to_string(),
                min_confidence: 0.8,
            },
            AlertSeverity::Critical,
        )
        .with_channels(vec!["webhook".to_string()]);
        zero_rule.suppress_window_secs = 0;
        let mut engine = AlertRuleEngine::new(vec![]);
        engine.update_rules(vec![zero_rule]);

        let diagnosis = scope_diagnosis("task-1", Some("scope-a"));
        let r1 = engine.evaluate(&diagnosis, &[]).unwrap();
        assert!(r1
            .iter()
            .any(|r| matches!(r, AlertEvaluationResult::Firing(_))));

        let r2 = engine.evaluate(&diagnosis, &[]).unwrap();
        assert!(r2
            .iter()
            .any(|r| matches!(r, AlertEvaluationResult::Firing(_))));
    }

    #[test]
    fn test_different_scope_no_suppress() {
        let rule = AlertRule::new(
            "cpu-rule",
            "CPU Alert",
            AlertCondition::ConclusionMatch {
                conclusion_pattern: "CPU*".to_string(),
                min_confidence: 0.8,
            },
            AlertSeverity::Critical,
        )
        .with_channels(vec!["webhook".to_string()]);
        let engine = AlertRuleEngine::new(vec![rule]);

        let diagnosis1 = scope_diagnosis("task-1", Some("scope-a"));
        let diagnosis2 = scope_diagnosis("task-2", Some("scope-b"));

        let r1 = engine.evaluate(&diagnosis1, &[]).unwrap();
        assert!(r1
            .iter()
            .any(|r| matches!(r, AlertEvaluationResult::Firing(_))));

        let r2 = engine.evaluate(&diagnosis2, &[]).unwrap();
        assert!(r2
            .iter()
            .any(|r| matches!(r, AlertEvaluationResult::Firing(_))));
    }

    #[test]
    fn test_no_scope_fallback_to_task_id() {
        let rule = AlertRule::new(
            "cpu-rule",
            "CPU Alert",
            AlertCondition::ConclusionMatch {
                conclusion_pattern: "CPU*".to_string(),
                min_confidence: 0.8,
            },
            AlertSeverity::Critical,
        )
        .with_channels(vec!["webhook".to_string()]);
        let engine = AlertRuleEngine::new(vec![rule]);

        let diagnosis1 = scope_diagnosis("task-1", None);
        let diagnosis2 = scope_diagnosis("task-2", None);

        let r1 = engine.evaluate(&diagnosis1, &[]).unwrap();
        assert!(r1
            .iter()
            .any(|r| matches!(r, AlertEvaluationResult::Firing(_))));

        // 无 scope 时回退 task_id，不同 task 不应抑制
        let r2 = engine.evaluate(&diagnosis2, &[]).unwrap();
        assert!(r2
            .iter()
            .any(|r| matches!(r, AlertEvaluationResult::Firing(_))));
    }

    use crate::types::evidence::{Attribution, CollectionMeta, Evidence, Scope, TimeWindow};

    /// 真实形态的空 scope 证据：scope_key 为 sha256("|") 常量，但 pod/cgroup 维度为空。
    fn real_empty_scope_evidence(task_id: &str) -> Evidence {
        Evidence {
            schema_version: "evidence.v0.2".to_string(),
            task_id: task_id.to_string(),
            evidence_id: "e1".to_string(),
            evidence_type: "cpu".to_string(),
            collection: CollectionMeta {
                collection_id: "c1".to_string(),
                collection_status: "done".to_string(),
                probe_id: String::new(),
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
                scope_key: "cbe5cfdf7c2118a9c3d78ef1d684f3afa089201352886449a06a6511cfef74a7"
                    .to_string(),
                network_target: None,
            },
            selection: None,
            metric_summary: std::collections::HashMap::new(),
            events_topology: vec![],
            top_calls: None,
            attribution: Attribution {
                status: "done".to_string(),
                confidence: None,
                source: None,
                mapping_version: None,
            },
        }
    }

    #[test]
    fn test_empty_scope_no_suppression() {
        let rule = AlertRule::new(
            "cpu-rule",
            "CPU Alert",
            AlertCondition::ConclusionMatch {
                conclusion_pattern: "CPU*".to_string(),
                min_confidence: 0.8,
            },
            AlertSeverity::Critical,
        )
        .with_channels(vec!["webhook".to_string()]);
        let engine = AlertRuleEngine::new(vec![rule]);

        // 真实形态的空 scope 证据：pod/cgroup 全 None，但 scope_key 为 sha256("|")
        let diagnosis = scope_diagnosis(
            "task-1",
            Some("cbe5cfdf7c2118a9c3d78ef1d684f3afa089201352886449a06a6511cfef74a7"),
        );
        let evidences = vec![real_empty_scope_evidence("task-1")];

        let r1 = engine.evaluate(&diagnosis, &evidences).unwrap();
        assert!(r1
            .iter()
            .any(|r| matches!(r, AlertEvaluationResult::Firing(_))));

        // 同一 task 的空 scope 诊断不应被抑制
        let r2 = engine.evaluate(&diagnosis, &evidences).unwrap();
        assert!(r2
            .iter()
            .any(|r| matches!(r, AlertEvaluationResult::Firing(_))));
    }

    #[test]
    fn test_release_suppression_allows_refire() {
        let mut rule = AlertRule::new(
            "cpu-rule",
            "CPU Alert",
            AlertCondition::ConclusionMatch {
                conclusion_pattern: "CPU*".to_string(),
                min_confidence: 0.8,
            },
            AlertSeverity::Critical,
        )
        .with_channels(vec!["webhook".to_string()]);
        rule.suppress_window_secs = 3600;
        let engine = AlertRuleEngine::new(vec![rule]);

        let diagnosis = scope_diagnosis("task-1", Some("scope-a"));
        let r1 = engine.evaluate(&diagnosis, &[]).unwrap();
        assert!(r1
            .iter()
            .any(|r| matches!(r, AlertEvaluationResult::Firing(_))));

        let r2 = engine.evaluate(&diagnosis, &[]).unwrap();
        assert!(r2
            .iter()
            .any(|r| matches!(r, AlertEvaluationResult::Suppressed(_))));

        let dedup_key = format!("cpu-rule-{}", "scope-a");
        assert!(engine.release_suppression(&dedup_key).unwrap());

        let r3 = engine.evaluate(&diagnosis, &[]).unwrap();
        assert!(r3
            .iter()
            .any(|r| matches!(r, AlertEvaluationResult::Firing(_))));
    }

    #[test]
    fn test_update_rules_with_configured_preserves_flag() {
        let mut engine = AlertRuleEngine::new_with_configured(vec![], false);
        assert!(!engine.rules_configured());
        engine.update_rules_with_configured(vec![], true);
        assert!(engine.rules_configured());
    }

    #[test]
    fn test_configured_empty_engine_fails_closed() {
        let engine = AlertRuleEngine::new_with_configured(vec![], true);
        assert!(engine.rules_configured());
        let diagnosis = scope_diagnosis("task-1", Some("scope-a"));
        let results = engine.evaluate(&diagnosis, &[]).unwrap();
        assert!(results
            .iter()
            .all(|r| matches!(r, AlertEvaluationResult::NotFiring)));
    }
}
