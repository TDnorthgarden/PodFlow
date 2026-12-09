# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- **CI/CD**: 新增 GitHub Actions CI workflow (`.github/workflows/ci.yml`)
  - 自动运行单元测试 + 6 个集成测试
  - clippy 报告模式 (退出码 0，仅报告不阻塞)
  - 使用 rust-cache 加速构建
  - protoc 版本 21.12
- **CHANGELOG**: 新增本变更日志文档
- **NRI Prometheus 指标**: 新增 `nri_mapping_table_size` 和 `nri_batch_queue_depth` 指标
- **blocking helper**: 新增 async handler 阻塞采集统一使用 `spawn_blocking`
- **规则管理 API**: 新增 11 条 `/v1/rules*` 路由 (受 API Key 保护)
  - 响应包含 note 说明

#### 本轮遗留事项改进 (工作区待提交)

**A. 规则 API 接入诊断引擎**
- trigger/condition 诊断改用共享 Arc<RuleManager>(TriggerState 结构体)
- API 增删改阈值规则即时生效
- 严格 operator 校验(仅 > < >= <=)
- POST /v1/rules/correlation|statistical|trend 三端点现返回 HTTP 501 UNSUPPORTED_RULE_TYPE(高级规则类型暂未开放)
- rebuild 保留默认规则
- rules.persist_path 配置+启动加载+原子持久化(临时文件+rename)
- 与内置规则同名拒绝
- status 报告区分 builtin/engine/动态规则
- statistical/trend/correlation 规则历史按 scope 隔离(LRU 上限 1024 scope,关联缓存上限 2048 条)

**B. 告警多渠道+链路接通**
- 新增 DingTalk(可选 HmacSHA256 加签,text/markdown)与 WeChat 企业微信(text/markdown)适配器
- AlertRouter+RetryingAlertPusher 接入 ResultPublisher
- trigger/condition 主路径诊断后异步推送(空结论跳过)
- severity 映射修正(结论 0-10 越大越严重→9-10 Critical/7-8 High/5-6 Medium/3-4 Low/其余 Info)
- Webhook 加 X-Dedup-Key 头
- AlertConfig 新增 channels(类型小写 webhook/dingtalk/wechat),旧 endpoint 字段向后兼容
- Email/Kafka/SMS 明确返回 UNSUPPORTED_CHANNEL(延后实现)
- alert_id 去除 XXX 占位
- config.yaml 的 ai/alert 段修正为真实字段(原 webhook_url/throttle_secs/provider/api_base 是不存在字段被静默忽略)
- 新增依赖 hmac =0.12.1、base64 =0.21.7

**C. 重命名收尾**
- 环境变量 PODFLOW_CONFIG/PODFLOW_NRI_*(6 个)/PODFLOW_AI_*(4 个)优先,NUTS_* 旧名兼容 fallback+一次性 deprecation warn
- collector daemon 日志 filter 修正(原 nuts_collector_daemon 永不匹配)
- from_nri_config 补齐 3 个缺失 env 覆盖
- 临时文件/目录名改 podflow

**D. 清理**
- 删除孤儿 src/completion.rs、src/proto/podflow.collector.rs、find_cgroup_path、NriFrame
- tests/containerd_nri_integration_example.rs 原 10 个空壳测试按现行 API 重写为真实测试

