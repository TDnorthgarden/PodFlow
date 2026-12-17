# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Breaking Changes

- **AlertSeverity serde 格式**: 必须使用小写 (`critical`, `high`, `medium`, `low`, `info`)，旧写法 (`Critical`, `High` 等) 解析失败
- **ThresholdOperator serde 格式**: 必须使用 snake_case (`greater_than`, `less_than`, `equal_to`, `not_equal_to`)，旧写法 (`GreaterThan`, `LessThan` 等) 解析失败
- **AlertRule.channels 默认值**: 省略时默认 `["webhook"]`，空数组 `[]` 时警告并回退群发
- **output_dir 默认值**: 从 `/tmp/podflow` 改为 `/var/log/podflow`
- **permission 配置段移除**: `config.permission` 死配置已删除，`/health` 端点改为返回 `collector_mode`

### Added

- **官方 NRI 协议适配器**: 新增 containerd NRI v0.6.1 官方协议适配器 (feature: `nri-official`)
  - 插件主动 dial runtime nri.sock → RegisterPlugin → Configure(events=0 全订阅) → Synchronize
  - CreateContainer/UpdateContainer/StopContainer/StateChange 全生命周期映射
  - **Stop 保留容器但清 PID，删除只在 StateChange(REMOVE_CONTAINER/REMOVE_POD_SANDBOX)**
  - 单 Unix 连接双向逻辑流: 自研 NRI mux 使用 8 字节大端 ConnID 帧
  - 断连指数退避重连 (100ms×2 至 1.6s 后 30s) + Synchronize 全量对账 (Pod 级 prune + 容器级 RemoveContainer)
  - 只读观察者模式，不调整容器
- **NRI 协议配置**: 新增 `config.nri.protocol` 配置项 (`official` | `legacy`)
  - 默认 `official` (需 nri-official feature)
  - 未编译 nri-official 但编译 nri-grpc 时回退 legacy + warn
  - `official` 模式下不使用 socket_path/auto_register (插件不监听)
- **健康检查增强**: `/health` 新增 `components.nri_ready` 字段 (official 模式: configured && synchronized)
- **NriContainerInfo 增强**: 新增 labels/annotations 透传字段与 clear_pids 标志 (pid==0 非保证字段不误清 PID)
- **映射表修复**: 容器更新清理旧 cgroup/失效 PID 反查、共享 cgroup 保守不误删
- **RPM 构建增强**: `%build features` 新增 `nri-official` feature
- **CI 测试步骤**: 新增 nri-official 与 nri-official,nri-grpc 组合的 check/clippy/lib 测试步骤
- **集成测试**: 新增 `nri_official_test` 离线 mock runtime 集成测试 (反向 mux，六阶段+容器级对账扩展)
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

#### 本轮改进 (工作区待提交)

**A. AlertRuleEngine 接入主链路**
- 告警经规则引擎评估后按 `rule.channels` 定向推送 (`push_channels_with_retry`)
- **稳定 dedup_key**: `{rule_id}-{scope_key}` 使抑制窗口真正生效（原 `task_id` 每请求新 UUID 抑制永不生效）
- 空 scope（pod_uid/cgroup_id 全 None）回退 task_id 且不抑制
- 规则配置支持 `alert.rules` 内联或 `alert.rules_file` 外部 YAML
- **serde breaking**: `AlertSeverity` 必须小写、`ThresholdOperator` 必须 snake_case
- `AlertRule.channels` 省略默认 `["webhook"]`，空 channels 警告并回退群发
- 未配置规则 → 保持 legacy 群发（向后兼容）
- 配置规则无匹配 → 不推送
- 规则解析失败 → fail-closed 空引擎（不群发），SIGHUP 可恢复
- SIGHUP 热更规则（含 `configured` 标志）
- 全渠道推送失败释放抑制窗口
- 周期清理 `active_alerts`（300s/3600s）
- 引擎路径支持无结论的纯证据阈值规则（`MetricThreshold`），legacy 路径保留空结论门控
- AI 增强复评共享同一引擎（窗口内被抑制避免双发）

