# Containerd NRI 官方协议集成指南

本文档描述了 podflow 与 containerd NRI (Node Resource Interface) 官方协议的集成实现。

## 概述

podflow 支持两种 NRI 协议模式：

| 模式 | 配置值 | Feature | 说明 |
|------|--------|---------|------|
| **官方协议** (默认) | `protocol: official` | `nri-official` | containerd NRI v0.6.1 官方 ttrpc 协议，插件主动 dial runtime |
| **遗留协议** | `protocol: legacy` | `nri-grpc` | 自定义 nri.plugin.v1 + tonic gRPC，插件监听 socket |

> **默认行为**: `config.nri.protocol` 默认为 `official`，需编译时启用 `nri-official` feature。未启用该 feature 但启用了 `nri-grpc` 时自动回退 legacy 模式。

## 官方协议接入方式

### 1. 编译要求

```bash
# 启用官方 NRI 协议适配器 (默认构建不含此 feature)
cargo build --release --features nri-official
```

### 2. 配置文件

编辑 `/etc/podflow/config.yaml`：

```yaml
nri:
  enabled: true
  protocol: official  # 默认为 official
  # 官方协议配置 (legacy 模式下不使用以下字段)
  runtime_socket_path: "/var/run/nri/nri.sock"  # containerd NRI socket 路径
  plugin_name: "podflow"  # 插件名称
  plugin_idx: "00"        # 插件索引 (00-99)
```

### 3. containerd 配置

编辑 `/etc/containerd/config.toml`：

```toml
version = 2

[plugins."io.containerd.nri.v1.nri"]
  # 启用 NRI
  disable = false

  # NRI 套接字目录
  socket_path = "/var/run/nri"

  # 插件配置目录
  plugin_config_path = "/etc/nri/conf.d"

  # 插件扫描目录
  plugin_path = "/var/run/nri"
```

重启 containerd:

```bash
sudo systemctl restart containerd
```

### 4. 注册时序

官方协议适配器的连接和注册流程：

1. **插件主动 Dial**: 插件主动连接 runtime 的 nri.sock（不是监听）
2. **RegisterPlugin RPC**: 向 containerd 注册插件，声明支持的事件类型
3. **Configure RPC**: runtime 发送配置（events=0 表示全订阅所有生命周期事件）
4. **Synchronize RPC**: runtime 发送当前容器状态完整快照，插件执行 Pod 级 prune + 容器级对账

### 5. 事件映射

官方协议完整映射 containerd 容器生命周期：

| NRI 事件 | 说明 | 处理 |
|----------|------|------|
| `CreateContainer` | 容器创建 | 添加到映射表 |
| `UpdateContainer` | 容器更新 | 更新映射表，清理旧 cgroup/失效 PID 反查 |
| `StopContainer` | 容器停止 | **保留容器但清空 PID**（pid==0 字段不保证） |
| `RemoveContainer` | 容器删除 | 从映射表移除 |
| `CreatePodSandbox` | Pod 创建 | 添加 Pod 元信息 |
| `StopPodSandbox` | Pod 停止 | 标记 Pod 停止 |
| `RemovePodSandbox` | Pod 删除 | 移除 Pod 及关联容器 |
| `StateChange` | 状态变更 | 处理 REMOVE_CONTAINER/REMOVE_POD_SANDBOX 删除事件 |

> **Stop vs Remove 语义**: StopContainer 只清空 PID（保留容器记录供查询），实际删除只在 StateChange 的 REMOVE_CONTAINER/REMOVE_POD_SANDBOX 事件。

### 6. 断连重连与对账

- **指数退避重连**: 100ms → 200ms → 400ms → 800ms → 1.6s → 30s 循环
- **全量对账**: 每次重连后执行 Synchronize，Pod 级 prune + 容器级 RemoveContainer 对账
- **只读观察者**: 插件不调整容器状态，仅监听和记录

### 7. 健康检查

`/health` 端点新增 `components.nri_ready` 字段：

```json
{
  "status": "healthy",
  "components": {
    "nri_ready": true  // official 模式: configured && synchronized
  }
}
```

### 8. 元数据透出

- **全链路透出**: NRI labels/annotations 从 official/legacy 事件→映射表→持久化→HTTP API
- **详情接口**: `/v1/nri/pods/:uid` 和 `/api/v3/nri/pod` 返回完整 labels/annotations
- **列表接口**: `/v1/nri/pods` 和 `/v1/nri/pods/search` 默认不返回 metadata
- **查询参数**: 如需在列表中返回 metadata，添加 `?include_metadata=true`
- **入库限长规则**:
  - 跳过 `kubectl.kubernetes.io/last-applied-configuration` annotation
  - key>512B 跳过
  - 单值>4KiB 截断加 marker
  - 合计限长 16KiB
