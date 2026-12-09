//! PodFlow Collector Daemon - 特权采集守护进程
//!
//! 此程序以特权模式运行（root 或 CAP_BPF + CAP_SYS_ADMIN），
//! 通过 Unix Socket 为非特权的 podflow 提供采集服务。
//!
//! # 权限要求
//! - 运行用户: root 或具有 CAP_BPF + CAP_SYS_ADMIN + CAP_SYS_PTRACE
//! - 文件权限: /run/podflow/collector.sock (0660, root:podflow)
//!
//! # 安全设计
//! - 只接受来自 Unix Socket 的请求
//! - 在连接层验证调用者 UID
//! - 限制单次采集时长（默认60秒）
//! - 白名单脚本路径验证
//! - 资源限制（cgroup）

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Parser;
use tokio::net::UnixListener;
use tokio::process::Command;
use tokio::sync::RwLock;
use tokio_stream::StreamExt;
use tonic::{transport::Server, Request, Response, Status};
use tracing::{error, info, warn};

// 导入认证类型
use podflow::auth::AuthenticatedStream;

// 引入生成的 protobuf 代码
mod proto {
    tonic::include_proto!("podflow.collector");
}

use proto::collector_server::{Collector, CollectorServer};
use proto::*;

/// 守护进程命令行参数
#[derive(Parser, Debug)]
#[command(name = "podflow-collector")]
#[command(about = "PodFlow privileged collector daemon")]
struct DaemonArgs {
    /// Unix Socket 路径（兼容旧版位置参数）
    #[arg(value_name = "SOCKET")]
    socket_path_positional: Option<String>,

    /// Unix Socket 路径
    #[arg(short, long, value_name = "PATH")]
    socket: Option<String>,

    /// 允许的 UID 列表，逗号分隔
    #[arg(long, value_name = "UIDS", default_value = "0,1000")]
    allowed_uids: String,

    /// Socket 属组（组名或数字 GID）
    #[arg(long, value_name = "GROUP")]
    socket_group: Option<String>,

    /// bpftrace 脚本根目录（部署默认 /usr/share/podflow/bpftrace，开发可指向 scripts/bpftrace）
    #[arg(
        long,
        value_name = "DIR",
        default_value = "/usr/share/podflow/bpftrace"
    )]
    scripts_dir: String,

    /// 允许执行任意脚本路径（绕过白名单，仅在受控环境使用）
    #[arg(long, value_name = "BOOL", default_value = "false")]
    allow_any_script: bool,
}

/// 守护进程配置
#[derive(Debug, Clone)]
struct DaemonConfig {
    /// Unix Socket 路径
    socket_path: String,
    /// 允许调用的 UID 列表
    allowed_uids: Vec<u32>,
    /// 最大采集时长（秒）
    max_duration_secs: u64,
    /// 脚本路径白名单（相对于 scripts_dir 的相对路径列表）
    script_whitelist: Vec<String>,
    /// 是否允许任意脚本路径（仅开发模式）
    allow_any_script: bool,
    /// bpftrace 脚本根目录
    scripts_dir: std::path::PathBuf,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            socket_path: "/run/podflow/collector.sock".to_string(),
            allowed_uids: vec![0, 1000], // root 和 uid 1000
            max_duration_secs: 60,
            script_whitelist: vec![
                "network/tcp_connect.bt".to_string(),
                "block_io/io_latency.bt".to_string(),
                "templates/network_latency.bt".to_string(),
                "templates/cgroup_contention.bt".to_string(),
                "templates/syscall_latency.bt".to_string(),
                "templates/fs_stall.bt".to_string(),
            ],
            allow_any_script: false,
            scripts_dir: std::path::PathBuf::from("/usr/share/podflow/bpftrace"),
        }
    }
}

