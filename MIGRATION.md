# PodFlow 迁移指南

本指南面向运维人员，帮助从旧版本(nuts-observer 及早期 podflow)迁移到当前 PodFlow 0.1.0 开发版。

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
| SMS | ✅ 已实现 | 通用 HTTP，模板占位符 {title}{severity}{description}{dedup_key} |
| Kafka | ❌ 延后 | 需 librdkafka C 依赖，aarch64 需专门验证构建 |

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

### 3.2 SMS 渠道配置示例

```yaml
alert:
  enabled: true
  endpoint: "https://your-sms-gateway.com/api/send"
  channels:
    - sms
  sms:
    url: "https://your-sms-gateway.com/api/send"  # SMS API 地址
    method: "POST"  # POST/GET
    template: "【PodFlow】{title}\n严重程度: {severity}\n描述: {description}\n告警 ID: {dedup_key}"  # 模板必须为字符串
    headers:  # 可选请求头
      Content-Type: "application/json"
      Authorization: "Bearer your-token"
    authorization: "Bearer your-token"  # 可选 Authorization 头
    timeout_secs: 10  # 请求超时秒数
    content_type: "json"  # json 或 text
```

**模板占位符说明**:
- `{title}`: 告警标题
- `{severity}`: 严重程度 (Critical/High/Medium/Low/Info)
- `{description}`: 告警描述
- `{dedup_key}`: 去重键

**重试策略**:
- 429/5xx/超时: 可重试
- 4xx: 不可重试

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

## 十二、告警规则 serde 格式迁移

### 12.1 AlertSeverity 必须小写

**旧格式（解析失败）**:
```yaml
severity: "Critical"  # ❌ 解析失败
severity: "High"      # ❌ 解析失败
```

**新格式（必须）**:
```yaml
severity: "critical"  # ✅
severity: "high"      # ✅
severity: "medium"    # ✅
severity: "low"       # ✅
severity: "info"      # ✅
```

### 12.2 ThresholdOperator 必须 snake_case

**旧格式（解析失败）**:
```yaml
operator: "GreaterThan"    # ❌ 解析失败
operator: "LessThan"       # ❌ 解析失败
```

**新格式（必须）**:
```yaml
operator: "greater_than"   # ✅
operator: "less_than"      # ✅
operator: "equal_to"       # ✅
operator: "not_equal_to"   # ✅
```

### 12.3 AlertRule.channels 默认值

- 省略时默认 `["webhook"]`
- 空数组 `[]` 会导致警告并回退到 legacy 群发

### 12.4 风险提示

如果整份 Config 解析失败（如旧格式写在大括号内），系统会回退到默认配置，可能导致告警行为与预期不符。请确保 YAML 格式正确。

### 12.5 配置示例

```yaml
alert:
  enabled: true
  endpoint: "https://your-alert.com/webhook"
  # 内联规则配置
  rules:
    - rule_id: "cpu-high"
      name: "CPU 使用率过高"
      condition:
        type: "metric_threshold"
        evidence_type: "cgroup_contention"
        metric_name: "cpu_usage_percent"
        operator: "greater_than"  # snake_case
        threshold: 95.0
      severity: "critical"  # 小写
      channels: ["webhook", "dingtalk"]  # 省略默认 ["webhook"]
      suppress_window_secs: 300
  # 或使用外部规则文件
  # rules_file: "/etc/podflow/alert_rules.yaml"
```

---

## 十三、采集器模式配置迁移

### 13.1 三种运行模式

| 模式 | 说明 | 配置值 |
|------|------|--------|
| in_process | 进程内采集（默认） | `config.collector.mode: "in_process"` |
| daemon | 通过 Unix socket 调用特权 daemon | `config.collector.mode: "daemon"` |
| auto | 自动回退模式 | `config.collector.mode: "auto"` |

### 13.2 daemon 模式配置

