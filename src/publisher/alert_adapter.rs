//! 告警推送适配器
//!
//! 支持多渠道告警推送：Webhook、Kafka、Email等

use crate::types::alert::AlertInstance;
use async_trait::async_trait;
use lettre::message::{Mailbox, Message};
use lettre::transport::smtp::authentication::Credentials;
use lettre::transport::smtp::client::Tls;
use lettre::transport::smtp::AsyncSmtpTransport;
use lettre::AsyncTransport;
use lettre::Tokio1Executor;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Duration;
use tracing::{error, info, warn};

/// 推送渠道类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AlertChannelType {
    Webhook,
    Kafka,
    Email,
    Sms,
    DingTalk,
    WeChat,
}

impl AlertChannelType {
    pub fn as_str(&self) -> &'static str {
        match self {
            AlertChannelType::Webhook => "webhook",
            AlertChannelType::Kafka => "kafka",
            AlertChannelType::Email => "email",
            AlertChannelType::Sms => "sms",
            AlertChannelType::DingTalk => "dingtalk",
            AlertChannelType::WeChat => "wechat",
        }
    }
}

/// 渠道配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelConfig {
    pub name: String,
    #[serde(rename = "type")]
    pub channel_type: AlertChannelType,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(flatten)]
    pub config: HashMap<String, String>,
}

fn default_true() -> bool {
    true
}

/// Webhook 配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookConfig {
    pub url: String,
    #[serde(default = "default_webhook_method")]
    pub method: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    #[serde(default = "default_retry")]
    pub retry_count: u32,
    #[serde(default = "default_retry_interval")]
    pub retry_interval_ms: u64,
}

fn default_webhook_method() -> String {
    "POST".to_string()
}

fn default_timeout() -> u64 {
    30
}

fn default_retry() -> u32 {
    3
}

fn default_retry_interval() -> u64 {
    1000
}

/// 告警推送适配器接口
#[async_trait]
pub trait AlertAdapter: Send + Sync {
    /// 适配器名称
    fn name(&self) -> &str;

    /// 渠道类型
    fn channel_type(&self) -> AlertChannelType;

    /// 是否可用
    fn is_available(&self) -> bool;

    /// 推送告警
    async fn push(&self, alert: &AlertInstance) -> Result<(), AdapterError>;

    /// 健康检查
    async fn health_check(&self) -> Result<(), AdapterError>;
}

/// 适配器错误
#[derive(Debug, Clone)]
pub struct AdapterError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

impl AdapterError {
    pub fn new(code: &str, message: &str, retryable: bool) -> Self {
        Self {
            code: code.to_string(),
            message: message.to_string(),
            retryable,
        }
    }

    pub fn non_retryable(code: &str, message: &str) -> Self {
        Self::new(code, message, false)
    }

    pub fn retryable(code: &str, message: &str) -> Self {
        Self::new(code, message, true)
    }
}

impl std::fmt::Display for AdapterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "AdapterError[{}]: {} (retryable: {})",
            self.code, self.message, self.retryable
        )
    }
}

impl std::error::Error for AdapterError {}

/// Webhook 推送适配器
pub struct WebhookAdapter {
    config: WebhookConfig,
    client: reqwest::Client,
    name: String,
}

impl WebhookAdapter {
    pub fn new(name: &str, config: WebhookConfig) -> Result<Self, AdapterError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(config.timeout_secs))
            .build()
            .map_err(|e| AdapterError::non_retryable("CLIENT_BUILD_FAILED", &e.to_string()))?;

        Ok(Self {
            config,
            client,
            name: name.to_string(),
        })
    }

    /// 从配置创建
    pub fn from_config(name: &str, config: &HashMap<String, String>) -> Result<Self, AdapterError> {
        let url = config
            .get("url")
            .ok_or_else(|| AdapterError::non_retryable("MISSING_URL", "Webhook URL is required"))?;

        let mut headers = HashMap::new();
        if let Some(auth) = config.get("authorization") {
            headers.insert("Authorization".to_string(), auth.clone());
        }

        let webhook_config = WebhookConfig {
            url: url.clone(),
            method: config
                .get("method")
                .cloned()
                .unwrap_or_else(|| "POST".to_string()),
            headers,
            timeout_secs: config
                .get("timeout_secs")
                .and_then(|s| s.parse().ok())
                .unwrap_or(30),
            // 重试由全局 AlertConfig 控制，不再从 channel 配置解析
            retry_count: default_retry(),
            retry_interval_ms: default_retry_interval(),
        };

        Self::new(name, webhook_config)
    }
}

#[async_trait]
impl AlertAdapter for WebhookAdapter {
    fn name(&self) -> &str {
        &self.name
    }

    fn channel_type(&self) -> AlertChannelType {
        AlertChannelType::Webhook
    }

    fn is_available(&self) -> bool {
        // 简单检查 URL 是否有效
        !self.config.url.is_empty() && self.config.url.starts_with("http")
    }

    async fn push(&self, alert: &AlertInstance) -> Result<(), AdapterError> {
        let payload = build_webhook_payload(alert);
        let json_body = serde_json::to_string(&payload)
            .map_err(|e| AdapterError::non_retryable("SERIALIZE_FAILED", &e.to_string()))?;

        info!(
            "Pushing alert {} to webhook {}",
            alert.alert_id, self.config.url
        );

        let mut request = self
            .client
            .request(
                reqwest::Method::from_bytes(self.config.method.as_bytes())
                    .unwrap_or(reqwest::Method::POST),
                &self.config.url,
            )
            .header("Content-Type", "application/json")
            .header("X-Dedup-Key", &alert.dedup_key);

        // 添加自定义 headers
        for (key, value) in &self.config.headers {
            request = request.header(key, value);
        }

        let response = request.body(json_body).send().await.map_err(|e| {
            if e.is_timeout() {
                AdapterError::retryable("TIMEOUT", &e.to_string())
            } else {
                AdapterError::retryable("REQUEST_FAILED", &e.to_string())
            }
        })?;

        let status = response.status();
        if status.is_success() {
            info!(
                "Alert {} pushed successfully to webhook (status: {})",
                alert.alert_id, status
            );
            Ok(())
        } else {
            let body = response.text().await.unwrap_or_default();
            error!(
                "Failed to push alert {}: HTTP {} - {}",
                alert.alert_id, status, body
            );
            Err(AdapterError::non_retryable(
                &format!("HTTP_{}", status.as_u16()),
                &format!("HTTP error {}: {}", status, body),
            ))
        }
    }

    async fn health_check(&self) -> Result<(), AdapterError> {
        // 发送一个空的 GET 请求到 webhook 端点检查可用性
        // 或者检查 URL 格式正确性
        if !self.is_available() {
            return Err(AdapterError::non_retryable(
                "NOT_AVAILABLE",
                "Webhook URL is invalid or empty",
            ));
        }

        // 实际健康检查可以通过 HEAD 请求实现
        match self.client.head(&self.config.url).send().await {
            Ok(_) => Ok(()),
            Err(e) => Err(AdapterError::retryable(
                "HEALTH_CHECK_FAILED",
                &e.to_string(),
            )),
        }
    }
}

