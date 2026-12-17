# 集成测试说明

## 测试结构

```
tests/
├── advanced_rules_integration_test.rs  # 高级规则集成测试
├── ai_async_pipeline_test.rs           # AI 异步流水线测试
├── api_integration_test.rs             # API 端点集成测试
├── collector_runtime_test.rs           # collector 运行时测试 (collector-client feature)
├── containerd_nri_integration_example.rs  # Containerd NRI 集成示例
├── fault_injection_test.rs             # 故障注入测试
├── k8s_e2e_test.rs                     # K8s E2E 测试 (需 k8s-integration feature)
├── nri_integration_test.rs             # NRI 集成测试
├── python_adapters_test.rs             # Python 适配器测试
├── test_daemon_observer_e2e.sh         # daemon e2e shell 脚本测试
├── test_privilege_separation.sh        # 特权分离 shell 脚本测试
├── uid_validation_test.rs              # UID 验证测试
└── README.md                           # 本文件
```

## 测试覆盖

### 1. 单元测试 (cargo test --lib)

- **默认构建**: 259 passed, 0 failed, 1 ignored (需真实 SMTP)
- **nri-official feature**: 274 passed
- **nri-grpc feature**: 265 passed
- **双 feature (nri-official + nri-grpc)**: 280 passed
- **运行命令**: `cargo test --locked --lib` 或 `cargo test --locked --lib --features nri-official`
- **无需特殊权限**

### 2. 集成测试 (CI 选中 8 个文件)

| 测试文件 | 通过 | 失败 | Ignored | 说明 |
|---------|------|------|---------|------|
| advanced_rules_integration_test | 5 | 0 | 0 | 高级规则 API 测试 |
| ai_async_pipeline_test | 6 | 0 | 0 | AI 异步流水线测试 |
| nri_integration_test | 4 | 0 | 0 | NRI 事件接收 |
| nri_official_test | 1 | 0 | 0 | 官方 NRI 协议离线测试 (反向 mux,六阶段+容器级对账) |
| api_integration_test | 6 | 0 | 3 | 需 root/bpftrace 环境 |
| fault_injection_test | 3 | 0 | 1 | 耗时套件 |
| python_adapters_test | 8 | 0 | 0 | Python 适配器 |
| uid_validation_test | 11 | 0 | 0 | UID 权限验证 (非 root,collector-client 时+1) |
| containerd_nri_integration_example | 10 | 0 | 0 | Containerd NRI 示例 |
| **合计 (CI 默认)** | **53** | **0** | **4** | + nri_official_test 1/1 |

#### Feature 附加测试

| 测试文件 | 通过 | 失败 | Ignored | 说明 |
|---------|------|------|---------|------|
| collector_runtime_test | 10 | 0 | 0 | collector-client feature |
| uid_validation_test (+1) | 12 | 0 | 1 | collector-client feature 额外 1 个 |
| daemon bin 白名单测试 | 13 | 0 | 0 | daemon feature (shell 脚本) |

> **注**: k8s_e2e_test 需要 k8s-integration feature，不在 CI 默认选中

#### 本轮新增测试类别

- **collector daemon 重连测试**: 测试懒重连、退避策略、传输错误失效、请求错误不失效、Auto 模式回退
- **NRI 元数据限长测试**: 测试 key>512B 跳过、单值>4KiB 截断、合计限长 16KiB、空 metadata 省略字段
- **SMS 渠道测试**: 测试模板占位符 JSON 转义、重试策略 (429/5xx/超时可重试、4xx 不可重试)
- **旧快照兼容测试**: 测试 Stop 后容器保留 PID 清空的向后兼容

### 3. Ignored 测试用例

#### api_integration_test (3 ignored)
- `test_trigger_with_real_bpftrace` - 需 root + bpftrace
- `test_trigger_with_syscall_collection` - 需 root + bpftrace  
- `test_full_pipeline_with_bpftrace` - 需 root + bpftrace

#### fault_injection_test (1 ignored)
- `test_concurrent_collections_stress` - 耗时套件，默认跳过

## 运行测试

### 运行所有测试
```bash
cargo test --locked
```

### 仅运行单元测试
```bash
cargo test --locked --lib
```

### 运行集成测试（非 root 环境）
```bash
# 高级规则集成测试 (本轮新增)
cargo test --locked --test advanced_rules_integration_test

# AI 异步流水线测试 (本轮新增)
cargo test --locked --test ai_async_pipeline_test

# NRI 集成测试
cargo test --locked --test nri_integration_test

# 官方 NRI 协议集成测试 (反向 mux mock,六阶段+容器级对账扩展)
cargo test --locked --test nri_official_test

# API 集成测试（部分需要 root）
cargo test --locked --test api_integration_test

# 故障注入测试
cargo test --locked --test fault_injection_test

# Python 适配器测试
cargo test --locked --test python_adapters_test

# UID 验证测试
cargo test --locked --test uid_validation_test

# Containerd NRI 集成示例
cargo test --locked --test containerd_nri_integration_example

# collector 运行时测试 (需要 collector-client feature)
cargo test --locked --features collector-client --test collector_runtime_test

# daemon bin 白名单测试 (需要 daemon feature)
cargo test --locked --features daemon --test test_daemon_observer_e2e
cargo test --locked --features daemon --test test_privilege_separation
```

### 运行需要 root + bpftrace 的测试
```bash
# 需要 root 权限
sudo cargo test --locked --test api_integration_test

# 需要 Kubernetes 集群
cargo test --locked --features k8s-integration --test k8s_e2e_test
```

