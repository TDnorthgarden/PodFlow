//! PodFlow - HTTP 服务主程序
//!
//! 纯服务端二进制，通过 HTTP API 提供诊断服务。
//! CLI 客户端请使用独立的 podflow-cli。

use axum::Router;
use podflow::api::case::router as case_router;
use podflow::api::condition::ConditionTrigger;
use podflow::api::diagnosis::{router as diagnosis_router, DiagnosisApiState};
use podflow::api::health::{router as health_router, AppState};
use podflow::api::nri::router as nri_router;
use podflow::api::nri_v3_enhanced::{router as nri_v3_enhanced_router, NriV3ApiState};
use podflow::api::rule_management::router as rule_router;
use podflow::api::rule_management::RuleApiState;
use podflow::api::trigger::router as trigger_router;
use podflow::api::trigger::TriggerState;
use podflow::collector::nri_mapping_v2::NriMappingTableV2;
use podflow::collector::nri_v3::{create_nri_v3_with_config, NriV3};
use podflow::collector::oom_events::{OomEventListener, OomListenerConfig};
use podflow::collector::runtime::{
    CollectorFallback, CollectorMode, CollectorRuntime, CollectorRuntimeConfig,
};
use podflow::diagnosis::case_library::CaseLibrary;
use podflow::diagnosis::rule_manager::RuleManager;

use podflow::ai::async_bridge::{start_ai_system, AiResultStore, AiWorker, AiWorkerConfig};
use podflow::ai::{AiAdapter, EvidenceCheckConfig};
#[cfg(feature = "nri-grpc")]
use podflow::collector::nri_containerd::ContainerdNriConfig;
#[cfg(any(feature = "nri-grpc", feature = "nri-official"))]
use podflow::collector::nri_mapping_v2::NriEvent;
#[cfg(feature = "nri-official")]
use podflow::collector::nri_official::{OfficialNriAdapter, OfficialNriConfig};
use podflow::config::Config;
use podflow::diagnosis::alert_engine::AlertRuleEngine;
use podflow::publisher::alert_adapter::{create_adapter, AlertRouter, RetryingAlertPusher};
use podflow::publisher::ResultPublisher;
use podflow::types::error::{PodflowError, Result};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::mpsc;
use tracing_subscriber::EnvFilter;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const NAME: &str = env!("CARGO_PKG_NAME");
const DESCRIPTION: &str = env!("CARGO_PKG_DESCRIPTION");

fn print_help() {
    println!("{} {}", NAME, VERSION);
    println!("{}", DESCRIPTION);
    println!();
    println!("Usage: {} [OPTIONS]", NAME);
    println!();
    println!("Options:");
    println!("  -h, --help       Print help information");
    println!("  -v, --version    Print version information");
    println!("  -c, --config     Specify config file path");
    println!();
    println!("Examples:");
    println!(
        "  {}                    # Start server with default config",
        NAME
    );
    println!("  {} --help             # Print this help message", NAME);
    println!("  {} --version          # Print version", NAME);
}

fn print_version() {
    println!("{} {}", NAME, VERSION);
}

#[tokio::main]
async fn main() {
    // 解析命令行参数
    let args: Vec<String> = std::env::args().collect();

    for arg in &args[1..] {
        match arg.as_str() {
            "-h" | "--help" => {
                print_help();
                return;
            }
            "-v" | "--version" => {
                print_version();
                return;
            }
            _ => {}
        }
    }

    // 服务器模式运行
    run_server().await;
}

