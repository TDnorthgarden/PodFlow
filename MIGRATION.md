# PodFlow 迁移指南

本指南面向运维人员，帮助从旧版本迁移到 PodFlow v0.2.0+。

## 一、环境变量变更

### 1.1 新旧对照表

| 旧环境变量 (NUTS_*) | 新环境变量 (PODFLOW_*) | 说明 | 默认值 |
|---------------------|------------------------|------|--------|
| `NUTS_CONFIG` | `PODFLOW_CONFIG` | 配置文件路径 | `/etc/podflow/config.yaml` |
| `NUTS_NRI_SOCKET_PATH` | `PODFLOW_NRI_SOCKET_PATH` | NRI socket 路径 | `/run/podflow/nri.sock` |
| `NUTS_NRI_MAX_PACKET_SIZE` | `PODFLOW_NRI_MAX_PACKET_SIZE` | NRI 最大包大小 | 8388608 |
| `NUTS_NRI_TIMEOUT_SECS` | `PODFLOW_NRI_TIMEOUT_SECS` | NRI 超时秒数 | 10 |
| `NUTS_NRI_BATCH_SIZE` | `PODFLOW_NRI_BATCH_SIZE` | NRI 批处理大小 | 100 |
| `NUTS_NRI_BATCH_QUEUE_DEPTH` | `PODFLOW_NRI_BATCH_QUEUE_DEPTH` | NRI 批处理队列深度 | 1000 |
| `NUTS_NRI_TABLE_SIZE` | `PODFLOW_NRI_TABLE_SIZE` | NRI 映射表大小 | 65536 |
| `NUTS_AI_ENABLED` | `PODFLOW_AI_ENABLED` | AI 增强启用 | `true` |
| `NUTS_AI_PROVIDER` | `PODFLOW_AI_PROVIDER` | AI 提供商 | `openai` |
| `NUTS_AI_MODEL` | `PODFLOW_AI_MODEL` | AI 模型 | `gpt-4` |
| `NUTS_LOG_LEVEL` | (已移除) | 日志级别由 config.yaml 控制 | - |

### 1.2 兼容期行为

- **优先级**: `PODFLOW_*` 优先于 `NUTS_*`
- **Fallback**: 如果未设置 `PODFLOW_*`，系统会自动尝试读取对应的 `NUTS_*`
- **Deprecation Warning**: 首次使用 `NUTS_*` 环境变量时，日志会输出一次性警告:

```
WARNING: NUTS_* environment variables are deprecated. Please use PODFLOW_* instead.
This is the last time this warning will be shown.
```

**建议**: 尽快迁移到 `PODFLOW_*` 环境变量，新配置将优先使用。

---

## 二、告警配置迁移

### 2.1 配置字段变更

**旧配置 (无效字段)**:
```yaml
alert:
  enabled: true
  webhook_url: "https://example.com/webhook"  # ❌ 从未生效
  throttle_secs: 60  # ❌ 从未生效
```

**新配置 (有效字段)**:
```yaml
alert:
  enabled: true
  endpoint: "https://example.com/webhook"  # ✅ 告警 webhook 地址
  api_key: "your-secret-key"  # ✅ 可选认证密钥
  channels:  # ✅ 告警渠道列表
    - webhook
    - dingtalk
    - wechat
```

### 2.2 渠道配置示例

#### 仅 Webhook
```yaml
alert:
  enabled: true
  endpoint: "https://your-webhook.com/alerts"
  channels:
    - webhook
```

#### Webhook + DingTalk (含加签)
```yaml
alert:
  enabled: true
  endpoint: "https://oapi.dingtalk.com/robot/send?access_token=XXX"
  api_key: "your-signing-secret"  # 用于 HmacSHA256 加签
  channels:
    - webhook
    - dingtalk
```

> **注意**: DingTalk 加签为可选功能。如启用，需在钉钉后台设置加签密钥，并在 `api_key` 中配置。

#### Webhook + 企业微信
```yaml
alert:
  enabled: true
  endpoint: "https://qyapi.weixin.qq.com/cgi-bin/webhook/send?key=XXX"
  channels:
    - webhook
    - wechat
```

#### 完整告警配置示例
```yaml
alert:
  enabled: true
  endpoint: "https://your-alert-platform.com/webhook"
  api_key: "your-api-key"
  channels:
    - webhook
    - dingtalk
    - wechat
```

### 2.3 Webhook Payload 契约变更

**旧版 Payload (AlertPayload)**:
```json
{
  "alert_id": "xxx",
  "title": "诊断结论",
  "message": "详细描述",
  "severity": 8,
  "timestamp": "2024-01-01T00:00:00Z"
}
```