```yaml
collector:
  mode: "daemon"
  daemon_socket: "/run/podflow/collector.sock"
  daemon:
    allowed_uids: [1000]  # 主服务运行用户的 UID
    socket_group: "podflow"
    scripts_dir: "/usr/share/podflow/bpftrace"
    allow_any_script: false
    max_duration_secs: 60
```

### 13.3 auto 模式回退配置

```yaml
collector:
  mode: "auto"
  fallback: "in_process"  # 回退模式
  allow_dev_mode: true    # 允许开发模式（sudo）
```

### 13.4 daemon 部署要点

1. **--allowed-uids 必须包含主服务 UID**: 如果为空，daemon 启动会报错
2. **--socket-group 需与主服务一致**: 默认 `podflow`
3. **scripts-dir 须 root 属主**: 防止 TOCTOU 攻击
4. **systemd ExecStart 示例**:
   ```
   ExecStart=/usr/bin/podflow-collector --socket=/run/podflow/collector.sock --allowed-uids=1000 --socket-group=podflow --scripts-dir=/usr/share/podflow/bpftrace
   ```

---

## 十四、permission 配置段移除

### 14.1 变更说明

- `config.permission` 死配置已删除
- `/health` 端点改为返回 `collector_mode` 字段（in_process/daemon/auto）

### 14.2 迁移步骤

1. 从 config.yaml 中删除 `permission` 配置段
2. 如需查询采集器模式，通过 `/health` 响应中的 `collector_mode` 字段

### 14.3 collector daemon 自动重连

- **懒重连**: daemon 连接断开后自动重连，无需手动重启服务
- **退避策略**: 2s 退避 (启动首次不做退避)
- **传输错误**: 传输类错误 (Unknown/Internal) 连续 3 次失效才断开连接
- **请求错误**: 请求级错误 (NotFound/PermissionDenied/Timeout) 不失效连接
- **错误码**: daemon 不可用时统一返回 HTTP 503 (NetworkError)

### 14.4 DaemonSet 鉴权配置

生产环境部署 DaemonSet 时必须配置 API Key 鉴权：
```yaml
server:
  api_key: "your-secret-api-key"  # 生产环境必须替换占位值
  api_key_header: "X-API-Key"  # 自定义请求头名称
```

---

## 十五、output_dir 默认值变更

### 15.1 变更说明

- **旧默认值**: `/tmp/podflow`
- **新默认值**: `/var/log/podflow`

### 15.2 非 root 开发注意

如果以非 root 用户运行，确保：
1. 目录存在且有写权限: `mkdir -p /var/log/podflow`
2. 或在 config.yaml 中显式指定:
   ```yaml
   output_dir: "/tmp/podflow"  # 开发环境使用
   ```

---]

## 十六、NRI 协议配置变更

### 16.1 协议默认值变更

- **旧行为**: 无 `protocol` 配置项，默认使用遗留协议 (nri-grpc)
- **新行为**: `config.nri.protocol` 默认值为 `official`，需 `nri-official` feature

### 16.2 配置迁移

**旧配置 (无需变更，仍兼容)**:
```yaml
nri:
  enabled: true
  socket_path: "/var/run/nri/podflow.sock"
  auto_register: true
```

**新配置 (官方协议，默认)**:
```yaml
nri:
  enabled: true
  protocol: official  # 默认为 official
  runtime_socket_path: "/var/run/nri/nri.sock"
  plugin_name: "podflow"
  plugin_idx: "00"
```

**显式使用遗留协议**:
```yaml
nri:
  enabled: true
  protocol: legacy  # 显式指定遗留协议
  socket_path: "/var/run/nri/podflow.sock"
  auto_register: true
```

### 16.3 official 模式特性

- **插件主动 dial**: official 模式下插件不监听 socket，而是主动连接 runtime 的 nri.sock
- **不使用 socket_path/auto_register**: 这些配置仅 legacy 模式生效
- **需编译 feature**: 默认构建不含 `nri-official` feature

### 16.4 回退策略

