pub mod block_io;
pub mod completion;
pub mod network;
pub mod nri_batch;
#[cfg(feature = "nri-grpc")]
pub mod nri_grpc;
pub mod nri_mapping_v2;
#[cfg(feature = "nri-official")]
pub mod nri_official;
pub mod nri_persist;
pub mod nri_socket;
pub mod nri_v3;
pub mod nri_version;
pub mod runtime;
pub mod tcp_connect_stages;
pub mod watch_mode;

#[cfg(test)]
mod nri_v3_tests;

// Containerd NRI 官方协议实现 (仅在启用 nri-grpc feature 时可用)
#[cfg(feature = "nri-grpc")]
pub mod nri_containerd;

pub mod bpftrace_adapter;
pub mod cgroup_contention;
#[cfg(feature = "collector-client")]
pub mod collector_client;
pub mod fs_stall;
pub mod oom_events;
pub mod syscall_latency;

/// 采集器原始输出，用于进程内 raw/parse 拆分与 daemon 客户端映射。
#[derive(Debug, Clone)]
pub struct CollectorRawOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub status: String,
    pub duration_ms: u64,
    pub timed_out: bool,
}

// 引入 protobuf 生成的代码 (在启用 nri-grpc 或 collector-client 时可用)
#[cfg(any(feature = "nri-grpc", feature = "collector-client"))]
pub mod proto {
    tonic::include_proto!("podflow.collector");
    #[cfg(feature = "nri-grpc")]
    pub mod nri {
        tonic::include_proto!("nri.plugin.v1");
    }
}
