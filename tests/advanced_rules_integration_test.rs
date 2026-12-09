//! 高级规则集成测试
//!
//! 离线验证统计、趋势、关联规则的端到端行为，以及规则持久化往返。

use podflow::diagnosis::correlation_rule::CorrelationCondition;
use podflow::diagnosis::rule_manager::{
    CorrelationRuleParams, DynamicRuleDef, RuleManager, StatisticalRuleParams,
};
use podflow::diagnosis::statistical_rule::AnomalyType;
use podflow::types::evidence::{Attribution, CollectionMeta, Evidence, Scope, TimeWindow};
use std::collections::HashMap;
use std::sync::Arc;

fn create_test_evidence(
    evidence_type: &str,
    metric_name: &str,
    value: f64,
    scope_key: &str,
    timestamp_ms: i64,
) -> Evidence {
    let mut metric_summary = HashMap::new();
    metric_summary.insert(metric_name.to_string(), value);

    Evidence {
        schema_version: "evidence.v0.2".to_string(),
        task_id: "advanced-rules-test".to_string(),
        evidence_id: format!("ev-{}-{}-{}", evidence_type, scope_key, timestamp_ms),
        evidence_type: evidence_type.to_string(),
        collection: CollectionMeta {
            collection_id: "col-advanced".to_string(),
            collection_status: "completed".to_string(),
            probe_id: "test".to_string(),
            errors: vec![],
        },
        time_window: TimeWindow {
            start_time_ms: timestamp_ms - 1000,
            end_time_ms: timestamp_ms,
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

fn create_test_evidence_with_metrics(
    evidence_type: &str,
    metrics: &[(&str, f64)],
    scope_key: &str,
    timestamp_ms: i64,
) -> Evidence {
    let mut metric_summary = HashMap::new();
    for (name, value) in metrics {
        metric_summary.insert(name.to_string(), *value);
    }

    Evidence {
        schema_version: "evidence.v0.2".to_string(),
        task_id: "advanced-rules-test".to_string(),
        evidence_id: format!("ev-{}-{}-{}", evidence_type, scope_key, timestamp_ms),
        evidence_type: evidence_type.to_string(),
        collection: CollectionMeta {
            collection_id: "col-advanced".to_string(),
            collection_status: "completed".to_string(),
            probe_id: "test".to_string(),
            errors: vec![],
        },
        time_window: TimeWindow {
            start_time_ms: timestamp_ms - 1000,
            end_time_ms: timestamp_ms,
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

#[tokio::test]
async fn test_statistical_sudden_spike_triggers() {
    let manager = Arc::new(RuleManager::new_empty());

    let rule = DynamicRuleDef {
        rule_id: "spike-rule".to_string(),
        name: "Spike Rule".to_string(),
        evidence_type: "network".to_string(),
        metric_name: "latency_ms".to_string(),
        threshold: 3.0,
        operator: ">".to_string(),
        conclusion_title: "Latency spike".to_string(),
        severity: 7,
        enabled: true,
        rule_kind: podflow::diagnosis::rule_manager::RuleKind::Statistical,
        statistical_params: Some(StatisticalRuleParams {
            anomaly_type: AnomalyType::SuddenSpike,
            window_secs: 60,
        }),
        ..Default::default()
    };

    manager.add_rule(rule).await.unwrap();

    let base = 1700000000000_i64;
    let values = [100.0, 100.0, 500.0];
    let mut conclusions = Vec::new();
    for (i, value) in values.iter().enumerate() {
        let evidence = create_test_evidence(
            "network",
            "latency_ms",
            *value,
            "scope-1",
            base + i as i64 * 1000,
        );
        let engine = manager.get_engine();
        let result = engine
            .read()
            .await
            .diagnose(std::slice::from_ref(&evidence));
        conclusions.push(result.conclusions);
    }

    assert!(conclusions[0].is_empty(), "first value should not trigger");
    assert!(conclusions[1].is_empty(), "second value should not trigger");
    assert!(
        conclusions[2].iter().any(|c| c.title == "Latency spike"),
        "third value should trigger sudden spike"
    );
}

#[tokio::test]
async fn test_statistical_history_preserved_across_unrelated_rule_changes() {
    let manager = Arc::new(RuleManager::new_empty());

    let rule = DynamicRuleDef {
        rule_id: "spike-rule".to_string(),
        name: "Spike Rule".to_string(),
        evidence_type: "network".to_string(),
        metric_name: "latency_ms".to_string(),
        threshold: 3.0,
        operator: ">".to_string(),
        conclusion_title: "Latency spike".to_string(),
        severity: 7,
        enabled: true,
        rule_kind: podflow::diagnosis::rule_manager::RuleKind::Statistical,
        statistical_params: Some(StatisticalRuleParams {
            anomaly_type: AnomalyType::SuddenSpike,
            window_secs: 60,
        }),
        ..Default::default()
    };

    manager.add_rule(rule).await.unwrap();

    let base = 1700000000000_i64;

    // Feed baseline
    for i in 0..2 {
        let evidence = create_test_evidence(
            "network",
            "latency_ms",
            100.0,
            "scope-1",
            base + i as i64 * 1000,
        );
        let engine = manager.get_engine();
        let _ = engine
            .read()
            .await
            .diagnose(std::slice::from_ref(&evidence));
    }

    // Add and remove an unrelated threshold rule
    let threshold_rule = DynamicRuleDef {
        rule_id: "unrelated-threshold".to_string(),
        name: "Unrelated Threshold".to_string(),
        evidence_type: "network".to_string(),
        metric_name: "loss_rate".to_string(),
        threshold: 0.5,
        operator: ">".to_string(),
        conclusion_title: "Unrelated".to_string(),
        severity: 5,
        enabled: true,
        ..Default::default()
    };
    manager.add_rule(threshold_rule).await.unwrap();
    manager.remove_rule("unrelated-threshold").await.unwrap();

    // Feed spike; history should be preserved
    let spike_evidence =
        create_test_evidence("network", "latency_ms", 500.0, "scope-1", base + 2000);
    let engine = manager.get_engine();
    let result = engine
        .read()
        .await
        .diagnose(std::slice::from_ref(&spike_evidence));
    assert!(result
        .conclusions
        .iter()
        .any(|c| c.title == "Latency spike"));
}

#[tokio::test]
async fn test_correlation_flat_and_triggers_only_when_all_metrics_met() {
    let manager = Arc::new(RuleManager::new_empty());

    let rule = DynamicRuleDef {
        rule_id: "corr-and".to_string(),
        name: "Correlation AND".to_string(),
        evidence_type: "network".to_string(),
        metric_name: String::new(),
        threshold: 0.0,
        operator: ">".to_string(),
        conclusion_title: "Network congestion".to_string(),
        severity: 8,
        enabled: true,
        rule_kind: podflow::diagnosis::rule_manager::RuleKind::Correlation,
        correlation_params: Some(CorrelationRuleParams {
            conditions: CorrelationCondition::All {
                conditions: vec![
                    CorrelationCondition::MetricThreshold {
                        metric_name: "latency_ms".to_string(),
                        threshold: 100.0,
                        operator:
                            podflow::diagnosis::correlation_rule::ComparisonOperator::GreaterThan,
                    },
                    CorrelationCondition::MetricThreshold {
                        metric_name: "packet_loss_rate".to_string(),
                        threshold: 0.01,
                        operator:
                            podflow::diagnosis::correlation_rule::ComparisonOperator::GreaterThan,
                    },
                ],
            },
            related_types: vec![],
            time_window_ms: 60000,
        }),
        ..Default::default()
    };

    manager.add_rule(rule).await.unwrap();

    let base = 1700000000000_i64;

    // Both metrics meet thresholds
    let both = create_test_evidence_with_metrics(
        "network",
        &[("latency_ms", 150.0), ("packet_loss_rate", 0.02)],
        "scope-1",
        base,
    );
    let engine = manager.get_engine();
    let result = engine.read().await.diagnose(std::slice::from_ref(&both));
    assert!(result
        .conclusions
        .iter()
        .any(|c| c.title == "Network congestion"));

    // Only one metric meets threshold
    let single = create_test_evidence_with_metrics(
        "network",
        &[("latency_ms", 150.0), ("packet_loss_rate", 0.001)],
        "scope-1",
        base + 1000,
    );
    let engine = manager.get_engine();
    let result = engine.read().await.diagnose(std::slice::from_ref(&single));
    assert!(!result
        .conclusions
        .iter()
        .any(|c| c.title == "Network congestion"));
}

#[tokio::test]
async fn test_yaml_roundtrip_with_rule_kind_and_params() {
    let manager = Arc::new(RuleManager::new_empty());
    manager
        .set_persist_path("/tmp/podflow_advanced_rules_test.yaml".to_string())
        .await;

    let rule = DynamicRuleDef {
        rule_id: "stat-advanced".to_string(),
        name: "Advanced Statistical".to_string(),
        evidence_type: "network".to_string(),
        metric_name: "latency_ms".to_string(),
        threshold: 3.0,
        operator: ">".to_string(),
        conclusion_title: "Advanced spike".to_string(),
        severity: 7,
        enabled: true,
        rule_kind: podflow::diagnosis::rule_manager::RuleKind::Statistical,
        statistical_params: Some(StatisticalRuleParams {
            anomaly_type: AnomalyType::SuddenSpike,
            window_secs: 60,
        }),
        ..Default::default()
    };

    manager.add_rule(rule).await.unwrap();

    let yaml = manager.export_yaml().await.unwrap();
    assert!(yaml.contains("statistical_params"));
    assert!(yaml.contains("rule_kind"));

    // New manager loads from YAML and gets the same rule
    let new_manager = RuleManager::new_empty();
    new_manager.import_yaml(&yaml).await.unwrap();

    let loaded = new_manager.get_rule("stat-advanced").await.unwrap();
    assert_eq!(
        loaded.rule_kind,
        podflow::diagnosis::rule_manager::RuleKind::Statistical
    );
    assert!(loaded.statistical_params.is_some());
    assert_eq!(loaded.statistical_params.unwrap().window_secs, 60);
}

#[tokio::test]
async fn test_old_threshold_yaml_still_imports() {
    let yaml = r#"
rules:
  - rule_id: old-threshold
    name: Old Threshold
    evidence_type: network
    metric_name: latency_ms
    threshold: 100.0
    operator: ">"
    conclusion_title: Old threshold
    severity: 7
    enabled: true
"#;

    let manager = RuleManager::new_empty();
    let result = manager.import_yaml(yaml).await.unwrap();
    assert_eq!(result.added, 1);
    assert!(result.errors.is_empty());

    let loaded = manager.get_rule("old-threshold").await.unwrap();
    assert_eq!(loaded.threshold, 100.0);
    assert_eq!(
        loaded.rule_kind,
        podflow::diagnosis::rule_manager::RuleKind::Threshold
    );
}