如果未编译 `nri-official` feature 但编译了 `nri-grpc` feature：
- 自动回退到 legacy 模式
- 输出警告日志: "NRI protocol 'official' requires nri-official feature, falling back to 'legacy'"

### 16.5 RPM/自行构建注意

- **RPM 构建**: `%build features` 已新增 `nri-official` feature
- **自行构建**: 如需官方协议支持，需显式编译: `cargo build --features nri-official`
- **RPM 配置安装路径**: 从 `/etc/nri/conf.d` 改为 `/usr/share/podflow/nri/`

### 16.6 NRI API 元数据查询

- **详情接口**: `/v1/nri/pods/:uid` 和 `/api/v3/nri/pod` 返回完整 labels/annotations
- **列表接口**: `/v1/nri/pods` 和 `/v1/nri/pods/search` 默认不返回 metadata
- **如需元数据**: 在列表接口添加 `?include_metadata=true` 查询参数
- **限长规则**:
  - 跳过 `kubectl.kubernetes.io/last-applied-configuration` annotation
  - key>512B 跳过
  - 单值>4KiB 截断加 marker
  - 合计限长 16KiB
- **空 metadata**: 响应中省略字段

---

## 十七、RPM 升级注意

### 17.1 collector 子包依赖

升级 RPM 时注意：
- `podflow-collector` 子包 now Requires `podflow` 主包
- 如果使用 collector 模式，需同时安装/升级两个包

### 17.2 配置文件路径变更

- **旧路径**: `/etc/nri/conf.d/podflow-nri.toml`
- **新路径**: `/usr/share/podflow/nri/`
- 99-podflow-nri.conf 需合并到 `/etc/containerd/config.toml` (不是 drop-in)

### 17.3 升级步骤

```bash
# 升级所有 PodFlow 包
sudo rpm -Uvh podflow-*.rpm

# 或使用 dnf/yum
sudo dnf upgrade podflow
```

---

## 十一、升级检查清单

- [ ] 更新环境变量: `NUTS_*` → `PODFLOW_*` (可选，兼容期内仍可用)
- [ ] 更新告警配置: `webhook_url` → `endpoint`，添加 `channels` 列表
- [ ] 更新告警规则格式: severity 小写、operator snake_case
- [ ] 如使用 alert.rules: 检查 YAML 格式是否符合新规范
- [ ] 更新 AI 配置: 添加 `endpoint` 字段，修正 `api_key` 位置
- [ ] 新增规则持久化配置: `rules.persist_path`
- [ ] 如使用 daemon 模式: 配置 collector.daemon、--allowed-uids、--socket-group、--scripts-dir
- [ ] 移除 permission 配置段（已废弃）
- [ ] 确认 output_dir 权限（非 root 用户可能需要创建目录或显式配置）
- [ ] 测试告警渠道: 验证 webhook/dingtalk/wechat/email 正常接收
- [ ] 确认高级规则: correlation/statistical/trend API 已开放 (HTTP 201)，支持增量同步
- [ ] 如使用 AI: 了解 should_push_alerts 语义变化（仅 Ok 推送）
- [ ] NRI 协议配置: 官方协议 (official) 需 `nri-official` feature，未启用则自动回退 legacy
- [ ] 如需官方协议支持: 编译时添加 `--features nri-official`
- [ ] RPM 升级: 确保同时升级 podflow 和 podflow-collector

---

## 十二、回滚与支持

如遇到迁移问题：

1. **环境变量回滚**: 保留 `NUTS_*` 环境变量，仍可兼容使用（会输出 deprecation warning）
2. **配置回滚**: 旧配置文件中的 `webhook_url`/`throttle_secs` 字段会被静默忽略，确保使用新字段
3. **获取帮助**: 查看 CHANGELOG.md 了解详细变更日志

---

## 版本信息

- **文档版本**: 1.1
- **适用版本**: 适用于当前 0.1.0 开发版 (Unreleased 变更)
- **最后更新**: 2026-12-09 (本轮更新)