**新版 Payload (WebhookPayload)**:
```json
{
  "alert_id": "diag-abc123",  # 去除 XXX 占位符
  "title": "CPU 使用率超过 80%",
  "message": "Pod default/nginx-pod CPU 使用率 85.5%，触发阈值规则 cpu_usage_high",
  "severity": "High",  # 映射规则: 9-10 Critical, 7-8 High, 5-6 Medium, 3-4 Low, 0-2 Info
  "timestamp": "2024-01-01T00:00:00Z",
  "scope": {
    "scope_type": "pod",
    "scope_key": "default/nginx-pod"
  },
  "conclusions": [
    {
      "title": "CPU 使用率超过 80%",
      "severity": 7,
      "confidence": 0.85
    }
  ]
}
```

**请求头变更**:
- 新增 `X-Dedup-Key: <diagnosis-id>` 头，用于去重
- 相同 `X-Dedup-Key` 的请求在重试周期内不会重复发送

---

## 三、AI 配置迁移

### 3.1 配置字段变更

**旧配置 (无效字段)**:
```yaml
ai:
  enabled: true
  provider: "openai"
  api_base: "https://api.openai.com/v1"  # ❌ 从未生效
```

**新配置 (有效字段)**:
```yaml
ai:
  enabled: true
  provider: "openai"  # openai, claude, local
  model: "gpt-4"
  endpoint: "https://api.openai.com/v1/chat/completions"  # ✅ 实际 endpoint
  api_key: "sk-..."
  timeout_secs: 30
```

### 3.2 各提供商配置示例

#### OpenAI
```yaml
ai:
  enabled: true
  provider: "openai"
  model: "gpt-4"
  endpoint: "https://api.openai.com/v1/chat/completions"
  api_key: "sk-..."
  timeout_secs: 30
```

#### Anthropic Claude
```yaml
ai:
  enabled: true
  provider: "claude"
  model: "claude-3-opus-20240229"
  endpoint: "https://api.anthropic.com/v1/messages"
  api_key: "sk-ant-..."
  timeout_secs: 30
```

#### 本地模型 (如 vLLM)
```yaml
ai:
  enabled: true
  provider: "local"
  model: "qwen/qwen3-coder-next"
  endpoint: "http://localhost:1234/v1/chat/completions"
  timeout_secs: 60
```

---

## 四、规则持久化配置

### 4.1 新增配置项

在 `config.yaml` 中新增规则持久化配置：

```yaml
rules:
  persist_path: "/var/lib/podflow/rules.json"  # 规则持久化文件路径
```

### 4.2 行为说明

- **启动加载**: 服务启动时自动从 `persist_path` 加载已保存的规则
- **动态生效**: 通过 API 增删改规则后，立即保存到持久化文件（原子写入，临时文件+rename）
- **rebuild 行为**: 调用 `/v1/rules/reload 会保留默认内置规则，同时清空 statistical/trend/correlation 规则的历史数据
- **clear_all 限制**: 调用 `/v1/rules/clear` 后重启服务，默认规则会重新加载（状态不持久化）

### 4.3 规则状态报告

通过 `/v1/rules/status` 端点可查看规则状态，按来源分类：

```json
{
  "builtin": 20,   // 内置默认规则
  "engine": 5,     // 引擎生成的规则
  "dynamic": 3     // 用户通过 API 创建的动态规则
}
```

---

## 五、高级规则 API 变更

### 5.1 端点状态变更

以下 API 端点暂未开放，返回 HTTP 501：

| 方法 | 端点 | 说明 |
|------|------|------|
| POST | `/v1/rules/correlation` | 关联规则创建 |
| POST | `/v1/rules/statistical` | 统计规则创建 |
| POST | `/v1/rules/trend` | 趋势规则创建 |

**示例响应**:
```json
{
  "error": "UNSUPPORTED_RULE_TYPE",
  "message": "Correlation rule creation not yet implemented"
}
```

### 5.2 替代方案

- **引擎内置规则**: 引擎内置的默认高级规则（correlation/statistical/trend）仍然生效，可通过 `/v1/rules` 列表查看
- **阈值规则 API**: 阈值规则 API (`POST /v1/rules`) 可正常创建和管理，支持即时生效

### 5.3 YAML 格式迁移

旧版 YAML 使用 operator 编码，新版使用 rule_kind + params 结构：

**旧格式 (已废弃，将自动迁移)**:
```yaml
rules:
  - rule_id: latency_spike
    evidence_type: network
    metric_name: latency_p99_ms
    threshold: 3.0
    operator: "STATISTICAL:SuddenSpike"  # ⚠️ 已废弃