## CI 测试策略

GitHub Actions CI (`.github/workflows/ci.yml`) 配置：

### 1. 质量门禁 (严格模式)

- **clippy**: `cargo clippy --all-targets --no-deps -- -D warnings` (退出码非 0 则失败)
- **fmt**: `cargo fmt --all -- --check` (退出码非 0 则失败)
- **check**: 4 组合测试 (默认/api/nri-grpc/k8s-integration)

> **注**: 本轮清理后 clippy 警告 135→0，有 17 处带理由的局部 `#[allow]` 注解

### 2. 默认运行 (非 root 环境)

- `cargo test --locked --lib` (单元测试)
- `cargo test --locked --test nri_integration_test`
- `cargo test --locked --test api_integration_test`
- `cargo test --locked --test fault_injection_test`
- `cargo test --locked --test python_adapters_test`
- `cargo test --locked --test uid_validation_test`
- `cargo test --locked --test containerd_nri_integration_example`
- `cargo test --locked --test advanced_rules_integration_test`
- `cargo test --locked --test ai_async_pipeline_test`

### 3. Feature 门控测试

- `cargo test --locked --features collector-client --test collector_runtime_test`
- `cargo test --locked --features daemon --test test_daemon_observer_e2e` (shell 脚本)
- `cargo test --locked --features daemon --test test_privilege_separation` (shell 脚本)
- `cargo test --locked --features nri-official --lib` (官方 NRI 协议单元测试)
- `cargo test --locked --features nri-official --test nri_official_test` (官方 NRI 协议集成测试)
- `cargo test --locked --features nri-official,nri-grpc --lib` (双 feature 组合测试)

### 3. 需要额外环境

- `k8s_e2e_test`: 需要 k8s-integration feature
- api_integration_test 部分用例: 需要 root + bpftrace

### 4. 不包含在默认 CI

- e2e_full_pipeline (需 root/外网)
- real_ai_integration (需外网)
- release_profile (需 release 构建)
- **concurrent_stress (需 root/高性能环境)**: 吞吐阈值测试在低性能环境会失败，仅在高规格机器 CI 中运行
- security_audit (需专业工具)

## 测试环境

- **操作系统**: Linux
- **Rust 工具链**: 1.70+
- **protoc**: 21.12
- **权限**: 大部分测试无需 root，集成测试部分需要 root + bpftrace
- **特殊依赖**: K8s 集群 (仅 k8s_e2e_test)

## 测试结果摘要

| 测试类型 | 通过 | 失败 | Ignored | 环境要求 |
|---------|------|------|---------|----------|
| 单元测试 (默认) | 273 | 0 | 1 | (ignored 项需真实 SMTP) |
| 单元测试 (nri-official) | 288 | 0 | 0 | nri-official feature |
| 单元测试 (nri-grpc) | 279 | 0 | 0 | nri-grpc feature |
| 单元测试 (双 feature) | 280 | 0 | 0 | nri-official + nri-grpc |

### 远程真实环境验证

#### Kylin V11 SP1 aarch64 / 内核 6.6 / bpftrace 0.19.1 root

| 测试套件 | 通过 | 失败 | 说明 |
|----------|------|------|------|
| 单元测试 (lib,含 feature 测试) | 262 | 0 | 包含 collector-client/daemon/nri-grpc/k8s-integration feature |
| e2e_full_pipeline | 5 | 0 | 5 类证据真实采集 (network/block_io/syscall_latency/fs_stall/cgroup_contention) |
| api --ignored | 3 | 0 | 需 root + bpftrace 环境 |
| uid --ignored | 1 | 0 | 需 root + collector-client feature |
| fault 全量 | 3 | 3 | 移除 SocketDisconnect 桩，3 真实场景 |

#### Kylin V11 aarch64 / containerd 1.7.23 真实环境 (官方 NRI 适配器)

| 测试套件 | 通过 | 失败 | 说明 |
|----------|------|------|------|
| 官方 NRI 协议接入 | 1 | 0 | 注册/Configure/Synchronize 流程 |
| crictl 生命周期映射 | 1 | 0 | runp/create/start/stop/rm/stopp/rmp 全映射断言 (cgroups_path/pid/labels) |
| Stop 语义验证 | 1 | 0 | Stop 后容器保留 PID 清空 |
| 断连重连对账 | 1 | 0 | 指数退避重连 + Synchronize 全量对账 |
| 系统 containerd 零接触 | 1 | 0 | 测后全部清理 |

> **远程验证内容**: vendor 依赖离线构建成功 + Rust 1.90.0 aarch64 + protoc 21.12 离线构建成功 + 严格白名单 daemon 模式 5 类证据真实采集成功 (含根 cgroup 与 /user.slice 真实指标) + UID 拒绝/白名单拒绝/symlink 逃逸拒绝生效 + nri.enabled=false 确认不写 /var/lib/podflow + NRI webhook 路径正常 + 9 个 bpftrace 脚本真实内核 smoke 全 PASS + **官方 NRI 适配器端到端全通过**

> **测试数据来源**: 非 root、无 K8s/containerd 环境实测 (本地); Kylin V11 SP1 aarch64 root 真实环境 (远程)
> **CI 门禁**: clippy -D warnings (退出码非 0 则失败)、fmt --check (退出码非 0 则失败)
> **工具链**: Rust 1.90.0 固定 (rust-toolchain.toml)
