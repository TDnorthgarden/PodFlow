//! 统计异常型规则 - 基于统计方法检测异常
//!
//! 支持以下异常检测算法：
//! - 突发异常检测（Sudden Spike/Drop）
//! - 方差异常（Variance Increase）
//! - 分布偏移（Distribution Shift）
//! - 离群值检测（3-sigma）

use crate::diagnosis::engine::Rule;
use crate::types::diagnosis::*;
use crate::types::evidence::Evidence;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

/// 异常类型
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum AnomalyType {
    /// 突发异常（突然跃迁）
    SuddenSpike,
    /// 骤降异常（突然下降）
    SuddenDrop,
    /// 方差异常（不稳定性增加）
    VarianceIncrease,
    /// 分布偏移（基线变化）
    DistributionShift,
    /// 离群值检测（3-sigma）
    OutlierDetection,
}

/// 统计异常型规则
pub struct StatisticalRule {
    pub name: String,
    pub evidence_type: String,
    pub metric_name: String,
    pub anomaly_type: AnomalyType,
    /// 统计窗口大小（秒）
    pub window_secs: u64,
    /// 阈值倍数（如3-sigma中的3.0）
    pub threshold: f64,
    pub conclusion_title: String,
    pub severity: u8,
    /// 每个 scope 的历史数据缓存（用于计算统计量）
    history: Arc<Mutex<HashMap<String, VecDeque<f64>>>>,
    /// scope 访问顺序，用于 LRU 淘汰
    scope_lru: Arc<Mutex<VecDeque<String>>>,
    /// 每个 scope 的最大缓存大小
    max_history_size: usize,
    /// 最大 scope 数量，防止内存无界增长
    pub max_scopes: usize,
}

impl StatisticalRule {
    // This is the public constructor for StatisticalRule; its parameters are the
    // canonical rule fields and boxing/grouping them would break the public API.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        name: &str,
        evidence_type: &str,
        metric_name: &str,
        anomaly_type: AnomalyType,
        window_secs: u64,
        threshold: f64,
        conclusion_title: &str,
        severity: u8,
    ) -> Self {
        // 根据窗口计算最大缓存（假设每秒一个样本）
        let max_history_size = window_secs as usize;

        Self {
            name: name.to_string(),
            evidence_type: evidence_type.to_string(),
            metric_name: metric_name.to_string(),
            anomaly_type,
            window_secs,
            threshold,
            conclusion_title: conclusion_title.to_string(),
            severity,
            history: Arc::new(Mutex::new(HashMap::new())),
            scope_lru: Arc::new(Mutex::new(VecDeque::new())),
            max_history_size,
            max_scopes: 1024,
        }
    }

    /// 添加历史数据点
    pub fn add_history(&self, scope_key: &str, value: f64) {
        let mut history = self.history.lock().unwrap_or_else(|e| e.into_inner());
        let mut lru = self.scope_lru.lock().unwrap_or_else(|e| e.into_inner());

        if !history.contains_key(scope_key) {
            history.insert(
                scope_key.to_string(),
                VecDeque::with_capacity(self.max_history_size),
            );
        }

        // 更新 LRU 顺序
        if let Some(pos) = lru.iter().position(|k| k == scope_key) {
            lru.remove(pos);
        }
        lru.push_back(scope_key.to_string());

        // 淘汰最久未使用的 scope
        while history.len() > self.max_scopes {
            if let Some(oldest) = lru.pop_front() {
                history.remove(&oldest);
            } else {
                break;
            }
        }

        let deque = history.get_mut(scope_key).expect("scope_key just inserted");
        if deque.len() >= self.max_history_size {
            deque.pop_front();
        }
        deque.push_back(value);
    }

    /// 计算历史统计量（均值、标准差）
    fn calculate_statistics(&self, scope_key: &str) -> Option<(f64, f64)> {
        let history = self.history.lock().ok()?;
        let deque = history.get(scope_key)?;
        if deque.len() < 2 {
            return None;
        }

        let mean: f64 = deque.iter().sum::<f64>() / deque.len() as f64;
        let variance: f64 =
            deque.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (deque.len() - 1) as f64;
        let std_dev = variance.sqrt();

        Some((mean, std_dev))
    }

    /// 检测突发异常
    fn detect_sudden_change(&self, current: f64, prev: f64) -> bool {
        if prev.abs() < f64::EPSILON {
            return false;
        }
        let change_ratio = (current - prev).abs() / prev;
        change_ratio > self.threshold
    }

    /// 检测方差异常
    fn detect_variance_anomaly(&self, current: f64, mean: f64, std_dev: f64) -> bool {
        if std_dev < f64::EPSILON {
            return false;
        }
        let z_score = (current - mean).abs() / std_dev;
        z_score > self.threshold
    }

    /// 检测离群值（3-sigma）
    fn detect_outlier(&self, current: f64, mean: f64, std_dev: f64) -> bool {
        if std_dev < f64::EPSILON {
            return false;
        }
        let z_score = (current - mean).abs() / std_dev;
        z_score > self.threshold
    }

    /// 计算置信度
    fn calculate_confidence(&self, current: f64, mean: f64, std_dev: f64) -> f64 {
        if std_dev < f64::EPSILON {
            return 0.5;
        }
        let z_score = (current - mean).abs() / std_dev;
        let confidence = 0.5 + (z_score / self.threshold).min(1.0) * 0.5;
        confidence.min(1.0)
    }
}