/// 采集器状态
#[derive(Debug)]
struct CollectorState {
    /// 当前活跃的采集任务（使用 std::sync::Mutex，Drop guard 中可同步清理）
    active_collections: std::sync::Mutex<HashMap<String, tokio::task::AbortHandle>>,
    /// 统计信息
    stats: RwLock<CollectorStats>,
    /// 启动时间
    start_time: Instant,
}

impl CollectorState {
    fn new() -> Self {
        Self {
            active_collections: std::sync::Mutex::new(HashMap::new()),
            stats: RwLock::new(CollectorStats {
                total_requests: 0,
                success_count: 0,
                error_count: 0,
                timeout_count: 0,
                evidence_type_counts: HashMap::new(),
                bytes_collected_total: 0,
            }),
            start_time: Instant::now(),
        }
    }
}

/// Collector 服务实现
#[derive(Debug)]
struct CollectorService {
    config: DaemonConfig,
    state: Arc<CollectorState>,
}

#[tonic::async_trait]
impl Collector for CollectorService {
    /// 执行 bpftrace 采集
    async fn collect_bpftrace(
        &self,
        request: Request<CollectRequest>,
    ) -> Result<Response<CollectResponse>, Status> {
        let req = request.into_inner();
        let collection_id = format!("{}-{}", req.task_id, uuid::Uuid::new_v4());

        info!(
            "Collection request: id={}, script={}, duration={}s, pid={:?}",
            collection_id, req.script_path, req.duration_secs, req.scope_pid
        );

        // 1. 验证脚本路径（返回 canonical 后的合法路径）
        let validated_path = match self.is_script_allowed(&req.script_path) {
            Some(path) => path,
            None => {
                error!("Script not in whitelist: {}", req.script_path);
                return Err(Status::permission_denied(format!(
                    "Script not in whitelist: {}",
                    req.script_path
                )));
            }
        };

        // 2. 限制采集时长
        let duration_secs = req.duration_secs.min(self.config.max_duration_secs);

        // 3. 执行采集（在独立任务中运行，支持 cancel）
        let start = Instant::now();
        let req_for_task = req.clone();
        let cid_for_task = collection_id.clone();
        let script_path = validated_path.to_string_lossy().to_string();
        let handle = tokio::spawn(async move {
            run_bpftrace(&req_for_task, &cid_for_task, duration_secs, &script_path).await
        });
        let abort_handle = handle.abort_handle();
        {
            let mut active = self.state.active_collections.lock().unwrap();
            active.insert(collection_id.clone(), abort_handle);
        }
        // Drop guard：任何路径退出（包括 future 被 drop）都会把任务从活跃表中移除
        let guard = ActiveCollectionGuard {
            state: self.state.clone(),
            collection_id: Some(collection_id.clone()),
        };
        // 显式 forget 会导致 guard 不 drop，所以不调用 forget，依靠作用域结束 drop
        let _guard = guard;

        let result = match handle.await {
            Ok(r) => r,
            Err(join_err) if join_err.is_cancelled() => Err((
                "cancelled".to_string(),
                "Collection was cancelled".to_string(),
            )),
            Err(join_err) => Err((
                "error".to_string(),
                format!("Collection task failed: {}", join_err),
            )),
        };
        let duration_ms = start.elapsed().as_millis() as u64;

        // 4. 更新统计
        self.update_stats(&result, &req.evidence_type).await;

        // 5. 构建响应
        let response = match result {
            Ok((output, event_count)) => {
                let bytes_collected = output.len() as u64;
                info!(
                    "Collection {} completed: {} events, {} bytes",
                    collection_id, event_count, bytes_collected
                );
                CollectResponse {
                    collection_id,
                    raw_output: output.into_bytes(),
                    duration_ms,
                    status: "success".to_string(),
                    error_msg: None,
                    event_count,
                    bytes_collected,
                }
            }
            Err((status, msg)) => {
                error!(
                    "Collection {} failed: status={}, msg={}",
                    collection_id, status, msg
                );
                CollectResponse {
                    collection_id,
                    raw_output: Vec::new(),
                    duration_ms,
                    status,
                    error_msg: Some(msg),
                    event_count: 0,
                    bytes_collected: 0,
                }
            }
        };

        Ok(Response::new(response))
    }