/// DingTalk 推送配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DingTalkConfig {
    pub url: String,
    pub secret: Option<String>,
    #[serde(default = "default_dingtalk_msg_type")]
    pub msg_type: String,
    #[serde(default)]
    pub at_mobiles: Vec<String>,
    #[serde(default)]
    pub at_all: bool,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
}

fn default_dingtalk_msg_type() -> String {
    "text".to_string()
}

/// DingTalk 推送适配器
pub struct DingTalkAdapter {
    config: DingTalkConfig,
    client: reqwest::Client,
    name: String,
}

impl DingTalkAdapter {
    pub fn new(name: &str, config: DingTalkConfig) -> Result<Self, AdapterError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(config.timeout_secs))
            .build()
            .map_err(|e| AdapterError::non_retryable("CLIENT_BUILD_FAILED", &e.to_string()))?;

        Ok(Self {
            config,
            client,
            name: name.to_string(),
        })
    }

    pub fn from_config(name: &str, config: &HashMap<String, String>) -> Result<Self, AdapterError> {
        let url = config.get("url").ok_or_else(|| {
            AdapterError::non_retryable("MISSING_URL", "DingTalk URL is required")
        })?;

        let msg_type = config
            .get("msg_type")
            .cloned()
            .unwrap_or_else(|| "text".to_string());
        if !matches!(msg_type.as_str(), "text" | "markdown") {
            return Err(AdapterError::non_retryable(
                "UNSUPPORTED_MSG_TYPE",
                &format!("DingTalk msg_type '{}' is not supported", msg_type),
            ));
        }

        let at_mobiles: Vec<String> = config
            .get("at_mobiles")
            .map(|s| s.split(',').map(|s| s.trim().to_string()).collect())
            .unwrap_or_default();

        let dingtalk_config = DingTalkConfig {
            url: url.clone(),
            secret: config.get("secret").cloned(),
            msg_type,
            at_mobiles,
            at_all: config
                .get("at_all")
                .map(|s| s.eq_ignore_ascii_case("true"))
                .unwrap_or(false),
            timeout_secs: config
                .get("timeout_secs")
                .and_then(|s| s.parse().ok())
                .unwrap_or(30),
        };

        Self::new(name, dingtalk_config)
    }

    fn build_text_content(&self, alert: &AlertInstance) -> String {
        format!(
            "告警标题: {}\n严重度: {}\n根因: {}\n建议: {}\n去重键: {}\n",
            alert.title, alert.severity, alert.root_cause, alert.suggestion, alert.dedup_key
        )
    }

    fn build_markdown_content(&self, alert: &AlertInstance) -> (String, String) {
        let title = alert.title.clone();
        let text = format!(
            "## {}\n\n**严重度**: {}\n\n**根因**: {}\n\n**建议**: {}\n\n**去重键**: {}\n",
            alert.title, alert.severity, alert.root_cause, alert.suggestion, alert.dedup_key
        );
        (title, text)
    }

    fn sign(secret: &str, timestamp: &str) -> Result<String, AdapterError> {
        use base64::Engine as _;
        use hmac::Mac;

        let sign_string = format!("{}\n{}", timestamp, secret);
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes())
            .map_err(|e| AdapterError::non_retryable("HMAC_INIT_FAILED", &e.to_string()))?;
        mac.update(sign_string.as_bytes());
        let result = mac.finalize();
        let bytes = result.into_bytes();
        let base64_str = base64::engine::general_purpose::STANDARD.encode(bytes);
        Ok(Self::url_encode(&base64_str))
    }

    fn url_encode(input: &str) -> String {
        let mut encoded = String::new();
        for ch in input.chars() {
            match ch {
                'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' | '.' | '~' => encoded.push(ch),
                ' ' => encoded.push_str("%20"),
                '+' => encoded.push_str("%2B"),
                '/' => encoded.push_str("%2F"),
                '=' => encoded.push_str("%3D"),
                _ => {
                    for b in ch.encode_utf8(&mut [0; 4]).bytes() {
                        encoded.push_str(&format!("%{:02X}", b));
                    }
                }
            }
        }
        encoded
    }

    async fn push_with_secret(
        &self,
        alert: &AlertInstance,
        secret: &str,
    ) -> Result<(), AdapterError> {
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| AdapterError::non_retryable("SYSTEM_TIME_ERROR", &e.to_string()))?
            .as_millis() as u64;

        let timestamp_str = timestamp.to_string();
        let sign = Self::sign(secret, &timestamp_str)?;
        let separator = if self.config.url.contains('?') {
            "&"
        } else {
            "?"
        };
        let url = format!(
            "{}{}timestamp={}&sign={}",
            self.config.url, separator, timestamp, sign
        );

        let body = self.build_body(alert)?;

        let response = self
            .client
            .post(&url)
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    AdapterError::retryable("TIMEOUT", &e.to_string())
                } else {
                    AdapterError::retryable("REQUEST_FAILED", &e.to_string())
                }
            })?;

        DingTalkAdapter::handle_response(response, alert).await
    }

    async fn push_without_secret(&self, alert: &AlertInstance) -> Result<(), AdapterError> {
        let body = self.build_body(alert)?;

        let response = self
            .client
            .post(&self.config.url)
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    AdapterError::retryable("TIMEOUT", &e.to_string())
                } else {
                    AdapterError::retryable("REQUEST_FAILED", &e.to_string())
                }
            })?;

        DingTalkAdapter::handle_response(response, alert).await
    }

    fn build_body(&self, alert: &AlertInstance) -> Result<serde_json::Value, AdapterError> {
        match self.config.msg_type.as_str() {
            "markdown" => {
                let (title, text) = self.build_markdown_content(alert);
                Ok(serde_json::json!({
                    "msgtype": "markdown",
                    "markdown": {
                        "title": title,
                        "text": text
                    },
                    "at": {
                        "atMobiles": self.config.at_mobiles,
                        "isAtAll": self.config.at_all
                    }
                }))
            }
            "text" => {
                let content = self.build_text_content(alert);
                Ok(serde_json::json!({
                    "msgtype": "text",
                    "text": {
                        "content": content
                    },
                    "at": {
                        "atMobiles": self.config.at_mobiles,
                        "isAtAll": self.config.at_all
                    }
                }))
            }
            _ => Err(AdapterError::non_retryable(
                "UNSUPPORTED_MSG_TYPE",
                &format!("msg_type '{}' not supported", self.config.msg_type),
            )),
        }
    }

    async fn handle_response(
        response: reqwest::Response,
        alert: &AlertInstance,
    ) -> Result<(), AdapterError> {
        let status = response.status();
        let body_text = response.text().await.unwrap_or_default();

        if !status.is_success() {
            return Err(AdapterError::non_retryable(
                &format!("HTTP_{}", status.as_u16()),
                &format!("HTTP error {}: {}", status, body_text),
            ));
        }

        // 尝试解析钉钉返回的 JSON
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&body_text) {
            if let Some(errcode) = json.get("errcode").and_then(|v| v.as_i64()) {
                if errcode != 0 {
                    let errmsg = json
                        .get("errmsg")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown");
                    // 限流等错误可重试 (130101 等)
                    let retryable = errcode == 130101 || (130100..130200).contains(&errcode);
                    return Err(AdapterError::new(
                        &format!("DINGTALK_ERR_{}", errcode),
                        &format!("DingTalk error {}: {}", errcode, errmsg),
                        retryable,
                    ));
                }
            }
        }

        info!("Alert {} pushed successfully to DingTalk", alert.alert_id);
        Ok(())
    }
}

