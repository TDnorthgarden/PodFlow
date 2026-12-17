//! Read-only adapter for the official containerd NRI v0.6.1 ttrpc protocol.
//!
//! Enable the `nri-official` feature to run [`OfficialNriAdapter::start`] from
//! the application integration layer.

pub mod mux;

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use dashmap::DashMap;
use tokio::net::UnixStream;
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use ttrpc::r#async::transport::{Listener, Socket};
use ttrpc::r#async::{Client, Server, TtrpcContext};

use super::nri_mapping_v2::{NriContainerInfo, NriEvent, NriMappingTableV2, NriPodEvent};
use super::nri_v3::NriV3;
use mux::{make_mux, MuxTask, OneShotLogicalListener};

/// Bindings generated from `proto/nri_official.proto` (containerd NRI v0.6.1).
pub mod nri_proto {
    include!(concat!(env!("OUT_DIR"), "/nri_official/mod.rs"));
}

use api::{
    create_plugin, ConfigureRequest, ConfigureResponse, Container, CreateContainerRequest,
    CreateContainerResponse, Empty, Event, Plugin, PodSandbox, RegisterPluginRequest,
    RuntimeClient, StateChangeEvent, StopContainerRequest, StopContainerResponse,
    SynchronizeRequest, SynchronizeResponse, UpdateContainerRequest, UpdateContainerResponse,
};
pub use nri_proto::nri::pkg::api::v1alpha1 as api;

const READY_TIMEOUT: Duration = Duration::from_secs(10);
const REGISTER_TIMEOUT: Duration = Duration::from_secs(5);
const SERVER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const SYNCHRONIZE_FLUSH_TIMEOUT: Duration = Duration::from_secs(5);
const INITIAL_RETRY_DELAY: Duration = Duration::from_millis(100);
const STEADY_RETRY_DELAY: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct OfficialNriConfig {
    pub runtime_socket_path: String,
    pub plugin_name: String,
    pub plugin_idx: String,
}