    /// 读取 /proc 文件
    async fn read_proc(
        &self,
        request: Request<ReadProcRequest>,
    ) -> Result<Response<ReadProcResponse>, Status> {
        let req = request.into_inner();

        // 安全验证：只允许访问 /proc/<pid>/ 下的特定文件
        let allowed_files = ["maps", "status", "stat", "cmdline", "environ", "fd"];
        let _path = Path::new(&req.path);

        // 检查路径是否在允许的范围内
        if !is_safe_proc_path(&req.path, &allowed_files) {
            return Err(Status::permission_denied(
                "Access to this path is not allowed",
            ));
        }

        let full_path = format!("/proc/{}", req.path);

        match tokio::fs::read(&full_path).await {
            Ok(content) => Ok(Response::new(ReadProcResponse {
                content,
                exists: true,
                error_msg: None,
            })),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok(Response::new(ReadProcResponse {
                    content: Vec::new(),
                    exists: false,
                    error_msg: Some(format!("File not found: {}", full_path)),
                }))
            }
            Err(e) => Err(Status::internal(format!("Failed to read file: {}", e))),
        }
    }

    /// 取消采集
    async fn cancel_collection(
        &self,
        request: Request<CancelRequest>,
    ) -> Result<Response<CancelResponse>, Status> {
        let req = request.into_inner();

        let mut active = self.state.active_collections.lock().unwrap();

        if let Some(handle) = active.remove(&req.collection_id) {
            handle.abort();
            info!("Collection {} cancelled: {}", req.collection_id, req.reason);
            Ok(Response::new(CancelResponse {
                success: true,
                status: "cancelled".to_string(),
            }))
        } else {
            // 对已完成或从未存在的条目不返回 success，避免调用方误判
            Ok(Response::new(CancelResponse {
                success: false,
                status: "not_found".to_string(),
            }))
        }
    }

    /// 健康检查
    async fn health(
        &self,
        request: Request<HealthRequest>,
    ) -> Result<Response<HealthResponse>, Status> {
        let include_stats = request.into_inner().include_stats;

        let uptime_secs = self.state.start_time.elapsed().as_secs();
        let active_collections = self.state.active_collections.lock().unwrap().len() as u32;

        let (total, capabilities) = if include_stats {
            let stats = self.state.stats.read().await;
            (stats.total_requests, check_capabilities())
        } else {
            (0, vec![])
        };

        Ok(Response::new(HealthResponse {
            healthy: true,
            version: env!("CARGO_PKG_VERSION").to_string(),
            active_collections,
            total_collections: total,
            uptime_secs,
            socket_path: self.config.socket_path.clone(),
            capabilities,
        }))
    }

    /// 权限检查
    ///
    /// 客户端主动上报 UID 进行权限验证。
    /// 真正的 UID 校验已在 Unix Socket 连接层完成。
    async fn check_permission(
        &self,
        request: Request<PermissionCheckRequest>,
    ) -> Result<Response<PermissionCheckResponse>, Status> {
        let uid = request.into_inner().uid;
        let allowed = self.config.allowed_uids.contains(&uid);

        info!(
            "[Auth] Permission check from UID {}, allowed: {}, allowed_list: {:?}",
            uid, allowed, self.config.allowed_uids
        );

        let message = if allowed {
            format!("UID {} is allowed to use collector", uid)
        } else {
            format!(
                "UID {} is not in allowed list: {:?}",
                uid, self.config.allowed_uids
            )
        };

        let permissions = if allowed {
            vec![
                "collect".to_string(),
                "read_proc".to_string(),
                "cancel".to_string(),
            ]
        } else {
            vec![]
        };

        Ok(Response::new(PermissionCheckResponse {
            allowed,
            granted_permissions: permissions,
            message,
        }))
    }
}