#[async_trait]
impl AlertAdapter for DingTalkAdapter {
    fn name(&self) -> &str {
        &self.name
    }

    fn channel_type(&self) -> AlertChannelType {
        AlertChannelType::DingTalk
    }

    fn is_available(&self) -> bool {
        !self.config.url.is_empty() && self.config.url.starts_with("http")
    }

    async fn push(&self, alert: &AlertInstance) -> Result<(), AdapterError> {
        if let Some(secret) = &self.config.secret {
            self.push_with_secret(alert, secret).await
        } else {
            self.push_without_secret(alert).await
        }
    }

    async fn health_check(&self) -> Result<(), AdapterError> {
        if !self.is_available() {
            return Err(AdapterError::non_retryable(
                "NOT_AVAILABLE",
                "DingTalk URL is invalid or empty",
            ));
        }
        Ok(())
    }
}

/// 企业微信推送配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WeChatWorkConfig {
    pub url: String,
    #[serde(default = "default_wechat_msg_type")]
    pub msg_type: String,
    #[serde(default)]
    pub mentioned_list: Vec<String>,
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
}

fn default_wechat_msg_type() -> String {
    "text".to_string()
}

/// 企业微信推送适配器
pub struct WeChatWorkAdapter {
    config: WeChatWorkConfig,
    client: reqwest::Client,
    name: String,
}

impl WeChatWorkAdapter {
    pub fn new(name: &str, config: WeChatWorkConfig) -> Result<Self, AdapterError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(config.timeout_secs))
            .build()
            .map_err(|e| AdapterError::non_retryable("CLIENT_BUILD_FAILED", &e.to_string()))?;

        Ok(Self {
            config,
            client,
            name: name.to_string(),
        })
    }

    pub fn from_config(name: &str, config: &HashMap<String, String>) -> Result<Self, AdapterError> {
        let url = config.get("url").ok_or_else(|| {
            AdapterError::non_retryable("MISSING_URL", "WeChat Work URL is required")
        })?;

        let msg_type = config
            .get("msg_type")
            .cloned()
            .unwrap_or_else(|| "text".to_string());
        if !matches!(msg_type.as_str(), "text" | "markdown") {
            return Err(AdapterError::non_retryable(
                "UNSUPPORTED_MSG_TYPE",
                &format!("WeChat msg_type '{}' is not supported", msg_type),
            ));
        }

        let mentioned_list: Vec<String> = config
            .get("mentioned_list")
            .map(|s| s.split(',').map(|s| s.trim().to_string()).collect())
            .unwrap_or_default();

        let wechat_config = WeChatWorkConfig {
            url: url.clone(),
            msg_type,
            mentioned_list,
            timeout_secs: config
                .get("timeout_secs")
                .and_then(|s| s.parse().ok())
                .unwrap_or(30),
        };

        Self::new(name, wechat_config)
    }
}

#[async_trait]
impl AlertAdapter for WeChatWorkAdapter {
    fn name(&self) -> &str {
        &self.name
    }

    fn channel_type(&self) -> AlertChannelType {
        AlertChannelType::WeChat
    }

    fn is_available(&self) -> bool {
        !self.config.url.is_empty() && self.config.url.starts_with("http")
    }

    async fn push(&self, alert: &AlertInstance) -> Result<(), AdapterError> {
        let content = format!(
            "告警标题: {}\n严重度: {}\n根因: {}\n建议: {}\n去重键: {}\n",
            alert.title, alert.severity, alert.root_cause, alert.suggestion, alert.dedup_key
        );

        let body = match self.config.msg_type.as_str() {
            "markdown" => serde_json::json!({
                "msgtype": "markdown",
                "markdown": {
                    "content": format!(
                        "## {}\n\n**严重度**: {}\n\n**根因**: {}\n\n**建议**: {}\n\n**去重键**: {}\n",
                        alert.title, alert.severity, alert.root_cause, alert.suggestion, alert.dedup_key
                    )
                }
            }),
            "text" => serde_json::json!({
                "msgtype": "text",
                "text": {
                    "content": content,
                    "mentioned_list": self.config.mentioned_list
                }
            }),
            _ => {
                return Err(AdapterError::non_retryable(
                    "UNSUPPORTED_MSG_TYPE",
                    &format!("WeChat msg_type '{}' not supported", self.config.msg_type),
                ))
            }
        };

        let response = self
            .client
            .post(&self.config.url)
            .header("Content-Type", "application/json")
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    AdapterError::retryable("TIMEOUT", &e.to_string())
                } else {
                    AdapterError::retryable("REQUEST_FAILED", &e.to_string())
                }
            })?;

        let status = response.status();
        let body_text = response.text().await.unwrap_or_default();

        if !status.is_success() {
            return Err(AdapterError::non_retryable(
                &format!("HTTP_{}", status.as_u16()),
                &format!("HTTP error {}: {}", status, body_text),
            ));
        }

        // 企业微信返回 errcode
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&body_text) {
            if let Some(errcode) = json.get("errcode").and_then(|v| v.as_i64()) {
                if errcode != 0 {
                    let errmsg = json
                        .get("errmsg")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown");
                    return Err(AdapterError::non_retryable(
                        &format!("WECHAT_ERR_{}", errcode),
                        &format!("WeChat Work error {}: {}", errcode, errmsg),
                    ));
                }
            }
        }

        info!(
            "Alert {} pushed successfully to WeChat Work",
            alert.alert_id
        );
        Ok(())
    }

    async fn health_check(&self) -> Result<(), AdapterError> {
        if !self.is_available() {
            return Err(AdapterError::non_retryable(
                "NOT_AVAILABLE",
                "WeChat Work URL is invalid or empty",
            ));
        }
        Ok(())
    }
}

/// Email TLS 模式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmailTlsMode {
    /// 明文 SMTP（仅推荐可信本地环境）
    None,
    /// STARTTLS（默认）
    Starttls,
    /// 隐式 TLS（SMTP over TLS，465 端口）
    Tls,
}

impl EmailTlsMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            EmailTlsMode::None => "none",
            EmailTlsMode::Starttls => "starttls",
            EmailTlsMode::Tls => "tls",
        }
    }
}

impl std::str::FromStr for EmailTlsMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "none" => Ok(EmailTlsMode::None),
            "starttls" => Ok(EmailTlsMode::Starttls),
            "tls" => Ok(EmailTlsMode::Tls),
            _ => Err(format!("Unknown TLS mode: {}", s)),
        }
    }
}

/// Email 推送配置
#[derive(Debug, Clone)]
pub struct EmailConfig {
    pub smtp_host: String,
    pub smtp_port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub from: String,
    pub to: Vec<String>,
    pub tls: EmailTlsMode,
    pub timeout_secs: u64,
    pub subject_prefix: String,
}

