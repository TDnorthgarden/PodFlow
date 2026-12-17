# PodFlow - 容器智能故障分析插件

[![Rust](https://img.shields.io/badge/Rust-1.70%2B-orange)](https://www.rust-lang.org/)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![CI](https://github.com/TDnorthgarden/PodFlow/actions/workflows/ci.yml/badge.svg)](https://github.com/TDnorthgarden/PodFlow/actions/workflows/ci.yml)

PodFlow 是一个面向容器环境的智能故障诊断插件，基于 eBPF/bpftrace 采集内核级观测数据，通过规则引擎和 AI 增强生成诊断结论，并支持告警推送。

## ✨ 核心特性

### 🔍 多维度采集

采集 7 类容器性能证据：

- **Block I/O**：块设备 I/O 延迟
- **Network**：网络连接延迟
- **Syscall Latency**：系统调用延迟
- **OOM Events**：内存溢出事件
- **FS Stall**：文件系统卡顿
- **NRI Events**：容器生命周期事件
- **Cgroup Metrics**：Cgroup 资源指标

### 🧠 智能诊断

支持 5 种诊断规则：

- **Threshold Rule**：阈值规则 ✅ API 已接入诊断引擎，即时生效
- **Trend Rule**：趋势规则 ⚠️ API 暂未开放 (HTTP 501)
- **Correlation Rule**：关联规则 ⚠️ API 暂未开放 (HTTP 501)
- **Statistical Rule**：统计规则 ⚠️ API 暂未开放 (HTTP 501)
- **Custom Rule**：自定义规则 (引擎内置默认规则)

### 🤖 AI 增强

集成真实 AI 服务：

- **OpenAI**：GPT-4、GPT-3.5-turbo
- **Anthropic**：Claude 3 系列
- **缓存机制**：避免重复调用
- **重试机制**：指数退避算法
- **降级策略**：AI 不可用时保持核心链路

### 📢 多渠道告警

支持多种告警推送方式：

- **Webhook**：HTTP 回调 ✅ 已实现 (含 X-Dedup-Key 去重头)
- **钉钉 (DingTalk)**：企业通讯 ✅ 已实现 (可选 HmacSHA256 加签)
- **企业微信 (WeChat)**：企业通讯 ✅ 已实现
- **Kafka**：消息队列 📅 延后实现
- **Email**：邮件通知 📅 延后实现

### 🔐 安全隔离

- **UID 验证**：基于 UID 的权限验证
- **gRPC 通道**：安全的通道隔离
- **TLS 支持**：加密通信

### ⚡ 高性能

- **异步处理**：Tokio 异步运行时
- **缓存优化**：智能缓存机制
- **批量处理**：批量事件处理
- **并发支持**：支持大规模集群

## 📊 项目质量

| 指标 | 值 |
|------|-----|
| 单元测试 (默认) | 273 passed, 0 failed, 1 ignored (需真实 SMTP) |
| 单元测试 (nri-official) | 288 passed |
| 单元测试 (nri-grpc) | 279 passed |
| 单元测试 (双 feature) | 280 passed |
| 集成测试 | 53 通过 / 0 失败 / 4 ignored(CI 默认 8 个集成测试文件,非 root 环境;另 collector-client feature 附加 collector_runtime_test 4/4、uid_validation 12 过+1 ignored、daemon bin 白名单测试 13/13) + nri_official_test 1/1 |
|            | - advanced_rules_integration_test: 5/5 |
|            | - ai_async_pipeline_test: 6/6 |
|            | - nri_integration_test: 4/4 |
|            | - nri_official_test: 1/1 (离线 mock runtime，反向 mux) |
|            | - api_integration_test: 6 通过 + 3 ignored (requires root/bpftrace)
|            | - fault_injection_test: 3 通过 + 1 ignored (耗时套件)
|            | - python_adapters_test: 8/8
|            | - uid_validation_test: 11 通过(默认 feature;collector-client 时 12 过+1 ignored)
|            | - containerd_nri_integration_example: 10/10
|            | - collector_runtime_test: 10/10 (collector-client feature 附加)
|            | - daemon bin 白名单测试: 13/13 (daemon feature 附加) |
| clippy | 0 警告 (CI 门禁 -D warnings) |
| cargo fmt | 全量格式化通过 (CI 门禁 --check) |
| 工具链 | Rust 1.90.0 固定 (rust-toolchain.toml) |
| 构建 | cargo check --locked 默认/api/nri-official/nri-grpc/k8s-integration 多组合全通过 |

> **测试环境**: 非 root、无 K8s/containerd 实测环境
> **远程验证**: 已在 Kylin V11 SP1 aarch64 / 内核 6.6 / bpftrace 0.19.1 root 真实环境完成离线构建与 daemon 特权分离 e2e 验证 (5 类证据真实采集: network/block_io/syscall_latency/fs_stall/cgroup_contention)
> **真实 containerd e2e**: Kylin V11 aarch64 / containerd 1.7.23 独立实例已完成官方 NRI 适配器端到端验证 (注册/Configure/Synchronize、crictl runp/create/start/stop/rm/stopp/rmp 全生命周期映射断言、Stop 后容器保留 PID 清空、断连重连对账)
> **bpftrace 脚本兼容性**: 脚本内探针与内核版本相关，请参考各脚本注释中的内核版本要求
> **CI 门禁策略**: clippy -D warnings (退出码非 0 则失败)、fmt --check (退出码非 0 则失败)

## 🚀 快速开始

### 前置要求

- **操作系统**: Linux 内核 5.8+（支持 eBPF）
- **Rust 工具链**: 1.70+（编译时需要）
- **bpftrace**: v0.19+
- **权限**: root 或 CAP_BPF, CAP_SYS_ADMIN, CAP_SYS_PTRACE

### 安装依赖

```bash
# Ubuntu/Debian
sudo apt-get update
sudo apt-get install -y bpftrace curl build-essential pkg-config libssl-dev

# CentOS/RHEL
sudo yum install -y bpftrace curl gcc make openssl-devel

# openEuler
sudo dnf install -y bpftrace curl gcc make openssl-devel
```

### 从源码编译

```bash
# 克隆项目
git clone https://github.com/TDnorthgarden/PodFlow.git
cd PodFlow

# 编译项目
cargo build --release

# 安装 bpftrace 脚本
sudo mkdir -p /usr/share/podflow/bpftrace
sudo cp -r scripts/bpftrace/* /usr/share/podflow/bpftrace/
sudo chmod -R 755 /usr/share/podflow/bpftrace
```

### 快速体验

```bash
# 启动服务（需要 root 权限）
sudo ./target/release/podflow

# 在另一个终端使用 CLI
./target/release/podflow-cli -s http://localhost:8080 trigger --cgroup-id <cgroup-id> --evidence-types network,block_io
```

## 🏗️ 架构设计

### 系统架构

```
┌─────────────────────────────────────────────────────────────┐
│                    Kubernetes / Runtime                     │
│  ┌─────────────┐                                            │
│  │    NRI      │─────Pod Metadata─────┐                    │
│  └─────────────┘                      │                    │
└───────────────────────────────────────┼────────────────────┘
                                        │
┌───────────────────────────────────────▼────────────────────┐
│                 PodFlow (Core Plugin)                 │
│  ┌─────────────┐  ┌─────────────┐  ┌─────────────┐        │
│  │   Trigger   │  │  Collector  │  │  Evidence   │        │
│  │   Service   │  │ (bpftrace)  │  │ Aggregator  │        │
│  └──────┬──────┘  └──────┬──────┘  └──────┬──────┘        │
│         │                │                 │               │
│         └────────────────┼─────────────────┘               │
│                          │                                 │
│                  ┌───────▼───────┐                        │
│                  │   Diagnosis   │                        │
│                  │    Engine     │                        │
│                  └───────┬───────┘                        │
│                          │                                 │
│                  ┌───────▼───────┐  ┌─────────────┐      │
│                  │    Result     │  │     AI      │      │
│                  │   Publisher   │◄─┤   Adapter   │      │
│                  └───────┬───────┘  └─────────────┘      │
│                          │                                 │
└──────────────────────────┼─────────────────────────────────┘
                           │
                  ┌────────▼────────┐
                  │  Output Targets │
                  │ ┌─────────────┐ │
                  │ │ Local Logs  │ │
                  │ │  (JSON)     │ │
                  │ └─────────────┘ │
                  │ ┌─────────────┐ │
                  │ │ Alert       │ │
                  │ │ Platform    │ │
                  │ └─────────────┘ │
                  └─────────────────┘
```

### 权限分离架构

```
┌─────────────────┐    gRPC/Unix Socket    ┌─────────────────┐
│  Main Service   │◄──────────────────────►│  Collector      │
│  (non-privileged)│                        │  Daemon         │
│                 │                        │  (privileged)   │
│  - HTTP API     │                        │  - bpftrace     │
│  - CLI          │                        │  - eBPF         │
│  - Rule Engine  │                        │  - kernel       │
│  - AI Adapter   │                        │  monitoring     │
└─────────────────┘                        └─────────────────┘
```

## 📁 项目结构

```
podflow/
├── .github/workflows/       # GitHub Actions CI 配置
├── benches/                 # 性能基准测试
├── cases/                   # 故障案例库 (cases.yaml)
├── deploy/                  # 部署配置
│   ├── kubernetes/          # K8s DaemonSet 配置
│   └── nri/                 # NRI 插件配置
├── docs/                    # 项目文档
├── proto/                   # gRPC 协议定义
├── rpm/                     # RPM 包构建配置
├── scripts/bpftrace/        # bpftrace 采集脚本
│   ├── adapters/            # 适配器配置
│   ├── block_io/            # 块设备 I/O 脚本
│   ├── network/             # 网络诊断脚本
│   └── templates/           # 脚本模板 (含 syscall_latency.bt)
├── src/                     # 源代码
│   ├── main.rs              # 主服务入口
│   ├── lib.rs               # 库定义
│   ├── auth.rs              # 认证模块
│   ├── bin/
│   │   ├── podflow_cli.rs           # CLI 工具
│   │   ├── podflow_adapters_cli.rs  # 适配器管理 CLI
│   │   └── collector_daemon.rs      # 特权采集守护进程
│   ├── api/                 # HTTP API 实现
│   │   ├── auth.rs          # API 认证
│   │   ├── blocking.rs      # 阻塞采集接口
│   │   ├── case.rs          # 案例库接口
│   │   ├── condition.rs     # 条件触发器
│   │   ├── diagnosis.rs     # 诊断结果查询
│   │   ├── health.rs        # 健康检查
│   │   ├── mod.rs           # API 模块
│   │   ├── nri.rs           # NRI 事件接收
│   │   ├── nri_v3_enhanced.rs  # NRI v3 增强
│   │   ├── rule_management.rs   # 规则管理 API
│   │   └── trigger.rs       # 触发诊断接口
│   ├── ai/                  # AI 增强模块
│   │   ├── async_bridge.rs
│   │   └── mod.rs
│   ├── collector/           # 数据采集模块
│   │   ├── runtime.rs       # 采集运行时 (支持 in_process/daemon/auto 模式)
│   │   ├── collector_client.rs  # gRPC 客户端 (collector-client feature)
│   │   └── ...
│   ├── diagnosis/           # 诊断引擎
│   ├── publisher/           # 结果发布器
│   └── types/               # 类型定义
├── Cargo.toml              # Rust 项目配置
├── config.yaml             # 主配置文件
└── README.md               # 本文档
```

## 🔧 配置说明

### 主配置文件

创建 `/etc/podflow/config.yaml`：

```yaml
# 服务器配置
server:
  bind_address: "0.0.0.0"
  port: 8080

# 日志级别
log_level: "info"

# AI 配置（可选）
ai:
  enabled: true
  provider: "openai"  # openai, claude, local
  model: "gpt-4"
  api_key: "your-api-key"
  timeout_secs: 30

# 告警配置（可选）
alert:
  enabled: true
  endpoint: "https://your-alert-platform.com/webhook"  # Webhook 地址
  api_key: "your-api-key"  # 可选认证密钥
  channels:  # 告警渠道列表
    - webhook
    - dingtalk    # 可选，支持 HmacSHA256 加签
    - wechat      # 可选，企业微信
    - email       # 可选，支持 none/starttls/tLS

# 告警规则配置（可选）
alert:
  # ... 上面的基础配置 ...
  # 规则内联配置
  rules:
    - rule_id: "cpu-high-p0"
      name: "CPU 使用率过高"
      condition:
        type: "metric_threshold"
        evidence_type: "cgroup_contention"
        metric_name: "cpu_usage_percent"
        operator: "greater_than"  # 必须 snake_case
        threshold: 95.0
      severity: "critical"  # 必须小写
      channels: ["webhook", "dingtalk"]  # 省略默认 ["webhook"]
      suppress_window_secs: 300
  # 或使用外部规则文件
  # rules_file: "/etc/podflow/alert_rules.yaml"

# 条件触发器
condition_triggers:
  - name: "high_io_latency"
    condition: "block_io.io_latency_p99_ms > 100"
    evidence_types: ["block_io", "syscall_latency"]
    window_seconds: 30
    cooldown_seconds: 300
    enabled: true

# 采集器配置
collector:
  mode: "in_process"  # in_process | daemon | auto
  # daemon 模式配置
  daemon_socket: "/run/podflow/collector.sock"  # Unix socket 路径
  daemon:
    allowed_uids: [1000]  # 允许连接的 UID，空数组启动报错
    socket_group: "podflow"  # socket 文件属组
    scripts_dir: "/usr/share/podflow/bpftrace"  # 脚本白名单目录
    allow_any_script: false  # 是否允许任意脚本
    max_duration_secs: 60  # 采集最大时长
  # auto 模式回退配置
  fallback: "in_process"  # 回退模式
  allow_dev_mode: true  # 允许开发模式（sudo）

# AI 队列配置（可选）
ai:
  queue_capacity: 1000  # 异步队列容量

### 环境变量

PodFlow 支持以下环境变量（`PODFLOW_*` 优先，`NUTS_*` 旧名兼容但已废弃）：

| 环境变量 | 说明 | 默认值 |
|----------|------|--------|
| `PODFLOW_CONFIG` | 配置文件路径 | — |
| `PODFLOW_NRI_SOCKET_PATH` | NRI socket 路径 | `/var/run/nri/podflow.sock` |
| `PODFLOW_NRI_PLUGIN_NAME` | NRI 插件名称 | `podflow` |
| `PODFLOW_NRI_PLUGIN_IDX` | NRI 插件索引 (00-99) | `00` |
| `PODFLOW_NRI_VERSION` | NRI 协议版本 | `1.0.0` |
| `PODFLOW_NRI_AUTO_REGISTER` | 是否自动注册 | `true` |
| `PODFLOW_NRI_RUNTIME_SOCKET` | containerd NRI 套接字路径 | `/var/run/nri/nri.sock` |
| `PODFLOW_SMTP_PASSWORD` | SMTP 密码 (Email 告警) | — |

> **说明**: 以上仅为代码中实际读取的环境变量。collector 模式 (`config.collector.mode` / `config.collector.daemon_socket` 等) 与告警规则 (`config.alert.rules` / `config.alert.rules_file`) 均为 YAML 配置项，不是环境变量。

> **迁移提示**: 旧 `NUTS_*` 环境变量仍可使用，但会输出一次性 deprecation warning。详见 [MIGRATION.md](MIGRATION.md)。

### NRI 集成

PodFlow 支持两种 NRI 协议模式：

| 模式 | 配置值 | 说明 |
|------|--------|------|
| **官方协议** (默认) | `protocol: official` | containerd NRI v0.6.1 官方 ttrpc 协议，需 `nri-official` feature |
| **遗留协议** | `protocol: legacy` | 自定义 nri.plugin.v1 + tonic gRPC，兼容保留 |

**配置示例**:

```yaml
nri:
  enabled: true
  protocol: official  # 默认 official，需 nri-official feature
  runtime_socket_path: "/var/run/nri/nri.sock"  # containerd NRI socket
```

**Feature 要求**:
- 默认构建**不含** `nri-official` feature
- 启用官方协议: `cargo build --features nri-official`
- 未编译 nri-official 但编译 nri-grpc 时自动回退 legacy 模式 + warn
- official 模式下不使用 `socket_path`/`auto_register`（插件主动 dial runtime，不监听）

**元数据查询**:
- 详情接口 (`/v1/nri/pods/:uid`、 `/api/v3/nri/pod`) 返回完整 labels/annotations
- 列表接口 (`/v1/nri/pods`、 `/v1/nri/pods/search`) 默认不返回 metadata
- 如需在列表中返回 metadata，请添加查询参数 `?include_metadata=true`
- 入库侧有限长规则: key>512B 跳过、单值>4KiB 截断、合计限长 16KiB

**DaemonSet 部署**: 详细部署方式见 [docs/CONTAINERD_NRI_INTEGRATION.md](docs/CONTAINERD_NRI_INTEGRATION.md)。
- 推荐使用 official 模式 (需 `--features nri-official` 编译)
- 需配置 API Key 鉴权 (生产环境必须替换占位值)
- 配置文件通过 ConfigMap 挂载，环境变量 `PODFLOW_CONFIG=/etc/podflow/config.yaml`
- `/var/run/nri` 需 hostPath 挂载

**已知限制**:
- 官方适配器需 nri-official feature（默认构建不含）
- k8s DaemonSet 部署样例已在 docs/CONTAINERD_NRI_INTEGRATION.md 更新
- labels/annotations 已透传至映射层并可通过 API 查询
- Kafka 告警渠道暂未实现 (需 librdkafka C 依赖，aarch64 需专门验证构建)

详细接入方式见 [docs/CONTAINERD_NRI_INTEGRATION.md](docs/CONTAINERD_NRI_INTEGRATION.md)。
```

## 📖 使用指南

### 用户指南
- **快速开始**: [docs/USER_GUIDE.md](docs/USER_GUIDE.md) - 完整的用户使用指南
- **常见问题**: [docs/FAQ.md](docs/FAQ.md) - 常见问题解答
- **最佳实践**: [docs/BEST_PRACTICES.md](docs/BEST_PRACTICES.md) - 生产环境最佳实践

### 技术文档
- **项目概述**: [docs/01_overview.md](docs/01_overview.md)
- **数据模式**: [docs/02_schemas.md](docs/02_schemas.md)
- **NRI映射**: [docs/03_nri_mapping_spec.md](docs/03_nri_mapping_spec.md)
- **字段映射**: [docs/08_collector_bpftrace_to_fields.md](docs/08_collector_bpftrace_to_fields.md)
- **案例库**: [docs/10_case_library_guide.md](docs/10_case_library_guide.md)
- **API契约**: [docs/05_api_cli_contract.md](docs/05_api_cli_contract.md)
- **排障指南**: [docs/PRODUCTION_DEPLOYMENT_OPERATIONS_MANUAL.md](docs/PRODUCTION_DEPLOYMENT_OPERATIONS_MANUAL.md)

### HTTP API

#### 触发诊断

```bash
curl -X POST http://localhost:8080/v1/diagnostics:trigger \
  -H "Content-Type: application/json" \
  -d '{
    "target": {
      "pod": {
        "namespace": "default",
        "name": "nginx"
      }
    },
    "evidence_types": ["network", "block_io"],
    "time_window": {
      "start_time": "2024-01-01T00:00:00Z",
      "end_time": "2024-01-01T00:01:00Z"
    }
  }'
```

#### 查询诊断结果

```bash
curl "http://localhost:8080/v1/diagnostics/<task-id>"
```

### CLI 工具

```bash
# 查看帮助
./target/release/podflow-cli --help

# 触发诊断
./target/release/podflow-cli -s http://localhost:8080 trigger \
  --cgroup-id <cgroup-id> \
  --evidence-types network,block_io

# 查询 AI 增强结果（使用诊断 ID）
./target/release/podflow-cli -s http://localhost:8080 query --diagnosis-id <diagnosis-id>

# 查看服务状态
./target/release/podflow-cli -s http://localhost:8080 status
```

## 🐳 容器化部署（计划中）

> **⚠️ 注意**: Docker 支持正在开发中，以下 Dockerfile 为参考示例。

### 构建镜像

创建 `Dockerfile`：

```dockerfile
FROM rust:1.70 as builder
WORKDIR /app
COPY . .
RUN cargo build --release

FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y bpftrace && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/podflow /usr/local/bin/
COPY --from=builder /app/target/release/podflow-collector /usr/local/bin/
COPY --from=builder /app/scripts/bpftrace /usr/share/podflow/bpftrace
COPY config.yaml /etc/podflow/config.yaml
EXPOSE 8080
CMD ["podflow"]
```

构建并运行：

```bash
docker build -t podflow:latest .
docker run -d --name podflow --privileged --pid=host -p 8080:8080 podflow:latest
```

### 运行容器

```bash
docker run -d \
  --name podflow \
  --privileged \
  --pid=host \
  -v /sys/fs/cgroup:/sys/fs/cgroup:ro \
  -v /run/podflow:/run/podflow \
  -v /etc/podflow:/etc/podflow:ro \
  -p 8080:8080 \
  podflow:latest
```

## 🏭 生产环境部署

### Systemd 服务部署

```bash
# 创建系统用户和组
sudo groupadd podflow
sudo useradd -r -g podflow -s /bin/false podflow

# 创建目录
sudo mkdir -p /etc/podflow /var/log/podflow /run/podflow /usr/share/podflow/bpftrace

# 复制文件
sudo cp systemd/*.service /etc/systemd/system/
sudo cp config.yaml /etc/podflow/
sudo cp -r scripts/bpftrace/* /usr/share/podflow/bpftrace/

# 启动服务
sudo systemctl daemon-reload
sudo systemctl enable podflow-collector podflow
sudo systemctl start podflow-collector podflow
```

## 📊 支持的证据类型

| 证据类型 | 采集指标 | 输出字段 |
|---------|---------|----------|
| `network` | TCP 连接延迟、丢包率、连通率 | `latency_p99_ms`, `loss_rate`, `connect_rate` |
| `block_io` | I/O 延迟、吞吐量、队列深度 | `io_latency_p99_ms`, `throughput_mbps`, `queue_depth` |
| `syscall_latency` | 系统调用延迟统计 | `top_syscalls`, `p99_latency_ms`, `call_count` |
| `fs_stall` | 文件系统卡顿分析 | `stall_duration_ms`, `operation_type`, `file_path` |
| `cgroup_contention` | cgroup 资源争抢 | `cpu_throttle_rate`, `memory_usage_percent`, `io_wait_time` |
| `oom` | OOM 事件检测 | `oom_time`, `victim_pid`, `memory_usage_before` |

> **⚠️ 开发阶段声明**  
> 本项目处于积极开发阶段（v0.1.0），部分功能尚未达到生产就绪状态。  
> 预计生产就绪时间：3-4 周

---

## 🤖 AI 增强功能

> **架构说明**: 删除了冗余的 llm_client.rs、real_ai_integration.rs (约 1500 行)，现仅保留 ai/mod.rs 中的 AiAdapter + async_bridge 队列/worker 单一实现。

### 支持的 AI 提供商

```yaml
# OpenAI
ai:
  enabled: true
  provider: "openai"
  model: "gpt-4"
  api_key: "sk-..."

# Claude
ai:
  enabled: true
  provider: "claude"
  model: "claude-3-opus-20240229"
  api_key: "sk-ant-..."

# 本地模型（如 vLLM）
ai:
  enabled: true
  provider: "local"
  model: "qwen/qwen3-coder-next"
  api_base: "http://localhost:1234/v1"
```

### AI 输出示例

```json
{
  "ai_enhancement": {
    "status": "completed",
    "summary": "检测到网络延迟异常升高，可能与后端服务负载过高有关",
    "root_cause_analysis": "1. 网络延迟 P99 从 50ms 升高到 200ms\n2. 同时观察到 CPU 使用率上升 30%\n3. 后端服务响应时间同步增加",
    "actionable_steps": [
      "检查后端服务监控指标",
      "验证网络带宽使用情况",
      "考虑增加服务实例或优化查询"
    ],
    "confidence": 0.85
  }
}
```

## 🔍 故障案例库

项目内置 openEuler 社区常见故障模式：

```bash
# 查看所有案例 (CLI)
./target/release/podflow-cli case list

# 匹配当前状态 (CLI)
./target/release/podflow-cli case match --target pod:nginx

# HTTP API 方式
curl http://localhost:8080/cases
curl http://localhost:8080/cases/<case-id>
```

内置案例包括：
- `cpu_throttle`: CPU Throttle 导致服务延迟升高
- `memory_pressure`: 内存压力触发 OOM Kill
- `network_latency_spike`: 网络延迟 P99 异常升高
- `disk_io_latency`: 磁盘 IO 延迟导致应用卡顿

> **HTTP API 路由**: `/cases*` 5 条路由已恢复可用，受 API Key 保护

## 📈 监控与运维

### 健康检查

```bash
# 基础健康检查
curl http://localhost:8080/health

# 详细健康状态
curl http://localhost:8080/health/ready

# 统计信息
curl http://localhost:8080/health/stats
```

### 日志查看

```bash
# 查看服务日志
sudo journalctl -u podflow -f

# 查看采集守护进程日志
sudo journalctl -u podflow-collector -f

# 查看结构化诊断日志
tail -f /var/log/podflow/diagnostics.log
```

## 🐛 故障排除

### 常见问题

1. **权限不足**
   ```bash
   # 检查 bpftrace 权限
   sudo bpftrace -l 'tracepoint:syscalls:sys_enter_*' | head -5
   
   # 检查 capabilities
   sudo getcap /usr/local/bin/podflow-collector
   ```

2. **bpftrace 脚本加载失败**
   ```bash
   # 验证脚本语法
   sudo bpftrace -d /usr/share/podflow/bpftrace/network/tcp_connect.bt
   
   # 检查内核版本
   uname -r
   ```

3. **服务无法启动**
   ```bash
   # 检查端口占用
   sudo lsof -i :8080
   
   # 查看服务状态
   sudo systemctl status podflow
   sudo journalctl -u podflow -n 50
   ```

### 调试模式

```bash
# 启用调试日志
export RUST_LOG=debug
./target/release/podflow

# 或修改配置文件
log_level: "debug"
```

## 🤝 贡献指南

欢迎提交 Issue 和 Pull Request！

1. Fork 项目
2. 创建功能分支 (`git checkout -b feature/amazing-feature`)
3. 提交更改 (`git commit -m 'Add some amazing feature'`)
4. 推送到分支 (`git push origin feature/amazing-feature`)
5. 打开 Pull Request

### 开发环境设置

```bash
# 安装开发依赖
cargo install cargo-watch

# 运行测试
cargo test

# 开发模式运行
cargo watch -x run

# 代码格式化
cargo fmt

# 代码检查
cargo clippy
```

## 📄 许可证

本项目采用 MIT 许可证 - 查看 [LICENSE](LICENSE) 文件了解详情。

## 📞 联系方式

- **项目主页**: [https://github.com/TDnorthgarden/PodFlow](https://github.com/TDnorthgarden/PodFlow)
- **问题反馈**: [GitHub Issues](https://github.com/TDnorthgarden/PodFlow/issues)
- **文档**: [项目 Wiki](https://github.com/TDnorthgarden/PodFlow/wiki)

## 🙏 致谢

感谢以下开源项目：
- [Rust](https://www.rust-lang.org/) - 系统编程语言
- [Tokio](https://tokio.rs/) - 异步运行时
- [Axum](https://github.com/tokio-rs/axum) - Web 框架
- [bpftrace](https://github.com/iovisor/bpftrace) - eBPF 追踪工具
- [openEuler](https://www.openeuler.org/) - 开源操作系统

---

**PodFlow** - 让容器故障诊断更智能、更高效！ 🚀