**B. 特权分离接线**
- 新 feature `collector-client`（tonic/prost/tokio-stream/hyper-util，默认构建不链接）
- 四类 bpftrace collector 拆 raw+parse（进程内行为不变）
- `CollectorRuntime` 三模式 `in_process`/`daemon`/`auto`（`config.collector`，默认 `in_process`；`auto` 回退需 `fallback=in_process` 且 `allow_dev_mode`）
- client Unix socket gRPC（`connect_with_connector`，`connect_timeout` 5s，每 RPC 超时）
- `TriggerState`/`ConditionTrigger` 8 调用点接线，cgroup 留进程内
- `PermissionConfig`/`permission.rs` 死配置删除，`/health` 改 `collector_mode`
- mock gRPC 往返测试（`tests/collector_runtime_test.rs`，feature 门控，进 CI）

**C. daemon 安全加固**
- **UID 连接层校验**（`AuthenticatedStream`/`SO_PEERCRED`，fail-closed，`--allowed-uids` 空→启动报错）
- **脚本白名单** `canonicalize`+`scripts-dir` 包含+等值比较（修复双向 `ends_with` 后缀绕过漏洞，`--scripts-dir` 默认 `/usr/share/podflow/bpftrace`，与 RPM 一致）
- `--allow-any-script` 显式开关（删除 debug 自动放行）
- symlink 外指拒绝
- PID 过滤 `-p`（多 PID proto `scope_pids`）
- 时长按配置窗口（原硬编码 5s）
- 可取消采集（`AbortHandle`+drop guard）
- `kill_on_drop` 防孤儿 root bpftrace
- stderr 有界读取+退出码检查（非零→error 状态，修复运行期失败被报 success）
- `DAEMON_ERROR`/`DAEMON_CANCELLED`/`BPFTRACE_NO_OUTPUT` → 证据 `failed`（不再掩盖为 partial/success）
- socket `--socket-group` chown（仅新建目录设权限，不破坏 `/tmp` sticky）
- clap CLI（`--socket`/`--allowed-uids`/`--socket-group`/`--scripts-dir`，位置参数兼容）
- systemd ExecStart 对齐
- RPM `%build` 加 `collector-client` feature、collector 子包 Requires podflow

**D. 小项**
- `nri_v3` shutdown（`&self`）顺序 flush→快照→abort
- main 优雅停机（SIGTERM/ctrl_c+`with_graceful_shutdown`）
- `BackpressureStats` 真实写入+监控刷新
- `RuleManagerStatus.persist_path` 不再经 API 泄漏
- output_dir 统一读 config（默认 `/var/log/podflow`，原 trigger 硬编码 `/tmp/podflow`）
- `ai.queue_capacity` 配置化（默认 1000）
- base64 直接依赖升 =0.23.1（与 lettre 合并，reqwest 传递 0.21 仍在）

**A1. 高级规则 API 开放**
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

**F. NRI 元数据透出与限长**
- NRI labels/annotations 全链路透出: official 与 legacy 事件→映射表→持久化→HTTP API
- 详情接口 (`/v1/nri/pods/:uid`、 `/api/v3/nri/pod`) 返回完整 metadata
- 列表接口 (`/v1/nri/pods`、 `/v1/nri/pods/search`) 默认不返回 metadata，需 `?include_metadata=true`
- 入库侧限长规则:
  - 跳过 `kubectl.kubernetes.io/last-applied-configuration` annotation
  - key>512B 跳过
  - 单值>4KiB 截断加 marker
  - 合计限长 16KiB
- 空 metadata 响应省略字段

**G. DaemonSet official 化**
- ConfigMap 配置: `nri {enabled:true, protocol:"official", runtime_socket_path:/var/run/nri/nri.sock, plugin_name:podflow, plugin_idx:"00"}`
- 环境变量: `PODFLOW_CONFIG=/etc/podflow/config.yaml`，删除 legacy env (`PODFLOW_NRI_SOCKET_PATH`/`AUTO_REGISTER`)
- server.api_key + api_key_header 示例 (Secret 渲染指引,生产必须替换占位值)
- `/var/run/nri` hostPath 挂载
- 镜像需 `--features nri-official` 编译
- 99-podflow-nri.conf 为官方 containerd 片段 (需合并进 `/etc/containerd/config.toml`,不是 drop-in)
- podflow-nri.toml 标为 legacy 专用
- RPM 改为安装到 `/usr/share/podflow/nri/` 而非 `/etc/nri/conf.d`