#[derive(Debug, thiserror::Error)]
pub enum OfficialNriError {
    #[error("official NRI socket connection failed: {0}")]
    Connection(#[from] io::Error),
    #[error("official NRI ttrpc operation failed: {0}")]
    Ttrpc(#[from] ttrpc::Error),
    #[error("official NRI plugin was not configured and synchronized within {READY_TIMEOUT:?}")]
    ReadyTimeout,
}

/// Official NRI plugin service and reconnecting runtime client.
#[derive(Clone)]
pub struct OfficialNriAdapter {
    config: OfficialNriConfig,
    nri_event_tx: mpsc::Sender<NriEvent>,
    table: Arc<NriMappingTableV2>,
    nri_v3: Option<Arc<NriV3>>,
    configured: Arc<AtomicBool>,
    synchronized: Arc<AtomicBool>,
    ready_notify: Arc<Notify>,
    /// Runtime sandbox id -> latest Pod metadata, used when a container event
    /// omits its optional Pod field.
    sandbox_pods: Arc<DashMap<String, PodSandbox>>,
}

impl OfficialNriAdapter {
    pub fn new(
        config: OfficialNriConfig,
        nri_event_tx: mpsc::Sender<NriEvent>,
        table: Arc<NriMappingTableV2>,
        nri_v3: Option<Arc<NriV3>>,
    ) -> Self {
        Self {
            config,
            nri_event_tx,
            table,
            nri_v3,
            configured: Arc::new(AtomicBool::new(false)),
            synchronized: Arc::new(AtomicBool::new(false)),
            ready_notify: Arc::new(Notify::new()),
            sandbox_pods: Arc::new(DashMap::new()),
        }
    }

    pub fn is_configured(&self) -> bool {
        self.configured.load(Ordering::Acquire)
    }

    pub fn is_synchronized(&self) -> bool {
        self.synchronized.load(Ordering::Acquire)
    }

    /// Maintain one registered session at a time, reconnecting after transport
    /// EOF/errors. The first five failures use exponential backoff; subsequent
    /// attempts use a steady 30-second delay.
    pub async fn start(&self) {
        let mut failed_attempts = 0_u32;
        loop {
            let delay = match self.connect_once().await {
                Ok(session) => {
                    failed_attempts = 0;
                    tracing::info!(
                        "[NriOfficial] Plugin {}.{} configured and synchronized",
                        self.config.plugin_name,
                        self.config.plugin_idx
                    );
                    let reason = session.wait_until_lost().await;
                    tracing::warn!("[NriOfficial] Session ended: {reason}; reconnecting");
                    failed_attempts = failed_attempts.saturating_add(1);
                    retry_delay(failed_attempts)
                }
                Err(error) => {
                    failed_attempts = failed_attempts.saturating_add(1);
                    let delay = retry_delay(failed_attempts);
                    tracing::warn!(
                        "[NriOfficial] Connection attempt {} failed: {}; retrying in {:?}",
                        failed_attempts,
                        error,
                        delay
                    );
                    delay
                }
            };
            sleep(delay).await;
        }
    }

    async fn connect_once(&self) -> Result<NriSession, OfficialNriError> {
        self.configured.store(false, Ordering::Release);
        self.synchronized.store(false, Ordering::Release);
        self.sandbox_pods.clear();

        let socket = UnixStream::connect(&self.config.runtime_socket_path).await?;
        let (ends, mux_tasks) = make_mux(socket);
        let listener = Listener::new(OneShotLogicalListener::new(ends.conn1));
        let service: Arc<dyn Plugin + Send + Sync> = Arc::new(self.clone());
        let mut server = Server::new()
            .add_listener(listener)
            .register_service(create_plugin(service));
        if let Err(error) = server.start().await {
            abort_mux_tasks(&mux_tasks);
            return Err(error.into());
        }

        let client = Client::new(Socket::new(ends.conn2));
        let registration = {
            let runtime = RuntimeClient::new(client.clone());
            runtime
                .register_plugin(
                    ttrpc::context::with_duration(REGISTER_TIMEOUT),
                    &RegisterPluginRequest {
                        plugin_name: self.config.plugin_name.clone(),
                        plugin_idx: self.config.plugin_idx.clone(),
                    },
                )
                .await
        };
        let mut session = NriSession {
            client: Some(client),
            server: Some(server),
            mux_tasks,
        };
        if let Err(error) = registration {
            session.cleanup().await;
            return Err(error.into());
        }

        if timeout(READY_TIMEOUT, self.wait_until_ready())
            .await
            .is_err()
        {
            session.cleanup().await;
            return Err(OfficialNriError::ReadyTimeout);
        }
        Ok(session)
    }

    async fn wait_until_ready(&self) {
        loop {
            // Register before checking the flags so a notification racing with
            // the check cannot be lost.
            let notified = self.ready_notify.notified();
            if self.is_configured() && self.is_synchronized() {
                return;
            }
            notified.await;
        }
    }

    fn emit(&self, event: NriEvent) {
        if let Err(error) = self.nri_event_tx.try_send(event) {
            // Observing NRI must never mutate or block runtime lifecycle calls.
            tracing::warn!("[NriOfficial] Failed to queue NRI event: {error}");
        }
    }

    async fn emit_snapshot(&self, event: NriEvent) {
        // A Synchronize response is authoritative: apply backpressure instead
        // of silently dropping part of the snapshot when the queue is full.
        if let Err(error) = self.nri_event_tx.send(event).await {
            tracing::warn!("[NriOfficial] Failed to queue synchronized NRI event: {error}");
        }
    }

    fn cache_pod(&self, pod: &PodSandbox) {
        let cache_key = pod_cache_key(pod);
        if !cache_key.is_empty() {
            self.sandbox_pods.insert(cache_key.clone(), pod.clone());
        }
    }

    fn resolve_pod(
        &self,
        event_pod: Option<&PodSandbox>,
        container: &Container,
    ) -> Option<PodSandbox> {
        if let Some(pod) = event_pod {
            self.cache_pod(pod);
            return Some(pod.clone());
        }
        if !container.pod_sandbox_id.is_empty() {
            if let Some(pod) = self.sandbox_pods.get(&container.pod_sandbox_id) {
                return Some(pod.clone());
            }
        }

        // Last-resort lookup for late events whose sandbox was already seen by
        // the internal table but is absent from this connection's cache.
        let (container_mapping, _) = self.table.get_container_details(&container.id)?;
        let (pod, _) = self.table.get_pod_details(&container_mapping.pod_uid)?;
        let pod = PodSandbox {
            id: container.pod_sandbox_id.clone(),
            uid: pod.pod_uid,
            name: pod.pod_name,
            namespace: pod.namespace,
            labels: pod.labels,
            annotations: pod.annotations,
            ..Default::default()
        };
        self.cache_pod(&pod);
        Some(pod)
    }

    fn emit_container(
        &self,
        event_pod: Option<&PodSandbox>,
        container: &Container,
        include_pid: bool,
    ) {
        let Some(pod) = self.resolve_pod(event_pod, container) else {
            tracing::warn!(
                "[NriOfficial] Ignoring container {} with unknown Pod sandbox {}",
                container.id,
                container.pod_sandbox_id
            );
            return;
        };
        let pod_uid = pod_uid(&pod);
        if pod_uid.is_empty() {
            tracing::warn!(
                "[NriOfficial] Ignoring container {} with empty Pod UID",
                container.id
            );
            return;
        }
        self.emit(NriEvent::AddOrUpdate(NriPodEvent {
            pod_uid,
            pod_name: pod.name,
            namespace: pod.namespace,
            labels: pod.labels,
            annotations: pod.annotations,
            containers: vec![container_info(container, include_pid)],
        }));
    }

    fn emit_pod(&self, pod: &PodSandbox) {
        self.cache_pod(pod);
        let uid = pod_uid(pod);
        if uid.is_empty() {
            tracing::warn!("[NriOfficial] Ignoring Pod event with empty UID and sandbox id");
            return;
        }
        // AddOrUpdate merges containers, so an empty list updates Pod metadata
        // without erasing containers already learned from other events.
        self.emit(NriEvent::AddOrUpdate(NriPodEvent {
            pod_uid: uid,
            pod_name: pod.name.clone(),
            namespace: pod.namespace.clone(),
            labels: pod.labels.clone(),
            annotations: pod.annotations.clone(),
            containers: vec![],
        }));
    }
}

#[async_trait]
impl Plugin for OfficialNriAdapter {
    async fn configure(
        &self,
        _ctx: &TtrpcContext,
        request: ConfigureRequest,
    ) -> ttrpc::Result<ConfigureResponse> {
        tracing::info!(
            "[NriOfficial] Configure from {}/{} ({} config bytes)",
            request.runtime_name,
            request.runtime_version,
            request.config.len()
        );
        self.synchronized.store(false, Ordering::Release);
        self.configured.store(true, Ordering::Release);
        self.ready_notify.notify_waiters();
        // NRI defines zero as the wildcard subscription: all lifecycle events.
        Ok(ConfigureResponse { events: 0 })
    }

    async fn synchronize(
        &self,
        _ctx: &TtrpcContext,
        request: SynchronizeRequest,
    ) -> ttrpc::Result<SynchronizeResponse> {
        // Apply previously queued events before treating this snapshot as the
        // authority for pruning, otherwise an older queued Add can resurrect
        // stale mappings after the prune. If draining fails, defer all pruning
        // until the next Synchronize rather than pruning against a stale table.
        let can_prune = if let Some(nri_v3) = &self.nri_v3 {
            match nri_v3.flush_with_timeout(SYNCHRONIZE_FLUSH_TIMEOUT).await {
                Ok(()) => true,
                Err(error) => {
                    tracing::warn!(
                        "[NriOfficial] Pre-synchronize flush failed: {}; skipping Pod/container prune until the next Synchronize",
                        error
                    );
                    false
                }
            }
        } else {
            true
        };

        let SynchronizeRequest { pods, containers } = request;
        let known: HashSet<String> = pods
            .iter()
            .map(pod_uid)
            .filter(|uid| !uid.is_empty())
            .collect();
        for pod in &pods {
            self.cache_pod(pod);
        }
        let pruned = if can_prune {
            self.table.prune_missing_pods(&known)
        } else {
            0
        };

        let mut grouped: HashMap<String, (PodSandbox, Vec<NriContainerInfo>)> = pods
            .into_iter()
            .filter_map(|pod| {
                let uid = pod_uid(&pod);
                if uid.is_empty() {
                    None
                } else {
                    Some((uid, (pod, Vec::new())))
                }
            })
            .collect();

        for container in &containers {
            let pod = self.resolve_pod(None, container).or_else(|| {
                // Valid runtime snapshots normally have no orphans. Retain an
                // orphan under its sandbox id rather than silently dropping it.
                // Use that non-empty id as its display name as well.
                if container.pod_sandbox_id.is_empty() {
                    None
                } else {
                    Some(PodSandbox {
                        id: container.pod_sandbox_id.clone(),
                        uid: container.pod_sandbox_id.clone(),
                        name: container.pod_sandbox_id.clone(),
                        ..Default::default()
                    })
                }
            });
            let Some(pod) = pod else {
                tracing::warn!(
                    "[NriOfficial] Ignoring synchronized container {} without a Pod",
                    container.id
                );
                continue;
            };
            let uid = pod_uid(&pod);
            let entry = grouped
                .entry(uid)
                .or_insert_with(|| (pod.clone(), Vec::new()));
            entry.1.push(container_info(container, true));
        }

        // AddOrUpdate intentionally merges containers for incremental events.
        // An authoritative snapshot must therefore explicitly withdraw every
        // table container omitted from each surviving Pod's snapshot.
        let mut stale_containers = Vec::new();
        if can_prune {
            for (pod_uid, (_, snapshot_containers)) in &grouped {
                let snapshot_ids: HashSet<&str> = snapshot_containers
                    .iter()
                    .map(|container| container.container_id.as_str())
                    .collect();
                if let Some((_, existing)) = self.table.get_pod_details(pod_uid) {
                    stale_containers.extend(
                        existing
                            .into_iter()
                            .filter(|container| {
                                !snapshot_ids.contains(container.container_id.as_str())
                            })
                            .map(|container| (pod_uid.clone(), container.container_id)),
                    );
                }
            }
        }

        tracing::info!(
            "[NriOfficial] Synchronize: {} pods, {} containers, pruned {} stale pods and {} stale containers (prune_skipped={})",
            known.len(),
            containers.len(),
            pruned,
            stale_containers.len(),
            !can_prune
        );

        for (pod_uid, container_id) in stale_containers {
            self.emit_snapshot(NriEvent::RemoveContainer {
                pod_uid,
                container_id,
            })
            .await;
        }
        for (_, (pod, pod_containers)) in grouped {
            self.emit_snapshot(NriEvent::AddOrUpdate(NriPodEvent {
                pod_uid: pod_uid(&pod),
                pod_name: pod.name,
                namespace: pod.namespace,
                labels: pod.labels,
                annotations: pod.annotations,
                containers: pod_containers,
            }))
            .await;
        }
        self.synchronized.store(true, Ordering::Release);
        self.ready_notify.notify_waiters();
        Ok(SynchronizeResponse::default())
    }

    async fn shutdown(&self, _ctx: &TtrpcContext, _: Empty) -> ttrpc::Result<Empty> {
        self.configured.store(false, Ordering::Release);
        self.synchronized.store(false, Ordering::Release);
        self.sandbox_pods.clear();
        self.ready_notify.notify_waiters();
        Ok(Empty {})
    }

    async fn create_container(
        &self,
        _ctx: &TtrpcContext,
        request: CreateContainerRequest,
    ) -> ttrpc::Result<CreateContainerResponse> {
        if let Some(container) = &request.container {
            self.emit_container(request.pod.as_ref(), container, true);
        }
        Ok(CreateContainerResponse::default())
    }

    async fn update_container(
        &self,
        _ctx: &TtrpcContext,
        request: UpdateContainerRequest,
    ) -> ttrpc::Result<UpdateContainerResponse> {
        if let Some(container) = &request.container {
            self.emit_container(request.pod.as_ref(), container, true);
        }
        Ok(UpdateContainerResponse::default())
    }

    async fn stop_container(
        &self,
        _ctx: &TtrpcContext,
        request: StopContainerRequest,
    ) -> ttrpc::Result<StopContainerResponse> {
        if let Some(container) = &request.container {
            // Stop only withdraws the PID association. The container and its
            // cgroup remain attributed until REMOVE_CONTAINER arrives.
            self.emit_container(request.pod.as_ref(), container, false);
        }
        Ok(StopContainerResponse::default())
    }

    async fn state_change(
        &self,
        _ctx: &TtrpcContext,
        request: StateChangeEvent,
    ) -> ttrpc::Result<Empty> {
        match Event::try_from(request.event).unwrap_or(Event::Unknown) {
            Event::RemoveContainer => {
                if let Some(container) = &request.container {
                    if let Some(pod) = self.resolve_pod(request.pod.as_ref(), container) {
                        let uid = pod_uid(&pod);
                        if !uid.is_empty() {
                            self.emit(NriEvent::RemoveContainer {
                                pod_uid: uid,
                                container_id: container.id.clone(),
                            });
                        }
                    }
                }
            }
            Event::RemovePodSandbox => {
                if let Some(pod) = &request.pod {
                    let uid = pod_uid(pod);
                    if !uid.is_empty() {
                        self.emit(NriEvent::Delete { pod_uid: uid });
                    }
                    let cache_key = pod_cache_key(pod);
                    if !cache_key.is_empty() {
                        self.sandbox_pods.remove(&cache_key);
                    }
                }
            }
            Event::RunPodSandbox | Event::StopPodSandbox => {
                // STOP_POD_SANDBOX is not removal; only REMOVE_POD_SANDBOX
                // deletes the Pod mapping.
                if let Some(pod) = &request.pod {
                    self.emit_pod(pod);
                }
            }
            Event::CreateContainer
            | Event::PostCreateContainer
            | Event::StartContainer
            | Event::PostStartContainer
            | Event::UpdateContainer
            | Event::PostUpdateContainer => {
                if let Some(container) = &request.container {
                    self.emit_container(request.pod.as_ref(), container, true);
                }
            }
            Event::StopContainer => {
                if let Some(container) = &request.container {
                    self.emit_container(request.pod.as_ref(), container, false);
                }
            }
            Event::Unknown | Event::Last => {
                tracing::debug!(
                    "[NriOfficial] Ignoring non-lifecycle state {}",
                    request.event
                );
            }
        }
        Ok(Empty {})
    }
}

fn pod_uid(pod: &PodSandbox) -> String {
    if pod.uid.is_empty() {
        pod.id.clone()
    } else {
        pod.uid.clone()
    }
}

fn pod_cache_key(pod: &PodSandbox) -> String {
    if pod.id.is_empty() {
        pod.uid.clone()
    } else {
        pod.id.clone()
    }
}

fn container_info(container: &Container, include_pid: bool) -> NriContainerInfo {
    let cgroup_ids = container
        .linux
        .as_ref()
        .filter(|linux| !linux.cgroups_path.is_empty())
        .map(|linux| vec![linux.cgroups_path.clone()])
        .unwrap_or_default();
    let pids = if include_pid && container.pid > 0 {
        vec![container.pid]
    } else {
        Vec::new()
    };
    NriContainerInfo {
        container_id: container.id.clone(),
        cgroup_ids,
        pids,
        labels: container.labels.clone(),
        annotations: container.annotations.clone(),
        // include_pid=false is used exclusively by official StopContainer.
        clear_pids: !include_pid,
    }
}

fn retry_delay(failed_attempts: u32) -> Duration {
    if failed_attempts <= 5 {
        let shift = failed_attempts.saturating_sub(1).min(5);
        INITIAL_RETRY_DELAY * 2_u32.pow(shift)
    } else {
        STEADY_RETRY_DELAY
    }
}

struct NriSession {
    client: Option<Client>,
    server: Option<Server>,
    mux_tasks: [MuxTask; 3],
}

impl NriSession {
    async fn wait_until_lost(mut self) -> String {
        let reason = {
            let [reader, conn1_writer, conn2_writer] = &mut self.mux_tasks;
            tokio::select! {
                result = reader => describe_mux_exit("socket reader", result),
                result = conn1_writer => describe_mux_exit("plugin writer", result),
                result = conn2_writer => describe_mux_exit("runtime writer", result),
            }
        };
        self.cleanup().await;
        reason
    }

    async fn cleanup(&mut self) {
        // Drop all client clones before asking the plugin server to disconnect.
        drop(self.client.take());
        if let Some(mut server) = self.server.take() {
            match timeout(SERVER_SHUTDOWN_TIMEOUT, server.shutdown()).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::debug!("[NriOfficial] Server shutdown returned: {error}")
                }
                Err(_) => tracing::warn!("[NriOfficial] Server shutdown timed out"),
            }
        }
        abort_mux_tasks(&self.mux_tasks);
    }
}