**E. 质量门禁**
- clippy 警告 135→0(17 处带理由局部 #[allow])
- cargo fmt 全量
- 新增 rust-toolchain.toml 固定 1.90.0
- CI 收紧:clippy -D warnings、新增 fmt --check job、check 增加 --all-targets 与 api/k8s-integration feature(共 4 组合)

### Fixed

> **注**: 部分修复已随 commit 04ee63d 提交，其余在工作区待提交。本轮遗留事项改进已全部纳入上方 Added 段落。

#### 第一轮修复 (已提交: commit 04ee63d)

- **syscall_latency 脚本路径**: 修正为 `scripts/bpftrace/templates/syscall_latency.bt`
- **syscall_latency 解析兼容**: 支持 `syscall_id` 和 `duration_us` 字段
- **syscall_latency p99 越界**: 修复 p99 百分位计算溢出
- **cgroup_contention 采集**: 从硬编码 POC 假数据改为真实 cgroup v2/v1 采集 (窗口增量/亚核配额初版)
- **案例 API 恢复**: `/cases*` 5 条路由恢复可用
- **规则 API 挂载**: `/v1/rules*` 11 条路由挂载
- **blocking helper**: 新增 async handler 阻塞采集统一使用 `spawn_blocking`
- **NRI 指标与 sled 锁修复**: 
  - 新增 `nri_mapping_table_size` 和 `nri_batch_queue_depth` 指标
  - `NriV3` shutdown 释放 sled 锁
- **benches API 漂移**: 修复 benches 模块 API 变更导致的编译错误

#### 第二轮修复 (待提交)

- **cgroup_id 校验修正**: 允许 `/kubepods` 前导斜杠、拒绝 `..` 路径
- **bpftrace 生命周期管理**:
  - 统一脚本路径解析 (CWD → `/usr/share/podflow/bpftrace/`)
  - SIGINT 优雅停止
  - 有界 stderr 读取 (避免管道阻塞)
  - 区分窗口超时/提前崩溃 (`expected_stop`)
- **亚核配额优化**: 去除 `.max(1.0)` 修正
- **fs_stall 事件名映射**: 修正事件名映射 + p99 修复
- **健康窗口语义修正**: NO_OUTPUT 事件不再误判失败
- **nri_batch permit 修正**: permit 随事件入队使 flush 真实等待
- **测试腐化清理**:
  - 删除 `NriSocketClient` 死代码
  - 确定性故障注入
  - deadline 轮询替代固定 sleep

#### 本轮遗留事项修复 (工作区待提交)
- **规则 API 已接入诊断引擎**: 阈值规则即时生效，高级类型返回 501
- **告警链路已接通**: webhook/dingtalk/wechat 渠道已实现并接入 ResultPublisher
- **重命名已完成**: 环境变量 PODFLOW_* 优先，NUTS_* 兼容 fallback+warn
- **代码质量门禁收紧**: clippy -D warnings，fmt --check，工具链固定 1.90.0

### Changed

- **采集语义**: cgroup_contention 从 POC 数据改为真实采集，语义更精确
- **测试策略**: 
  - 删除过期测试结果
  - 更新为当前实测数据 (非 root 环境)
  - 明确 ignored 用例及原因
  - 标注 CI 选择性运行策略
- **告警配置字段**: config.yaml 的 alert 段从无效字段(webhook_url/throttle_secs)迁移至真实字段(endpoint/channels)
- **AI 配置字段**: config.yaml 的 ai 段从无效字段(provider/api_base)迁移至真实字段(provider/endpoint/api_key等)
- **规则持久化**: 新增 rules.persist_path 配置，启动时加载规则，原子持久化(临时文件+rename)

### Known Issues

1. **高级规则类型暂未开放**: POST /v1/rules/correlation|statistical|trend 返回 HTTP 501 UNSUPPORTED_RULE_TYPE，引擎内置默认高级规则仍参与诊断
2. **告警通道延后实现**: Email/Kafka/SMS 通道返回 UNSUPPORTED_CHANNEL，仅 webhook/dingtalk/wechat 已实现
3. **特权分离未接入主链路**: collector daemon 未接主链路，主服务直接 sudo bpftrace
4. **AI 三套实现待去重**: async_bridge/llm_client/real_ai_integration 存在冗余，需统一架构
5. **clear_all 状态不持久化**: 删除所有规则后重启服务，默认规则会重新加载
6. **rebuild 重置统计/趋势历史**: 调用 /v1/rules/reload 会清空 statistical/trend/correlation 规则的历史数据
7. **无 scope 证据共用单桶**: 未指定 scope 的诊断请求所有证据共用单一统计桶，可能相互干扰
8. **dedup_key 去重范围有限**: X-Dedup-Key 仅在同一诊断重试周期内去重，跨诊断 ID 不去重
9. **AlertRuleEngine 未接主链路**: 告警引擎已实现但未接入 trigger/condition 主路径(仅通过测试验证)
10. **CI action 未 pin SHA**: GitHub Actions workflow 未固定 action commit SHA，存在供应链风险
11. **集成测试环境**:
    - 4 个集成测试用例需要 root/bpftrace 环境
    - k8s_e2e_test 需要 k8s-integration feature 和真实 K8s 集群

## [0.1.0] - 2024-01-XX (Initial Release)

### Added

- 初始版本发布
- 7 类容器性能证据采集 (Block I/O, Network, Syscall Latency, OOM, FS Stall, NRI Events, Cgroup Metrics)
- 5 种诊断规则支持 (Threshold, Trend, Correlation, Statistical, Custom)
- AI 增强集成 (OpenAI GPT-4/3.5, Anthropic Claude 3)
- Webhook 告警通道
- NRI 插件支持
- 案例库基础功能