**H. collector daemon 自动重连**
- 懒重连 + 2s 退避 (启动首次不做退避)
- 传输类错误失效连接 (Unknown/Internal 连续 3 次失效)
- 请求级错误 (NotFound/PermissionDenied/Timeout) 不失效
- `Arc::ptr_eq` 防误删新连接
- Auto 模式 RPC 传输失败即回退 (满足三条件)
- daemon 不可用统一 NetworkError (HTTP 503)

**I. SMS 渠道 (通用 HTTP)**
- url/method/template (占位符 `{title}{severity}{description}{dedup_key}`)/headers JSON/authorization/timeout_secs/content_type json|text
- json 模式占位符值做 JSON 转义
- 无模板默认 JSON
- 429/5xx/超时可重试,4xx 不可重试
- ChannelConfig Debug 脱敏
- health_check 校验状态码
- 错误体截断 1KiB
- Kafka 仍延后 (需 librdkafka C 依赖,aarch64 需专门验证构建)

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
- **stale PID 反查修复**: 容器更新时清理失效 PID 反查，避免 stale 映射
- **容器级对账增强**: Synchronize 时执行容器级 RemoveContainer 对账
- **pid==0 语义修正**: 明确 pid==0 为非保证字段，清 PID 时使用 clear_pids 标志保护
- **cgroup 变更清理**: 容器更新时清理旧 cgroup 映射
- **快照可靠投递**: 修复 NRI 事件快照投递可靠性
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

#### 本轮修复
- **SMS JSON 转义**: json 模式下模板占位符值做 JSON 转义
- **daemon 错误码**: daemon 不可用统一返回 HTTP 503 (NetworkError)
- **首次连接退避**: 启动首次连接不做退避，避免启动慢
- **传输错误兜底**: 传输类错误 (Unknown/Internal) 连续 3 次失效才断开连接
- **RPM 配置安装路径**: 从 `/etc/nri/conf.d` 改为 `/usr/share/podflow/nri/`
- **元数据暴露面**: 列表接口默认不返回 metadata，需显式 `?include_metadata=true`

#### 远程真实环境验证与修复 (Kylin V11 SP1 aarch64 / 内核 6.6 / bpftrace 0.19.1 真实环境)

> **验证概要**: 离线交付验证成功，vendor 依赖 + Rust 1.90.0 aarch64 + protoc 21.12 离线构建成功；严格白名单 daemon 模式 5 类证据真实采集成功 (network/block_io/syscall_latency/fs_stall/cgroup_contention，含根 cgroup 与 /user.slice 真实指标)；UID 拒绝/白名单拒绝/symlink 逃逸拒绝生效；nri.enabled=false 确认不写 /var/lib/podflow；NRI webhook 路径正常；9 个 bpftrace 脚本真实内核 smoke 全 PASS。

**① bpftrace 脚本 0.19.x 兼容**
- 修复 `count(@map)` 滥用 → 改用直接累加或保留映射
- 修复 `probeFunc` → `func`/`kretprobe` 语法 (kprobe 仅支持 `argN`)
- 修复 `probeFunc args` → `ret` → `retval` 语义 (kretprobe 返回值)
- 内核 6.6 探针适配:
  - `blk_account_io_*` → `block_rq_insert`/`block_rq_complete` tracepoint (含排队时间)
  - `block_rq_abort` → `block_rq_error` tracepoint
  - `vfs_openat` → `sys_enter_openat` tracepoint
  - `__alloc_pages_slowpath` → `__alloc_pages_noprof` (厂商内核符号，注释已注明)
  - `sched_stat_throttled` → `sched_stat_iowait` (字段改名 iowait_delay_us，非 CFS 限流)
  - 删除不存在探针 `ftrace_raw_event_sched_sched_stat`

**② nri.enabled 门控 + 配置映射修复**
- `nri.enabled=false` 时不初始化 V3/不开 sled/不启插件
- NriV3 配置映射生效 (`db_path` 可配置)
- 修复同路径双开冲突

