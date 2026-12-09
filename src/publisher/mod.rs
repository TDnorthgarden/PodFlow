use crate::diagnosis::alert_engine::AlertRuleEngine;
use crate::publisher::alert_adapter::RetryingAlertPusher;
use crate::types::alert::AlertEvaluationResult;
use crate::types::alert::{AlertInstance, AlertSeverity, AlertStatus};
use crate::types::diagnosis::{AiStatus, DiagnosisResult};
use crate::types::evidence::Evidence;
use serde_json;
use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub mod alert_adapter;

/// 告警平台配置
#[derive(Debug, Clone)]
pub struct AlertPlatformConfig {
    /// 告警平台 API 端点
    pub endpoint: String,
    /// API 密钥/Token
    pub api_key: Option<String>,
    /// 请求超时（秒）
    pub timeout_secs: u64,
    /// 重试次数
    pub max_retries: u32,
    /// 重试间隔（毫秒）
    pub retry_interval_ms: u64,
}

/// 根据 AI 处理状态决定是否应该推送远程告警。
///
/// 仅当 AI 增强成功返回 `AiStatus::Ok` 时才允许推送告警，
/// 其他状态（失败/超时/不可用/证据不足）只进行本地落盘，
/// 避免重复或错误告警。
pub fn should_push_alerts(ai_status: &AiStatus) -> bool {
    matches!(ai_status, AiStatus::Ok)
}

impl Default for AlertPlatformConfig {
    fn default() -> Self {
        Self {
            endpoint: "http://localhost:8080/api/v1/alerts".to_string(),
            api_key: None,
            timeout_secs: 30,
            max_retries: 3,
            retry_interval_ms: 1000,
        }
    }
}

/// 结果发布器 - 负责输出结构化日志和告警推送
pub struct ResultPublisher {
    output_dir: String,
    /// 告警平台配置（可选，已废弃，保留用于兼容）
    alert_config: Option<AlertPlatformConfig>,
    /// 多渠道告警推送器（可选）
    alert_pusher: Option<Arc<RetryingAlertPusher>>,
    /// 告警规则引擎（可选），用于按规则路由推送
    alert_engine: Option<Arc<tokio::sync::RwLock<AlertRuleEngine>>>,
}

impl ResultPublisher {
    pub fn new(output_dir: &str) -> Self {
        Self {
            output_dir: output_dir.to_string(),
            alert_config: None,
            alert_pusher: None,
            alert_engine: None,
        }
    }

    /// 使用告警平台配置创建发布器
    pub fn with_alert_config(output_dir: &str, config: AlertPlatformConfig) -> Self {
        Self {
            output_dir: output_dir.to_string(),
            alert_config: Some(config),
            alert_pusher: None,
            alert_engine: None,
        }
    }

    /// 设置告警平台配置
    pub fn set_alert_config(&mut self, config: AlertPlatformConfig) {
        self.alert_config = Some(config);
    }

    /// 设置多渠道告警推送器
    pub fn with_alert_router(&mut self, pusher: Arc<RetryingAlertPusher>) -> &mut Self {
        self.alert_pusher = Some(pusher);
        self
    }

    /// 设置告警规则引擎，启用按规则路由的告警推送。
    pub fn with_alert_rule_engine(
        &mut self,
        engine: Arc<tokio::sync::RwLock<AlertRuleEngine>>,
    ) -> &mut Self {
        self.alert_engine = Some(engine);
        self
    }

    /// 发布诊断结果到本地结构化日志
    pub fn publish_diagnosis(&self, diagnosis: &DiagnosisResult) -> Result<(), PublishError> {
        // 确保输出目录存在
        std::fs::create_dir_all(&self.output_dir)?;

        // 生成文件名
        let filename = format!("{}/diagnosis_{}.json", self.output_dir, diagnosis.task_id);
        let path = Path::new(&filename);

        // 序列化为 JSON
        let json = serde_json::to_string_pretty(diagnosis)?;

        // 写入文件
        let mut file = File::create(path)?;
        file.write_all(json.as_bytes())?;

        tracing::info!("Diagnosis result published to {}", filename);
        Ok(())
    }

    /// 发布证据到本地结构化日志
    pub fn publish_evidence(&self, evidence: &Evidence) -> Result<(), PublishError> {
        // 确保输出目录存在
        std::fs::create_dir_all(&self.output_dir)?;

        // 生成文件名
        let filename = format!(
            "{}/evidence_{}_{}.json",
            self.output_dir, evidence.task_id, evidence.evidence_type
        );
        let path = Path::new(&filename);

        // 序列化为 JSON
        let json = serde_json::to_string_pretty(evidence)?;

        // 写入文件
        let mut file = File::create(path)?;
        file.write_all(json.as_bytes())?;

        tracing::info!("Evidence published to {}", filename);
        Ok(())
    }