impl EmailConfig {
    /// 从 HashMap 解析配置，兼容 smtp_server 旧 host key
    pub fn from_config(config: &HashMap<String, String>) -> Result<Self, AdapterError> {
        let smtp_host = config
            .get("smtp_host")
            .or_else(|| config.get("smtp_server"))
            .ok_or_else(|| AdapterError::non_retryable("MISSING_HOST", "smtp_host is required"))?
            .clone();

        let tls = config
            .get("tls")
            .map(|s| {
                s.parse::<EmailTlsMode>()
                    .map_err(|e| AdapterError::non_retryable("INVALID_TLS", &e))
            })
            .unwrap_or(Ok(EmailTlsMode::Starttls))?;

        let default_port = if tls == EmailTlsMode::Tls {
            465
        } else if tls == EmailTlsMode::None {
            25
        } else {
            587
        };
        let smtp_port = config
            .get("smtp_port")
            .and_then(|s| s.parse().ok())
            .unwrap_or(default_port);

        let username = config.get("username").filter(|s| !s.is_empty()).cloned();

        let env_password =
            crate::utils::env::var_legacy("PODFLOW_SMTP_PASSWORD", "NUTS_SMTP_PASSWORD");
        let password = resolve_password(
            config.get("password").map(|s| s.as_str()),
            env_password.as_deref(),
        );

        if username.is_some() && password.is_none() {
            return Err(AdapterError::non_retryable(
                "MISSING_PASSWORD",
                "SMTP password is required when username is set",
            ));
        }

        let from = config
            .get("from")
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AdapterError::non_retryable("MISSING_FROM", "from is required"))?
            .clone();

        let to: Vec<String> = config
            .get("to")
            .map(|s| {
                s.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let subject_prefix = config
            .get("subject_prefix")
            .cloned()
            .unwrap_or_else(|| "[PodFlow] ".to_string());

        let timeout_secs = config
            .get("timeout_secs")
            .and_then(|s| s.parse().ok())
            .unwrap_or(30);

        Ok(EmailConfig {
            smtp_host,
            smtp_port,
            username,
            password,
            from,
            to,
            tls,
            timeout_secs,
            subject_prefix,
        })
    }
}

/// 解析 SMTP 密码优先级：配置 > PODFLOW_SMTP_PASSWORD > NUTS_SMTP_PASSWORD。
/// 以纯函数形式实现，便于单元测试。
pub fn resolve_password(
    config_password: Option<&str>,
    env_password: Option<&str>,
) -> Option<String> {
    if let Some(p) = config_password {
        if !p.is_empty() {
            return Some(p.to_string());
        }
    }
    env_password.map(|s| s.to_string())
}

/// Email 告警适配器
pub struct EmailAdapter {
    name: String,
    config: EmailConfig,
    transport: AsyncSmtpTransport<Tokio1Executor>,
}

impl EmailAdapter {
    /// 从配置创建 Email 适配器
    pub fn from_config(name: &str, config: &HashMap<String, String>) -> Result<Self, AdapterError> {
        let email_config = EmailConfig::from_config(config)?;
        let transport = Self::build_transport(&email_config)?;

        Ok(Self {
            name: name.to_string(),
            config: email_config,
            transport,
        })
    }

    /// 构造 SMTP 传输
    fn build_transport(
        config: &EmailConfig,
    ) -> Result<AsyncSmtpTransport<Tokio1Executor>, AdapterError> {
        let mut builder = match config.tls {
            EmailTlsMode::None => {
                AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&config.smtp_host)
                    .port(config.smtp_port)
                    .tls(Tls::None)
            }
            EmailTlsMode::Starttls => {
                AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&config.smtp_host)
                    .map_err(|e| AdapterError::non_retryable("SMTP_BUILD_FAILED", &e.to_string()))?
                    .port(config.smtp_port)
            }
            EmailTlsMode::Tls => AsyncSmtpTransport::<Tokio1Executor>::relay(&config.smtp_host)
                .map_err(|e| AdapterError::non_retryable("SMTP_BUILD_FAILED", &e.to_string()))?
                .port(config.smtp_port),
        };

        builder = builder.timeout(Some(Duration::from_secs(config.timeout_secs)));

        if let (Some(username), Some(password)) = (&config.username, &config.password) {
            builder = builder.credentials(Credentials::new(username.clone(), password.clone()));
        }