/// 脚本路径校验错误
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScriptValidationError {
    /// 脚本文件不存在或无法访问
    NotFound,
    /// 请求路径位于 scripts_dir 之外
    OutsideScriptsDir,
    /// 脚本不在白名单中
    NotInWhitelist,
}

impl std::fmt::Display for ScriptValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "script not found"),
            Self::OutsideScriptsDir => write!(f, "script outside scripts directory"),
            Self::NotInWhitelist => write!(f, "script not in whitelist"),
        }
    }
}

/// 校验请求的脚本路径是否合法。
///
/// 规则：
/// - 相对路径会相对于 `scripts_dir` 解析；
/// - 对请求路径和 `scripts_dir` 均做 canonicalize；
/// - 要求 canonical 后的请求路径位于 `scripts_dir` 之下（starts_with，分量级）；
/// - 相对于 `scripts_dir` 的路径必须与白名单条目逐项等值比较；
/// - 删除原来的双向 ends_with 匹配，防止后缀/前缀绕过。
pub fn validate_script_path(
    scripts_dir: &std::path::Path,
    requested_path: &str,
    whitelist: &[String],
) -> Result<std::path::PathBuf, ScriptValidationError> {
    use std::path::Path;

    let requested = Path::new(requested_path);
    let resolved = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        scripts_dir.join(requested)
    };

    let canonical = resolved
        .canonicalize()
        .map_err(|_| ScriptValidationError::NotFound)?;
    let canonical_dir = scripts_dir
        .canonicalize()
        .map_err(|_| ScriptValidationError::NotFound)?;

    if !canonical.starts_with(&canonical_dir) {
        return Err(ScriptValidationError::OutsideScriptsDir);
    }

    let rel = canonical
        .strip_prefix(&canonical_dir)
        .map_err(|_| ScriptValidationError::OutsideScriptsDir)?;
    let rel_str = rel.to_string_lossy();

    if whitelist.iter().any(|w| w == &rel_str) {
        Ok(canonical)
    } else {
        Err(ScriptValidationError::NotInWhitelist)
    }
}

impl CollectorService {
    fn new(config: DaemonConfig) -> Self {
        Self {
            config,
            state: Arc::new(CollectorState::new()),
        }
    }

    /// 检查脚本是否在白名单中
    fn is_script_allowed(&self, script_path: &str) -> Option<std::path::PathBuf> {
        if self.config.allow_any_script {
            return Some(std::path::PathBuf::from(script_path));
        }

        validate_script_path(
            &self.config.scripts_dir,
            script_path,
            &self.config.script_whitelist,
        )
        .ok()
    }

    /// 更新统计信息
    async fn update_stats(
        &self,
        result: &Result<(String, u32), (String, String)>,
        evidence_type: &str,
    ) {
        let mut stats = self.state.stats.write().await;
        stats.total_requests += 1;

        match result {
            Ok((output, _)) => {
                stats.success_count += 1;
                stats.bytes_collected_total += output.len() as u64;
                *stats
                    .evidence_type_counts
                    .entry(evidence_type.to_string())
                    .or_insert(0) += 1;
            }
            Err((status, _)) => {
                if status == "timeout" {
                    stats.timeout_count += 1;
                } else {
                    stats.error_count += 1;
                }
            }
        }
    }
}

/// Drop guard：在 collect_bpftrace 未来被 drop 时确保从 active_collections 中移除任务。
struct ActiveCollectionGuard {
    state: Arc<CollectorState>,
    collection_id: Option<String>,
}

impl Drop for ActiveCollectionGuard {
    fn drop(&mut self) {
        if let Some(id) = self.collection_id.take() {
            let mut active = self.state.active_collections.lock().unwrap();
            active.remove(&id);
        }
    }
}