    /// 生成告警平台 payload（第 1 周 PoC - 仅打印到日志）
    pub fn generate_alert_payload(&self, diagnosis: &DiagnosisResult) -> AlertPayload {
        // 构建告警 payload
        let payload = AlertPayload {
            payload_version: "alert_payload.v0.1".to_string(),
            task_id: diagnosis.task_id.clone(),
            trigger_time_ms: diagnosis.trigger.trigger_time_ms,
            status: format!("{:?}", diagnosis.status),
            conclusions_summary: diagnosis
                .conclusions
                .iter()
                .map(|c| ConclusionSummary {
                    conclusion_id: c.conclusion_id.clone(),
                    title: c.title.clone(),
                    confidence: c.confidence,
                    evidence_strength: format!("{:?}", c.evidence_strength),
                })
                .collect(),
            top_evidence_types: diagnosis
                .evidence_refs
                .iter()
                .filter_map(|e| e.evidence_type.clone())
                .collect(),
            dedup_key: format!(
                "{}-{}",
                diagnosis.task_id, diagnosis.trigger.trigger_time_ms
            ),
        };

        // 第 1 周 PoC：打印到日志
        tracing::info!("Alert payload generated: {:?}", payload);

        payload
    }

    /// 推送到告警平台（已废弃，内部转发到 RetryingAlertPusher）
    ///
    /// 支持 HTTP POST 推送，包含重试机制和幂等性保障
    #[deprecated(
        since = "0.1.0",
        note = "Use push_all_with_retry via alert_router instead"
    )]
    pub async fn push_to_alert_platform(&self, payload: &AlertPayload) -> Result<(), PublishError> {
        let _ = payload;
        if self.alert_pusher.is_some() {
            tracing::debug!(
                "push_to_alert_platform is deprecated, alerts are pushed via alert_router"
            );
            return Ok(());
        }
        let config = match &self.alert_config {
            Some(c) => c,
            None => {
                tracing::warn!("Alert platform config not set, skipping push");
                return Ok(());
            }
        };

        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(config.timeout_secs))
            .build()
            .map_err(|e| PublishError {
                code: "HTTP_CLIENT_ERROR".to_string(),
                message: e.to_string(),
            })?;

        let payload_json = serde_json::to_string(payload).map_err(|e| PublishError {
            code: "SERIALIZATION_ERROR".to_string(),
            message: e.to_string(),
        })?;

        // 重试逻辑
        let mut last_error = None;
        for attempt in 0..config.max_retries {
            let mut request = client
                .post(&config.endpoint)
                .header("Content-Type", "application/json")
                .header("X-Dedup-Key", &payload.dedup_key);

            // 添加 API 密钥认证
            if let Some(api_key) = &config.api_key {
                request = request.header("Authorization", format!("Bearer {}", api_key));
            }

            match request.body(payload_json.clone()).send().await {
                Ok(response) => {
                    let status = response.status();
                    if status.is_success() {
                        tracing::info!(
                            "Alert pushed successfully to {} (task_id: {}, status: {})",
                            config.endpoint,
                            payload.task_id,
                            status
                        );
                        return Ok(());
                    } else {
                        let error_msg = format!(
                            "HTTP {}: {}",
                            status,
                            response.text().await.unwrap_or_default()
                        );
                        tracing::warn!(
                            "Alert push failed (attempt {}): {}",
                            attempt + 1,
                            error_msg
                        );
                        last_error = Some(PublishError {
                            code: format!("HTTP_{}", status.as_u16()),
                            message: error_msg,
                        });
                    }
                }
                Err(e) => {
                    tracing::warn!("Alert push request failed (attempt {}): {}", attempt + 1, e);
                    last_error = Some(PublishError {
                        code: "REQUEST_ERROR".to_string(),
                        message: e.to_string(),
                    });
                }
            }

            // 等待后重试
            if attempt < config.max_retries - 1 {
                tokio::time::sleep(Duration::from_millis(config.retry_interval_ms)).await;
            }
        }

        // 所有重试都失败
        Err(last_error.unwrap_or_else(|| PublishError {
            code: "MAX_RETRIES_EXCEEDED".to_string(),
            message: "Failed to push alert after max retries".to_string(),
        }))
    }

    /// 统一的告警推送逻辑。
    ///
    /// - 当规则引擎已配置时，按规则评估并推送到指定渠道；
    /// - 否则回退到 legacy 模式，把整份诊断结果作为单个告警群发。
    async fn push_alerts_internal(
        &self,
        diagnosis: &DiagnosisResult,
        evidences: &[Evidence],
        result: &mut PublishResult,
    ) -> Result<(), PublishError> {
        let pusher = match self.alert_pusher.as_ref() {
            Some(p) => p,
            None => return Ok(()),
        };

        // 规则引擎已配置且规则非空时，按规则路由推送
        if let Some(engine) = self.alert_engine.as_ref() {
            let eval_results = {
                let guard = engine.read().await;
                if guard.rules_configured() {
                    Some(guard.evaluate(diagnosis, evidences))
                } else {
                    None
                }
            };

            if let Some(eval_results) = eval_results {
                let eval_results = eval_results.map_err(|e| PublishError {
                    code: "ALERT_ENGINE_ERROR".to_string(),
                    message: e.to_string(),
                })?;

                let mut any_firing = false;
                let mut errors: Vec<String> = Vec::new();

                for eval_result in eval_results {
                    match eval_result {
                        AlertEvaluationResult::Firing(alert) => {
                            any_firing = true;
                            let channels = alert.channels.clone();

                            // channels 为空时回退到所有已注册渠道
                            let push_results = if channels.is_empty() {
                                tracing::warn!(
                                    "Alert {} has no configured channels; falling back to all registered channels",
                                    alert.alert_id
                                );
                                pusher.push_all_with_retry(&alert).await
                            } else {
                                // 释放读锁后再执行网络推送
                                pusher.push_channels_with_retry(&channels, &alert).await
                            };

                            let mut any_ok = false;
                            for (channel, res) in push_results {
                                match res {
                                    Ok(()) => {
                                        any_ok = true;
                                        result.alert_pushed = true;
                                        tracing::info!(
                                            "Alert pushed successfully to channel {}",
                                            channel
                                        );
                                    }
                                    Err(e) => {
                                        tracing::warn!(
                                            "Alert push failed for channel {}: {}",
                                            channel,
                                            e
                                        );
                                        errors.push(format!("{}: {}", channel, e));
                                    }
                                }
                            }

                            // 所有渠道都失败时释放抑制窗口，避免告警丢失
                            if !any_ok {
                                if let Some(engine) = self.alert_engine.as_ref() {
                                    if let Err(e) =
                                        engine.write().await.release_suppression(&alert.dedup_key)
                                    {
                                        tracing::warn!(
                                            "Failed to release suppression for {}: {}",
                                            alert.dedup_key,
                                            e
                                        );
                                    }
                                }
                            }
                        }
                        AlertEvaluationResult::Suppressed(key) => {
                            tracing::info!("Alert suppressed: {}", key);
                        }
                        AlertEvaluationResult::Error(e) => {
                            tracing::warn!("Alert evaluation error: {}", e);
                        }
                        AlertEvaluationResult::NotFiring => {
                            // 不触发，无需处理
                        }
                    }
                }

                if !errors.is_empty() && result.alert_error.is_none() {
                    result.alert_error = Some(PublishError {
                        code: "ALERT_PUSH_PARTIAL".to_string(),
                        message: errors.join("; "),
                    });
                }

                if !any_firing {
                    result.alert_pushed = false;
                }

                return Ok(());
            }
        }

        // 回退 legacy：把诊断结果转换为单个告警，群发到所有已注册渠道。
        // 保持向后兼容：结论为空时不走 legacy 路径。
        if diagnosis.conclusions.is_empty() {
            return Ok(());
        }
        let alert = diagnosis_to_alert_instance(diagnosis);
        let push_results = pusher.push_all_with_retry(&alert).await;
        let mut any_ok = false;
        let mut errors = Vec::new();
        for (channel, res) in push_results {
            match res {
                Ok(()) => {
                    any_ok = true;
                    tracing::info!("Alert pushed successfully to channel {}", channel);
                }
                Err(e) => {
                    tracing::warn!("Alert push failed for channel {}: {}", channel, e);
                    errors.push(format!("{}: {}", channel, e));
                }
            }
        }
        result.alert_pushed = any_ok;
        if !errors.is_empty() {
            result.alert_error = Some(PublishError {
                code: "ALERT_PUSH_PARTIAL".to_string(),
                message: errors.join("; "),
            });
        }

        Ok(())
    }

    /// 仅推送告警，不生成本地文件。没有告警推送器时跳过。
    ///
    /// 规则引擎路径不依赖结论存在即可评估（如 MetricThreshold 纯证据规则）；
    /// legacy 回退路径仍会在结论为空时跳过，保持向后兼容。
    pub async fn push_alerts_only(
        &self,
        diagnosis: &DiagnosisResult,
        evidences: &[Evidence],
    ) -> Result<PublishResult, PublishError> {
        let mut result = PublishResult {
            local_files: Vec::new(),
            alert_pushed: false,
            alert_error: None,
        };

        if self.alert_pusher.is_none() {
            return Ok(result);
        }

        self.push_alerts_internal(diagnosis, evidences, &mut result)
            .await?;

        Ok(result)
    }

    /// 仅发布本地结构化日志，不推送任何告警。
    /// 用于 AI 增强失败或证据不足的场景，避免重复/无效告警推送。
    pub async fn publish_local_only(
        &self,
        diagnosis: &DiagnosisResult,
        evidences: &[Evidence],
    ) -> Result<PublishResult, PublishError> {
        let mut result = PublishResult {
            local_files: Vec::new(),
            alert_pushed: false,
            alert_error: None,
        };

        // 发布本地结构化日志（在 spawn_blocking 中执行，避免在 tokio worker 上同步写文件）
        let output_dir = self.output_dir.clone();
        let diagnosis_for_files = diagnosis.clone();
        let evidences_for_files: Vec<Evidence> = evidences.to_vec();
        let join_handle = tokio::task::spawn_blocking(move || {
            let mut local_files = Vec::new();
            let publisher = ResultPublisher::new(&output_dir);
            for evidence in &evidences_for_files {
                match publisher.publish_evidence(evidence) {
                    Ok(()) => {
                        let filename = format!(
                            "{}/evidence_{}_{}.json",
                            output_dir, evidence.task_id, evidence.evidence_type
                        );
                        local_files.push(filename);
                    }
                    Err(e) => {
                        tracing::warn!("Failed to publish evidence: {:?}", e);
                    }
                }
            }
            match publisher.publish_diagnosis(&diagnosis_for_files) {
                Ok(()) => {
                    let filename = format!(
                        "{}/diagnosis_{}.json",
                        output_dir, diagnosis_for_files.task_id
                    );
                    local_files.push(filename);
                }
                Err(e) => {
                    tracing::warn!("Failed to publish diagnosis: {:?}", e);
                }
            }
            local_files
        });
        result.local_files = join_handle.await.unwrap_or_else(|e| {
            tracing::error!(
                "spawn_blocking failed while publishing local files: {:?}",
                e
            );
            Vec::new()
        });

        Ok(result)
    }

    /// 一键发布：本地文件 + 告警平台推送
    pub async fn publish_all(
        &self,
        diagnosis: &DiagnosisResult,
        evidences: &[Evidence],
    ) -> Result<PublishResult, PublishError> {
        let mut result = PublishResult {
            local_files: Vec::new(),
            alert_pushed: false,
            alert_error: None,
        };

        // 1. 发布本地结构化日志（在 spawn_blocking 中执行，避免在 tokio worker 上同步写文件）
        let output_dir = self.output_dir.clone();
        let diagnosis_for_files = diagnosis.clone();
        let evidences_for_files: Vec<Evidence> = evidences.to_vec();
        let join_handle = tokio::task::spawn_blocking(move || {
            let mut local_files = Vec::new();
            let publisher = ResultPublisher::new(&output_dir);
            for evidence in &evidences_for_files {
                match publisher.publish_evidence(evidence) {
                    Ok(()) => {
                        let filename = format!(
                            "{}/evidence_{}_{}.json",
                            output_dir, evidence.task_id, evidence.evidence_type
                        );
                        local_files.push(filename);
                    }
                    Err(e) => {
                        tracing::warn!("Failed to publish evidence: {:?}", e);
                    }
                }
            }
            match publisher.publish_diagnosis(&diagnosis_for_files) {
                Ok(()) => {
                    let filename = format!(
                        "{}/diagnosis_{}.json",
                        output_dir, diagnosis_for_files.task_id
                    );
                    local_files.push(filename);
                }
                Err(e) => {
                    tracing::warn!("Failed to publish diagnosis: {:?}", e);
                }
            }
            local_files
        });
        result.local_files = join_handle.await.unwrap_or_else(|e| {
            tracing::error!(
                "spawn_blocking failed while publishing local files: {:?}",
                e
            );
            Vec::new()
        });

        // 2. 推送告警平台（通过新的多渠道推送器）
        // 规则引擎路径可在结论为空时评估纯证据规则；legacy 路径内部会保留空结论门控。
        self.push_alerts_internal(diagnosis, evidences, &mut result)
            .await?;

        Ok(result)
    }
}