        Ok(builder.build())
    }

    /// 构建要发送的邮件
    pub fn build_message(&self, alert: &AlertInstance) -> Result<Message, AdapterError> {
        let from: Mailbox = self.config.from.parse().map_err(|e| {
            AdapterError::non_retryable("INVALID_RECIPIENT", &format!("from: {}", e))
        })?;

        if self.config.to.is_empty() {
            return Err(AdapterError::non_retryable(
                "INVALID_RECIPIENT",
                "No recipients configured",
            ));
        }

        let to: Vec<Mailbox> = self
            .config
            .to
            .iter()
            .map(|addr| {
                addr.parse::<Mailbox>().map_err(|e| {
                    AdapterError::non_retryable("INVALID_RECIPIENT", &format!("to: {}", e))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;

        let subject = format!("{}{}", self.config.subject_prefix, alert.title);
        let body = format!(
            "Severity: {}\nStatus: {}\nTitle: {}\nDescription: {}\nRoot Cause: {}\nSuggestion: {}\nTask ID: {}\nDedup Key: {}\n",
            alert.severity,
            alert.status,
            alert.title,
            alert.description,
            alert.root_cause,
            alert.suggestion,
            alert.task_id,
            alert.dedup_key
        );

        let mut builder = Message::builder().from(from).subject(subject);
        for recipient in to {
            builder = builder.to(recipient);
        }
        builder
            .body(body)
            .map_err(|e| AdapterError::non_retryable("BUILD_MESSAGE_FAILED", &e.to_string()))
    }
}

#[async_trait]
impl AlertAdapter for EmailAdapter {
    fn name(&self) -> &str {
        &self.name
    }

    fn channel_type(&self) -> AlertChannelType {
        AlertChannelType::Email
    }

    fn is_available(&self) -> bool {
        !self.config.smtp_host.is_empty()
            && !self.config.from.is_empty()
            && !self.config.to.is_empty()
    }

    async fn push(&self, alert: &AlertInstance) -> Result<(), AdapterError> {
        let message = self.build_message(alert)?;

        info!(
            "Pushing alert {} to email via {}:{}",
            alert.alert_id, self.config.smtp_host, self.config.smtp_port
        );

        match self.transport.send(message).await {
            Ok(_) => {
                info!("Alert {} pushed successfully to email", alert.alert_id);
                Ok(())
            }
            Err(e) => {
                let code = if e.is_timeout() {
                    "SMTP_TIMEOUT"
                } else if e.is_permanent() {
                    "SMTP_PERMANENT"
                } else {
                    "SMTP_SEND_FAILED"
                };
                let message = e.to_string();
                let retryable = !e.is_permanent();

                if retryable {
                    error!(
                        "Failed to push alert {} to {}: {} - {}",
                        alert.alert_id, self.config.smtp_host, code, message
                    );
                    Err(AdapterError::retryable(code, &message))
                } else {
                    error!(
                        "Failed to push alert {} to {}: {} - {}",
                        alert.alert_id, self.config.smtp_host, code, message
                    );
                    Err(AdapterError::non_retryable(code, &message))
                }
            }
        }
    }

    async fn health_check(&self) -> Result<(), AdapterError> {
        if !self.is_available() {
            return Err(AdapterError::non_retryable(
                "NOT_AVAILABLE",
                "Email adapter is not available: missing host, from or recipients",
            ));
        }

        match tokio::time::timeout(
            Duration::from_secs(self.config.timeout_secs),
            self.transport.test_connection(),
        )
        .await
        {
            Ok(Ok(true)) => Ok(()),
            Ok(Ok(false)) => Err(AdapterError::non_retryable(
                "HEALTH_CHECK_FAILED",
                "SMTP test connection returned false",
            )),
            Ok(Err(e)) => Err(AdapterError::retryable(
                "HEALTH_CHECK_FAILED",
                &e.to_string(),
            )),
            Err(_) => Err(AdapterError::retryable(
                "HEALTH_CHECK_TIMEOUT",
                "SMTP health check timed out",
            )),
        }
    }
}

/// 根据渠道类型和配置创建适配器
pub fn create_adapter(
    name: &str,
    config: &ChannelConfig,
) -> Result<Box<dyn AlertAdapter>, AdapterError> {
    match config.channel_type {
        AlertChannelType::Webhook => {
            let adapter = WebhookAdapter::from_config(name, &config.config)?;
            Ok(Box::new(adapter))
        }
        AlertChannelType::DingTalk => {
            let adapter = DingTalkAdapter::from_config(name, &config.config)?;
            Ok(Box::new(adapter))
        }
        AlertChannelType::WeChat => {
            let adapter = WeChatWorkAdapter::from_config(name, &config.config)?;
            Ok(Box::new(adapter))
        }
        AlertChannelType::Kafka => Err(AdapterError::non_retryable(
            "UNSUPPORTED_CHANNEL",
            "Kafka channel is not supported yet",
        )),
        AlertChannelType::Email => {
            let adapter = EmailAdapter::from_config(name, &config.config)?;
            Ok(Box::new(adapter))
        }
        AlertChannelType::Sms => Err(AdapterError::non_retryable(
            "UNSUPPORTED_CHANNEL",
            "SMS channel is not supported yet",
        )),
    }
}

/// Webhook 告警 Payload 结构
#[derive(Debug, Serialize, Deserialize)]
pub struct WebhookPayload {
    pub version: String,
    pub alert_id: String,
    pub rule_id: String,
    pub task_id: String,
    pub severity: String,
    pub status: String,
    pub title: String,
    pub description: String,
    pub root_cause: String,
    pub suggestion: String,
    pub triggered_at: i64,
    pub labels: HashMap<String, String>,
    pub evidence_refs: Vec<String>,
    pub dedup_key: String,
}

fn build_webhook_payload(alert: &AlertInstance) -> WebhookPayload {
    WebhookPayload {
        version: "v1.0".to_string(),
        alert_id: alert.alert_id.clone(),
        rule_id: alert.rule_id.clone(),
        task_id: alert.task_id.clone(),
        severity: alert.severity.to_string(),
        status: alert.status.to_string(),
        title: alert.title.clone(),
        description: alert.description.clone(),
        root_cause: alert.root_cause.clone(),
        suggestion: alert.suggestion.clone(),
        triggered_at: alert.triggered_at,
        labels: alert.labels.clone(),
        evidence_refs: alert.evidence_refs.clone(),
        dedup_key: alert.dedup_key.clone(),
    }
}

/// 告警推送路由器
pub struct AlertRouter {
    /// 注册的适配器
    adapters: HashMap<String, Box<dyn AlertAdapter>>,
    /// 默认适配器
    default_adapter: Option<String>,
}

impl AlertRouter {
    /// 创建新的路由器
    pub fn new() -> Self {
        Self {
            adapters: HashMap::new(),
            default_adapter: None,
        }
    }

    /// 注册适配器
    pub fn register(&mut self, name: &str, adapter: Box<dyn AlertAdapter>) {
        let channel_type = adapter.channel_type();
        self.adapters.insert(name.to_string(), adapter);
        info!("Registered alert adapter: {} ({:?})", name, channel_type);
    }

    /// 注册具体的适配器实例
    pub fn register_adapter<A: AlertAdapter + 'static>(&mut self, name: &str, adapter: A) {
        self.register(name, Box::new(adapter));
    }

    /// 设置默认适配器
    pub fn set_default(&mut self, name: &str) -> Result<(), String> {
        if self.adapters.contains_key(name) {
            self.default_adapter = Some(name.to_string());
            Ok(())
        } else {
            Err(format!("Adapter {} not found", name))
        }
    }

    /// 获取适配器
    pub fn get_adapter(&self, name: &str) -> Option<&dyn AlertAdapter> {
        self.adapters.get(name).map(|a| a.as_ref())
    }

    /// 推送告警到指定渠道
    pub async fn push_to(&self, channel: &str, alert: &AlertInstance) -> Result<(), AdapterError> {
        let adapter = self.adapters.get(channel).ok_or_else(|| {
            AdapterError::non_retryable(
                "CHANNEL_NOT_FOUND",
                &format!("Channel {} not found", channel),
            )
        })?;

        adapter.push(alert).await
    }

    /// 推送告警到多个渠道
    pub async fn push_to_channels(
        &self,
        channels: &[String],
        alert: &AlertInstance,
    ) -> Vec<(String, Result<(), AdapterError>)> {
        let mut results = Vec::new();

        for channel in channels {
            let result = self.push_to(channel, alert).await;
            results.push((channel.clone(), result));
        }

        results
    }

    /// 使用默认适配器推送
    pub async fn push(&self, alert: &AlertInstance) -> Result<(), AdapterError> {
        let default = self.default_adapter.as_ref().ok_or_else(|| {
            AdapterError::non_retryable("NO_DEFAULT", "No default adapter configured")
        })?;

        self.push_to(default, alert).await
    }

    /// 执行健康检查
    pub async fn health_check(&self) -> HashMap<String, Result<(), AdapterError>> {
        let mut results = HashMap::new();

        for (name, adapter) in &self.adapters {
            let result = adapter.health_check().await;
            results.insert(name.clone(), result);
        }

        results
    }

    /// 获取可用适配器列表
    pub fn available_adapters(&self) -> Vec<(String, AlertChannelType)> {
        self.adapters
            .iter()
            .filter(|(_, a)| a.is_available())
            .map(|(name, a)| (name.clone(), a.channel_type()))
            .collect()
    }

    /// 获取所有已注册的渠道名称
    pub fn channel_names(&self) -> Vec<String> {
        self.adapters.keys().cloned().collect()
    }
}

impl Default for AlertRouter {
    fn default() -> Self {
        Self::new()
    }
}

/// 创建带重试的推送器
pub struct RetryingAlertPusher {
    router: AlertRouter,
    max_retries: u32,
    retry_interval_ms: u64,
}

impl RetryingAlertPusher {
    pub fn new(router: AlertRouter, max_retries: u32, retry_interval_ms: u64) -> Self {
        Self {
            router,
            max_retries,
            retry_interval_ms,
        }
    }

    /// 推送告警（带重试）
    pub async fn push_with_retry(
        &self,
        channel: &str,
        alert: &AlertInstance,
    ) -> Result<(), AdapterError> {
        let mut last_error = None;

        for attempt in 0..=self.max_retries {
            if attempt > 0 {
                info!(
                    "Retrying alert {} push to {} (attempt {})",
                    alert.alert_id, channel, attempt
                );
                tokio::time::sleep(Duration::from_millis(self.retry_interval_ms)).await;
            }

            match self.router.push_to(channel, alert).await {
                Ok(()) => return Ok(()),
                Err(e) => {
                    if !e.retryable || attempt == self.max_retries {
                        return Err(e);
                    }
                    warn!(
                        "Push failed (retryable), will retry: {} - {}",
                        e.code, e.message
                    );
                    last_error = Some(e);
                }
            }
        }

        Err(last_error
            .unwrap_or_else(|| AdapterError::non_retryable("MAX_RETRIES", "Max retries exceeded")))
    }

    /// 对指定渠道逐一推送，未知渠道会报错但不阻断其他渠道。
    pub async fn push_channels_with_retry(
        &self,
        channels: &[String],
        alert: &AlertInstance,
    ) -> Vec<(String, Result<(), AdapterError>)> {
        let mut results = Vec::new();

        for channel in channels {
            let result = self.push_with_retry(channel, alert).await;
            results.push((channel.clone(), result));
        }

        results
    }

    /// 对所有已注册渠道逐一推送，失败不阻断其他渠道
    pub async fn push_all_with_retry(
        &self,
        alert: &AlertInstance,
    ) -> Vec<(String, Result<(), AdapterError>)> {
        let channels = self.router.channel_names();
        self.push_channels_with_retry(&channels, alert).await
    }
}

/// 创建默认的告警推送路由器（带 webhook 适配器）
pub fn create_default_router(webhook_url: &str) -> Result<AlertRouter, AdapterError> {
    let mut router = AlertRouter::new();

    // 创建 webhook 适配器
    let config = WebhookConfig {
        url: webhook_url.to_string(),
        method: "POST".to_string(),
        headers: HashMap::new(),
        timeout_secs: 30,
        retry_count: 3,
        retry_interval_ms: 1000,
    };

    let webhook = WebhookAdapter::new("webhook", config)?;
    router.register("webhook", Box::new(webhook));
    router
        .set_default("webhook")
        .map_err(|e| AdapterError::non_retryable("SETUP_FAILED", &e))?;

    Ok(router)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::alert::{AlertSeverity, AlertStatus};
    use axum::{routing::post, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::net::TcpListener;

    fn create_test_alert() -> AlertInstance {
        AlertInstance {
            alert_id: "alert-1".to_string(),
            rule_id: "rule-1".to_string(),
            task_id: "task-1".to_string(),
            severity: AlertSeverity::High,
            status: AlertStatus::Firing,
            title: "Test Alert".to_string(),
            description: "Test description".to_string(),
            root_cause: "Test root cause".to_string(),
            suggestion: "Test suggestion".to_string(),
            triggered_at: 1234567890,
            resolved_at: None,
            acknowledged_at: None,
            labels: HashMap::new(),
            evidence_refs: vec!["e1".to_string()],
            dedup_key: "task-1-1000".to_string(),
            channels: vec![],
        }
    }

    struct MockAdapter {
        name: String,
        calls: AtomicUsize,
        should_fail: bool,
        retryable: bool,
    }

    #[async_trait]
    impl AlertAdapter for MockAdapter {
        fn name(&self) -> &str {
            &self.name
        }

        fn channel_type(&self) -> AlertChannelType {
            AlertChannelType::Webhook
        }

        fn is_available(&self) -> bool {
            true
        }

        async fn push(&self, _alert: &AlertInstance) -> Result<(), AdapterError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.should_fail {
                return Err(if self.retryable {
                    AdapterError::retryable("MOCK_RETRYABLE", "mock retryable error")
                } else {
                    AdapterError::non_retryable("MOCK_FAIL", "mock non-retryable error")
                });
            }
            Ok(())
        }

        async fn health_check(&self) -> Result<(), AdapterError> {
            Ok(())
        }
    }

    #[test]
    fn test_webhook_config_default() {
        let config = WebhookConfig {
            url: "http://example.com/webhook".to_string(),
            method: default_webhook_method(),
            headers: HashMap::new(),
            timeout_secs: default_timeout(),
            retry_count: default_retry(),
            retry_interval_ms: default_retry_interval(),
        };

        assert_eq!(config.method, "POST");
        assert_eq!(config.timeout_secs, 30);
    }

    #[test]
    fn test_alert_router() {
        let mut router = AlertRouter::new();

        // 创建一个 mock webhook 配置
        let config = WebhookConfig {
            url: "http://test.com/webhook".to_string(),
            method: "POST".to_string(),
            headers: HashMap::new(),
            timeout_secs: 5,
            retry_count: 1,
            retry_interval_ms: 100,
        };

        let adapter = WebhookAdapter::new("test-webhook", config).unwrap();
        router.register("test", Box::new(adapter));

        assert!(router.get_adapter("test").is_some());
        assert!(router.get_adapter("nonexistent").is_none());
    }

    #[tokio::test]
    async fn test_webhook_adapter_dedup_key() {
        let received = Arc::new(std::sync::Mutex::new(None));
        let received_clone = received.clone();

        let app = Router::new().route(
            "/webhook",
            post(
                move |headers: axum::http::HeaderMap, body: String| async move {
                    let dedup_key = headers
                        .get("X-Dedup-Key")
                        .and_then(|v| v.to_str().ok())
                        .map(|s| s.to_string());
                    let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
                    *received_clone.lock().unwrap() = Some((dedup_key, parsed));
                    "ok"
                },
            ),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        // 等待服务启动
        tokio::time::sleep(Duration::from_millis(100)).await;

        let config = WebhookConfig {
            url: format!("http://{}/webhook", addr),
            method: "POST".to_string(),
            headers: HashMap::new(),
            timeout_secs: 5,
            retry_count: 1,
            retry_interval_ms: 100,
        };

        let adapter = WebhookAdapter::new("test-webhook", config).unwrap();
        let alert = create_test_alert();
        adapter.push(&alert).await.unwrap();

        let (dedup_key, parsed) = received.lock().unwrap().take().unwrap();
        assert_eq!(dedup_key, Some("task-1-1000".to_string()));
        assert_eq!(parsed["alert_id"], "alert-1");
        assert_eq!(parsed["dedup_key"], "task-1-1000");
        assert_eq!(parsed["severity"], "high");
    }

    #[tokio::test]
    async fn test_dingtalk_without_secret() {
        let received = Arc::new(std::sync::Mutex::new(None));
        let received_clone = received.clone();

        let app = Router::new().route(
            "/dingtalk",
            post(move |body: String| async move {
                *received_clone.lock().unwrap() = Some(body);
                "{\"errcode\":0,\"errmsg\":\"ok\"}"
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        let config = DingTalkConfig {
            url: format!("http://{}/dingtalk", addr),
            secret: None,
            msg_type: "text".to_string(),
            at_mobiles: vec!["13800138000".to_string()],
            at_all: false,
            timeout_secs: 30,
        };

        let adapter = DingTalkAdapter::new("test-dingtalk", config).unwrap();
        let alert = create_test_alert();
        adapter.push(&alert).await.unwrap();

        let body = received.lock().unwrap().take().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["msgtype"], "text");
        assert!(parsed["text"]["content"]
            .as_str()
            .unwrap()
            .contains("Test Alert"));
        assert!(parsed["at"]["atMobiles"][0] == "13800138000");
    }

    #[tokio::test]
    async fn test_dingtalk_markdown() {
        let received = Arc::new(std::sync::Mutex::new(None));
        let received_clone = received.clone();

        let app = Router::new().route(
            "/dingtalk",
            post(move |body: String| async move {
                *received_clone.lock().unwrap() = Some(body);
                "{\"errcode\":0,\"errmsg\":\"ok\"}"
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        let config = DingTalkConfig {
            url: format!("http://{}/dingtalk", addr),
            secret: None,
            msg_type: "markdown".to_string(),
            at_mobiles: vec![],
            at_all: false,
            timeout_secs: 5,
        };

        let adapter = DingTalkAdapter::new("test-dingtalk-md", config).unwrap();
        let alert = create_test_alert();
        adapter.push(&alert).await.unwrap();

        let body = received.lock().unwrap().take().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["msgtype"], "markdown");
        assert!(parsed["markdown"]["text"]
            .as_str()
            .unwrap()
            .contains("Test Alert"));
    }

    #[test]
    fn test_dingtalk_sign_fixed_vector() {
        // 固定 secret/timestamp 向量，防止 base64/HMAC 算法回归。
        // 计算方式：base64(hmac_sha256("{timestamp}\n{secret}", secret))
        // 再对 base64 结果做钉钉风格的 URL 编码。
        let sign = DingTalkAdapter::sign("SECabc", "1712345678901").unwrap();
        assert_eq!(
            sign, "o%2FszADMHNz7WxVg3PS4pZYj4uOYhwZ2W01ODFQ7HwbU%3D",
            "DingTalk sign fixed vector mismatch"
        );
    }

    #[tokio::test]
    async fn test_dingtalk_with_secret_sign() {
        let secret = "SECabc".to_string();
        let secret_clone = secret.clone();
        let received_url = Arc::new(std::sync::Mutex::new(None));
        let received_url_clone = received_url.clone();

        let app = Router::new().route(
            "/dingtalk",
            post(
                move |req: axum::extract::OriginalUri, _body: String| async move {
                    *received_url_clone.lock().unwrap() =
                        Some(req.0.query().unwrap_or("").to_string());
                    "{\"errcode\":0,\"errmsg\":\"ok\"}"
                },
            ),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        let config = DingTalkConfig {
            url: format!("http://{}/dingtalk", addr),
            secret: Some(secret),
            msg_type: "text".to_string(),
            at_mobiles: vec![],
            at_all: false,
            timeout_secs: 30,
        };

        let adapter = DingTalkAdapter::new("test-dingtalk", config).unwrap();
        let alert = create_test_alert();
        adapter.push(&alert).await.unwrap();

        let url = received_url.lock().unwrap().take().unwrap();
        assert!(url.contains("timestamp="));
        assert!(url.contains("sign="));

        // 提取 timestamp 和 sign，验证签名
        let parts: std::collections::HashMap<String, String> = url
            .split('&')
            .filter_map(|s| {
                let mut iter = s.splitn(2, '=');
                Some((iter.next()?.to_string(), iter.next()?.to_string()))
            })
            .collect();

        let timestamp = parts.get("timestamp").cloned().unwrap_or_default();
        let sign = parts.get("sign").cloned().unwrap_or_default();

        // 使用已知的签名算法计算期望值
        let expected_sign = DingTalkAdapter::sign(&secret_clone, &timestamp).unwrap();
        assert_eq!(sign, expected_sign, "timestamp={}", timestamp);
    }

    #[tokio::test]
    async fn test_wechat_work_body() {
        let received = Arc::new(std::sync::Mutex::new(None));
        let received_clone = received.clone();

        let app = Router::new().route(
            "/wechat",
            post(move |body: String| async move {
                *received_clone.lock().unwrap() = Some(body);
                "{\"errcode\":0,\"errmsg\":\"ok\"}"
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        let config = WeChatWorkConfig {
            url: format!("http://{}/wechat", addr),
            msg_type: "text".to_string(),
            mentioned_list: vec!["user1".to_string()],
            timeout_secs: 30,
        };

        let adapter = WeChatWorkAdapter::new("test-wechat", config).unwrap();
        let alert = create_test_alert();
        adapter.push(&alert).await.unwrap();

        let body = received.lock().unwrap().take().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["msgtype"], "text");
        assert!(parsed["text"]["content"]
            .as_str()
            .unwrap()
            .contains("Test Alert"));
        assert_eq!(parsed["text"]["mentioned_list"][0], "user1");
    }

    #[tokio::test]
    async fn test_wechat_markdown() {
        let received = Arc::new(std::sync::Mutex::new(None));
        let received_clone = received.clone();

        let app = Router::new().route(
            "/wechat",
            post(move |body: String| async move {
                *received_clone.lock().unwrap() = Some(body);
                "{\"errcode\":0,\"errmsg\":\"ok\"}"
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        tokio::time::sleep(Duration::from_millis(100)).await;

        let config = WeChatWorkConfig {
            url: format!("http://{}/wechat", addr),
            msg_type: "markdown".to_string(),
            mentioned_list: vec![],
            timeout_secs: 5,
        };

        let adapter = WeChatWorkAdapter::new("test-wechat-md", config).unwrap();
        let alert = create_test_alert();
        adapter.push(&alert).await.unwrap();

        let body = received.lock().unwrap().take().unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["msgtype"], "markdown");
        assert!(parsed["markdown"]["content"]
            .as_str()
            .unwrap()
            .contains("Test Alert"));
    }

    #[test]
    fn test_create_adapter_unsupported() {
        let config = ChannelConfig {
            name: "kafka".to_string(),
            channel_type: AlertChannelType::Kafka,
            enabled: true,
            config: HashMap::new(),
        };

        let result = create_adapter("kafka", &config);
        assert!(result.is_err());
        let err = result.err().unwrap();
        assert_eq!(err.code, "UNSUPPORTED_CHANNEL");
    }

    #[tokio::test]
    async fn test_router_multi_channel_and_retry() {
        let mut router = AlertRouter::new();

        let success_adapter = MockAdapter {
            name: "success".to_string(),
            calls: AtomicUsize::new(0),
            should_fail: false,
            retryable: false,
        };
        let fail_adapter = MockAdapter {
            name: "fail".to_string(),
            calls: AtomicUsize::new(0),
            should_fail: true,
            retryable: false,
        };

        router.register_adapter("success", success_adapter);
        router.register_adapter("fail", fail_adapter);

        let alert = create_test_alert();
        let results = router
            .push_to_channels(&["success".to_string(), "fail".to_string()], &alert)
            .await;

        assert_eq!(results.len(), 2);
        assert!(results[0].1.is_ok());
        assert!(results[1].1.is_err());
    }

    #[tokio::test]
    async fn test_push_with_retry_non_retryable() {
        let mut router = AlertRouter::new();
        let adapter = MockAdapter {
            name: "fail".to_string(),
            calls: AtomicUsize::new(0),
            should_fail: true,
            retryable: false,
        };
        router.register_adapter("fail", adapter);

        let pusher = RetryingAlertPusher::new(router, 2, 10);
        let alert = create_test_alert();
        let result = pusher.push_with_retry("fail", &alert).await;
        assert!(result.is_err());

        // 非重试错误应只调用一次
        let _adapter = pusher.router.get_adapter("fail").unwrap();
        // 注意：MockAdapter 的 calls 被 Box 包装后不好直接访问，这里仅验证返回错误
        assert_eq!(result.unwrap_err().code, "MOCK_FAIL");
    }

    #[tokio::test]
    async fn test_push_all_with_retry_partial_failure() {
        let mut router = AlertRouter::new();

        let success = MockAdapter {
            name: "success".to_string(),
            calls: AtomicUsize::new(0),
            should_fail: false,
            retryable: false,
        };
        let fail = MockAdapter {
            name: "fail".to_string(),
            calls: AtomicUsize::new(0),
            should_fail: true,
            retryable: false,
        };

        router.register_adapter("success", success);
        router.register_adapter("fail", fail);

        let pusher = RetryingAlertPusher::new(router, 1, 10);
        let alert = create_test_alert();
        let results = pusher.push_all_with_retry(&alert).await;

        assert_eq!(results.len(), 2);
        let ok_count = results.iter().filter(|(_, r)| r.is_ok()).count();
        let err_count = results.iter().filter(|(_, r)| r.is_err()).count();
        assert_eq!(ok_count, 1);
        assert_eq!(err_count, 1);
    }

    #[test]
    fn test_email_config_defaults() {
        let mut config = HashMap::new();
        config.insert("smtp_host".to_string(), "smtp.example.com".to_string());
        config.insert("from".to_string(), "from@example.com".to_string());
        config.insert("to".to_string(), "to@example.com".to_string());

        let email_config = EmailConfig::from_config(&config).unwrap();
        assert_eq!(email_config.smtp_host, "smtp.example.com");
        assert_eq!(email_config.smtp_port, 587);
        assert_eq!(email_config.tls, EmailTlsMode::Starttls);
        assert_eq!(email_config.timeout_secs, 30);
        assert_eq!(email_config.subject_prefix, "[PodFlow] ".to_string());
        assert!(email_config.username.is_none());
        assert!(email_config.password.is_none());
    }

    #[test]
    fn test_email_config_tls_defaults_port() {
        let mut config = HashMap::new();
        config.insert("smtp_host".to_string(), "smtp.example.com".to_string());
        config.insert("from".to_string(), "from@example.com".to_string());
        config.insert("to".to_string(), "to@example.com".to_string());
        config.insert("tls".to_string(), "tls".to_string());

        let email_config = EmailConfig::from_config(&config).unwrap();
        assert_eq!(email_config.smtp_port, 465);
        assert_eq!(email_config.tls, EmailTlsMode::Tls);
    }

    #[test]
    fn test_email_config_missing_from() {
        let mut config = HashMap::new();
        config.insert("smtp_host".to_string(), "smtp.example.com".to_string());
        config.insert("to".to_string(), "to@example.com".to_string());

        let result = EmailConfig::from_config(&config);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().code, "MISSING_FROM");
    }

    #[test]
    fn test_email_config_missing_password_with_username() {
        let mut config = HashMap::new();
        config.insert("smtp_host".to_string(), "smtp.example.com".to_string());
        config.insert("from".to_string(), "from@example.com".to_string());
        config.insert("to".to_string(), "to@example.com".to_string());
        config.insert("username".to_string(), "user".to_string());

        let result = EmailConfig::from_config(&config);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().code, "MISSING_PASSWORD");
    }

    #[test]
    fn test_email_config_smtp_server_fallback() {
        let mut config = HashMap::new();
        config.insert("smtp_server".to_string(), "smtp.example.com".to_string());
        config.insert("from".to_string(), "from@example.com".to_string());
        config.insert("to".to_string(), "to@example.com".to_string());

        let email_config = EmailConfig::from_config(&config).unwrap();
        assert_eq!(email_config.smtp_host, "smtp.example.com");
    }

    #[test]
    fn test_resolve_password_priority() {
        // config 优先
        assert_eq!(
            resolve_password(Some("cfg"), Some("env")),
            Some("cfg".to_string())
        );
        // 空 config 回退 env
        assert_eq!(
            resolve_password(Some(""), Some("env")),
            Some("env".to_string())
        );
        // 两者都缺
        assert_eq!(resolve_password(None, None), None::<String>);
        // config None 但 env 有值
        assert_eq!(resolve_password(None, Some("env")), Some("env".to_string()));
    }

    #[test]
    fn test_email_build_message() {
        let mut config = HashMap::new();
        config.insert("smtp_host".to_string(), "smtp.example.com".to_string());
        config.insert("from".to_string(), "PodFlow <from@example.com>".to_string());
        config.insert("to".to_string(), "Admin <to@example.com>".to_string());
        config.insert("subject_prefix".to_string(), "[TEST] ".to_string());

        let adapter = EmailAdapter::from_config("test-email", &config).unwrap();
        let alert = create_test_alert();
        let message = adapter.build_message(&alert).unwrap();

        let email = message.formatted();
        let email_str = std::str::from_utf8(&email).unwrap();
        assert!(email_str.contains("Subject: [TEST] Test Alert"));
        assert!(email_str.contains("Test Alert"));
        assert!(email_str.contains("Test description"));
        assert!(email_str.contains("Test root cause"));
        assert!(email_str.contains("Test suggestion"));
        assert!(email_str.contains("task-1"));
        assert!(email_str.contains("task-1-1000"));
    }

    #[test]
    fn test_email_adapter_availability() {
        let mut config = HashMap::new();
        config.insert("smtp_host".to_string(), "localhost".to_string());
        config.insert("smtp_port".to_string(), "2525".to_string());
        config.insert("from".to_string(), "from@example.com".to_string());
        config.insert("to".to_string(), "to@example.com".to_string());
        config.insert("tls".to_string(), "none".to_string());

        let adapter = EmailAdapter::from_config("test-email", &config).unwrap();
        assert!(adapter.is_available());
        assert_eq!(adapter.channel_type(), AlertChannelType::Email);
    }

    #[test]
    fn test_create_adapter_email_success() {
        let mut config_map = HashMap::new();
        config_map.insert("smtp_host".to_string(), "localhost".to_string());
        config_map.insert("smtp_port".to_string(), "2525".to_string());
        config_map.insert("from".to_string(), "from@example.com".to_string());
        config_map.insert("to".to_string(), "to@example.com".to_string());
        config_map.insert("tls".to_string(), "none".to_string());

        let config = ChannelConfig {
            name: "email".to_string(),
            channel_type: AlertChannelType::Email,
            enabled: true,
            config: config_map,
        };

        let adapter = create_adapter("email", &config);
        assert!(adapter.is_ok());
        let adapter = adapter.unwrap();
        assert_eq!(adapter.channel_type(), AlertChannelType::Email);
        assert!(adapter.is_available());
    }

    #[tokio::test]
    #[ignore = "requires a real SMTP server"]
    async fn test_email_send_real_smtp() {
        let mut config = HashMap::new();
        config.insert("smtp_host".to_string(), "smtp.example.com".to_string());
        config.insert("smtp_port".to_string(), "587".to_string());
        config.insert("from".to_string(), "from@example.com".to_string());
        config.insert("to".to_string(), "to@example.com".to_string());
        config.insert("tls".to_string(), "starttls".to_string());

        let adapter = EmailAdapter::from_config("real-email", &config).unwrap();
        let alert = create_test_alert();
        adapter.push(&alert).await.unwrap();
    }
}