/// 运行 bpftrace 采集
///
/// `script_path` 已经过白名单校验并 canonicalize，可直接使用。
async fn run_bpftrace(
    req: &CollectRequest,
    _collection_id: &str,
    max_duration_secs: u64,
    script_path: &str,
) -> Result<(String, u32), (String, String)> {
    // 检查脚本文件是否存在（防御性校验，白名单步骤已 canonicalize）
    if !Path::new(script_path).exists() {
        return Err((
            "error".to_string(),
            format!("Script not found: {}", script_path),
        ));
    }

    // 构建命令
    let mut cmd = Command::new("bpftrace");
    cmd.arg(script_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    // 多 PID 支持：优先使用 scope_pids，兼容旧版 scope_pid
    if !req.scope_pids.is_empty() {
        for pid in &req.scope_pids {
            cmd.arg("-p").arg(pid.to_string());
        }
    } else if let Some(pid) = req.scope_pid {
        cmd.arg("-p").arg(pid.to_string());
    }

    // 启动进程（kill_on_drop 会在 future 被 drop 时同步终止子进程）
    let child = cmd.spawn().map_err(|e| {
        (
            "error".to_string(),
            format!("Failed to spawn bpftrace: {}", e),
        )
    })?;

    run_bpftrace_child(child, max_duration_secs, req.duration_secs).await
}

/// 读取 stderr/stdout，等待子进程退出，并校验退出码。
///
/// 正常读取到 stdout EOF 后，调用 wait()；若退出码非 0 则返回 status="error"
/// 并携带 stderr 尾部。超时路径保持现有 timeout 语义。
async fn run_bpftrace_child(
    mut child: tokio::process::Child,
    max_duration_secs: u64,
    requested_duration_secs: u64,
) -> Result<(String, u32), (String, String)> {
    // 获取 stdout/stderr
    let stdout = child
        .stdout
        .take()
        .ok_or(("error".to_string(), "Failed to capture stdout".to_string()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or(("error".to_string(), "Failed to capture stderr".to_string()))?;

    // 并行读取 stderr 到 bounded buffer，避免管道写端阻塞导致死锁
    let stderr_handle = tokio::spawn(async move {
        read_to_end_limited(stderr, 64 * 1024)
            .await
            .unwrap_or_default()
    });

    // 在超时内读取 stdout
    let timeout = Duration::from_secs(max_duration_secs.min(requested_duration_secs));
    let read_future = tokio::time::timeout(timeout, read_to_end(stdout));
    let output_result = read_future.await;

    match output_result {
        Ok(Ok(output)) => {
            let stderr_bytes = stderr_handle.await.unwrap_or_default();
            let stderr_text = String::from_utf8_lossy(&stderr_bytes);
            let tail = tail_str(&stderr_text, 2048);

            // wait() 后校验退出码；正常被 kill 的超时路径不会走到这里
            match child.wait().await {
                Ok(status) if status.success() => {
                    let output_str = String::from_utf8_lossy(&output);
                    let event_count = output_str.lines().count() as u32;
                    Ok((output_str.to_string(), event_count))
                }
                Ok(status) => Err((
                    "error".to_string(),
                    format!(
                        "bpftrace exited with status {}: stderr tail: {}",
                        status, tail
                    ),
                )),
                Err(e) => Err((
                    "error".to_string(),
                    format!("Failed to wait for bpftrace: {}; stderr tail: {}", e, tail),
                )),
            }
        }
        Ok(Err(e)) => Err(("error".to_string(), format!("Failed to read output: {}", e))),
        Err(_) => {
            // 超时：child 被 drop，kill_on_drop 会同步 kill 子进程
            Err((
                "timeout".to_string(),
                format!("Collection timed out after {}s", max_duration_secs),
            ))
        }
    }
}

/// 从字符串尾部截取最多 max_bytes 字节，不拆分 UTF-8 字符边界。
fn tail_str(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut pos = s.len() - max_bytes;
    while pos < s.len() && !s.is_char_boundary(pos) {
        pos += 1;
    }
    &s[pos..]
}

/// 与 `read_to_end` 类似，但最多读取 max_bytes 字节，防止超大 stderr 阻塞。
async fn read_to_end_limited<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    max_bytes: usize,
) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut total = 0usize;
    loop {
        let n = reader.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        let to_copy = n.min(max_bytes.saturating_sub(total));
        buffer.extend_from_slice(&chunk[..to_copy]);
        total += to_copy;
        if total >= max_bytes {
            break;
        }
    }
    Ok(buffer)
}

/// 安全地读取 /proc 路径
fn is_safe_proc_path(path: &str, allowed_files: &[&str]) -> bool {
    // 路径格式应该是: <pid>/<file> 或 <pid>/task/<tid>/<file>
    let parts: Vec<&str> = path.split('/').collect();

    // 至少需要两部分: pid/file
    if parts.len() < 2 {
        return false;
    }

    // 验证 PID 部分是数字
    if parts[0].parse::<u32>().is_err() {
        return false;
    }

    // 检查文件是否在白名单中
    let file_name = parts[parts.len() - 1];
    allowed_files.contains(&file_name)
}

/// 读取命令输出
async fn read_to_end<R: tokio::io::AsyncRead + Unpin>(mut reader: R) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut buffer = Vec::new();
    reader.read_to_end(&mut buffer).await?;
    Ok(buffer)
}