/// 发布结果汇总
#[derive(Debug)]
pub struct PublishResult {
    /// 生成的本地文件路径列表
    pub local_files: Vec<String>,
    /// 是否成功推送到告警平台
    pub alert_pushed: bool,
    /// 告警推送错误（如有）
    pub alert_error: Option<PublishError>,
}

#[derive(Debug)]
pub struct PublishError {
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for PublishError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PublishError[{}]: {}", self.code, self.message)
    }
}

impl std::error::Error for PublishError {}

impl From<std::io::Error> for PublishError {
    fn from(e: std::io::Error) -> Self {
        Self {
            code: "IO_ERROR".to_string(),
            message: e.to_string(),
        }
    }
}

impl From<serde_json::Error> for PublishError {
    fn from(e: serde_json::Error) -> Self {
        Self {
            code: "SERIALIZATION_ERROR".to_string(),
            message: e.to_string(),
        }
    }
}

/// 告警平台 payload 结构
#[derive(Debug, serde::Serialize)]
pub struct AlertPayload {
    pub payload_version: String,
    pub task_id: String,
    pub trigger_time_ms: i64,
    pub status: String,
    pub conclusions_summary: Vec<ConclusionSummary>,
    pub top_evidence_types: Vec<String>,
    pub dedup_key: String,
}