fn describe_mux_exit(task: &str, result: Result<io::Result<()>, tokio::task::JoinError>) -> String {
    match result {
        Ok(Ok(())) => format!("{task} reached EOF"),
        Ok(Err(error)) => format!("{task} failed: {error}"),
        Err(error) => format!("{task} join failed: {error}"),
    }
}

fn abort_mux_tasks(tasks: &[JoinHandle<io::Result<()>>]) {
    for task in tasks {
        task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use api::LinuxContainer;

    fn test_adapter() -> (OfficialNriAdapter, mpsc::Receiver<NriEvent>) {
        let (event_tx, event_rx) = mpsc::channel(16);
        let config = OfficialNriConfig {
            runtime_socket_path: "/tmp/unused-nri.sock".to_string(),
            plugin_name: "podflow-test".to_string(),
            plugin_idx: "00".to_string(),
        };
        (
            OfficialNriAdapter::new(config, event_tx, Arc::new(NriMappingTableV2::new()), None),
            event_rx,
        )
    }

    fn pod(id: &str, uid: &str) -> PodSandbox {
        PodSandbox {
            id: id.to_string(),
            uid: uid.to_string(),
            name: format!("pod-{uid}"),
            namespace: "default".to_string(),
            ..Default::default()
        }
    }

    fn container(id: &str, sandbox_id: &str, pid: u32) -> Container {
        Container {
            id: id.to_string(),
            pod_sandbox_id: sandbox_id.to_string(),
            pid,
            linux: Some(LinuxContainer {
                cgroups_path: format!("/kubepods/{sandbox_id}/{id}"),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn configure_subscribes_all_and_create_maps_metadata() {
        let (adapter, mut events) = test_adapter();
        let response = adapter
            .configure(&TtrpcContext::default(), ConfigureRequest::default())
            .await
            .unwrap();
        assert_eq!(response.events, 0);
        assert!(adapter.is_configured());

        let mut container = container("container-1", "sandbox-1", 4242);
        container
            .labels
            .insert("app".to_string(), "demo".to_string());
        container
            .annotations
            .insert("example.io/key".to_string(), "value".to_string());
        let response = adapter
            .create_container(
                &TtrpcContext::default(),
                CreateContainerRequest {
                    pod: Some(pod("sandbox-1", "pod-uid-1")),
                    container: Some(container),
                },
            )
            .await
            .unwrap();
        assert!(response.adjust.is_none());
        assert!(response.update.is_empty());
        assert!(response.evict.is_empty());

        match events.recv().await.unwrap() {
            NriEvent::AddOrUpdate(event) => {
                assert_eq!(event.pod_uid, "pod-uid-1");
                assert_eq!(event.pod_name, "pod-pod-uid-1");
                assert_eq!(event.namespace, "default");
                assert_eq!(event.containers.len(), 1);
                let container = &event.containers[0];
                assert_eq!(container.container_id, "container-1");
                assert_eq!(container.cgroup_ids, ["/kubepods/sandbox-1/container-1"]);
                assert_eq!(container.pids, [4242]);
                assert_eq!(container.labels.get("app").unwrap(), "demo");
                assert_eq!(
                    container.annotations.get("example.io/key").unwrap(),
                    "value"
                );
            }
            other => panic!("expected AddOrUpdate, got {other:?}"),
        }

        adapter
            .shutdown(&TtrpcContext::default(), Empty {})
            .await
            .unwrap();
        assert!(!adapter.is_configured());
    }

    #[tokio::test]
    async fn stop_updates_with_empty_pids_instead_of_removing_container() {
        let (adapter, mut events) = test_adapter();
        let running = container("container-1", "sandbox-1", 4242);
        adapter
            .create_container(
                &TtrpcContext::default(),
                CreateContainerRequest {
                    pod: Some(pod("sandbox-1", "pod-uid-1")),
                    container: Some(running.clone()),
                },
            )
            .await
            .unwrap();
        let event = events.recv().await.unwrap();
        match &event {
            NriEvent::AddOrUpdate(event) => assert_eq!(event.containers[0].pids, [4242]),
            other => panic!("expected CreateContainer AddOrUpdate, got {other:?}"),
        }
        adapter.table.update_from_nri(event).unwrap();
        assert_eq!(adapter.table.pid_count(), 1);

        adapter
            .stop_container(
                &TtrpcContext::default(),
                StopContainerRequest {
                    pod: Some(pod("sandbox-1", "pod-uid-1")),
                    container: Some(running),
                },
            )
            .await
            .unwrap();

        let event = events.recv().await.unwrap();
        match &event {
            NriEvent::AddOrUpdate(event) => {
                assert_eq!(event.pod_uid, "pod-uid-1");
                assert_eq!(event.containers[0].container_id, "container-1");
                assert!(event.containers[0].pids.is_empty());
                assert!(event.containers[0].clear_pids);
                assert_eq!(event.containers[0].cgroup_ids.len(), 1);
            }
            other => panic!("StopContainer must not remove mappings: {other:?}"),
        }
        adapter.table.update_from_nri(event).unwrap();
        let (_, cgroups) = adapter.table.get_container_details("container-1").unwrap();
        assert_eq!(cgroups.len(), 1);
        assert!(cgroups[0].pids.is_empty());
        assert_eq!(adapter.table.pid_count(), 0);
        assert!(adapter
            .table
            .resolve_attribution(None, None, Some(4242))
            .is_err());
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn state_change_remove_events_delete_exact_scope() {
        let (adapter, mut events) = test_adapter();
        adapter
            .state_change(
                &TtrpcContext::default(),
                StateChangeEvent {
                    event: Event::RemoveContainer as i32,
                    pod: Some(pod("sandbox-1", "pod-uid-1")),
                    container: Some(container("container-1", "sandbox-1", 0)),
                },
            )
            .await
            .unwrap();
        match events.recv().await.unwrap() {
            NriEvent::RemoveContainer {
                pod_uid,
                container_id,
            } => {
                assert_eq!(pod_uid, "pod-uid-1");
                assert_eq!(container_id, "container-1");
            }
            other => panic!("expected RemoveContainer, got {other:?}"),
        }

        adapter
            .state_change(
                &TtrpcContext::default(),
                StateChangeEvent {
                    event: Event::RemovePodSandbox as i32,
                    pod: Some(pod("sandbox-1", "pod-uid-1")),
                    container: None,
                },
            )
            .await
            .unwrap();
        match events.recv().await.unwrap() {
            NriEvent::Delete { pod_uid } => assert_eq!(pod_uid, "pod-uid-1"),
            other => panic!("expected Pod Delete, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn synchronize_groups_containers_and_prunes_stale_pod_indexes() {
        let (adapter, mut events) = test_adapter();
        adapter
            .table
            .update_from_nri(NriEvent::AddOrUpdate(NriPodEvent {
                pod_uid: "stale-uid".to_string(),
                pod_name: "stale".to_string(),
                namespace: "default".to_string(),
                containers: vec![NriContainerInfo {
                    container_id: "stale-container".to_string(),
                    cgroup_ids: vec!["/stale-cgroup".to_string()],
                    pids: vec![999],
                    ..Default::default()
                }],
                ..Default::default()
            }))
            .unwrap();

        let pods = vec![pod("sandbox-a", "uid-a"), pod("sandbox-b", "uid-b")];
        let containers = vec![
            container("container-a1", "sandbox-a", 101),
            container("container-a2", "sandbox-a", 102),
            container("container-b1", "sandbox-b", 201),
        ];
        adapter
            .synchronize(
                &TtrpcContext::default(),
                SynchronizeRequest { pods, containers },
            )
            .await
            .unwrap();

        assert!(adapter.is_synchronized());
        assert_eq!(
            adapter
                .table
                .prune_missing_pods(&HashSet::from(["uid-a".to_string(), "uid-b".to_string(),])),
            0
        );
        assert!(adapter.table.get_pod_details("stale-uid").is_none());
        assert!(adapter
            .table
            .get_container_details("stale-container")
            .is_none());
        assert!(adapter
            .table
            .resolve_attribution(None, Some("/stale-cgroup"), None)
            .is_err());

        let mut synchronized = HashMap::new();
        for _ in 0..2 {
            match events.recv().await.unwrap() {
                NriEvent::AddOrUpdate(event) => {
                    synchronized.insert(event.pod_uid.clone(), event);
                }
                other => panic!("expected synchronized AddOrUpdate, got {other:?}"),
            }
        }
        assert_eq!(synchronized.len(), 2);
        let pod_a = &synchronized["uid-a"];
        let mut ids: Vec<&str> = pod_a
            .containers
            .iter()
            .map(|container| container.container_id.as_str())
            .collect();
        ids.sort_unstable();
        assert_eq!(ids, ["container-a1", "container-a2"]);
        assert_eq!(synchronized["uid-b"].containers.len(), 1);
        assert_eq!(synchronized["uid-b"].containers[0].pids, [201]);
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn synchronize_removes_containers_missing_from_a_surviving_pod() {
        let (adapter, mut events) = test_adapter();
        adapter
            .table
            .update_from_nri(NriEvent::AddOrUpdate(NriPodEvent {
                pod_uid: "uid-a".to_string(),
                pod_name: "pod-a".to_string(),
                namespace: "default".to_string(),
                containers: vec![
                    NriContainerInfo {
                        container_id: "survivor".to_string(),
                        cgroup_ids: vec!["/kubepods/sandbox-a/survivor".to_string()],
                        pids: vec![101],
                        ..Default::default()
                    },
                    NriContainerInfo {
                        container_id: "deleted-while-disconnected".to_string(),
                        cgroup_ids: vec!["/kubepods/sandbox-a/deleted".to_string()],
                        pids: vec![102],
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }))
            .unwrap();

        adapter
            .synchronize(
                &TtrpcContext::default(),
                SynchronizeRequest {
                    pods: vec![pod("sandbox-a", "uid-a")],
                    containers: vec![container("survivor", "sandbox-a", 101)],
                },
            )
            .await
            .unwrap();

        match events.recv().await.unwrap() {
            NriEvent::RemoveContainer {
                pod_uid,
                container_id,
            } => {
                assert_eq!(pod_uid, "uid-a");
                assert_eq!(container_id, "deleted-while-disconnected");
                adapter
                    .table
                    .update_from_nri(NriEvent::RemoveContainer {
                        pod_uid,
                        container_id,
                    })
                    .unwrap();
            }
            other => panic!("expected stale container removal first, got {other:?}"),
        }
        let snapshot = events.recv().await.unwrap();
        adapter.table.update_from_nri(snapshot).unwrap();

        assert!(adapter.table.get_container_details("survivor").is_some());
        assert!(adapter
            .table
            .get_container_details("deleted-while-disconnected")
            .is_none());
        assert!(adapter
            .table
            .resolve_attribution(None, Some("/kubepods/sandbox-a/deleted"), None)
            .is_err());
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn synchronize_applies_backpressure_without_dropping_snapshot_events() {
        let (event_tx, mut events) = mpsc::channel(1);
        let adapter = OfficialNriAdapter::new(
            OfficialNriConfig {
                runtime_socket_path: "/tmp/unused-nri.sock".to_string(),
                plugin_name: "podflow-test".to_string(),
                plugin_idx: "00".to_string(),
            },
            event_tx,
            Arc::new(NriMappingTableV2::new()),
            None,
        );
        let synchronizer = {
            let adapter = adapter.clone();
            tokio::spawn(async move {
                adapter
                    .synchronize(
                        &TtrpcContext::default(),
                        SynchronizeRequest {
                            pods: vec![pod("sandbox-a", "uid-a"), pod("sandbox-b", "uid-b")],
                            containers: vec![],
                        },
                    )
                    .await
            })
        };

        let mut received = HashSet::new();
        for _ in 0..2 {
            let event = timeout(Duration::from_secs(1), events.recv())
                .await
                .expect("snapshot sender should remain pending for queue capacity")
                .unwrap();
            match event {
                NriEvent::AddOrUpdate(event) => {
                    received.insert(event.pod_uid);
                }
                other => panic!("expected snapshot AddOrUpdate, got {other:?}"),
            }
        }
        timeout(Duration::from_secs(1), synchronizer)
            .await
            .expect("synchronize should finish after the receiver drains the snapshot")
            .unwrap()
            .unwrap();
        assert_eq!(
            received,
            HashSet::from(["uid-a".to_string(), "uid-b".to_string()])
        );
    }

    #[tokio::test]
    async fn empty_pod_uid_falls_back_to_sandbox_id() {
        let (adapter, mut events) = test_adapter();
        adapter
            .create_container(
                &TtrpcContext::default(),
                CreateContainerRequest {
                    pod: Some(pod("sandbox-fallback", "")),
                    container: Some(container("container-1", "sandbox-fallback", 1)),
                },
            )
            .await
            .unwrap();
        match events.recv().await.unwrap() {
            NriEvent::AddOrUpdate(event) => assert_eq!(event.pod_uid, "sandbox-fallback"),
            other => panic!("expected AddOrUpdate, got {other:?}"),
        }
    }

    #[test]
    fn reconnect_backoff_switches_to_thirty_seconds_after_five_failures() {
        assert_eq!(retry_delay(1), Duration::from_millis(100));
        assert_eq!(retry_delay(2), Duration::from_millis(200));
        assert_eq!(retry_delay(3), Duration::from_millis(400));
        assert_eq!(retry_delay(4), Duration::from_millis(800));
        assert_eq!(retry_delay(5), Duration::from_millis(1600));
        assert_eq!(retry_delay(6), Duration::from_secs(30));
    }
}
