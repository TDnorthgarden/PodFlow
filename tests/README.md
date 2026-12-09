# 集成测试说明

## 测试结构

```
tests/
├── advanced_rules_integration_test.rs  # 高级规则集成测试 (本轮新增)
├── ai_async_pipeline_test.rs           # AI 异步流水线测试 (本轮新增)
├── api_integration_test.rs             # API 端点集成测试
├── containerd_nri_integration_example.rs  # Containerd NRI 集成示例
├── fault_injection_test.rs             # 故障注入测试
├── k8s_e2e_test.rs                     # K8s E2E 测试 (需 k8s-integration feature)
├── nri_integration_test.rs             # NRI 集成测试
├── python_adapters_test.rs             # Python 适配器测试
├── uid_validation_test.rs              # UID 验证测试
└── README.md                           # 本文件
```

## 测试覆盖

### 1. 单元测试 (cargo test --lib)

- **结果**: 203 passed, 0 failed, 1 ignored (需真实 SMTP)
- **运行命令**: `cargo test --locked --lib`
- **无需特殊权限**

### 2. 集成测试 (CI 选中 8 个文件)

| 测试文件 | 通过 | 失败 | Ignored | 说明 |
|---------|------|------|---------|------|
| advanced_rules_integration_test | 5 | 0 | 0 | 高级规则 API 测试 (本轮新增) |
| ai_async_pipeline_test | 6 | 0 | 0 | AI 异步流水线测试 (本轮新增) |
| nri_integration_test | 4 | 0 | 0 | NRI 事件接收 |
| api_integration_test | 6 | 0 | 3 | 需 root/bpftrace 环境 |
| fault_injection_test | 3 | 0 | 1 | 耗时套件 |
| python_adapters_test | 8 | 0 | 0 | Python 适配器 |
| uid_validation_test | 11 | 0 | 0 | UID 权限验证 |
| containerd_nri_integration_example | 10 | 0 | 0 | Containerd NRI 示例 |
| **合计** | **53** | **0** | **4** | - |

> **注**: k8s_e2e_test 需要 k8s-integration feature，不在 CI 默认选中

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

### 3. 需要额外环境

- `k8s_e2e_test`: 需要 k8s-integration feature
- api_integration_test 部分用例: 需要 root + bpftrace

### 4. 不包含在默认 CI

- e2e_full_pipeline (需 root/外网)
- real_ai_integration (需外网)
- release_profile (需 release 构建)
- concurrent_stress (需 root)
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
| 单元测试 (lib) | 203 | 0 | 1 | 无 (需真实 SMTP) |
| 高级规则集成 | 5 | 0 | 0 | 无 |
| AI 异步流水线 | 6 | 0 | 0 | 无 |
| NRI 集成 | 4 | 0 | 0 | 无 |
| API 集成 | 6 | 0 | 3 | 无 (部分需 root) |
| 故障注入 | 3 | 0 | 1 | 无 |
| Python 适配器 | 8 | 0 | 0 | 无 |
| UID 验证 | 11 | 0 | 0 | 无 |
| Containerd NRI | 10 | 0 | 0 | 无 |
| **总计** | **256** | **0** | **5** | - |

> **测试数据来源**: 非 root、无 K8s/containerd 环境实测
> **CI 门禁**: clippy -D warnings (退出码非 0 则失败)、fmt --check (退出码非 0 则失败)
> **工具链**: Rust 1.90.0 固定 (rust-toolchain.toml)