#[derive(Debug, serde::Serialize)]
pub struct ConclusionSummary {
    pub conclusion_id: String,
    pub title: String,
    pub confidence: f64,
    pub evidence_strength: String,
}

/// 将诊断结果转换为告警实例
pub fn diagnosis_to_alert_instance(diagnosis: &DiagnosisResult) -> AlertInstance {
    // severity 取结论中最大严重度（结论 severity 越大越严重）
    let severity = diagnosis
        .conclusions
        .iter()
        .filter_map(|c| c.severity)
        .max()
        .and_then(AlertSeverity::from_conclusion_severity)
        .unwrap_or(AlertSeverity::High);

    // dedup_key 沿用 "{task_id}-{trigger_time_ms}" 语义
    let dedup_key = format!(
        "{}-{}",
        diagnosis.task_id, diagnosis.trigger.trigger_time_ms
    );

    // 从结论映射 title / root_cause / suggestion
    let (title, root_cause, suggestion) = summarize_conclusions(diagnosis);

    // 收集证据引用
    let evidence_refs: Vec<String> = diagnosis
        .evidence_refs
        .iter()
        .map(|e| e.evidence_id.clone())
        .collect();

    let mut labels = HashMap::new();
    labels.insert("task_id".to_string(), diagnosis.task_id.clone());
    labels.insert("status".to_string(), format!("{:?}", diagnosis.status));

    AlertInstance {
        alert_id: format!(
            "alert-{}-{}",
            diagnosis.task_id, diagnosis.trigger.trigger_time_ms
        ),
        rule_id: "diagnosis-publisher".to_string(),
        task_id: diagnosis.task_id.clone(),
        severity,
        status: AlertStatus::Firing,
        title,
        description: root_cause.clone(),
        root_cause,
        suggestion,
        triggered_at: diagnosis.trigger.trigger_time_ms / 1000,
        resolved_at: None,
        acknowledged_at: None,
        labels,
        evidence_refs,
        dedup_key,
        channels: vec![],
    }
}

