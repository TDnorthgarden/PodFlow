#![cfg(feature = "nri-official")]

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use podflow::api::nri::router as nri_router;
use podflow::collector::nri_batch::BatchProcessorConfig;
use podflow::collector::nri_mapping_v2::NriEvent;
use podflow::collector::nri_official::api::{
    create_runtime, ConfigureRequest, Container, CreateContainerRequest, Empty, Event,
    LinuxContainer, PluginClient, PodSandbox, RegisterPluginRequest, Runtime, StateChangeEvent,
    StopContainerRequest, SynchronizeRequest,
};
use podflow::collector::nri_official::mux::{make_mux, MuxTask, OneShotLogicalListener};
use podflow::collector::nri_official::{OfficialNriAdapter, OfficialNriConfig};
use podflow::collector::nri_v3::{NriV3, NriV3Config};
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{timeout, Instant};
use tower::util::ServiceExt;
use ttrpc::r#async::transport::{Listener, Socket};
use ttrpc::r#async::{Client, Server, TtrpcContext};

const RPC_TIMEOUT: Duration = Duration::from_secs(5);
const WAIT_TIMEOUT: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

struct MockRuntime {
    registrations: mpsc::UnboundedSender<RegisterPluginRequest>,
}

#[async_trait]
impl Runtime for MockRuntime {
    async fn register_plugin(
        &self,
        _ctx: &TtrpcContext,
        request: RegisterPluginRequest,
    ) -> ttrpc::Result<Empty> {
        self.registrations.send(request).map_err(|_| {
            ttrpc::Error::Others("mock runtime registration receiver closed".to_string())
        })?;
        Ok(Empty {})
    }
}

struct MockSession {
    plugin: Option<PluginClient>,
    client: Option<Client>,
    server: Option<Server>,
    mux_tasks: [MuxTask; 3],
}

impl MockSession {
    fn plugin(&self) -> &PluginClient {
        self.plugin.as_ref().expect("mock Plugin client is present")
    }

    async fn disconnect(mut self) {
        // Closing the physical socket makes both mux readers observe EOF. Drop
        // ttrpc clients first so no new RPC can race with the forced disconnect.
        self.plugin.take();
        self.client.take();
        for task in &self.mux_tasks {
            task.abort();
        }
        if let Some(mut server) = self.server.take() {
            timeout(RPC_TIMEOUT, server.shutdown())
                .await
                .expect("mock Runtime server shutdown timed out")
                .expect("mock Runtime server shutdown failed");
        }
        for task in self.mux_tasks {
            let _ = task.await;
        }
    }
}

async fn accept_mock_session(listener: &UnixListener, runtime: &Arc<MockRuntime>) -> MockSession {
    let (socket, _) = timeout(WAIT_TIMEOUT, listener.accept())
        .await
        .expect("adapter did not reconnect before the deadline")
        .expect("mock runtime UnixListener accept failed");

    // Reverse the adapter's roles: the runtime serves Runtime on ConnID 2 and
    // calls the adapter's Plugin service through a client on ConnID 1.
    let (ends, mux_tasks) = make_mux(socket);
    let service: Arc<dyn Runtime + Send + Sync> = runtime.clone();
    let mut server = Server::new()
        .add_listener(Listener::new(OneShotLogicalListener::new(ends.conn2)))
        .register_service(create_runtime(service));
    server
        .start()
        .await
        .expect("mock Runtime server failed to start");
    let client = Client::new(Socket::new(ends.conn1));
    let plugin = PluginClient::new(client.clone());

    MockSession {
        plugin: Some(plugin),
        client: Some(client),
        server: Some(server),
        mux_tasks,
    }
}

async fn expect_registration(registrations: &mut mpsc::UnboundedReceiver<RegisterPluginRequest>) {
    let registration = timeout(WAIT_TIMEOUT, registrations.recv())
        .await
        .expect("RegisterPlugin was not received before the deadline")
        .expect("mock runtime registration channel closed");
    assert_eq!(registration.plugin_name, "podflow-integration");
    assert_eq!(registration.plugin_idx, "42");
}

fn rpc_context() -> ttrpc::context::Context {
    ttrpc::context::with_duration(RPC_TIMEOUT)
}

fn pod(id: &str, uid: &str, name: &str) -> PodSandbox {
    PodSandbox {
        id: id.to_string(),
        uid: uid.to_string(),
        name: name.to_string(),
        namespace: "integration".to_string(),
        ..Default::default()
    }
}