/// 检查当前进程的 capabilities
fn check_capabilities() -> Vec<String> {
    let mut caps = vec![];

    // 读取 /proc/self/status
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if line.starts_with("CapEff:") {
                if let Some(caps_hex) = line.split(':').nth(1) {
                    if let Ok(caps_val) = u64::from_str_radix(caps_hex.trim(), 16) {
                        // CAP_BPF = 39
                        if (caps_val >> 39) & 1 == 1 {
                            caps.push("CAP_BPF".to_string());
                        }
                        // CAP_SYS_ADMIN = 21
                        if (caps_val >> 21) & 1 == 1 {
                            caps.push("CAP_SYS_ADMIN".to_string());
                        }
                        // CAP_SYS_PTRACE = 19
                        if (caps_val >> 19) & 1 == 1 {
                            caps.push("CAP_SYS_PTRACE".to_string());
                        }
                    }
                }
                break;
            }
        }
    }

    caps
}

/// 创建安全的 Unix Socket
async fn create_secure_socket(path: &str) -> std::io::Result<UnixListener> {
    use std::os::unix::fs::PermissionsExt;

    // 如果 socket 文件已存在，删除它
    if Path::new(path).exists() {
        tokio::fs::remove_file(path).await?;
    }

    // 确保目录存在
    let dir = Path::new(path)
        .parent()
        .unwrap_or(Path::new("/run/podflow"));

    // 仅当目录是本次新建时才设置权限；已存在目录（如 /tmp）一律不改，
    // 避免清掉 sticky bit 等既有权限。
    let newly_created = !dir.exists();
    tokio::fs::create_dir_all(dir).await?;
    if newly_created {
        tokio::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).await?;
    }

    // 创建 socket
    let listener = UnixListener::bind(path)?;

    // 设置权限 (0660 = rw-rw----)
    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660)).await?;

    info!("Unix socket created at {} with permissions 0660", path);

    Ok(listener)
}

/// 解析允许的 UID 列表
fn parse_allowed_uids(s: &str) -> Vec<u32> {
    s.split(',')
        .map(|x| x.trim())
        .filter(|x| !x.is_empty())
        .filter_map(|x| x.parse().ok())
        .collect()
}

