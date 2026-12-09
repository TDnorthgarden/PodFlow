//! 规则管理 HTTP API 模块
//!
//! 提供诊断规则的动态 CRUD 接口。通过共享 RuleManager，规则变更即时生效。

use axum::{
    extract::{Path, State},
    http::StatusCode,
    routing::{delete, get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::diagnosis::correlation_rule::{ComparisonOperator, CorrelationCondition};
use crate::diagnosis::rule_manager::{
    CorrelationRuleParams, DynamicRuleDef, RuleManager, RuleManagerError, RuleManagerStatus,
    RuleUpdates, StatisticalRuleParams, TrendRuleParams,
};
use crate::diagnosis::statistical_rule::AnomalyType;
use crate::diagnosis::trend_rule::{TrendDirection, TrendType};

/// API 共享状态
pub struct RuleApiState {
    pub rule_manager: Arc<RuleManager>,
}

impl RuleApiState {
    pub fn new(rule_manager: Arc<RuleManager>) -> Self {
        Self { rule_manager }
    }
}

/// 创建规则管理路由
pub fn router(state: Arc<RuleApiState>) -> Router {
    Router::new()
        .route(
            "/v1/rules",
            get(list_rules_handler).post(create_rule_handler),
        )
        .route(
            "/v1/rules/:rule_id",
            get(get_rule_handler)
                .put(update_rule_handler)
                .delete(delete_rule_handler),
        )
        .route("/v1/rules/status", get(status_handler))
        .route("/v1/rules/reload", post(reload_defaults_handler))
        .route("/v1/rules/import", post(import_rules_handler))
        .route("/v1/rules/export", get(export_rules_handler))
        .route("/v1/rules/clear", delete(clear_rules_handler))
        // 高级规则类型端点
        .route(
            "/v1/rules/correlation",
            post(create_correlation_rule_handler),
        )
        .route(
            "/v1/rules/statistical",
            post(create_statistical_rule_handler),
        )
        .route("/v1/rules/trend", post(create_trend_rule_handler))
        .with_state(state)
}

/// 规则列表响应
#[derive(Debug, Serialize)]
pub struct ListRulesResponse {
    pub rules: Vec<DynamicRuleDef>,
    pub total: usize,
}

/// 创建规则请求
#[derive(Debug, Deserialize)]
pub struct CreateRuleRequest {
    pub rule: DynamicRuleDef,
}

/// 更新规则请求
#[derive(Debug, Deserialize)]
pub struct UpdateRuleRequest {
    pub name: Option<String>,
    pub threshold: Option<f64>,
    pub operator: Option<String>,
    pub conclusion_title: Option<String>,
    pub severity: Option<u8>,
    pub description: Option<String>,
    pub enabled: Option<bool>,
    pub statistical_params: Option<StatisticalRuleParams>,
    pub correlation_params: Option<CorrelationRuleParams>,
    pub trend_params: Option<TrendRuleParams>,
    pub rule_kind: Option<crate::diagnosis::rule_manager::RuleKind>,
    pub evidence_type: Option<String>,
    pub metric_name: Option<String>,
}

/// 通用 API 响应包装
#[derive(Debug, Serialize)]
pub struct ApiResponse<T> {
    pub success: bool,
    pub data: Option<T>,
    pub error: Option<String>,
}

impl<T: Serialize> ApiResponse<T> {
    pub fn success(data: T) -> Self {
        Self {
            success: true,
            data: Some(data),
            error: None,
        }
    }

    pub fn error(msg: impl Into<String>) -> Self {
        Self {
            success: false,
            data: None,
            error: Some(msg.into()),
        }
    }
}

/// 列出所有规则
async fn list_rules_handler(
    State(state): State<Arc<RuleApiState>>,
) -> Json<ApiResponse<ListRulesResponse>> {
    let rules = state.rule_manager.list_rules().await;
    let total = rules.len();

    Json(ApiResponse::success(ListRulesResponse { rules, total }))
}

/// 获取单个规则
async fn get_rule_handler(
    State(state): State<Arc<RuleApiState>>,
    Path(rule_id): Path<String>,
) -> Json<ApiResponse<DynamicRuleDef>> {
    match state.rule_manager.get_rule(&rule_id).await {
        Some(rule) => Json(ApiResponse::success(rule)),
        None => Json(ApiResponse::error(format!("Rule not found: {}", rule_id))),
    }
}

/// 创建新规则
async fn create_rule_handler(
    State(state): State<Arc<RuleApiState>>,
    Json(request): Json<CreateRuleRequest>,
) -> Json<ApiResponse<DynamicRuleDef>> {
    let rule = request.rule;

    match state.rule_manager.add_rule(rule.clone()).await {
        Ok(_) => Json(ApiResponse::success(rule)),
        Err(e) => Json(ApiResponse::error(format!("Failed to create rule: {}", e))),
    }
}

/// 更新规则
async fn update_rule_handler(
    State(state): State<Arc<RuleApiState>>,
    Path(rule_id): Path<String>,
    Json(request): Json<UpdateRuleRequest>,
) -> (StatusCode, Json<ApiResponse<DynamicRuleDef>>) {
    let updates = RuleUpdates {
        name: request.name,
        threshold: request.threshold,
        operator: request.operator,
        conclusion_title: request.conclusion_title,
        severity: request.severity,
        description: request.description,
        enabled: request.enabled,
        statistical_params: request.statistical_params,
        correlation_params: request.correlation_params,
        trend_params: request.trend_params,
        rule_kind: request.rule_kind,
        evidence_type: request.evidence_type,
        metric_name: request.metric_name,
    };

    match state.rule_manager.update_rule(&rule_id, updates).await {
        Ok(_) => {
            // 返回更新后的规则
            match state.rule_manager.get_rule(&rule_id).await {
                Some(rule) => (StatusCode::OK, Json(ApiResponse::success(rule))),
                None => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(ApiResponse::error("Rule updated but not found")),
                ),
            }
        }
        Err(e) => {
            let status = match &e {
                RuleManagerError::RuleNotFound(_) => StatusCode::NOT_FOUND,
                RuleManagerError::ImmutableFieldChanged
                | RuleManagerError::ValidationError(_)
                | RuleManagerError::UnsupportedOperator(_)
                | RuleManagerError::MissingParams(_) => StatusCode::BAD_REQUEST,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (
                status,
                Json(ApiResponse::error(format!("Failed to update rule: {}", e))),
            )
        }
    }
}

/// 删除规则
async fn delete_rule_handler(
    State(state): State<Arc<RuleApiState>>,
    Path(rule_id): Path<String>,
) -> Json<ApiResponse<()>> {
    match state.rule_manager.remove_rule(&rule_id).await {
        Ok(_) => Json(ApiResponse::success(())),
        Err(e) => Json(ApiResponse::error(format!("Failed to delete rule: {}", e))),
    }
}

/// 重新加载默认规则
async fn reload_defaults_handler(State(state): State<Arc<RuleApiState>>) -> Json<ApiResponse<()>> {
    match state.rule_manager.reload_defaults().await {
        Ok(_) => Json(ApiResponse::success(())),
        Err(e) => Json(ApiResponse::error(format!(
            "Failed to reload defaults: {}",
            e
        ))),
    }
}

/// 清空所有规则
async fn clear_rules_handler(State(state): State<Arc<RuleApiState>>) -> Json<ApiResponse<()>> {
    match state.rule_manager.clear_all().await {
        Ok(_) => Json(ApiResponse::success(())),
        Err(e) => Json(ApiResponse::error(format!("Failed to clear rules: {}", e))),
    }
}

/// 导入规则请求
#[derive(Debug, Deserialize)]
pub struct ImportRulesRequest {
    pub yaml_content: String,
}

/// 导入规则响应
#[derive(Debug, Serialize)]
pub struct ImportRulesResponse {
    pub added: usize,
    pub updated: usize,
    pub errors: Vec<String>,
}

/// 导入规则（YAML）
async fn import_rules_handler(
    State(state): State<Arc<RuleApiState>>,
    Json(request): Json<ImportRulesRequest>,
) -> Json<ApiResponse<ImportRulesResponse>> {
    match state.rule_manager.import_yaml(&request.yaml_content).await {
        Ok(result) => {
            let response = ImportRulesResponse {
                added: result.added,
                updated: result.updated,
                errors: result.errors,
            };
            Json(ApiResponse::success(response))
        }
        Err(e) => Json(ApiResponse::error(format!("Failed to import rules: {}", e))),
    }
}

/// 导出规则响应
#[derive(Debug, Serialize)]
pub struct ExportRulesResponse {
    pub yaml_content: String,
}

/// 导出规则（YAML）
async fn export_rules_handler(
    State(state): State<Arc<RuleApiState>>,
) -> Json<ApiResponse<ExportRulesResponse>> {
    match state.rule_manager.export_yaml().await {
        Ok(yaml) => Json(ApiResponse::success(ExportRulesResponse {
            yaml_content: yaml,
        })),
        Err(e) => Json(ApiResponse::error(format!("Failed to export rules: {}", e))),
    }
}

/// 获取规则管理器状态
async fn status_handler(
    State(state): State<Arc<RuleApiState>>,
) -> Json<ApiResponse<RuleManagerStatus>> {
    let status = state.rule_manager.status_report().await;
    Json(ApiResponse::success(status))
}

// ==================== 高级规则类型 API ====================

/// 关联型规则创建请求
#[derive(Debug, Clone, Deserialize)]
pub struct CreateCorrelationRuleRequest {
    pub rule_id: String,
    pub name: String,
    pub primary_evidence_type: String,
    pub related_types: Vec<String>,
    pub conditions: Vec<MetricCondition>,
    pub conclusion_title: String,
    pub severity: u8,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub description: String,
    pub time_window_ms: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MetricCondition {
    pub metric_name: String,
    pub threshold: f64,
    pub operator: ComparisonOperator,
}

/// 统计型规则创建请求
#[derive(Debug, Clone, Deserialize)]
pub struct CreateStatisticalRuleRequest {
    pub rule_id: String,
    pub name: String,
    pub evidence_type: String,
    pub metric_name: String,
    pub anomaly_type: AnomalyType,
    pub window_secs: u64,
    pub threshold: f64,
    pub conclusion_title: String,
    pub severity: u8,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub description: String,
}

/// 趋势型规则创建请求
#[derive(Debug, Clone, Deserialize)]
pub struct CreateTrendRuleRequest {
    pub rule_id: String,
    pub name: String,
    pub evidence_type: String,
    pub metric_name: String,
    pub direction: TrendDirection,
    pub trend_type: TrendType,
    pub min_slope: f64,
    pub forecast_window_secs: u64,
    pub forecast_threshold: f64,
    pub window_size: usize,
    pub conclusion_title: String,
    pub severity: u8,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub description: String,
}

fn default_true() -> bool {
    true
}

/// 通用规则创建响应
#[derive(Debug, Serialize)]
pub struct CreateAdvancedRuleResponse {
    pub rule_id: String,
    pub rule_type: String,
    pub status: String,
}

/// 创建关联型规则
async fn create_correlation_rule_handler(
    State(state): State<Arc<RuleApiState>>,
    Json(request): Json<CreateCorrelationRuleRequest>,
) -> (StatusCode, Json<serde_json::Value>) {
    let conditions = CorrelationCondition::All {
        conditions: request
            .conditions
            .into_iter()
            .map(|c| CorrelationCondition::MetricThreshold {
                metric_name: c.metric_name,
                threshold: c.threshold,
                operator: c.operator,
            })
            .collect(),
    };

    let rule = DynamicRuleDef {
        rule_id: request.rule_id.clone(),
        name: request.name,
        evidence_type: request.primary_evidence_type.clone(),
        metric_name: String::new(),
        threshold: 0.0,
        operator: ">".to_string(),
        conclusion_title: request.conclusion_title,
        severity: request.severity,
        description: request.description,
        enabled: request.enabled,
        rule_kind: crate::diagnosis::rule_manager::RuleKind::Correlation,
        correlation_params: Some(CorrelationRuleParams {
            conditions,
            related_types: request.related_types,
            time_window_ms: request.time_window_ms.unwrap_or(60000),
        }),
        statistical_params: None,
        trend_params: None,
        created_at: None,
        updated_at: None,
    };

    match state.rule_manager.add_rule(rule).await {
        Ok(_) => (
            StatusCode::CREATED,
            Json(serde_json::json!({
                "rule_id": request.rule_id,
                "rule_type": "correlation",
                "status": "created",
            })),
        ),
        Err(crate::diagnosis::rule_manager::RuleManagerError::RuleAlreadyExists(_))
        | Err(crate::diagnosis::rule_manager::RuleManagerError::BuiltinRuleConflict(_)) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "success": false,
                "error": "Rule already exists or conflicts with builtin rule",
            })),
        ),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "success": false,
                "error": format!("Failed to create correlation rule: {}", e),
            })),
        ),
    }
}