impl Rule for StatisticalRule {
    fn name(&self) -> &str {
        &self.name
    }

    fn evaluate(&self, evidence: &Evidence) -> Option<Conclusion> {
        // 只处理匹配的证据类型
        if evidence.evidence_type != self.evidence_type {
            return None;
        }

        // 获取当前指标值
        let current_value = evidence.metric_summary.get(&self.metric_name)?;

        // 按 scope 隔离历史数据
        let scope_key = &evidence.scope.scope_key;
        self.add_history(scope_key, *current_value);

        // 获取本 scope 的历史统计量
        let stats = self.calculate_statistics(scope_key)?;
        let (mean, std_dev) = stats;

        let triggered = match self.anomaly_type {
            AnomalyType::SuddenSpike => {
                // 检测突增
                if let Some(prev_value) = {
                    let history = self.history.lock().ok()?;
                    history.get(scope_key)?.iter().rev().nth(1).copied()
                } {
                    *current_value > mean && self.detect_sudden_change(*current_value, prev_value)
                } else {
                    false
                }
            }
            AnomalyType::SuddenDrop => {
                // 检测突降
                if let Some(prev_value) = {
                    let history = self.history.lock().ok()?;
                    history.get(scope_key)?.iter().rev().nth(1).copied()
                } {
                    *current_value < mean && self.detect_sudden_change(*current_value, prev_value)
                } else {
                    false
                }
            }
            AnomalyType::VarianceIncrease => {
                // 检测方差异常（当前值偏离均值超过阈值倍标准差）
                self.detect_variance_anomaly(*current_value, mean, std_dev)
            }
            AnomalyType::DistributionShift => {
                // 检测分布偏移（需要更复杂算法，简化为3-sigma检测）
                self.detect_outlier(*current_value, mean, std_dev)
            }
            AnomalyType::OutlierDetection => {
                // 离群值检测（3-sigma）
                self.detect_outlier(*current_value, mean, std_dev)
            }
        };

        if triggered {
            let confidence = self.calculate_confidence(*current_value, mean, std_dev);

            Some(Conclusion {
                conclusion_id: format!(
                    "stat-{}-{}-{:?}",
                    self.name,
                    &evidence.evidence_id[..8.min(evidence.evidence_id.len())],
                    self.anomaly_type
                ),
                title: self.conclusion_title.clone(),
                confidence,
                evidence_strength: if confidence > 0.8 {
                    EvidenceStrength::High
                } else if confidence > 0.5 {
                    EvidenceStrength::Medium
                } else {
                    EvidenceStrength::Low
                },
                severity: Some(self.severity),
                details: Some(serde_json::json!({
                    "rule_type": "statistical",
                    "anomaly_type": format!("{:?}", self.anomaly_type),
                    "metric": self.metric_name,
                    "current_value": current_value,
                    "mean": mean,
                    "std_dev": std_dev,
                    "threshold": self.threshold,
                    "window_secs": self.window_secs,
                    "z_score": (current_value - mean).abs() / std_dev,
                })),
            })
        } else {
            None
        }
    }
}