fn container(id: &str, sandbox_id: &str, pid: u32, cgroup: &str) -> Container {
    Container {
        id: id.to_string(),
        pod_sandbox_id: sandbox_id.to_string(),
        pid,
        linux: Some(LinuxContainer {
            cgroups_path: cgroup.to_string(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

async fn wait_until(description: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        if condition() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {description}"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

fn observed_container(
    events: &Arc<Mutex<Vec<NriEvent>>>,
    container_id: &str,
) -> Option<podflow::collector::nri_mapping_v2::NriContainerInfo> {
    events.lock().unwrap().iter().rev().find_map(|event| {
        let NriEvent::AddOrUpdate(pod) = event else {
            return None;
        };
        pod.containers
            .iter()
            .find(|container| container.container_id == container_id)
            .cloned()
    })
}

async fn abort_task(task: JoinHandle<()>) {
    task.abort();
    let _ = task.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn official_ttrpc_lifecycle_pipeline_and_reconnect_reconciliation() {
    let directory = tempfile::tempdir().expect("create temporary socket directory");
    let socket_path = directory.path().join("nri.sock");
    let listener = UnixListener::bind(&socket_path).expect("bind mock runtime socket");
    let (registration_tx, mut registration_rx) = mpsc::unbounded_channel();
    let runtime = Arc::new(MockRuntime {
        registrations: registration_tx,
    });

    let nri_v3 = Arc::new(
        NriV3::new(NriV3Config {
            enable_persistence: false,
            enable_metrics: false,
            batch: BatchProcessorConfig {
                worker_threads: 1,
                max_queue_depth: 128,
                batch_size: 1,
                max_buffer_ms: 1,
                ..Default::default()
            },
            ..Default::default()
        })
        .await
        .expect("create in-memory NRI V3 pipeline"),
    );
    let table = nri_v3.table();
    let (event_tx, mut event_rx) = mpsc::channel::<NriEvent>(128);
    let observed = Arc::new(Mutex::new(Vec::new()));
    let observed_by_consumer = Arc::clone(&observed);
    let pipeline = Arc::clone(&nri_v3);
    let event_consumer = tokio::spawn(async move {
        while let Some(event) = event_rx.recv().await {
            observed_by_consumer.lock().unwrap().push(event.clone());
            pipeline
                .submit_event(event)
                .await
                .expect("submit official NRI event to V3");
        }
    });

    let adapter = OfficialNriAdapter::new(
        OfficialNriConfig {
            runtime_socket_path: socket_path.to_string_lossy().into_owned(),
            plugin_name: "podflow-integration".to_string(),
            plugin_idx: "42".to_string(),
        },
        event_tx,
        Arc::clone(&table),
        Some(Arc::clone(&nri_v3)),
    );
    let adapter_task = {
        let adapter = adapter.clone();
        tokio::spawn(async move { adapter.start().await })
    };

    // 1. Real registration, Configure and Synchronize RPCs over both mux IDs.
    let session = accept_mock_session(&listener, &runtime).await;
    expect_registration(&mut registration_rx).await;
    let configure = session
        .plugin()
        .configure(
            rpc_context(),
            &ConfigureRequest {
                config: "{}".to_string(),
                runtime_name: "mock-containerd".to_string(),
                runtime_version: "v0.6.1".to_string(),
            },
        )
        .await
        .expect("Configure RPC failed");
    assert_eq!(configure.events, 0, "zero subscribes to all NRI events");

    let mut pod_a = pod("sandbox-a", "uid-a", "pod-a");
    pod_a
        .labels
        .insert("app".to_string(), "official-pod".to_string());
    pod_a
        .annotations
        .insert("example.io/pod-owner".to_string(), "podflow".to_string());
    let pod_b = pod("sandbox-b", "uid-b", "pod-b");
    let container_a = container("container-a", "sandbox-a", 101, "/kubepods/uid-a/a");
    let container_b = container("container-b", "sandbox-b", 202, "/kubepods/uid-b/b");
    let synchronized = session
        .plugin()
        .synchronize(
            rpc_context(),
            &SynchronizeRequest {
                pods: vec![pod_a.clone(), pod_b.clone()],
                containers: vec![container_a.clone(), container_b.clone()],
            },
        )
        .await
        .expect("initial Synchronize RPC failed");
    assert!(synchronized.update.is_empty());

    wait_until("initial two-Pod snapshot in the mapping table", || {
        table.pod_count() == 2
            && table.get_container_details("container-a").is_some()
            && table.get_container_details("container-b").is_some()
    })
    .await;
    let (container_mapping, _) = table.get_container_details("container-a").unwrap();
    assert_eq!(container_mapping.pod_uid, "uid-a");
    let (container_mapping, _) = table.get_container_details("container-b").unwrap();
    assert_eq!(container_mapping.pod_uid, "uid-b");
    let (pod_mapping, _) = table.get_pod_details("uid-a").unwrap();
    assert_eq!(pod_mapping.labels, pod_a.labels);
    assert_eq!(pod_mapping.annotations, pod_a.annotations);

    let initial_events: Vec<_> = observed
        .lock()
        .unwrap()
        .iter()
        .filter_map(|event| match event {
            NriEvent::AddOrUpdate(pod) => Some(pod.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(initial_events.len(), 2);
    assert_eq!(
        initial_events
            .iter()
            .map(|event| event.pod_uid.clone())
            .collect::<HashSet<_>>(),
        HashSet::from(["uid-a".to_string(), "uid-b".to_string()])
    );

    // 2. CreateContainer retains cgroup/PID mappings and OCI metadata.
    let mut created = container(
        "container-created",
        "sandbox-a",
        4343,
        "/kubepods/uid-a/created",
    );
    created.labels = HashMap::from([
        ("app".to_string(), "official-integration".to_string()),
        ("tier".to_string(), "test".to_string()),
    ]);
    created
        .annotations
        .insert("example.io/owner".to_string(), "podflow".to_string());
    let create_response = session
        .plugin()
        .create_container(
            rpc_context(),
            &CreateContainerRequest {
                pod: Some(pod_a.clone()),
                container: Some(created.clone()),
            },
        )
        .await
        .expect("CreateContainer RPC failed");
    assert!(create_response.adjust.is_none());
    assert!(create_response.update.is_empty());
    assert!(create_response.evict.is_empty());

    wait_until("CreateContainer mapping and metadata event", || {
        table.get_container_details("container-created").is_some()
            && observed_container(&observed, "container-created").is_some()
    })
    .await;
    let (container_mapping, cgroups) = table.get_container_details("container-created").unwrap();
    assert_eq!(container_mapping.pod_uid, "uid-a");
    assert_eq!(container_mapping.cgroup_ids, ["/kubepods/uid-a/created"]);
    assert_eq!(container_mapping.labels, created.labels);
    assert_eq!(container_mapping.annotations, created.annotations);
    assert_eq!(cgroups.len(), 1);
    assert_eq!(cgroups[0].cgroup_id, "/kubepods/uid-a/created");
    assert_eq!(cgroups[0].pids, [4343]);
    let created_event = observed_container(&observed, "container-created").unwrap();
    assert_eq!(created_event.cgroup_ids, ["/kubepods/uid-a/created"]);
    assert_eq!(created_event.pids, [4343]);
    assert_eq!(created_event.labels, created.labels);
    assert_eq!(created_event.annotations, created.annotations);

    let response = nri_router(Arc::clone(&nri_v3))
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/v1/nri/pods/uid-a")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("query official NRI metadata through HTTP API");
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["labels"]["app"], "official-pod");
    assert_eq!(json["annotations"]["example.io/pod-owner"], "podflow");
    let containers = json["containers"].as_array().unwrap();
    let created_json = containers
        .iter()
        .find(|container| container["container_id"] == "container-created")
        .unwrap();
    assert_eq!(created_json["labels"]["app"], "official-integration");
    assert_eq!(created_json["annotations"]["example.io/owner"], "podflow");
    let initial_json = containers
        .iter()
        .find(|container| container["container_id"] == "container-a")
        .unwrap();
    assert!(initial_json.get("labels").is_none());
    assert!(initial_json.get("annotations").is_none());

    // 3. StopContainer withdraws PID attribution but does not delete the container.
    session
        .plugin()
        .stop_container(
            rpc_context(),
            &StopContainerRequest {
                pod: Some(pod_a.clone()),
                container: Some(created.clone()),
            },
        )
        .await
        .expect("StopContainer RPC failed");
    wait_until("stopped container with empty cgroup PID list", || {
        table
            .get_container_details("container-created")
            .is_some_and(|(_, cgroups)| cgroups.len() == 1 && cgroups[0].pids.is_empty())
    })
    .await;
    assert!(table.get_container_details("container-created").is_some());
    assert!(observed_container(&observed, "container-created")
        .unwrap()
        .pids
        .is_empty());

    // 4. Only the explicit REMOVE events delete container/Pod mappings.
    session
        .plugin()
        .state_change(
            rpc_context(),
            &StateChangeEvent {
                event: Event::RemoveContainer as i32,
                pod: Some(pod_a.clone()),
                container: Some(created.clone()),
            },
        )
        .await
        .expect("REMOVE_CONTAINER StateChange RPC failed");
    wait_until("removed container mapping", || {
        table.get_container_details("container-created").is_none()
    })
    .await;
    assert!(table.get_pod_details("uid-a").is_some());

    session
        .plugin()
        .state_change(
            rpc_context(),
            &StateChangeEvent {
                event: Event::RemovePodSandbox as i32,
                pod: Some(pod_b.clone()),
                container: None,
            },
        )
        .await
        .expect("REMOVE_POD_SANDBOX StateChange RPC failed");
    wait_until("removed Pod and its container", || {
        table.get_pod_details("uid-b").is_none()
            && table.get_container_details("container-b").is_none()
    })
    .await;

    // Add a short-lived Pod before disconnect. The next authoritative snapshot
    // omits it, making reconnect pruning observable without direct table writes.
    let stale_pod = pod("sandbox-stale", "uid-stale", "pod-stale");
    session
        .plugin()
        .state_change(
            rpc_context(),
            &StateChangeEvent {
                event: Event::RunPodSandbox as i32,
                pod: Some(stale_pod),
                container: None,
            },
        )
        .await
        .expect("RUN_POD_SANDBOX StateChange RPC failed");
    wait_until("short-lived Pod before reconnect", || {
        table.get_pod_details("uid-stale").is_some()
    })
    .await;

    // This container disappears while the transport is down. Omitting it from
    // the next snapshot must remove it even though its Pod still survives.
    let deleted_during_disconnect = container(
        "container-deleted-during-disconnect",
        "sandbox-a",
        5050,
        "/kubepods/uid-a/deleted-during-disconnect",
    );
    session
        .plugin()
        .create_container(
            rpc_context(),
            &CreateContainerRequest {
                pod: Some(pod_a.clone()),
                container: Some(deleted_during_disconnect),
            },
        )
        .await
        .expect("CreateContainer before disconnect failed");
    wait_until("short-lived container before reconnect", || {
        table
            .get_container_details("container-deleted-during-disconnect")
            .is_some()
    })
    .await;

    // 5. Force EOF, accept the adapter's backoff reconnect, and reconcile.
    session.disconnect().await;
    let session = accept_mock_session(&listener, &runtime).await;
    expect_registration(&mut registration_rx).await;
    let configure = session
        .plugin()
        .configure(rpc_context(), &ConfigureRequest::default())
        .await
        .expect("Configure RPC after reconnect failed");
    assert_eq!(configure.events, 0);
    session
        .plugin()
        .synchronize(
            rpc_context(),
            &SynchronizeRequest {
                pods: vec![pod_a],
                containers: vec![container_a],
            },
        )
        .await
        .expect("reconnect Synchronize RPC failed");
    wait_until(
        "post-reconnect authoritative snapshot and stale Pod prune",
        || {
            table.existing_pod_uids() == HashSet::from(["uid-a".to_string()])
                && table.get_container_details("container-a").is_some()
                && table
                    .get_container_details("container-deleted-during-disconnect")
                    .is_none()
        },
    )
    .await;
    assert!(table.get_pod_details("uid-stale").is_none());
    assert!(table.get_pod_details("uid-b").is_none());
    assert!(table
        .get_container_details("container-deleted-during-disconnect")
        .is_none());
    assert!(table
        .resolve_attribution(
            None,
            Some("/kubepods/uid-a/deleted-during-disconnect"),
            None,
        )
        .is_err());

    // The successful request/response flow above exercises real ttrpc frames in
    // both directions on ConnID 1 (Plugin) and ConnID 2 (RegisterPlugin).
    session.disconnect().await;
    abort_task(adapter_task).await;
    drop(adapter);
    abort_task(event_consumer).await;
    nri_v3.shutdown().await;
    drop(listener);
}