/// 创建统计型规则
async fn create_statistical_rule_handler(
    State(state): State<Arc<RuleApiState>>,
    Json(request): Json<CreateStatisticalRuleRequest>,
) -> (StatusCode, Json<serde_json::Value>) {
    let rule_id = request.rule_id.clone();
    let rule = DynamicRuleDef {
        rule_id: request.rule_id,
        name: request.name,
        evidence_type: request.evidence_type,
        metric_name: request.metric_name,
        threshold: request.threshold,
        operator: ">".to_string(),
        conclusion_title: request.conclusion_title,
        severity: request.severity,
        description: request.description,
        enabled: request.enabled,
        rule_kind: crate::diagnosis::rule_manager::RuleKind::Statistical,
        statistical_params: Some(StatisticalRuleParams {
            anomaly_type: request.anomaly_type,
            window_secs: request.window_secs,
        }),
        correlation_params: None,
        trend_params: None,
        created_at: None,
        updated_at: None,
    };

    match state.rule_manager.add_rule(rule).await {
        Ok(_) => (
            StatusCode::CREATED,
            Json(serde_json::json!({
                "rule_id": rule_id,
                "rule_type": "statistical",
                "status": "created",
            })),
        ),
        Err(crate::diagnosis::rule_manager::RuleManagerError::RuleAlreadyExists(_))
        | Err(crate::diagnosis::rule_manager::RuleManagerError::BuiltinRuleConflict(_)) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "success": false,
                "error": "Rule already exists or conflicts with builtin rule",
            })),
        ),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "success": false,
                "error": format!("Failed to create statistical rule: {}", e),
            })),
        ),
    }
}