/// 创建默认统计规则集
pub fn create_default_statistical_rules() -> Vec<Box<dyn Rule>> {
    vec![
        Box::new(StatisticalRule::new(
            "network_latency_sudden_spike",
            "network",
            "latency_p99_ms",
            AnomalyType::SuddenSpike,
            60,  // 60秒窗口
            3.0, // 超过基线3倍
            "网络延迟突发性跃迁，可能存在网络拥塞",
            8,
        )),
        Box::new(StatisticalRule::new(
            "io_latency_outlier",
            "block_io",
            "io_latency_ms",
            AnomalyType::OutlierDetection,
            300, // 5分钟窗口
            3.0, // 3-sigma
            "I/O 延迟出现离群值，可能存在存储设备异常",
            7,
        )),
        Box::new(StatisticalRule::new(
            "cpu_usage_variance_high",
            "cgroup_contention",
            "cpu_usage_percent",
            AnomalyType::VarianceIncrease,
            120, // 2分钟窗口
            2.5, // 2.5-sigma
            "CPU使用率波动异常，存在不稳定性",
            6,
        )),
        // softirq 速率突变检测
        Box::new(StatisticalRule::new(
            "net_rx_softirq_rate_spike",
            "softirq_contention",
            "net_rx_softirq_rate",
            AnomalyType::VarianceIncrease,
            60,  // 1分钟窗口
            3.0, // 3-sigma
            "NET_RX 软中断速率出现突发性峰值，可能存在瞬时流量冲击",
            7,
        )),
        Box::new(StatisticalRule::new(
            "softirq_latency_variance_high",
            "softirq_contention",
            "softirq_latency_p99_us",
            AnomalyType::VarianceIncrease,
            60,  // 1分钟窗口
            2.0, // 2-sigma
            "软中断延迟波动异常，报文处理稳定性下降",
            6,
        )),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    use crate::types::evidence::{Attribution, CollectionMeta, Scope, TimeWindow};

    fn create_test_evidence(value: f64, scope_key: &str) -> Evidence {
        let mut metric_summary = HashMap::new();
        metric_summary.insert("latency_p99_ms".to_string(), value);
        let now = chrono::Utc::now().timestamp_millis();

        Evidence {
            schema_version: "evidence.v0.2".to_string(),
            task_id: "task-001".to_string(),
            evidence_id: "test-001".to_string(),
            evidence_type: "network".to_string(),
            collection: CollectionMeta {
                collection_id: "test-collection".to_string(),
                collection_status: "completed".to_string(),
                probe_id: "test".to_string(),
                errors: vec![],
            },
            time_window: TimeWindow {
                start_time_ms: now - 60000,
                end_time_ms: now,
                collection_interval_ms: Some(1000),
            },
            scope: Scope {
                scope_key: scope_key.to_string(),
                ..Default::default()
            },
            selection: None,
            metric_summary,
            events_topology: vec![],
            top_calls: None,
            attribution: Attribution::default(),
        }
    }

    #[test]
    fn test_statistical_rule_outlier_detection() {
        let rule = StatisticalRule::new(
            "test_outlier",
            "network",
            "latency_p99_ms",
            AnomalyType::OutlierDetection,
            10,
            2.0,
            "Test outlier",
            5,
        );

        // 添加正常历史数据（均值~10）
        for i in 0..5 {
            rule.add_history("scope-a", 10.0 + i as f64 * 0.1);
        }

        // 测试异常值
        let evidence = create_test_evidence(50.0, "scope-a"); // 5倍于均值
        let result = rule.evaluate(&evidence);
        assert!(result.is_some());
    }

    #[test]
    fn test_statistical_rule_scope_isolation() {
        let rule = StatisticalRule::new(
            "test_scope_isolation",
            "network",
            "latency_p99_ms",
            AnomalyType::OutlierDetection,
            10,
            2.0,
            "Test scope isolation",
            5,
        );

        // scope A 保持平稳
        for i in 0..5 {
            rule.add_history("scope-a", 10.0 + i as f64 * 0.1);
        }

        // scope B 产生突增
        for _ in 0..5 {
            rule.add_history("scope-b", 100.0);
        }

        // A 的下一个正常值不应被 B 污染
        let a_evidence = create_test_evidence(10.0, "scope-a");
        assert!(
            rule.evaluate(&a_evidence).is_none(),
            "scope A should remain stable"
        );

        // B 的异常值应触发
        let b_evidence = create_test_evidence(200.0, "scope-b");
        assert!(
            rule.evaluate(&b_evidence).is_some(),
            "scope B should trigger outlier"
        );
    }

    #[test]
    fn test_statistical_rule_scope_lru_eviction() {
        let rule = StatisticalRule::new(
            "test_lru",
            "network",
            "latency_p99_ms",
            AnomalyType::OutlierDetection,
            10,
            2.0,
            "Test LRU",
            5,
        );

        // 小上限：最多保留 2 个 scope
        let rule = StatisticalRule {
            max_scopes: 2,
            ..rule
        };

        rule.add_history("a", 1.0);
        rule.add_history("b", 2.0);
        rule.add_history("c", 3.0);

        let history = rule.history.lock().unwrap();
        assert!(
            !history.contains_key("a"),
            "oldest scope a should be evicted"
        );
        assert!(history.contains_key("b"));
        assert!(history.contains_key("c"));
    }

    #[test]
    fn test_statistical_rule_scope_lru_access_keeps_recent() {
        let rule = StatisticalRule::new(
            "test_lru_access",
            "network",
            "latency_p99_ms",
            AnomalyType::OutlierDetection,
            10,
            2.0,
            "Test LRU access",
            5,
        );

        let rule = StatisticalRule {
            max_scopes: 2,
            ..rule
        };

        rule.add_history("a", 1.0);
        rule.add_history("b", 2.0);
        // 访问 a，使其变为最近使用
        rule.add_history("a", 1.1);
        rule.add_history("c", 3.0);

        let history = rule.history.lock().unwrap();
        assert!(
            !history.contains_key("b"),
            "b should be evicted after a is accessed"
        );
        assert!(history.contains_key("a"), "a should be retained");
        assert!(history.contains_key("c"));
    }
}