fn summarize_conclusions(diagnosis: &DiagnosisResult) -> (String, String, String) {
    if diagnosis.conclusions.is_empty() {
        return (
            "PodFlow 诊断告警".to_string(),
            "无详细结论".to_string(),
            "请查看诊断详情".to_string(),
        );
    }

    let title = diagnosis
        .conclusions
        .first()
        .map(|c| c.title.clone())
        .unwrap_or_else(|| "PodFlow 诊断告警".to_string());

    let root_cause = diagnosis
        .conclusions
        .iter()
        .map(|c| c.title.clone())
        .collect::<Vec<_>>()
        .join("; ");

    let suggestion = diagnosis
        .recommendations
        .iter()
        .map(|r| r.action.clone())
        .collect::<Vec<_>>()
        .join("; ");

    (
        title,
        root_cause,
        if suggestion.is_empty() {
            "请查看诊断详情".to_string()
        } else {
            suggestion
        },
    )
}

impl Default for ResultPublisher {
    fn default() -> Self {
        Self::new("/var/log/podflow")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::publisher::alert_adapter::{AdapterError, AlertAdapter, AlertRouter};
    use crate::types::diagnosis::{
        Conclusion, DiagnosisResult, DiagnosisStatus, EvidenceRef, EvidenceStrength,
        Recommendation, RuntimeInfo, Traceability, TriggerInfo,
    };
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    fn create_test_diagnosis() -> DiagnosisResult {
        DiagnosisResult {
            schema_version: "diagnosis.v0.2".to_string(),
            task_id: "task-123".to_string(),
            status: DiagnosisStatus::Done,
            runtime: Some(RuntimeInfo {
                started_time_ms: Some(1000),
                finished_time_ms: Some(2000),
                duration_ms: Some(1000),
            }),
            trigger: TriggerInfo {
                trigger_type: "manual".to_string(),
                trigger_reason: "test".to_string(),
                trigger_time_ms: 1700000000000,
                matched_condition: None,
                event_type: None,
            },
            evidence_refs: vec![EvidenceRef {
                evidence_id: "e1".to_string(),
                evidence_type: Some("cpu".to_string()),
                scope_key: None,
                role: Some("primary".to_string()),
            }],
            conclusions: vec![Conclusion {
                conclusion_id: "c1".to_string(),
                title: "CPU资源争抢严重".to_string(),
                confidence: 0.92,
                evidence_strength: EvidenceStrength::High,
                severity: Some(8),
                details: None,
            }],
            recommendations: vec![crate::types::diagnosis::Recommendation {
                priority: 1,
                action: "CPU使用率持续高位".to_string(),
                expected_impact: None,
                verification: None,
            }],
            traceability: Traceability {
                references: vec![],
                engine_version: None,
            },
            ai: None,
        }
    }

    #[test]
    fn test_diagnosis_to_alert_instance_severity_mapping() {
        let diagnosis = create_test_diagnosis();
        let alert = diagnosis_to_alert_instance(&diagnosis);

        assert_eq!(alert.task_id, "task-123");
        assert_eq!(alert.severity, AlertSeverity::High);
        assert_eq!(alert.dedup_key, "task-123-1700000000000");
        assert_eq!(alert.title, "CPU资源争抢严重");
        assert!(alert.root_cause.contains("CPU资源争抢严重"));
        assert!(alert.suggestion.contains("CPU使用率持续高位"));
        assert!(!alert.suggestion.contains("description"));
        assert_eq!(alert.status, AlertStatus::Firing);
    }

    #[test]
    fn test_diagnosis_to_alert_instance_dedup_key_stability() {
        let diagnosis = create_test_diagnosis();
        let alert1 = diagnosis_to_alert_instance(&diagnosis);
        let alert2 = diagnosis_to_alert_instance(&diagnosis);
        assert_eq!(alert1.dedup_key, alert2.dedup_key);
        assert_eq!(alert1.dedup_key, "task-123-1700000000000");
    }

    #[test]
    fn test_diagnosis_to_alert_instance_highest_severity() {
        // 新映射下 severity=1 属于 Info 区间，用 10 验证 Critical
        let mut diagnosis = create_test_diagnosis();
        diagnosis.conclusions.push(Conclusion {
            conclusion_id: "c2".to_string(),
            title: "内存泄漏".to_string(),
            confidence: 0.85,
            evidence_strength: EvidenceStrength::High,
            severity: Some(10),
            details: None,
        });
        let alert = diagnosis_to_alert_instance(&diagnosis);
        assert_eq!(alert.severity, AlertSeverity::Critical);
    }

    #[test]
    fn test_diagnosis_to_alert_instance_severity_10_is_critical() {
        let mut diagnosis = create_test_diagnosis();
        diagnosis.conclusions[0].severity = Some(10);
        let alert = diagnosis_to_alert_instance(&diagnosis);
        assert_eq!(alert.severity, AlertSeverity::Critical);
    }

    #[test]
    fn test_diagnosis_to_alert_instance_severity_7_is_high() {
        let mut diagnosis = create_test_diagnosis();
        diagnosis.conclusions[0].severity = Some(7);
        let alert = diagnosis_to_alert_instance(&diagnosis);
        assert_eq!(alert.severity, AlertSeverity::High);
    }

    #[test]
    fn test_diagnosis_to_alert_instance_mixed_severity_takes_max() {
        let mut diagnosis = create_test_diagnosis();
        diagnosis.conclusions[0].severity = Some(5);
        diagnosis.conclusions.push(Conclusion {
            conclusion_id: "c2".to_string(),
            title: "高负载".to_string(),
            confidence: 0.8,
            evidence_strength: EvidenceStrength::High,
            severity: Some(8),
            details: None,
        });
        let alert = diagnosis_to_alert_instance(&diagnosis);
        assert_eq!(alert.severity, AlertSeverity::High);
    }

    struct MockAlertAdapter {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl AlertAdapter for MockAlertAdapter {
        fn name(&self) -> &str {
            "mock"
        }

        fn channel_type(&self) -> crate::publisher::alert_adapter::AlertChannelType {
            crate::publisher::alert_adapter::AlertChannelType::Webhook
        }

        fn is_available(&self) -> bool {
            true
        }

        async fn push(
            &self,
            _alert: &crate::types::alert::AlertInstance,
        ) -> Result<(), AdapterError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn health_check(&self) -> Result<(), AdapterError> {
            Ok(())
        }
    }

    fn create_test_publisher_with_mock(output_dir: &str) -> (ResultPublisher, Arc<AtomicUsize>) {
        let mut router = AlertRouter::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let adapter = MockAlertAdapter {
            calls: Arc::clone(&calls),
        };
        router.register("mock", Box::new(adapter));
        let pusher = RetryingAlertPusher::new(router, 0, 0);
        let mut publisher = ResultPublisher::new(output_dir);
        publisher.with_alert_router(Arc::new(pusher));
        (publisher, calls)
    }

    #[tokio::test]
    async fn test_publish_all_triggers_alert_push() {
        let (publisher, calls) = create_test_publisher_with_mock("/tmp/publish_all_push");
        let diagnosis = create_test_diagnosis();
        let result = publisher.publish_all(&diagnosis, &[]).await.unwrap();
        assert!(result.alert_pushed);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_publish_all_skips_alert_when_no_conclusions() {
        let (publisher, calls) = create_test_publisher_with_mock("/tmp/publish_all_skip");
        let mut diagnosis = create_test_diagnosis();
        diagnosis.conclusions.clear();
        let result = publisher.publish_all(&diagnosis, &[]).await.unwrap();
        assert!(!result.alert_pushed);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_publish_all_uses_recommendations_for_suggestion() {
        let (publisher, _calls) = create_test_publisher_with_mock("/tmp/publish_all_suggestion");
        let mut diagnosis = create_test_diagnosis();
        diagnosis.recommendations.push(Recommendation {
            priority: 1,
            action: "扩容 CPU".to_string(),
            expected_impact: None,
            verification: None,
        });
        let result = publisher.publish_all(&diagnosis, &[]).await.unwrap();
        assert!(result.alert_pushed);
        // suggestion 来源于 recommendations
    }

    #[tokio::test]
    async fn test_push_alerts_only_triggers_alert_push() {
        let (publisher, calls) = create_test_publisher_with_mock("/tmp/push_alerts_only_push");
        let diagnosis = create_test_diagnosis();
        let result = publisher.push_alerts_only(&diagnosis, &[]).await.unwrap();
        assert!(result.alert_pushed);
        assert!(result.local_files.is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_push_alerts_only_skips_when_no_conclusions() {
        let (publisher, calls) = create_test_publisher_with_mock("/tmp/push_alerts_only_skip");
        let mut diagnosis = create_test_diagnosis();
        diagnosis.conclusions.clear();
        let result = publisher.push_alerts_only(&diagnosis, &[]).await.unwrap();
        assert!(!result.alert_pushed);
        assert!(result.local_files.is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_publish_local_only_does_not_push_alert() {
        let (publisher, calls) = create_test_publisher_with_mock("/tmp/publish_local_only");
        let diagnosis = create_test_diagnosis();
        let result = publisher.publish_local_only(&diagnosis, &[]).await.unwrap();
        assert!(!result.alert_pushed);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn test_should_push_alerts_ok() {
        assert!(should_push_alerts(&AiStatus::Ok));
    }

    #[test]
    fn test_should_push_alerts_non_ok_local_only() {
        for status in [
            AiStatus::Unavailable,
            AiStatus::Timeout,
            AiStatus::Failed,
            AiStatus::SkippedInsufficientEvidence,
        ] {
            assert!(
                !should_push_alerts(&status),
                "{:?} should not push alerts",
                status
            );
        }
    }

    use crate::diagnosis::alert_engine::AlertRuleEngine;
    use crate::types::alert::{AlertCondition, AlertRule, AlertSeverity};

    fn create_test_publisher_with_engine(
        output_dir: &str,
        rule: Option<AlertRule>,
    ) -> (ResultPublisher, Arc<AtomicUsize>) {
        let mut router = AlertRouter::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let adapter = MockAlertAdapter {
            calls: Arc::clone(&calls),
        };
        router.register("mock", Box::new(adapter));
        let pusher = RetryingAlertPusher::new(router, 0, 0);
        let mut publisher = ResultPublisher::new(output_dir);
        publisher.with_alert_router(Arc::new(pusher));
        if let Some(rule) = rule {
            let engine = AlertRuleEngine::new_with_configured(vec![rule], true);
            publisher.with_alert_rule_engine(Arc::new(tokio::sync::RwLock::new(engine)));
        }
        (publisher, calls)
    }

    fn cpu_rule(channels: Vec<String>) -> AlertRule {
        let mut rule = AlertRule::new(
            "cpu-rule",
            "CPU Alert",
            AlertCondition::ConclusionMatch {
                conclusion_pattern: "CPU*".to_string(),
                min_confidence: 0.8,
            },
            AlertSeverity::Critical,
        );
        rule.channels = channels;
        rule
    }

    #[tokio::test]
    async fn test_rule_engine_routes_to_configured_channels() {
        let (publisher, calls) = create_test_publisher_with_engine(
            "/tmp/publisher_engine_routes",
            Some(cpu_rule(vec!["mock".to_string()])),
        );
        let diagnosis = create_test_diagnosis();
        let result = publisher.push_alerts_only(&diagnosis, &[]).await.unwrap();
        assert!(result.alert_pushed);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_rule_engine_no_match_does_not_push() {
        let (publisher, calls) = create_test_publisher_with_engine(
            "/tmp/publisher_engine_no_match",
            Some(cpu_rule(vec!["mock".to_string()])),
        );
        let mut diagnosis = create_test_diagnosis();
        diagnosis.conclusions[0].title = "network latency".to_string();
        let result = publisher.push_alerts_only(&diagnosis, &[]).await.unwrap();
        assert!(!result.alert_pushed);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_rule_engine_suppressed_does_not_push() {
        let (publisher, calls) = create_test_publisher_with_engine(
            "/tmp/publisher_engine_suppressed",
            Some(cpu_rule(vec!["mock".to_string()])),
        );
        // 使用带 scope 的诊断，确保同一 rule + scope 的第二次告警被抑制
        let diagnosis = scoped_diagnosis("task-suppressed");
        // 第一次触发
        let r1 = publisher.push_alerts_only(&diagnosis, &[]).await.unwrap();
        assert!(r1.alert_pushed);
        // 同 rule + scope 第二次应被抑制
        let r2 = publisher.push_alerts_only(&diagnosis, &[]).await.unwrap();
        assert!(!r2.alert_pushed);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_no_rule_engine_fallback_push_all() {
        let (publisher, calls) =
            create_test_publisher_with_engine("/tmp/publisher_fallback_all", None);
        let diagnosis = create_test_diagnosis();
        let result = publisher.push_alerts_only(&diagnosis, &[]).await.unwrap();
        assert!(result.alert_pushed);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_empty_channels_fallback_push_all() {
        let (publisher, calls) = create_test_publisher_with_engine(
            "/tmp/publisher_empty_channels_fallback",
            Some(cpu_rule(vec![])),
        );
        let diagnosis = create_test_diagnosis();
        let result = publisher.push_alerts_only(&diagnosis, &[]).await.unwrap();
        assert!(result.alert_pushed);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    struct FailingMockAdapter {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl AlertAdapter for FailingMockAdapter {
        fn name(&self) -> &str {
            "failing"
        }

        fn channel_type(&self) -> crate::publisher::alert_adapter::AlertChannelType {
            crate::publisher::alert_adapter::AlertChannelType::Webhook
        }

        fn is_available(&self) -> bool {
            true
        }

        async fn push(
            &self,
            _alert: &crate::types::alert::AlertInstance,
        ) -> Result<(), AdapterError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(AdapterError::non_retryable("MOCK_FAIL", "always fails"))
        }

        async fn health_check(&self) -> Result<(), AdapterError> {
            Ok(())
        }
    }

    fn create_test_publisher_with_failing_adapter(
        output_dir: &str,
        rule: AlertRule,
    ) -> (ResultPublisher, Arc<AtomicUsize>) {
        let mut router = AlertRouter::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let adapter = FailingMockAdapter {
            calls: Arc::clone(&calls),
        };
        router.register("failing", Box::new(adapter));
        let pusher = RetryingAlertPusher::new(router, 0, 0);
        let mut publisher = ResultPublisher::new(output_dir);
        publisher.with_alert_router(Arc::new(pusher));
        let engine = AlertRuleEngine::new_with_configured(vec![rule], true);
        publisher.with_alert_rule_engine(Arc::new(tokio::sync::RwLock::new(engine)));
        (publisher, calls)
    }

    fn scoped_diagnosis(task_id: &str) -> DiagnosisResult {
        DiagnosisResult {
            schema_version: "diagnosis.v0.2".to_string(),
            task_id: task_id.to_string(),
            status: DiagnosisStatus::Done,
            runtime: None,
            trigger: TriggerInfo {
                trigger_type: "manual".to_string(),
                trigger_reason: "test".to_string(),
                trigger_time_ms: 1700000000000,
                matched_condition: None,
                event_type: None,
            },
            evidence_refs: vec![EvidenceRef {
                evidence_id: "e1".to_string(),
                evidence_type: Some("cpu".to_string()),
                scope_key: Some("scope-a".to_string()),
                role: Some("primary".to_string()),
            }],
            conclusions: vec![Conclusion {
                conclusion_id: "c1".to_string(),
                title: "CPU资源争抢严重".to_string(),
                confidence: 0.92,
                evidence_strength: EvidenceStrength::High,
                severity: Some(8),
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

    #[tokio::test]
    async fn test_all_channels_failed_releases_suppression() {
        let mut rule = cpu_rule(vec!["failing".to_string()]);
        // 足够长的抑制窗口，确保失败释放后才能再次触发
        rule.suppress_window_secs = 3600;
        let (publisher, calls) =
            create_test_publisher_with_failing_adapter("/tmp/publisher_all_fail_release", rule);
        let diagnosis = scoped_diagnosis("task-release");

        let r1 = publisher.push_alerts_only(&diagnosis, &[]).await.unwrap();
        assert!(!r1.alert_pushed);
        let calls1 = calls.load(Ordering::SeqCst);
        assert!(calls1 > 0);

        let r2 = publisher.push_alerts_only(&diagnosis, &[]).await.unwrap();
        assert!(!r2.alert_pushed);
        let calls2 = calls.load(Ordering::SeqCst);
        // 由于所有渠道都失败，抑制窗口被释放，第二次仍会触发推送（再失败一次）
        assert!(calls2 > calls1);
    }

    #[tokio::test]
    async fn test_legacy_still_skips_when_no_conclusions() {
        let (publisher, calls) =
            create_test_publisher_with_engine("/tmp/publisher_legacy_skip", None);
        let mut diagnosis = create_test_diagnosis();
        diagnosis.conclusions.clear();
        let result = publisher.push_alerts_only(&diagnosis, &[]).await.unwrap();
        assert!(!result.alert_pushed);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    fn metric_rule(channels: Vec<String>) -> AlertRule {
        let mut rule = AlertRule::new(
            "metric-rule",
            "Metric Alert",
            AlertCondition::MetricThreshold {
                evidence_type: "cpu".to_string(),
                metric_name: "usage".to_string(),
                operator: crate::types::alert::ThresholdOperator::GreaterThan,
                threshold: 50.0,
                duration_secs: 0,
            },
            AlertSeverity::Critical,
        );
        rule.channels = channels;
        rule
    }

    fn evidence_with_metric(task_id: &str) -> crate::types::evidence::Evidence {
        use crate::types::evidence::{Attribution, CollectionMeta, Evidence, Scope, TimeWindow};
        use std::collections::HashMap;

        let mut metric_summary = HashMap::new();
        metric_summary.insert("usage".to_string(), 80.0);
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
                pod: Some(crate::types::evidence::PodInfo {
                    uid: Some("pod-1".to_string()),
                    name: None,
                    namespace: None,
                }),
                container_id: None,
                cgroup_id: Some("cgroup-1".to_string()),
                pid_scope: None,
                scope_key: "scope-a".to_string(),
                network_target: None,
            },
            selection: None,
            metric_summary,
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

    #[tokio::test]
    async fn test_metric_threshold_evaluates_without_conclusions() {
        let (publisher, calls) = create_test_publisher_with_engine(
            "/tmp/publisher_metric_no_conclusions",
            Some(metric_rule(vec!["mock".to_string()])),
        );
        let mut diagnosis = create_test_diagnosis();
        diagnosis.conclusions.clear();
        let evidences = vec![evidence_with_metric("task-metric")];
        let result = publisher
            .push_alerts_only(&diagnosis, &evidences)
            .await
            .unwrap();
        assert!(result.alert_pushed);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