**③ daemon 脚本路径归一与错误分类**
- `scripts/bpftrace/` 前缀兼容 (可写 `network/tcp_connect.bt` 或 `scripts/bpftrace/network/tcp_connect.bt`)
- 错误分类: `not_found` (脚本不存在/路径不在白名单) vs `permission_denied` (UID 不在白名单)
- 启动时校验 `scripts_dir` 存在性 (不存在则报错)

**④ 采集语义修正**
- 窗口到期 + 有数据/控制行 = success (原误判 timeout/partial)
- 提前异常退出: 即使有输出也标记为 error
- daemon 错误文本输出到 stderr
- stdout 64MiB 有界截断 + 标记
- 服务端解码上限 1MiB

**⑤ cgroup 采集增强**
- 无 cgroup_id 不伪造 contention_score
- 根 cgroup 内存估算: `anon + file` (去 shmem 重复)
- `cgroup_root` 可配置

**⑥ nri_containerd Unix socket 连接修复**
- 改用 `connect_with_connector` (与 collector client 一致)

**⑦ fault 套件修复**
- 移除 SocketDisconnect 桩 (3 真实场景)
- register 单测补 gRPC mock

**⑧ test_bpftrace_standard.sh 假绿修复**
- 改为真 smoke + 静态 lint

**⑨ .gitignore 补全**
- 排除验证产物

### Changed

- **采集语义**: cgroup_contention 从 POC 数据改为真实采集，语义更精确
- **NRI 协议默认**: `config.nri.protocol` 默认值从 legacy 改为 `official` (需 nri-official feature)
- **回退策略**: 当未编译 nri-official 但编译 nri-grpc 时，自动回退 legacy 模式并输出警告
- **RPM features 更新**: `%build features` 包含 `nri-official`
- **测试策略**: 
  - 删除过期测试结果
  - 更新为当前实测数据 (非 root 环境)
  - 明确 ignored 用例及原因
  - 标注 CI 选择性运行策略
- **告警配置字段**: config.yaml 的 alert 段从无效字段(webhook_url/throttle_secs)迁移至真实字段(endpoint/channels)
- **AI 配置字段**: config.yaml 的 ai 段从无效字段(provider/api_base)迁移至真实字段(provider/endpoint/api_key等)
- **规则持久化**: 新增 rules.persist_path 配置，启动时加载规则，原子持久化(临时文件+rename)
- **列表接口默认不含 metadata**: `/v1/nri/pods` 和 `/v1/nri/pods/search` 默认不返回 labels/annotations，需 `?include_metadata=true`
- **错误码语义**: daemon 不可用时统一返回 HTTP 503 (NetworkError)

### Known Issues

1. **Kafka 通道延后**: 需 librdkafka C 依赖，aarch64 需专门验证构建
2. **scripts-dir 须 root 属主**: TOCTOU 缓解需确保脚本目录由 root 拥有
3. **k8s DaemonSet 鉴权配置**: API Key 占位符需在生产环境替换为真实值
4. **真实 daemon e2e 需 root**: 非 root 环境只能测进程内模式
5. **MetricThreshold.duration_secs 未实现**: 阈值规则的时间窗口参数尚未支持
6. **AlertNotification 类型未使用**: 告警通知类型字段已定义但未在推送时填充
7. **concurrent_stress 吞吐阈值测试在低性能环境失败**: 环境限制，不在 CI (高并发压力测试需高性能机器)
8. **oom_events.bt 依赖厂商内核符号**: 需内核开启 `sched_schedstats=1` 和厂商特定符号
9. **bpftrace 脚本探针与内核版本相关**: 脚本内已注释注明各探针依赖的内核版本
10. **官方适配器需 nri-official feature**: 默认构建不含此 feature，需显式编译 (`cargo build --features nri-official`)
11. **未做真实 K8s 集群部署验证**: DaemonSet 部署样例未在真实 K8s 集群中验证

## [0.1.0] - 2024-01-XX (Initial Release)

### Added

- 初始版本发布
- 7 类容器性能证据采集 (Block I/O, Network, Syscall Latency, OOM, FS Stall, NRI Events, Cgroup Metrics)
- 5 种诊断规则支持 (Threshold, Trend, Correlation, Statistical, Custom)
- AI 增强集成 (OpenAI GPT-4/3.5, Anthropic Claude 3)
- Webhook 告警通道
- NRI 插件支持
- 案例库基础功能