/// 服务器模式运行
async fn run_server() {
    // 加载配置文件（使用 Arc<Mutex> 支持热重载）
    let config = match load_config() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Failed to load config: {}. Using default.", e);
            Config::default()
        }
    };
    let config = std::sync::Arc::new(tokio::sync::RwLock::new(config));

    // 基础日志初始化（使用默认级别，避免初始化时的锁竞争）
    let initial_log_level = config.read().await.log_level.clone();
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::new(&initial_log_level))
        .init();

    // 获取初始配置读取锁
    let config_read = config.read().await;

    tracing::info!(
        "Configuration loaded: log_level={}, ai_enabled={}, alert_enabled={}",
        config_read.log_level,
        config_read.ai.enabled,
        config_read.alert.enabled
    );

    // 根据 nri.enabled 决定是否初始化 NRI V3；禁用时提供独立的空映射表，
    // 避免打开 sled 持久化数据库和启动 containerd 插件。
    let nri_enabled = config_read.nri.enabled;
    let (nri_v3_opt, nri_table): (Option<Arc<NriV3>>, Arc<NriMappingTableV2>) = if nri_enabled {
        tracing::info!("Starting NRI V3 initialization...");
        let nri_v3_config = config_read.nri.v3.to_runtime_config(nri_enabled);
        match create_nri_v3_with_config(nri_v3_config).await {
            Ok(nri) => {
                tracing::info!("NRI V3 initialized successfully");
                let nri = Arc::new(nri);
                let table = nri.table();
                (Some(nri), table)
            }
            Err(e) => {
                tracing::error!("Failed to initialize NRI V3: {:?}", e);
                eprintln!("FATAL: Failed to initialize NRI V3: {:?}", e);
                return;
            }
        }
    } else {
        tracing::info!("NRI is disabled; using an empty NRI mapping table");
        (None, Arc::new(NriMappingTableV2::new()))
    };

    #[cfg(not(any(feature = "nri-grpc", feature = "nri-official")))]
    if nri_enabled {
        tracing::warn!(
            "NRI is enabled, but neither nri-official nor nri-grpc is compiled; NRI plugin not started"
        );
    }

    // 按配置启动 official 或 legacy NRI 插件；两种协议共享同一事件流水线。
    #[cfg(feature = "nri-official")]
    let mut official_nri_adapter = None;
    #[cfg(any(feature = "nri-grpc", feature = "nri-official"))]
    if nri_enabled {
        let (nri_event_tx, mut nri_event_rx) = mpsc::channel::<NriEvent>(5000);
        let nri_cfg = config_read.nri.clone();
        let requested_protocol = nri_cfg.protocol.as_str();

        // 仅编译 legacy 时保留既有部署的可运行性，并明确记录协议回退。
        #[cfg(all(feature = "nri-grpc", not(feature = "nri-official")))]
        let selected_protocol = if requested_protocol == "official" {
            tracing::warn!(
                "NRI protocol 'official' requested, but the nri-official feature is not compiled; falling back to legacy"
            );
            "legacy"
        } else {
            requested_protocol
        };
        #[cfg(any(feature = "nri-official", not(feature = "nri-grpc")))]
        let selected_protocol = requested_protocol;

        match selected_protocol {
            "official" => {
                #[cfg(feature = "nri-official")]
                {
                    let official_config = OfficialNriConfig {
                        runtime_socket_path: nri_cfg.runtime_socket_path.clone(),
                        plugin_name: nri_cfg.plugin_name.clone(),
                        plugin_idx: nri_cfg.plugin_idx.clone(),
                    };
                    let runtime_socket_path = official_config.runtime_socket_path.clone();
                    tracing::info!(
                        "[NriOfficial] Config: protocol=official, runtime_socket={}, plugin={}.{}; socket_path and auto_register are ignored (registration is mandatory)",
                        official_config.runtime_socket_path,
                        official_config.plugin_name,
                        official_config.plugin_idx
                    );
                    let adapter = OfficialNriAdapter::new(
                        official_config,
                        nri_event_tx.clone(),
                        Arc::clone(&nri_table),
                        nri_v3_opt.clone(),
                    );
                    official_nri_adapter = Some(adapter.clone());
                    tokio::spawn(async move {
                        adapter.start().await;
                    });
                    tracing::info!(
                        "Official NRI adapter started (protocol=official, runtime socket={})",
                        runtime_socket_path
                    );
                }
                #[cfg(not(feature = "nri-official"))]
                tracing::warn!(
                    "NRI protocol 'official' requested, but nri-official is not compiled; NRI plugin not started"
                );
            }
            "legacy" => {
                #[cfg(feature = "nri-grpc")]
                {
                    let containerd_nri_config = ContainerdNriConfig::from_nri_config(&nri_cfg);
                    let containerd_socket_path = containerd_nri_config.socket_path.clone();
                    tracing::info!(
                        "[ContainerdNri] Config: protocol=legacy, socket={}, runtime_socket={}, plugin={}.{}, auto_register={}",
                        containerd_nri_config.socket_path,
                        containerd_nri_config.runtime_socket_path,
                        containerd_nri_config.plugin_name,
                        containerd_nri_config.plugin_idx,
                        containerd_nri_config.auto_register
                    );

                    let containerd_nri =
                        podflow::collector::nri_containerd::ContainerdNriPlugin::new(
                            containerd_nri_config,
                            Arc::clone(&nri_table),
                            nri_event_tx,
                        );
                    tokio::spawn(async move {
                        if let Err(e) = containerd_nri.start().await {
                            tracing::error!("[ContainerdNri] Service error: {}", e);
                        }
                    });
                    tracing::info!(
                        "Containerd NRI Plugin service started (protocol=legacy, socket={})",
                        containerd_socket_path
                    );
                }
                #[cfg(not(feature = "nri-grpc"))]
                tracing::warn!(
                    "NRI protocol 'legacy' requested, but nri-grpc is not compiled; NRI plugin not started"
                );
            }
            other => {
                tracing::warn!(
                    "Unsupported NRI protocol '{}'; expected 'official' or 'legacy', NRI plugin not started",
                    other
                );
            }
        }

        // 唯一的共享消费者：协议适配器只产生事件，V3 批量处理器统一更新映射表。
        let nri_v3_for_events = Arc::clone(nri_v3_opt.as_ref().unwrap());
        tokio::spawn(async move {
            while let Some(event) = nri_event_rx.recv().await {
                if let Err(e) = nri_v3_for_events.submit_event(event).await {
                    tracing::warn!("[NRI] Failed to submit event to V3 batch processor: {}", e);
                }
            }
        });
    }

    // 初始化共享 RuleManager（条件触发器与规则 API 共用）
    let rule_manager = Arc::new(RuleManager::new());

    // 构造 CollectorRuntime
    let collector_mode = config_read
        .collector
        .mode
        .parse::<CollectorMode>()
        .unwrap_or(CollectorMode::InProcess);
    let collector_fallback = config_read
        .collector
        .fallback
        .parse::<CollectorFallback>()
        .unwrap_or(CollectorFallback::InProcess);
    let collector_config = CollectorRuntimeConfig {
        mode: collector_mode,
        socket_path: config_read.collector.socket_path.clone(),
        allow_dev_mode: config_read.collector.allow_dev_mode,
        fallback: collector_fallback,
        cgroup_root: config_read.collector.cgroup_root.clone(),
    };
    let collector_runtime = Arc::new(CollectorRuntime::new(collector_config).await);
    let collector_mode_str = collector_runtime.config.mode.as_str().to_string();
    if let Some(ref persist_path) = config_read.rules.persist_path {
        rule_manager.set_persist_path(persist_path.clone()).await;
        if std::path::Path::new(persist_path).exists() {
            if let Err(e) = rule_manager.load_from_file(persist_path).await {
                tracing::warn!("Failed to load rules from {}: {}", persist_path, e);
            }
        }
    }

    // 构建多渠道告警推送器（如果启用）
    let alert_pusher = if config_read.alert.enabled {
        let mut router = AlertRouter::new();

        // 注入配置的 channels
        for channel in &config_read.alert.channels {
            if !channel.enabled {
                continue;
            }
            let name = channel.name.clone();
            match create_adapter(&name, channel) {
                Ok(adapter) => {
                    router.register(&name, adapter);
                }
                Err(e) => {
                    tracing::warn!("Failed to create alert adapter {}: {}", name, e);
                }
            }
        }

        // 旧字段兼容：如果 channels 为空，则构造默认 webhook channel
        if let Some(fallback) = config_read.alert.fallback_webhook_channel() {
            match create_adapter(&fallback.name, &fallback) {
                Ok(adapter) => {
                    router.register(&fallback.name, adapter);
                }
                Err(e) => {
                    tracing::warn!("Failed to create fallback alert adapter: {}", e);
                }
            }
        }

        let available = router.available_adapters();
        if available.is_empty() {
            tracing::warn!(
                "Alert is enabled but no alert adapters are available; alerts will not be pushed"
            );
        } else {
            tracing::info!("Available alert adapters: {:?}", available);
        }

        Some(Arc::new(RetryingAlertPusher::new(
            router,
            config_read.alert.max_retries,
            config_read.alert.retry_interval_ms,
        )))
    } else {
        None
    };

    // 解析并创建告警规则引擎
    let alert_engine: Option<Arc<tokio::sync::RwLock<AlertRuleEngine>>> =
        match config_read.alert.resolved_alert_rules() {
            Ok((rules, configured)) => {
                tracing::info!(
                    "Alert rules configured: {} rules, configured flag={}",
                    rules.len(),
                    configured
                );
                let engine = AlertRuleEngine::new_with_configured(rules, configured);
                Some(Arc::new(tokio::sync::RwLock::new(engine)))
            }
            Err(e) => {
                // 解析失败时构造 configured=true 的空规则引擎，fail-closed：
                // 不推送任何告警，同时保留 SIGHUP 恢复能力。
                tracing::error!(
                "Failed to resolve alert rules: {}. Initializing fail-closed empty rule engine.",
                e
            );
                let engine = AlertRuleEngine::new_with_configured(vec![], true);
                Some(Arc::new(tokio::sync::RwLock::new(engine)))
            }
        };

    // 共享结果发布器：触发器与条件触发器共用 output_dir
    let trigger_publisher = {
        let mut publisher = ResultPublisher::new(&config_read.output_dir.clone());
        if let Some(pusher) = alert_pusher.clone() {
            publisher.with_alert_router(pusher);
        }
        if let Some(engine) = alert_engine.clone() {
            publisher.with_alert_rule_engine(engine);
        }
        Arc::new(publisher)
    };

    // 启动 active_alerts 过期清理任务（每 300s 清理超过 3600s 的活跃告警）
    if let Some(cleanup_engine) = alert_engine.clone() {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(300));
            loop {
                interval.tick().await;
                match cleanup_engine
                    .try_write()
                    .map_err(|e| podflow::types::error::PodflowError::internal(&e.to_string()))
                {
                    Ok(engine) => {
                        if let Err(e) = engine.cleanup_expired_alerts(3600) {
                            tracing::warn!(
                                "[AlertCleanup] Failed to cleanup expired alerts: {}",
                                e
                            );
                        }
                    }
                    Err(e) => {
                        tracing::warn!("[AlertCleanup] Could not acquire engine lock: {}", e);
                    }
                }
            }
        });
    }

    // 启动条件触发服务（从配置读取）
    let condition_triggers: Vec<_> = config_read.condition_triggers.clone();
    for trigger_config in condition_triggers {
        let collector_runtime_clone = Arc::clone(&collector_runtime);
        let nri_table_clone = Arc::clone(&nri_table);
        let rule_manager_clone = Arc::clone(&rule_manager);
        let publisher_clone = Arc::clone(&trigger_publisher);
        let config_def = trigger_config.clone();
        let cooldown_ms = config_def.cooldown_ms;
        tokio::spawn(async move {
            let trigger = ConditionTrigger::new(
                config_def.into(),
                Some(nri_table_clone),
                rule_manager_clone,
                publisher_clone,
                collector_runtime_clone,
            )
            .with_cooldown(cooldown_ms);
            trigger.start().await;
        });
    }

    // 启动 OOM 事件监听器（异常联动触发）
    let server_bind = config_read.server.bind_address.clone();
    let server_port = config_read.server.port;
    drop(config_read); // 释放读取锁

    let oom_config = OomListenerConfig {
        enabled: true,
        evidence_types: vec![
            "block_io".to_string(),
            "syscall_latency".to_string(),
            "network".to_string(),
        ],
        collection_window_secs: 10,
        cooldown_secs: 60,
        server_url: format!("http://{}:{}", server_bind, server_port),
    };
    let nri_table_for_oom = Arc::clone(&nri_table);
    tokio::spawn(async move {
        let oom_listener = OomEventListener::new(oom_config, nri_table_for_oom);
        oom_listener.start().await;
    });
    tracing::info!("OOM event listener started (oom_kill monitoring)");

    // 获取配置读取锁
    let config_read = config.read().await;

    // 初始化案例库与规则管理 API 状态（AI 启用/禁用两个分支共用）
    let case_library = Arc::new(CaseLibrary::new());
    let rule_api_state = Arc::new(RuleApiState::new(Arc::clone(&rule_manager)));

    // 初始化异步AI系统（如果启用）
    let (app, _ai_store) = if config_read.ai.enabled {
        let worker_config = AiWorkerConfig {
            adapter_config: config_read.ai.clone().into(),
            max_concurrent: 3,
            queue_timeout_ms: 300_000,
            retry_limit: 3,
            poll_interval_ms: 100,
            cleanup_interval_secs: 300,
            queue_capacity: config_read.ai.queue_capacity,
        };
        let (queue, store, rx) = start_ai_system(worker_config.clone());

        // 由外部持有通知通道发送端，Worker 存活期间通道不会关闭
        let (notif_tx, mut notif_rx) = mpsc::channel(100);

        // 启动AI Worker后台任务
        let worker = AiWorker::new(
            worker_config,
            rx,
            Arc::clone(&store),
            queue.get_pending_tasks(),
            Some(notif_tx),
        );
        tokio::spawn(async move {
            worker.run().await;
        });

        // 启动Publisher通知接收任务（增量触发）
        let mut publisher = ResultPublisher::new(&config_read.output_dir.clone());
        if let Some(pusher) = alert_pusher.clone() {
            publisher.with_alert_router(pusher);
        }
        if let Some(engine) = alert_engine.clone() {
            publisher.with_alert_rule_engine(engine);
        }
        let publisher = publisher;
        let store_for_notif = Arc::clone(&store);
        tokio::spawn(async move {
            tracing::info!("[Publisher Notifier] Starting notification receiver...");
            loop {
                match notif_rx.recv().await {
                    Some(notification) => {
                        tracing::info!(
                            "[Publisher Notifier] Received AI completion for task {}",
                            notification.task_id
                        );

                        // 查询AI增强结果
                        if let Some(enhanced) = store_for_notif.get(&notification.task_id).await {
                            // 获取原始证据数据（现在存储在 enhanced.evidences 中）
                            let evidences = &enhanced.evidences;
                            let diagnosis = &enhanced.enhanced;

                            tracing::info!(
                                "[Publisher Notifier] AI enhanced result ready for task {} (status: {:?}, processing: {}ms, evidences: {})",
                                notification.task_id,
                                enhanced.ai_status,
                                enhanced.processing_ms,
                                evidences.len()
                            );

                            // 仅当 AI 增强成功时才推送告警；失败/证据不足只落盘，
                            // 避免与主链路的告警推送重复。
                            let publish_result =
                                if podflow::publisher::should_push_alerts(&enhanced.ai_status) {
                                    publisher.publish_all(diagnosis, evidences).await
                                } else {
                                    publisher.publish_local_only(diagnosis, evidences).await
                                };

                            match publish_result {
                                Ok(result) => {
                                    tracing::info!(
                                        "[Publisher Notifier] Published AI enhanced result for task {} (files: {}, alert: {})",
                                        notification.task_id,
                                        result.local_files.len(),
                                        result.alert_pushed
                                    );
                                }
                                Err(e) => {
                                    tracing::error!(
                                        "[Publisher Notifier] Failed to publish AI enhanced result for task {}: {}",
                                        notification.task_id,
                                        e
                                    );
                                }
                            }
                        }
                    }
                    None => {
                        tracing::warn!("[Publisher Notifier] Notification channel closed");
                        break;
                    }
                }
            }
        });

        tracing::info!("AI async enhancement system started with incremental publisher notifications (enabled=true)");

        // 创建应用状态
        let app_state = AppState::new(Arc::clone(&nri_table), collector_mode_str.clone());
        #[cfg(feature = "nri-official")]
        let app_state = app_state.with_official_nri(official_nri_adapter.clone());
        let app_state = Arc::new(app_state);

        // 创建 AI 适配器（带证据充分性检查配置）
        let evidence_check_config = EvidenceCheckConfig::default();
        let ai_adapter = Arc::new(AiAdapter::with_evidence_check(
            config_read.ai.clone().into(),
            evidence_check_config,
        ));

        // 构建路由：触发器 + 健康检查 + 诊断查询；NRI 相关路由仅在 NRI 启用时挂载
        let queue_for_router = Arc::new(queue);
        let trigger_state = TriggerState {
            nri_table: Arc::clone(&nri_table),
            rule_manager: Arc::clone(&rule_manager),
            ai_queue: Some(queue_for_router),
            ai_adapter: Some(ai_adapter),
            publisher: Arc::clone(&trigger_publisher),
            collector: Arc::clone(&collector_runtime),
        };
        let mut app = Router::new()
            .merge(trigger_router(trigger_state))
            .merge(health_router(app_state));

        if let Some(nri_v3) = nri_v3_opt.as_ref() {
            let nri_v3_api_state = Arc::new(NriV3ApiState::new(Arc::clone(nri_v3)));
            app = app
                .merge(nri_router(Arc::clone(nri_v3)))
                .merge(nri_v3_enhanced_router(nri_v3_api_state));
        }

        // 添加诊断查询路由（AI 启用时）
        let diagnosis_state = Arc::new(DiagnosisApiState::new(Arc::clone(&store)));
        app = app.merge(diagnosis_router(diagnosis_state));
        tracing::info!("AI diagnosis query API enabled");

        // 添加案例库API路由
        app = app.merge(case_router(Arc::clone(&case_library)));
        app = app.merge(rule_router(Arc::clone(&rule_api_state)));
        tracing::info!("Case library API enabled");

        drop(config_read); // 释放读取锁
        (app, Some(store))
    } else {
        tracing::info!("AI async enhancement system disabled");

        // 创建诊断存储（空）
        let store = Arc::new(AiResultStore::new());

        // 创建应用状态
        let app_state = AppState::new(Arc::clone(&nri_table), collector_mode_str.clone());
        #[cfg(feature = "nri-official")]
        let app_state = app_state.with_official_nri(official_nri_adapter.clone());
        let app_state = Arc::new(app_state);

        // 构建基础路由（含诊断查询，但 AI 未启用时返回空）
        let trigger_state = TriggerState {
            nri_table: Arc::clone(&nri_table),
            rule_manager: Arc::clone(&rule_manager),
            ai_queue: None,
            ai_adapter: None,
            publisher: Arc::clone(&trigger_publisher),
            collector: Arc::clone(&collector_runtime),
        };
        let mut app = Router::new()
            .merge(trigger_router(trigger_state))
            .merge(health_router(app_state));

        if let Some(nri_v3) = nri_v3_opt.as_ref() {
            let nri_v3_api_state = Arc::new(NriV3ApiState::new(Arc::clone(nri_v3)));
            app = app
                .merge(nri_router(Arc::clone(nri_v3)))
                .merge(nri_v3_enhanced_router(nri_v3_api_state));
        }

        // 添加诊断查询路由（即使 AI 禁用也注册，返回 503 Service Unavailable）
        let diagnosis_state = Arc::new(DiagnosisApiState::new(Arc::clone(&store)));
        app = app.merge(diagnosis_router(diagnosis_state));

        // 添加案例库与规则管理 API 路由
        app = app.merge(case_router(Arc::clone(&case_library)));
        app = app.merge(rule_router(Arc::clone(&rule_api_state)));

        drop(config_read); // 释放读取锁
        (app, None)
    };

    // 添加 API Key 认证中间件
    let config_read = config.read().await;
    let api_key_config = podflow::api::auth::ApiKeyConfig {
        api_key: config_read.server.api_key.clone(),
        header_name: config_read.server.api_key_header.clone(),
    };
    let bind_address = config_read.server.bind_address.clone();
    let port = config_read.server.port;
    drop(config_read);

    let app = app.layer(axum::middleware::from_fn_with_state(
        api_key_config,
        podflow::api::auth::api_key_auth,
    ));

    let addr = std::net::SocketAddr::from((parse_bind_address(&bind_address), port));
    tracing::info!("podflow listening on {addr}");

    // 准备优雅停机：保留 NRI V3 引用以便 server 退出后关闭
    let nri_v3_shutdown = nri_v3_opt;

    // 启动 SIGHUP 信号监听器（配置热重载）
    let config_for_reload = Arc::clone(&config);
    let engine_for_reload = alert_engine.clone();
    tokio::spawn(async move {
        match signal(SignalKind::hangup()) {
            Ok(mut sig) => {
                tracing::info!(
                    "[Hot Reload] SIGHUP handler registered. Send SIGHUP to reload config."
                );
                loop {
                    sig.recv().await;
                    tracing::info!(
                        "[Hot Reload] Received SIGHUP signal, reloading configuration..."
                    );

                    let mut config = config_for_reload.write().await;
                    match config.reload() {
                        Ok(_) => {
                            tracing::info!("[Hot Reload] Configuration reloaded successfully!");
                            tracing::info!("[Hot Reload] New config: {}", config.reload_summary());

                            // 热更新告警规则
                            match config.alert.resolved_alert_rules() {
                                Ok((rules, configured)) => {
                                    if let Some(engine) = engine_for_reload.as_ref() {
                                        engine
                                            .write()
                                            .await
                                            .update_rules_with_configured(rules, configured);
                                        tracing::info!(
                                            "[Hot Reload] Alert rules updated successfully"
                                        );
                                    }
                                }
                                Err(e) => {
                                    tracing::error!(
                                        "[Hot Reload] Failed to resolve alert rules: {}. Old rules kept.",
                                        e
                                    );
                                }
                            }

                            // 注意：channels/enabled 等推送配置变化需要重启才能生效
                            tracing::info!("[Hot Reload] Alert channel/enabled changes require a restart to take effect");
                            // 注意：日志级别变化需要重启才能生效
                            // 端口、绑定地址等关键配置变化也需要重启
                        }
                        Err(e) => {
                            tracing::error!("[Hot Reload] Failed to reload configuration: {}", e);
                        }
                    }
                }
            }
            Err(e) => {
                tracing::warn!("[Hot Reload] Failed to register SIGHUP handler: {}", e);
            }
        }
    });

    let listener = match TcpListener::bind(&addr).await {
        Ok(listener) => listener,
        Err(e) => {
            tracing::error!("Failed to bind to address {}: {}", addr, e);
            return;
        }
    };
    tracing::info!(
        "[Server] Starting HTTP server on {}. Send SIGHUP to reload config.",
        addr
    );
    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        tracing::error!("Server failed: {}", e);
    }

    // 服务器退出后优雅关闭 NRI V3
    if let Some(nri_v3_shutdown) = nri_v3_shutdown {
        nri_v3_shutdown.shutdown().await;
    }
}

