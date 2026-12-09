# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- **CI/CD**: 新增 GitHub Actions CI workflow (`.github/workflows/ci.yml`)
  - 自动运行单元测试 + 8 个集成测试
  - clippy 阻塞门禁 (退出码非 0 则失败，`-D warnings`)
  - 使用 rust-cache 加速构建
  - protoc 版本 21.12
  - 全部 action pin SHA (checkout/rust-toolchain/rust-cache/setup-protoc v3.0.0)
- **CHANGELOG**: 新增本变更日志文档
- **NRI Prometheus 指标**: 新增 `nri_mapping_table_size` 和 `nri_batch_queue_depth` 指标
- **blocking helper**: 新增 async handler 阻塞采集统一使用 `spawn_blocking`
- **规则管理 API**: 新增 11 条 `/v1/rules*` 路由 (受 API Key 保护)
  - 响应包含 note 说明
- **Email 告警渠道**: 支持 none/starttls/tls，password 优先 config 否则 env PODFLOW_SMTP_PASSWORD

#### 本轮遗留事项改进 (工作区待提交)

**A. 高级规则 API 开放**
- POST /v1/rules/correlation|statistical|trend 从 501 改为真实创建 (HTTP 201; 参数错误 400; 冲突 409)
- DynamicRuleDef 新增 rule_kind (threshold/correlation/statistical/trend) + 嵌套 params，serde 向后兼容旧阈值 YAML
- legacy operator 编码迁移 ("STATISTICAL:x"/"TREND:dir" 自动转 kind+deprecation warn，"CORRELATION" 返回 LegacyOperatorEncoding 错误提示改用 rule_kind)
- **引擎增量同步** (add/remove/update 单条增量、批量 diff)，未变规则(含内置高级规则)的历史状态在 CRUD 后保留
- reload_defaults 强制重建修复孤儿规则
- clear_all 的 default_rules_loaded 标志持久化 (重启不再重现默认规则)
- 参数校验 (window>0、关联条件递归非空、不可变字段变更 400、原值回传放行、RuleNotFound 404)
- CorrelationCondition All/Any 为结构变体 {"type":"all","conditions":[...]}

**B. AI 去重**
- 删除 llm_client.rs/real_ai_integration.rs/ai_enhanced_engine.rs/tests/real_ai_integration_test.rs (约 1500 行)
- 权威实现唯一 (ai/mod.rs AiAdapter + async_bridge 队列/worker)
- **修复 AI 完成通知通道** (原 start_ai_system 内部通道即创建即丢弃、main 传 None，通知循环启动即退出——现端到端接通)
- AI 完成告警仅 ai_status==Ok 推送 (should_push_alerts 纯函数)，失败/证据不足只本地落盘，避免双发
- 增强版复用原 dedup_key (依赖平台 upsert 语义，文档需注明)
- 新增 tests/ai_async_pipeline_test.rs 6 个离线测试 (mock HTTP 成功/失败/降级/队列-worker-store-通知端到端/失败通知)

**C. Email 告警渠道**
- lettre =0.11.25 (native-tls 复用现有 openssl，无新增 C 依赖)
- EmailAdapter 支持 none/starttls/tls (默认端口 25/587/465)、password 优先 config 否则 env PODFLOW_SMTP_PASSWORD (兼容 NUTS_SMTP_PASSWORD)、错误分类重试、health_check 建连探测、日志不含密码
- libc =0.2.155→=0.2.155→=0.2.191 (lettre→socket2 要求)
- tokio 补 net/time features
- config.yaml 增 email 渠道注释示例
- 告警渠道现状: webhook/dingtalk/wechat/email 已实现，Kafka/SMS 仍 UNSUPPORTED_CHANNEL

**C. 重命名收尾**
- 环境变量 PODFLOW_CONFIG/PODFLOW_NRI_*(6 个)/PODFLOW_AI_*(4 个)优先,NUTS_* 旧名兼容 fallback+一次性 deprecation warn
- collector daemon 日志 filter 修正(原 nuts_collector_daemon 永不匹配)
- from_nri_config 补齐 3 个缺失 env 覆盖
- 临时文件/目录名改 podflow

**D. nri_batch 修复**
- try_submit permit 随事件入队 (背压真实)
- worker 通道关闭正常退出
- flush 响应 notify 立即刷+默认 5s 超时 (flush_with_timeout)
- ChannelClosed 错误分类
- CI: 8 个集成测试文件 (新增 advanced_rules/ai_async_pipeline)，全部 action pin SHA (checkout/rust-toolchain/rust-cache/setup-protoc v3.0.0)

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

1. **Kafka/SMS 通道延后实现**: Kafka/SMS 通道返回 UNSUPPORTED_CHANNEL，仅 webhook/dingtalk/wechat/email 已实现
2. **AlertRuleEngine 未接主链路**: 告警引擎已实现但未接入 trigger/condition 主路径(仅通过测试验证)
3. **特权分离未接主链路**: collector daemon 未接主链路，主服务直接 sudo bpftrace
4. **无 scope 证据共用单桶**: 未指定 scope 的诊断请求所有证据共用单一统计桶，可能相互干扰 (规范行为)
5. **dedup_key 去重范围**: X-Dedup-Key 仅在同一诊断重试周期内去重，跨诊断 ID 不去重；增强版复用 dedup_key 依赖平台 upsert 语义
6. **shutdown 快照顺序**: 服务关闭时并发写入可能导致快照文件顺序不确定
7. **BackpressureStats 无写入点**: 统计指标存在但无实际写入代码
8. **base64 双版本**: 代码中同时存在 base64 0.21 和 0.22 版本依赖
9. **status_report 暴露 persist_path**: 规则状态 API 暴露文件系统路径，存在信息泄露风险

## [0.1.0] - 2024-01-XX (Initial Release)

### Added

- 初始版本发布
- 7 类容器性能证据采集 (Block I/O, Network, Syscall Latency, OOM, FS Stall, NRI Events, Cgroup Metrics)
- 5 种诊断规则支持 (Threshold, Trend, Correlation, Statistical, Custom)
- AI 增强集成 (OpenAI GPT-4/3.5, Anthropic Claude 3)
- Webhook 告警通道
- NRI 插件支持
- 案例库基础功能