/// 解析组名或数字 GID
fn resolve_group_gid(name_or_gid: &str) -> Result<libc::gid_t, String> {
    if let Ok(gid) = name_or_gid.parse::<libc::gid_t>() {
        return Ok(gid);
    }

    let c_name =
        std::ffi::CString::new(name_or_gid).map_err(|_| "Invalid group name".to_string())?;
    let gr = unsafe { libc::getgrnam(c_name.as_ptr()) };
    if gr.is_null() {
        return Err(format!("Group {} not found", name_or_gid));
    }
    Ok(unsafe { (*gr).gr_gid })
}

/// 设置 socket 属组
fn chown_socket_to_group(path: &str, group: &str) -> Result<(), Box<dyn std::error::Error>> {
    let gid = resolve_group_gid(group)?;
    let c_path = std::ffi::CString::new(path)?;
    unsafe {
        if libc::chown(c_path.as_ptr(), 0, gid) == -1 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // 初始化日志
    tracing_subscriber::fmt()
        .with_env_filter("podflow_collector=info,error")
        .init();

    // 解析命令行参数
    let args = DaemonArgs::parse();

    let socket_path = args
        .socket
        .or(args.socket_path_positional)
        .unwrap_or_else(|| "/run/podflow/collector.sock".to_string());

    info!("Starting podflow-collector v{}", env!("CARGO_PKG_VERSION"));

    // 检查权限
    let uid = unsafe { libc::getuid() };
    let caps = check_capabilities();

    if uid != 0 && !caps.contains(&"CAP_BPF".to_string()) {
        error!("Insufficient privileges: need root or CAP_BPF");
        eprintln!("Error: This daemon requires root or CAP_BPF capability");
        std::process::exit(1);
    }

    info!("Running as UID: {}, Capabilities: {:?}", uid, caps);

    // 创建配置
    let allowed_uids = parse_allowed_uids(&args.allowed_uids);
    if allowed_uids.is_empty() {
        error!("No valid allowed UIDs provided; daemon will not accept any connection");
        eprintln!("Error: No valid allowed UIDs provided");
        std::process::exit(1);
    }

    let scripts_dir = std::path::PathBuf::from(&args.scripts_dir);
    let config = DaemonConfig {
        socket_path: socket_path.clone(),
        allowed_uids: allowed_uids.clone(),
        scripts_dir,
        allow_any_script: args.allow_any_script,
        ..DaemonConfig::default()
    };

    // 创建安全的 Unix Socket
    let listener = create_secure_socket(&socket_path).await?;

    // 设置 socket 属组
    if let Some(group) = args.socket_group.as_ref() {
        if let Err(e) = chown_socket_to_group(&socket_path, group) {
            error!("Failed to chown socket to group {}: {}", group, e);
            return Err(e);
        }
        info!("Socket {} ownership set to group {}", socket_path, group);
    }

    info!("Collector daemon listening on {}", socket_path);

    // 创建服务
    let service = CollectorService::new(config);

    // 启动 gRPC 服务器，在连接层做 UID 校验
    let allowed_uids_for_stream = allowed_uids;
    let incoming =
        tokio_stream::wrappers::UnixListenerStream::new(listener).filter_map(move |res| {
            let allowed = allowed_uids_for_stream.clone();
            match res {
                Ok(stream) => match AuthenticatedStream::new(stream, allowed) {
                    Ok(auth) => Some(Ok(auth.into_inner())),
                    Err(e) => {
                        warn!("Rejected unauthorized Unix socket connection: {}", e);
                        None
                    }
                },
                Err(e) => Some(Err(e)),
            }
        });

    Server::builder()
        .add_service(CollectorServer::new(service))
        .serve_with_incoming(incoming)
        .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_scripts_dir() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("bpftrace");
        std::fs::create_dir_all(root.join("network")).unwrap();
        std::fs::create_dir_all(root.join("block_io")).unwrap();
        std::fs::create_dir_all(root.join("templates")).unwrap();
        std::fs::create_dir_all(root.join("evil/scripts/bpftrace/network")).unwrap();

        std::fs::write(root.join("network/tcp_connect.bt"), "test").unwrap();
        std::fs::write(root.join("block_io/io_latency.bt"), "test").unwrap();
        std::fs::write(root.join("templates/syscall_latency.bt"), "test").unwrap();
        std::fs::write(
            root.join("evil/scripts/bpftrace/network/tcp_connect.bt"),
            "evil",
        )
        .unwrap();

        // 创建一个位于 scripts_dir 之外的真实文件，用于测试 ../ 穿越
        std::fs::write(dir.path().join("outside.bt"), "outside").unwrap();

        (dir, root)
    }

    #[test]
    fn test_validate_script_path_valid_relative() {
        let (_dir, root) = temp_scripts_dir();
        let whitelist = vec!["network/tcp_connect.bt".to_string()];
        let result = validate_script_path(&root, "network/tcp_connect.bt", &whitelist);
        assert!(result.is_ok(), "合法相对路径应该通过校验");
    }

    #[test]
    fn test_validate_script_path_absolute_outside() {
        let (_dir, root) = temp_scripts_dir();
        let whitelist = vec!["network/tcp_connect.bt".to_string()];
        let result = validate_script_path(&root, "/etc/passwd", &whitelist);
        assert!(
            matches!(result, Err(ScriptValidationError::OutsideScriptsDir)),
            "scripts_dir 外的绝对路径应该被拒绝"
        );
    }

    #[test]
    fn test_validate_script_path_suffix_spoof() {
        let (_dir, root) = temp_scripts_dir();
        let whitelist = vec!["network/tcp_connect.bt".to_string()];
        // 旧的双向 ends_with 会把 "bpftrace/network/tcp_connect.bt" 后缀匹配成白名单，
        // 新的逐项等值比较应拒绝。
        let result = validate_script_path(
            &root,
            "evil/scripts/bpftrace/network/tcp_connect.bt",
            &whitelist,
        );
        assert!(
            matches!(result, Err(ScriptValidationError::NotInWhitelist)),
            "后缀伪装路径应该被拒绝"
        );
    }

    #[test]
    fn test_validate_script_path_traversal() {
        let (_dir, root) = temp_scripts_dir();
        let whitelist = vec!["network/tcp_connect.bt".to_string()];
        let result = validate_script_path(&root, "../outside.bt", &whitelist);
        assert!(
            matches!(result, Err(ScriptValidationError::OutsideScriptsDir)),
            "../ 穿越应该被拒绝"
        );
    }

    #[test]
    fn test_validate_script_path_symlink_outside() {
        // scripts-dir 内 symlink 指向外部文件应被识别为 OutsideScriptsDir
        let (_dir, root) = temp_scripts_dir();
        let outside = _dir.path().join("outside_target.bt");
        std::fs::write(&outside, "evil").unwrap();
        let symlink = root.join("network/symlink.bt");
        std::os::unix::fs::symlink(&outside, &symlink).unwrap();

        let whitelist = vec!["network/tcp_connect.bt".to_string()];
        let result = validate_script_path(&root, "network/symlink.bt", &whitelist);
        assert!(
            matches!(result, Err(ScriptValidationError::OutsideScriptsDir)),
            "指向 scripts_dir 外部的 symlink 应该被拒绝"
        );
    }

    #[tokio::test]
    async fn test_run_bpftrace_child_nonzero_exit_reports_error() {
        // 用 sh 模拟 bpftrace 输出 stderr 并以非零退出
        let child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg("echo err >&2; exit 1")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();

        let result = run_bpftrace_child(child, 5, 1).await;
        assert!(result.is_err(), "非零退出应返回 Err");
        let (status, msg) = result.unwrap_err();
        assert_eq!(status, "error");
        assert!(
            msg.contains("stderr tail: err"),
            "错误消息应包含 stderr 尾部: {}",
            msg
        );
    }
}