- **空 metadata**: 响应中省略字段

## 遗留协议（兼容）

遗留协议 (`protocol: legacy`) 保留用于兼容旧部署：

```yaml
nri:
  enabled: true
  protocol: legacy
  socket_path: "/var/run/nri/podflow.sock"  # 插件监听 socket
  auto_register: true
```

部署方式：

```bash
# 编译启用遗留协议
cargo build --release --features nri-grpc
```

## 架构

```
┌─────────────────────────────────────────────────────────────────┐
│                       Kubernetes Node                            │
├─────────────────────────────────────────────────────────────────┤
│                                                                  │
│   ┌──────────────┐      gRPC/Unix Socket      ┌──────────────┐ │
│   │  containerd  │  <──────────────────────>  │ podflow      │ │
│   │              │      NRI Protocol          │ NRI Plugin   │ │
│   │  (official)  │      (ttrpc 0.10.1)        │ (dial mode)  │ │
│   └──────────────┘                            └──────────────┘ │
│          │                                           │          │
│          │ CRI                                       │ HTTP     │
│          │                                           │          │
│   ┌──────────────┐                            ┌──────────────┐ │
│   │   CRI Shim   │                            │   HTTP API   │ │
│   │  (containerd)│                            │   (Port 8080)│ │
│   └──────────────┘                            └──────────────┘ │
│                                                          │       │
│                                                   ┌──────────┐   │
│                                                   │  CLI/UI  │   │
│                                                   └──────────┘   │
└─────────────────────────────────────────────────────────────────┘
```

## 实现组件

### 1. Protobuf 定义

- **官方协议**: `proto/nri_official.proto` (containerd NRI v0.6.1)
- **遗留协议**: `proto/nri.proto`
- **包含服务**:
  - `Runtime`: containerd 暴露给插件的服务（注册、更新容器）
  - `Plugin`: 插件暴露给 containerd 的服务（配置、同步、容器事件）

### 2. NRI Multiplexer

- **文件**: `src/collector/nri_official/mux.rs`
- **描述**: 自研 NRI mux，使用 8 字节大端 ConnID 帧在单 Unix 连接上实现双向逻辑流

### 3. 官方协议适配器

- **文件**: `src/collector/nri_official.rs`
- **描述**: containerd NRI v0.6.1 官方 ttrpc 协议只读适配器
- **功能**:
  - 插件主动 dial runtime nri.sock
  - RegisterPlugin → Configure(events=0 全订阅) → Synchronize
  - CreateContainer/UpdateContainer/StopContainer/StateChange 全映射
  - Stop 保留容器清 PID，删除只在 StateChange
  - 断连指数退避重连 + Synchronize 全量对账

### 4. 遗留协议实现 (legacy)

- **文件**: `src/collector/nri_containerd.rs`
- **描述**: 自定义 nri.plugin.v1 + tonic gRPC 实现
- **功能**:
  - Unix Socket 监听 (`/var/run/nri/podflow.sock`)
  - 自动向 containerd 注册
  - 处理 Configure/Synchronize/CreateContainer/UpdateContainer/StopContainer 事件

### 5. 集成启动

- **文件**: `src/main.rs`
- **描述**: 根据 `config.nri.protocol` 自动启动 official 或 legacy NRI 服务

## 部署方式

### 方式 1: 二进制直接部署 - 官方协议 (默认)

```bash
# 编译启用官方协议 (默认构建不含 nri-official feature)
cargo build --release --features nri-official

# 复制二进制文件
sudo cp target/release/podflow /usr/bin/

# 启动服务 (官方协议默认启用)
sudo podflow
```

### 方式 2: 二进制直接部署 - 遗留协议

```bash
# 编译启用遗留协议
cargo build --release --features nri-grpc

# 复制二进制文件
sudo cp target/release/podflow /usr/bin/

# 创建 NRI 配置目录 (旧路径)
sudo mkdir -p /etc/nri/conf.d

# 复制 NRI 插件配置 (仅 legacy 模式使用)
sudo cp deploy/nri/podflow-nri.toml /etc/nri/conf.d/

# 启动服务 (需指定 legacy 协议)
sudo podflow --config /etc/podflow/config.yaml
```

**RPM 安装路径变更**:
- **旧路径**: `/etc/nri/conf.d/podflow-nri.toml`
- **新路径**: `/usr/share/podflow/nri/`
- 99-podflow-nri.conf 需合并到 `/etc/containerd/config.toml` (不是 drop-in)