/// 创建趋势型规则
async fn create_trend_rule_handler(
    State(state): State<Arc<RuleApiState>>,
    Json(request): Json<CreateTrendRuleRequest>,
) -> (StatusCode, Json<serde_json::Value>) {
    let rule_id = request.rule_id.clone();
    let rule = DynamicRuleDef {
        rule_id: request.rule_id,
        name: request.name,
        evidence_type: request.evidence_type,
        metric_name: request.metric_name,
        threshold: 0.0,
        operator: ">".to_string(),
        conclusion_title: request.conclusion_title,
        severity: request.severity,
        description: request.description,
        enabled: request.enabled,
        rule_kind: crate::diagnosis::rule_manager::RuleKind::Trend,
        trend_params: Some(TrendRuleParams {
            direction: request.direction,
            trend_type: request.trend_type,
            min_slope: request.min_slope,
            forecast_window_secs: request.forecast_window_secs,
            forecast_threshold: request.forecast_threshold,
            window_size: request.window_size,
        }),
        statistical_params: None,
        correlation_params: None,
        created_at: None,
        updated_at: None,
    };

    match state.rule_manager.add_rule(rule).await {
        Ok(_) => (
            StatusCode::CREATED,
            Json(serde_json::json!({
                "rule_id": rule_id,
                "rule_type": "trend",
                "status": "created",
            })),
        ),
        Err(crate::diagnosis::rule_manager::RuleManagerError::RuleAlreadyExists(_))
        | Err(crate::diagnosis::rule_manager::RuleManagerError::BuiltinRuleConflict(_)) => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "success": false,
                "error": "Rule already exists or conflicts with builtin rule",
            })),
        ),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "success": false,
                "error": format!("Failed to create trend rule: {}", e),
            })),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 注意：由于 axum 测试需要完整的 HTTP stack，
    // 这里的单元测试主要测试响应结构序列化
    // 集成测试可以通过 main.rs 中的集成测试进行

    #[tokio::test]
    async fn test_create_statistical_rule_success() {
        let manager = Arc::new(RuleManager::new_empty());
        let state = Arc::new(RuleApiState::new(manager));

        let request = CreateStatisticalRuleRequest {
            rule_id: "stat-001".to_string(),
            name: "Stat Rule".to_string(),
            evidence_type: "network".to_string(),
            metric_name: "latency_ms".to_string(),
            anomaly_type: AnomalyType::SuddenSpike,
            window_secs: 60,
            threshold: 3.0,
            conclusion_title: "Statistical anomaly".to_string(),
            severity: 7,
            enabled: true,
            description: String::new(),
        };

        let (status, Json(body)) =
            create_statistical_rule_handler(State(state), Json(request)).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(body["rule_id"], "stat-001");
        assert_eq!(body["rule_type"], "statistical");
    }

    #[tokio::test]
    async fn test_create_trend_rule_success() {
        let manager = Arc::new(RuleManager::new_empty());
        let state = Arc::new(RuleApiState::new(manager));

        let request = CreateTrendRuleRequest {
            rule_id: "trend-001".to_string(),
            name: "Trend Rule".to_string(),
            evidence_type: "cgroup_contention".to_string(),
            metric_name: "memory_usage_percent".to_string(),
            direction: TrendDirection::Increasing,
            trend_type: TrendType::SustainedGrowth,
            min_slope: 0.5,
            forecast_window_secs: 300,
            forecast_threshold: 90.0,
            window_size: 10,
            conclusion_title: "Memory growing".to_string(),
            severity: 7,
            enabled: true,
            description: String::new(),
        };

        let (status, Json(body)) = create_trend_rule_handler(State(state), Json(request)).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(body["rule_id"], "trend-001");
        assert_eq!(body["rule_type"], "trend");
    }

    #[tokio::test]
    async fn test_create_correlation_rule_success() {
        let manager = Arc::new(RuleManager::new_empty());
        let state = Arc::new(RuleApiState::new(manager));

        let request = CreateCorrelationRuleRequest {
            rule_id: "corr-001".to_string(),
            name: "Correlation Rule".to_string(),
            primary_evidence_type: "network".to_string(),
            related_types: vec!["network".to_string()],
            conditions: vec![
                MetricCondition {
                    metric_name: "latency_ms".to_string(),
                    threshold: 100.0,
                    operator: ComparisonOperator::GreaterThan,
                },
                MetricCondition {
                    metric_name: "packet_loss_rate".to_string(),
                    threshold: 0.01,
                    operator: ComparisonOperator::GreaterThan,
                },
            ],
            conclusion_title: "Network issue".to_string(),
            severity: 8,
            enabled: true,
            description: String::new(),
            time_window_ms: Some(60000),
        };

        let (status, Json(body)) =
            create_correlation_rule_handler(State(state), Json(request)).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(body["rule_id"], "corr-001");
        assert_eq!(body["rule_type"], "correlation");
    }

    #[tokio::test]
    async fn test_create_advanced_rule_conflict() {
        let manager = Arc::new(RuleManager::new_empty());
        let state = Arc::new(RuleApiState::new(manager));

        let request = CreateStatisticalRuleRequest {
            rule_id: "stat-002".to_string(),
            name: "Stat Rule".to_string(),
            evidence_type: "network".to_string(),
            metric_name: "latency_ms".to_string(),
            anomaly_type: AnomalyType::SuddenSpike,
            window_secs: 60,
            threshold: 3.0,
            conclusion_title: "Statistical anomaly".to_string(),
            severity: 7,
            enabled: true,
            description: String::new(),
        };

        // First creation succeeds
        let (status, _) =
            create_statistical_rule_handler(State(Arc::clone(&state)), Json(request.clone())).await;
        assert_eq!(status, StatusCode::CREATED);

        // Second creation returns conflict
        let (status, _) = create_statistical_rule_handler(State(state), Json(request)).await;
        assert_eq!(status, StatusCode::CONFLICT);
    }

    #[test]
    fn test_api_response_success() {
        let response: ApiResponse<String> = ApiResponse::success("created".to_string());
        assert!(response.success);
        assert_eq!(response.data.as_deref(), Some("created"));
        assert!(response.error.is_none());
    }

    #[test]
    fn test_api_response_error() {
        let response: ApiResponse<String> = ApiResponse::error("not found".to_string());
        assert!(!response.success);
        assert!(response.data.is_none());
        assert!(response.error.is_some());
    }
}