```

**新格式**:
```yaml
rules:
  - rule_id: latency_spike
    rule_kind: statistical
    evidence_type: network
    metric_name: latency_p99_ms
    params:
      anomaly_type: SuddenSpike
      window_size: 60
      threshold: 3.0
```

**自动迁移行为**:
- `operator: "STATISTICAL:x"` → 自动转换为 `rule_kind: statistical` + `params`，输出 deprecation warning
- `operator: "TREND:dir"` → 自动转换为 `rule_kind: trend` + `params`，输出 deprecation warning
- `operator: "CORRELATION"` → 返回 `LegacyOperatorEncoding` 错误，要求改用 `rule_kind` + `params` 格式

---

## 六、告警渠道支持状态

| 渠道 | 状态 | 说明 |
|------|------|------|
| Webhook | ✅ 已实现 | 含 X-Dedup-Key 去重头 |
| DingTalk | ✅ 已实现 | 可选 HmacSHA256 加签 |
| WeChat | ✅ 已实现 | 企业微信 |
| Email | ✅ 已实现 | 支持 none/starttls/tls，密码优先 config 否则 env PODFLOW_SMTP_PASSWORD |
| Kafka | ❌ 延后 | 返回 UNSUPPORTED_CHANNEL |
| SMS | ❌ 延后 | 返回 UNSUPPORTED_CHANNEL |

### 3.1 Email 渠道配置示例

```yaml
alert:
  enabled: true
  endpoint: "https://your-email-server.com/smtp"
  channels:
    - email
  email:
    smtp_host: "smtp.example.com"
    smtp_port: 587  # 25/587/465
    smtp_security: starttls  # none/starttls/tls
    from: "podflow@example.com"
    to:
      - "admin@example.com"
      - "oncall@example.com"
    # password 优先从 config.yaml 获取，否则从环境变量 PODFLOW_SMTP_PASSWORD 读取
```

---

## 七、severity 映射变更

诊断结论的 severity 从数值（0-10）映射为字符串：

| 数值范围 | 映射结果 |
|----------|----------|
| 9-10 | Critical |
| 7-8 | High |
| 5-6 | Medium |
| 3-4 | Low |
| 0-2 | Info |

---

## 八、AI 公开符号移除

### 8.1 已删除的模块

以下模块已从 `podflow::ai` 公开 API 中移除：

- `podflow::ai::llm_client` - 已删除
- `podflow::ai::real_ai_integration` - 已删除
- `podflow::ai::ai_enhanced_engine` (在 diagnosis 模块) - 已删除

### 8.2 唯一实现

现在 `podflow::ai::AiAdapter` + `async_bridge` 队列/worker 是唯一的 AI 实现。

### 8.3 迁移说明

如果代码中使用了已删除的模块，需要修改 import：

```rust
// 旧 (已失效)
use podflow::ai::llm_client::LlmClient;
use podflow::ai::real_ai_integration::RealAiIntegration;
use podflow::diagnosis::ai_enhanced_engine::AiEnhancedEngine;

// 新 (唯一实现)
use podflow::ai::AiAdapter;
```

---

## 十一、升级检查清单

- [ ] 更新环境变量: `NUTS_*` → `PODFLOW_*` (可选，兼容期内仍可用)
- [ ] 更新告警配置: `webhook_url` → `endpoint`，添加 `channels` 列表
- [ ] 更新 AI 配置: 添加 `endpoint` 字段，修正 `api_key` 位置
- [ ] 新增规则持久化配置: `rules.persist_path`
- [ ] 测试告警渠道: 验证 webhook/dingtalk/wechat/email 正常接收
- [ ] 确认高级规则: correlation/statistical/trend API 已开放 (HTTP 201)，支持增量同步
- [ ] 如使用 AI: 了解 should_push_alerts 语义变化（仅 Ok 推送）

---

## 十二、回滚与支持

如遇到迁移问题：

1. **环境变量回滚**: 保留 `NUTS_*` 环境变量，仍可兼容使用（会输出 deprecation warning）
2. **配置回滚**: 旧配置文件中的 `webhook_url`/`throttle_secs` 字段会被静默忽略，确保使用新字段
3. **获取帮助**: 查看 CHANGELOG.md 了解详细变更日志

---

## 版本信息

- **文档版本**: 1.0
- **适用版本**: podflow >= 0.2.0
- **最后更新**: 2026-04-24