**Legacy 参考文件**:
- `podflow-nri.toml`: 仅 legacy 模式使用
- `99-podflow-nri.conf`: 官方 NRI 配置文件，需合并到 containerd 配置

### 方式 3: Systemd 服务部署

```bash
# 复制 systemd 服务文件
sudo cp systemd/podflow.service /etc/systemd/system/

# 重载 systemd
sudo systemctl daemon-reload

# 启动服务
sudo systemctl start podflow
sudo systemctl enable podflow
```

### 方式 4: Kubernetes DaemonSet 部署（推荐生产环境）

```bash
# 部署到 Kubernetes
kubectl apply -f deploy/kubernetes/podflow-nri-daemonset.yaml

# 验证部署
kubectl get pods -n kube-system -l app=podflow-nri
kubectl logs -n kube-system -l app=podflow-nri
```

**DaemonSet official 部署要点**:
- ConfigMap 配置: `nri {enabled:true, protocol:"official", runtime_socket_path:/var/run/nri/nri.sock, plugin_name:podflow, plugin_idx:"00"}`
- 环境变量: `PODFLOW_CONFIG=/etc/podflow/config.yaml`
- 鉴权配置: 需配置 `server.api_key` 和 `api_key_header` (生产环境必须替换占位值)
- `/var/run/nri` 需 hostPath 挂载
- 镜像需 `--features nri-official` 编译
- 99-podflow-nri.conf 需合并进 `/etc/containerd/config.toml` (不是 drop-in)
- podflow-nri.toml 标为 legacy 专用

## Containerd 配置

### 启用 NRI 支持

编辑 `/etc/containerd/config.toml`:

```toml
version = 2

[plugins."io.containerd.nri.v1.nri"]
  # 启用 NRI
  disable = false
  
  # NRI 套接字目录
  socket_path = "/var/run/nri"
  
  # 插件配置目录
  plugin_config_path = "/etc/nri/conf.d"
  
  # 插件扫描目录
  plugin_path = "/var/run/nri"
```

### 重启 containerd

```bash
sudo systemctl restart containerd
```

## 验证集成

### 1. 检查健康状态

```bash
# 检查 NRI ready 状态 (official 模式)
curl http://localhost:8080/health | jq '.components.nri_ready'

# 官方协议应返回 true (configured && synchronized)
```

### 2. 检查 containerd 日志 (官方协议)

```bash
# 查看 containerd 是否识别到官方协议插件
sudo journalctl -u containerd -f | grep -i nri

# 官方协议插件不创建监听 socket，而是主动 dial runtime
```

### 3. 检查 podflow 日志 (官方协议)

```bash
# 查看官方协议适配器日志
sudo journalctl -u podflow -f | grep -i "NriOfficial"

# 应看到: RegisterPlugin → Configure → Synchronize 流程
```

### 4. 使用 crictl 测试完整生命周期 (官方协议)

```bash
# 创建 Pod
crictl runp -r containerd /tmp/sandbox-config.json

# 创建容器
crictl create <pod-id> /tmp/container-config.json /tmp/sandbox-config.json

# 启动容器
crictl start <container-id>

# 停止容器
crictl stop <container-id>

# 删除容器
crictl rm <container-id>

# 停止 Pod
crictl stopp <pod-id>

# 删除 Pod
crictl rmp <pod-id>

# 检查 podflow 日志应看到完整生命周期映射
```

### 5. 检查遗留协议 Socket (legacy 模式)

```bash
# 仅 legacy 模式下才有监听 socket
ls -la /var/run/nri/podflow.sock

# 检查权限
stat /var/run/nri/podflow.sock
```

### 6. 运行 E2E 测试

```bash
# 运行端到端测试脚本
./tests/e2e_containerd_nri.sh
```

### 7. 真实环境验证 (Kylin V11 aarch64 / containerd 1.7.23)

已验证官方协议适配器在真实环境中正常工作：

- 注册/Configure/Synchronize 流程成功
- crictl runp/create/start/stop/rm/stopp/rmp 全生命周期映射断言 (cgroups_path/pid/labels)
- Stop 后容器保留 PID 清空
- 断连重连对账正常
- 测试期间发现并修复 stale PID 反查缺陷
- 系统 containerd 零接触，测后全部清理

## 参考

- [Containerd NRI GitHub](https://github.com/containerd/nri)
- [NRI Protocol Documentation](https://github.com/containerd/nri/tree/main/pkg/api)