/// 优雅停机信号：等待 SIGTERM（Unix）或 Ctrl+C
async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.ok();
    };

    #[cfg(unix)]
    let terminate = async {
        let mut sig = signal(SignalKind::terminate()).expect("SIGTERM signal handler");
        sig.recv().await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("Received Ctrl+C, starting graceful shutdown"),
        _ = terminate => tracing::info!("Received SIGTERM, starting graceful shutdown"),
    }
}

/// 加载配置文件
fn load_config() -> Result<Config> {
    // 尝试从多个路径加载配置文件
    let config_paths = vec![
        "podflow.yaml",
        "/etc/podflow/config.yaml",
        "config/podflow.yaml",
    ];

    for path in &config_paths {
        if std::path::Path::new(path).exists() {
            tracing::info!("Loading config from: {}", path);
            return Config::from_file(path).map_err(|e| PodflowError::config(&e.to_string()));
        }
    }

    // 如果没有找到配置文件，检查环境变量（新名 PODFLOW_CONFIG，兼容旧名 NUTS_CONFIG）
    if let Some(config_path) = podflow::utils::env::var_legacy("PODFLOW_CONFIG", "NUTS_CONFIG") {
        tracing::info!("Loading config from PODFLOW_CONFIG: {}", config_path);
        return Config::from_file(config_path).map_err(|e| PodflowError::config(&e.to_string()));
    }

    // 返回默认配置
    tracing::warn!("No config file found, using default configuration");
    Ok(Config::default())
}

/// 解析绑定地址
fn parse_bind_address(addr: &str) -> std::net::IpAddr {
    addr.parse().unwrap_or_else(|e| {
        tracing::warn!(
            "Failed to parse bind address '{}': {}. Using default 0.0.0.0",
            addr,
            e
        );
        std::net::Ipv4Addr::new(0, 0, 0, 0).into()
    })
}
