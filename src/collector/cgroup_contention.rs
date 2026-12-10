//! cgroup 资源争抢检测采集器
//!
//! 监控 cgroup 的 CPU/内存/IO 资源争抢迹象，包括：
//! - CPU throttle（被限制次数/时间）
//! - 内存压力（memory.pressure）
//! - IO 等待时间（io.stat）

use crate::collector::nri_mapping_v2::AttributionSource;
use crate::collector::nri_mapping_v2::NriMappingTableV2;
use crate::types::evidence::*;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// cgroup 资源争抢采集配置
pub struct CgroupContentionConfig {
    pub task_id: String,
    pub time_window: TimeWindow,
    pub pod: Option<PodInfo>,
    pub container_id: Option<String>,
    pub cgroup_id: Option<String>,
    pub requested_metrics: Vec<String>,
    pub requested_events: Vec<String>,
    /// NRI 映射表引用
    pub nri_table: Option<Arc<NriMappingTableV2>>,
    /// cgroup 文件系统根目录
    pub cgroup_root: String,
}

/// cgroup 资源争抢统计（用于诊断展示）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CgroupContentionStats {
    pub cpu: Option<CpuContentionStats>,
    pub memory: Option<MemoryContentionStats>,
    pub io: Option<IoContentionStats>,
    pub contention_score: f64,
    pub primary_contention_type: String,
}

/// CPU 争抢统计
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CpuContentionStats {
    /// CPU 使用配额（微秒）
    pub cpu_usage_us: u64,
    /// CPU 限制配额（微秒）
    pub cpu_limit_us: u64,
    /// Throttle 次数（周期被限制）
    pub nr_throttled: u64,
    /// Throttle 时间（纳秒）
    pub throttled_time_ns: u64,
    /// CPU 使用率百分比
    pub usage_percent: f64,
    /// Throttle 率（被限制周期占比）
    pub throttle_rate: f64,
    /// 是否高 CPU 争抢
    pub is_high_contention: bool,
}

/// 内存争抢统计
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryContentionStats {
    /// 当前内存使用（字节）
    pub memory_usage_bytes: u64,
    /// 内存限制（字节）
    pub memory_limit_bytes: u64,
    /// 内存使用百分比
    pub usage_percent: f64,
    /// 内存压力 - 等待时间（微秒）
    pub memory_pressure_wait_us: u64,
    /// 内存压力 - 压力分数（0-100）
    pub memory_pressure_score: f64,
    /// 页面回收次数
    pub pgpgin: u64,
    /// 页面换出次数
    pub pgpgout: u64,
    /// 是否高内存争抢
    pub is_high_contention: bool,
}

/// IO 争抢统计
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IoContentionStats {
    /// IO 等待时间（微秒）
    pub io_wait_time_us: u64,
    /// IO 服务时间（微秒）
    pub io_service_time_us: u64,
    /// IO 队列深度
    pub queue_depth: u32,
    /// 设备 IO 时间（毫秒）
    pub device_io_time_ms: u64,
    /// IO 权重（cgroup 权重配置）
    pub io_weight: u32,
    /// 是否高 IO 争抢
    pub is_high_contention: bool,
}

/// 原始 CPU 采样（cgroup v2）
#[derive(Clone, Copy, Debug, Default)]
struct CpuStatSample {
    usage_us: u64,
    nr_periods: u64,
    nr_throttled: u64,
    throttled_time_ns: u64,
    limit_us: u64,
    period_us: u64,
}

fn parse_cpu_max(cpu_max_path: &Path) -> (u64, u64) {
    if cpu_max_path.exists() {
        if let Ok(content) = fs::read_to_string(cpu_max_path) {
            let parts: Vec<&str> = content.split_whitespace().collect();
            if parts.len() >= 2 {
                let limit = if parts[0] == "max" {
                    u64::MAX
                } else {
                    parts[0].parse().unwrap_or(u64::MAX)
                };
                let period = parts[1].parse().unwrap_or(100_000u64);
                return (limit, period);
            }
        }
    }
    (u64::MAX, 100_000u64)
}

fn parse_cpu_sample_v2(cgroup_path: &Path) -> Option<CpuStatSample> {
    let cpu_stat_path = cgroup_path.join("cpu.stat");
    let cpu_max_path = cgroup_path.join("cpu.max");

    if !cpu_stat_path.exists() {
        return None;
    }

    let content = fs::read_to_string(&cpu_stat_path).ok()?;
    let mut usage_us = 0u64;
    let mut nr_periods = 0u64;
    let mut nr_throttled = 0u64;
    let mut throttled_time_ns = 0u64;

    for line in content.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 2 {
            match parts[0] {
                "usage_usec" => usage_us = parts[1].parse().unwrap_or(0),
                "nr_periods" => nr_periods = parts[1].parse().unwrap_or(0),
                "nr_throttled" => nr_throttled = parts[1].parse().unwrap_or(0),
                "throttled_usec" => throttled_time_ns = parts[1].parse::<u64>().unwrap_or(0) * 1000,
                _ => {}
            }
        }
    }

    let (limit_us, period_us) = parse_cpu_max(&cpu_max_path);

    Some(CpuStatSample {
        usage_us,
        nr_periods,
        nr_throttled,
        throttled_time_ns,
        limit_us,
        period_us,
    })
}

fn compute_cpu_stats_v2(
    s1: &CpuStatSample,
    s2: &CpuStatSample,
    wall_us: u64,
    online_cpus: f64,
) -> CpuContentionStats {
    let delta_usage = s2.usage_us.saturating_sub(s1.usage_us);
    let delta_periods = s2.nr_periods.saturating_sub(s1.nr_periods);
    let delta_throttled = s2.nr_throttled.saturating_sub(s1.nr_throttled);

    // 计算可用 CPU 核数：有 quota 时按 quota/period，否则按在线 CPU 数
    // 去掉 .max(1.0)，避免把亚核配额（如 500m）钳到 1 核导致 usage_percent 低估。
    let cores = if s2.limit_us != u64::MAX && s2.period_us > 0 {
        s2.limit_us as f64 / s2.period_us as f64
    } else {
        online_cpus.max(1.0)
    };

    // 窗口内 CPU 使用率；多核下可超过 100%
    let usage_percent = if wall_us > 0 && delta_usage > 0 && cores > 0.0 {
        (delta_usage as f64 / (wall_us as f64 * cores)) * 100.0
    } else {
        f64::NAN
    };

    // throttle 率 = 被限制周期数 / 总周期数 * 100
    let throttle_rate = if delta_periods > 0 {
        (delta_throttled as f64 / delta_periods as f64) * 100.0
    } else {
        f64::NAN
    };

    let is_high_contention = (!usage_percent.is_nan() && usage_percent > 95.0)
        || (!throttle_rate.is_nan() && throttle_rate > 10.0);

    CpuContentionStats {
        cpu_usage_us: s2.usage_us,
        cpu_limit_us: s2.limit_us,
        nr_throttled: s2.nr_throttled,
        throttled_time_ns: s2.throttled_time_ns,
        usage_percent,
        throttle_rate,
        is_high_contention,
    }
}

/// 从 cgroup fs 读取内存统计
fn read_memory_stats(cgroup_path: &Path) -> Option<MemoryContentionStats> {
    let memory_current_path = cgroup_path.join("memory.current");
    let memory_max_path = cgroup_path.join("memory.max");
    let memory_stat_path = cgroup_path.join("memory.stat");
    let memory_pressure_path = cgroup_path.join("memory.pressure");

    // 读取当前内存使用；根 cgroup 可能缺失 memory.current，此时从 memory.stat 估算
    let memory_usage = if memory_current_path.exists() {
        fs::read_to_string(&memory_current_path)
            .ok()?
            .trim()
            .parse::<u64>()
            .unwrap_or(0)
    } else if memory_stat_path.exists() {
        // cgroup v2 memory.stat 的 file 已包含 shmem；仅用 anon+file 估算，避免重复计数。
        // 该近似不包含 slab、sock 等其他内存项，不能视作完整 memory.current。
        if let Ok(content) = fs::read_to_string(&memory_stat_path) {
            let mut total = 0u64;
            for line in content.lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 2 {
                    match parts[0] {
                        "anon" | "file" => {
                            total += parts[1].parse::<u64>().unwrap_or(0);
                        }
                        _ => {}
                    }
                }
            }
            total
        } else {
            0
        }
    } else {
        return None;
    };

    // 读取内存限制
    let memory_limit = if memory_max_path.exists() {
        let max_str = fs::read_to_string(&memory_max_path).ok()?;
        if max_str.trim() == "max" {
            u64::MAX
        } else {
            max_str.trim().parse::<u64>().unwrap_or(u64::MAX)
        }
    } else {
        u64::MAX
    };

    // 计算内存使用百分比
    let usage_percent = if memory_limit > 0 && memory_limit != u64::MAX {
        (memory_usage as f64 / memory_limit as f64) * 100.0
    } else {
        0.0
    };

    // 读取内存统计详情
    let mut pgpgin = 0u64;
    let mut pgpgout = 0u64;
    if memory_stat_path.exists() {
        if let Ok(content) = fs::read_to_string(&memory_stat_path) {
            for line in content.lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 2 {
                    match parts[0] {
                        "pgpgin" => pgpgin = parts[1].parse().unwrap_or(0),
                        "pgpgout" => pgpgout = parts[1].parse().unwrap_or(0),
                        _ => {}
                    }
                }
            }
        }
    }

    // 读取内存压力（cgroup v2 memory.pressure）
    let (pressure_wait, pressure_score) = if memory_pressure_path.exists() {
        read_memory_pressure(&memory_pressure_path).unwrap_or((0, 0.0))
    } else {
        (0, 0.0)
    };

    // 判断是否高内存争抢
    let is_high_contention = usage_percent > 90.0 || pressure_score > 50.0;

    Some(MemoryContentionStats {
        memory_usage_bytes: memory_usage,
        memory_limit_bytes: memory_limit,
        usage_percent,
        memory_pressure_wait_us: pressure_wait,
        memory_pressure_score: pressure_score,
        pgpgin,
        pgpgout,
        is_high_contention,
    })
}

/// 解析 memory.pressure 文件
fn read_memory_pressure(path: &Path) -> Option<(u64, f64)> {
    let content = fs::read_to_string(path).ok()?;

    // 格式示例: "some avg10=0.00 avg60=0.00 avg300=0.00 total=12345\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=67890"
    let mut total_wait = 0u64;
    let mut avg10_score = 0.0f64;

    for line in content.lines() {
        if line.starts_with("some") || line.starts_with("full") {
            // 提取 total=xxx（微秒）
            if let Some(total_start) = line.find("total=") {
                let total_str = &line[total_start + 6..];
                let total_val = total_str
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                total_wait += total_val;
            }

            // 提取 avg10 分数
            if let Some(avg_start) = line.find("avg10=") {
                let avg_str = &line[avg_start + 6..];
                let avg_val = avg_str
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0);
                avg10_score = avg10_score.max(avg_val);
            }
        }
    }

    Some((total_wait, avg10_score))
}

/// 从 cgroup fs 读取 IO 统计
fn read_io_stats(cgroup_path: &Path) -> Option<IoContentionStats> {
    let io_stat_path = cgroup_path.join("io.stat");
    let io_weight_path = cgroup_path.join("io.weight");

    if !io_stat_path.exists() {
        return None;
    }

    let content = match fs::read_to_string(&io_stat_path) {
        Ok(c) => c,
        Err(_) => return None,
    };
    let mut io_wait_time = 0u64;
    let mut io_service_time = 0u64;

    for line in content.lines() {
        // 格式: "8:0 rbytes=... wbytes=... rios=... wios=... dbytes=... dios=..."
        if line.contains(':') {
            // 这是一个设备行
            let parts: Vec<&str> = line.split_whitespace().collect();
            for part in parts.iter().skip(1) {
                if let Some(idx) = part.find('=') {
                    let key = &part[..idx];
                    let val = &part[idx + 1..];
                    // 真实 v2 io.stat 没有 wait/delay 键；如解析不到真实等待数据，不输出该指标
                    if key.contains("wait") || key.contains("delay") {
                        io_wait_time += val.parse::<u64>().unwrap_or(0);
                    } else if key.contains("service") {
                        io_service_time += val.parse::<u64>().unwrap_or(0);
                    }
                }
            }
        }
    }

    // 读不到真实等待数据时不输出该指标
    if io_wait_time == 0 && io_service_time == 0 {
        return None;
    }

    // 读取 IO 权重
    let io_weight = if io_weight_path.exists() {
        fs::read_to_string(&io_weight_path)
            .ok()?
            .trim()
            .parse::<u32>()
            .unwrap_or(100)
    } else {
        100
    };

    // 估算队列深度（简化）
    let queue_depth = if io_wait_time > 0 { 1 } else { 0 };

    // 判断是否高 IO 争抢（等待时间较长）
    let is_high_contention = io_wait_time > 1_000_000; // > 1秒

    Some(IoContentionStats {
        io_wait_time_us: io_wait_time,
        io_service_time_us: io_service_time,
        queue_depth,
        device_io_time_ms: io_wait_time / 1000,
        io_weight,
        is_high_contention,
    })
}

/// 原始 CPU 采样（cgroup v1）
#[derive(Clone, Copy, Debug, Default)]
struct CpuStatSampleV1 {
    usage_ns: u64,
    nr_periods: u64,
    nr_throttled: u64,
    throttled_time_ns: u64,
    quota: i64,
    period_us: u64,
}

fn parse_cpu_sample_v1(cgroup_path: &Path) -> Option<CpuStatSampleV1> {
    // cgroup_path 已经是完整的 v1 cpu/cpuacct 子系统路径
    let base = cgroup_path;

    // cpuacct.usage 单位：纳秒；cpu.stat 包含 nr_periods/nr_throttled/throttled_time
    let usage_path = base.join("cpuacct.usage");
    let cfs_quota_path = base.join("cpu.cfs_quota_us");
    let cfs_period_path = base.join("cpu.cfs_period_us");
    let stat_path = base.join("cpu.stat");

    if !usage_path.exists() && !stat_path.exists() {
        return None;
    }

    let usage_ns = fs::read_to_string(&usage_path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0);

    let quota = fs::read_to_string(&cfs_quota_path)
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(-1);
    let period = fs::read_to_string(&cfs_period_path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(100_000);

    let mut nr_throttled = 0u64;
    let mut throttled_time_ns = 0u64;
    let mut nr_periods = 0u64;
    if let Ok(content) = fs::read_to_string(&stat_path) {
        for line in content.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 2 {
                match parts[0] {
                    "nr_throttled" => nr_throttled = parts[1].parse().unwrap_or(0),
                    "throttled_time" => throttled_time_ns = parts[1].parse().unwrap_or(0),
                    "nr_periods" => nr_periods = parts[1].parse().unwrap_or(0),
                    _ => {}
                }
            }
        }
    }

    Some(CpuStatSampleV1 {
        usage_ns,
        nr_periods,
        nr_throttled,
        throttled_time_ns,
        quota,
        period_us: period,
    })
}

fn compute_cpu_stats_v1(
    s1: &CpuStatSampleV1,
    s2: &CpuStatSampleV1,
    wall_us: u64,
    online_cpus: f64,
) -> CpuContentionStats {
    let delta_usage_ns = s2.usage_ns.saturating_sub(s1.usage_ns);
    let delta_usage_us = delta_usage_ns / 1000;
    let delta_periods = s2.nr_periods.saturating_sub(s1.nr_periods);
    let delta_throttled = s2.nr_throttled.saturating_sub(s1.nr_throttled);

    // 计算可用 CPU 核数：有 quota 时按 quota/period，否则按在线 CPU 数
    // 去掉 .max(1.0)，避免把亚核配额（如 quota=50000/period=100000）钳到 1 核。
    let cores = if s2.quota > 0 {
        (s2.quota as f64) / (s2.period_us as f64)
    } else {
        online_cpus.max(1.0)
    };

    let usage_percent = if wall_us > 0 && delta_usage_us > 0 && cores > 0.0 {
        (delta_usage_us as f64 / (wall_us as f64 * cores)) * 100.0
    } else {
        f64::NAN
    };

    let throttle_rate = if delta_periods > 0 {
        (delta_throttled as f64 / delta_periods as f64) * 100.0
    } else {
        f64::NAN
    };

    let limit_us = if s2.quota > 0 {
        s2.quota as u64
    } else {
        u64::MAX
    };

    let is_high_contention = (!usage_percent.is_nan() && usage_percent > 95.0)
        || (!throttle_rate.is_nan() && throttle_rate > 10.0);

    CpuContentionStats {
        cpu_usage_us: s2.usage_ns / 1000,
        cpu_limit_us: limit_us,
        nr_throttled: s2.nr_throttled,
        throttled_time_ns: s2.throttled_time_ns,
        usage_percent,
        throttle_rate,
        is_high_contention,
    }
}

/// 从 cgroup v1 读取内存统计
fn read_memory_stats_v1(
    memory_path: &Path,
    errors: &mut Vec<CollectionError>,
) -> Option<MemoryContentionStats> {
    let usage_path = memory_path.join("memory.usage_in_bytes");
    let limit_path = memory_path.join("memory.limit_in_bytes");
    let stat_path = memory_path.join("memory.stat");
    let pressure_path = memory_path.join("memory.pressure");

    if !usage_path.exists() {
        return None;
    }

    let memory_usage = fs::read_to_string(&usage_path)
        .ok()?
        .trim()
        .parse::<u64>()
        .unwrap_or(0);
    let memory_limit = fs::read_to_string(&limit_path)
        .ok()
        .and_then(|s| {
            let t = s.trim();
            if t.is_empty() {
                Some(u64::MAX)
            } else {
                t.parse::<u64>().ok().or(Some(u64::MAX))
            }
        })
        .unwrap_or(u64::MAX);

    let usage_percent = if memory_limit > 0 && memory_limit != u64::MAX {
        (memory_usage as f64 / memory_limit as f64) * 100.0
    } else {
        0.0
    };

    let mut pgpgin = 0u64;
    let mut pgpgout = 0u64;
    if let Ok(content) = fs::read_to_string(&stat_path) {
        for line in content.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 2 {
                match parts[0] {
                    "pgpgin" => pgpgin = parts[1].parse().unwrap_or(0),
                    "pgpgout" => pgpgout = parts[1].parse().unwrap_or(0),
                    _ => {}
                }
            }
        }
    }

    // PSI: 优先 cgroup v1 memory.pressure，缺失回退 /proc/pressure/memory
    let (pressure_wait, pressure_score) = if pressure_path.exists() {
        read_memory_pressure(&pressure_path).unwrap_or((0, 0.0))
    } else if let Some((wait, score)) = read_proc_pressure("/proc/pressure/memory") {
        errors.push(CollectionError {
            code: "CGROUP_PSI_FALLBACK_USED".into(),
            message: "cgroup memory.pressure missing, fallback to /proc/pressure/memory".into(),
            retryable: Some(false),
            detail: None,
        });
        (wait, score)
    } else {
        (0, 0.0)
    };

    let is_high_contention = usage_percent > 90.0 || pressure_score > 50.0;

    Some(MemoryContentionStats {
        memory_usage_bytes: memory_usage,
        memory_limit_bytes: memory_limit,
        usage_percent,
        memory_pressure_wait_us: pressure_wait,
        memory_pressure_score: pressure_score,
        pgpgin,
        pgpgout,
        is_high_contention,
    })
}

/// 从 cgroup v1 读取 IO 统计（blkio_path 为完整 blkio 子系统路径）
fn read_io_stats_v1(blkio_path: &Path) -> Option<IoContentionStats> {
    // 优先使用 throttle 统计；回退 legacy blkio.io_wait_time
    let throttle_path = blkio_path.join("blkio.throttle.io_wait_time");
    let legacy_path = blkio_path.join("blkio.io_wait_time");

    let wait_ns = if throttle_path.exists() {
        let content = fs::read_to_string(&throttle_path).ok()?;
        let mut total = 0u64;
        for line in content.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 2 {
                if let Ok(v) = parts[1].parse::<u64>() {
                    total += v;
                }
            }
        }
        total
    } else if legacy_path.exists() {
        let content = fs::read_to_string(&legacy_path).ok()?;
        let mut total = 0u64;
        for line in content.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 2 {
                if let Ok(v) = parts[1].parse::<u64>() {
                    total += v;
                }
            }
        }
        total
    } else {
        return None;
    };

    if wait_ns == 0 {
        return None;
    }

    // v1 blkio 等待时间单位为 ns，转换为 us
    let io_wait_time = wait_ns / 1000;
    let device_io_time_ms = io_wait_time / 1000;

    let io_weight = blkio_path
        .join("blkio.weight")
        .exists()
        .then(|| {
            fs::read_to_string(blkio_path.join("blkio.weight"))
                .ok()?
                .trim()
                .parse::<u32>()
                .ok()
        })
        .flatten()
        .unwrap_or(100);

    let queue_depth = if io_wait_time > 0 { 1 } else { 0 };
    let is_high_contention = io_wait_time > 1_000_000;

    Some(IoContentionStats {
        io_wait_time_us: io_wait_time,
        io_service_time_us: 0,
        queue_depth,
        device_io_time_ms,
        io_weight,
        is_high_contention,
    })
}

/// 读取 /proc/pressure 文件
fn read_proc_pressure(path: &str) -> Option<(u64, f64)> {
    read_memory_pressure(Path::new(path))
}

fn nz(v: f64) -> f64 {
    if v.is_nan() {
        0.0
    } else {
        v
    }
}

/// 计算综合争抢评分 (0-100)
fn calculate_contention_score(
    cpu: &Option<CpuContentionStats>,
    memory: &Option<MemoryContentionStats>,
    io: &Option<IoContentionStats>,
) -> (f64, String) {
    let mut score = 0.0;
    let mut max_type = "none".to_string();
    let mut _max_subtype_score = 0.0;

    // CPU 评分 (权重 40%)
    if let Some(c) = cpu {
        let cpu_score = (nz(c.throttle_rate) * 0.5) + (nz(c.usage_percent) * 0.5);
        let weighted_cpu_score = cpu_score * 0.4;
        score += weighted_cpu_score;
        if cpu_score > _max_subtype_score {
            _max_subtype_score = cpu_score;
            max_type = "cpu".to_string();
        }
    }

    // 内存评分 (权重 35%)
    if let Some(m) = memory {
        let mem_score = (m.usage_percent * 0.7) + (m.memory_pressure_score * 0.3);
        let weighted_mem_score = mem_score * 0.35;
        score += weighted_mem_score;
        if mem_score > _max_subtype_score {
            _max_subtype_score = mem_score;
            max_type = "memory".to_string();
        }
    }

    // IO 评分 (权重 25%)
    if let Some(i) = io {
        // IO 等待时间转换为分数 (假设 > 100ms 为高分)
        let io_score = (i.io_wait_time_us as f64 / 100_000.0).min(100.0);
        let weighted_io_score = io_score * 0.25;
        score += weighted_io_score;
        if io_score > _max_subtype_score {
            _max_subtype_score = io_score;
            max_type = "io".to_string();
        }
    }

    (score.min(100.0), max_type)
}

fn make_scope_key(pod_uid: Option<&str>, cgroup_id: Option<&str>) -> String {
    let u = pod_uid.unwrap_or("");
    let c = cgroup_id.unwrap_or("");
    let mut hasher = Sha256::new();
    hasher.update(format!("{u}|{c}"));
    format!("{:x}", hasher.finalize())
}

fn make_evidence_id(
    task_id: &str,
    evidence_type: &str,
    collection_id: &str,
    scope_key: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!(
        "{task_id}|{evidence_type}|{collection_id}|{scope_key}"
    ));
    format!("{:x}", hasher.finalize())
}

fn make_collection_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// 获取在线 CPU 数量（简化实现：读取 /proc/cpuinfo）
fn online_cpu_count() -> f64 {
    fs::read_to_string("/proc/cpuinfo")
        .map(|content| {
            content
                .lines()
                .filter(|l| l.trim().starts_with("processor"))
                .count() as f64
        })
        .unwrap_or(1.0)
        .max(1.0)
}

/// 同步核心：从指定 cgroup 根目录采集资源争抢证据
pub fn collect_from_base_path(
    cfg: &CgroupContentionConfig,
    cgroup_root: &Path,
) -> Result<Evidence, CollectionError> {
    let collection_id = make_collection_id();
    let mut errors: Vec<CollectionError> = Vec::new();

    // 解析 cgroup_id：cfg.cgroup_id 优先，否则通过 NRI 映射表解析
    let cgroup_id: Option<String> = if let Some(ref id) = cfg.cgroup_id {
        Some(id.clone())
    } else if let Some(ref table) = cfg.nri_table {
        let pod_uid = cfg.pod.as_ref().and_then(|p| p.uid.as_deref());
        if let Some(uid) = pod_uid {
            match table.resolve_attribution(Some(uid), None, None) {
                Ok(info) => {
                    if info.cgroup_id.is_empty() {
                        errors.push(CollectionError {
                            code: "CGROUP_ID_NOT_RESOLVED".into(),
                            message: "NRI resolved but cgroup_id is empty".into(),
                            retryable: Some(false),
                            detail: None,
                        });
                        None
                    } else {
                        Some(info.cgroup_id)
                    }
                }
                Err(e) => {
                    errors.push(CollectionError {
                        code: "CGROUP_ID_NOT_RESOLVED".into(),
                        message: format!("NRI resolve failed: {}", e),
                        retryable: Some(false),
                        detail: None,
                    });
                    None
                }
            }
        } else {
            errors.push(CollectionError {
                code: "CGROUP_ID_NOT_RESOLVED".into(),
                message: "No cgroup_id provided and no pod_uid to resolve".into(),
                retryable: Some(false),
                detail: None,
            });
            None
        }
    } else {
        errors.push(CollectionError {
            code: "CGROUP_ID_NOT_RESOLVED".into(),
            message: "No cgroup_id provided and no NRI table available".into(),
            retryable: Some(false),
            detail: None,
        });
        None
    };

    let scope_key = make_scope_key(
        cfg.pod.as_ref().and_then(|p| p.uid.as_deref()),
        cgroup_id.as_deref(),
    );

    let scope = Scope {
        pod: cfg.pod.clone(),
        container_id: cfg.container_id.clone(),
        cgroup_id: cgroup_id.clone(),
        pid_scope: None,
        scope_key: scope_key.clone(),
        network_target: None,
    };

    // 如果无法解析 cgroup_id，返回 partial 证据
    if cgroup_id.is_none() {
        return build_evidence_from_stats(
            cfg,
            collection_id,
            scope_key,
            scope,
            None,
            None,
            None,
            errors,
        );
    }

    let cgroup_id_str = cgroup_id.unwrap();

    // 拒绝非法 cgroup_id：不允许向上越界。
    // NRI 表的 cgroups_path 惯例以 / 开头（如 /kubepods/...），因此保留对绝对路径的支持；
    // 后续 trim_start_matches('/') + join 已保证拼接后的路径安全。
    if Path::new(&cgroup_id_str)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        errors.push(CollectionError {
            code: "CGROUP_ID_INVALID".into(),
            message: "cgroup_id contains parent directory references".into(),
            retryable: Some(false),
            detail: None,
        });
        return build_evidence_from_stats(
            cfg,
            collection_id,
            scope_key,
            scope,
            None,
            None,
            None,
            errors,
        );
    }

    let rel_path = cgroup_id_str.trim_start_matches('/');
    let cgroup_path = cgroup_root.join(rel_path);

    // 判断 v2 或 v1：v2 下 cpu.stat / memory.current 等文件与 cgroup 同目录
    let is_v2 =
        cgroup_path.join("cpu.stat").exists() || cgroup_path.join("memory.current").exists();

    // v2 要求合并路径存在；v1 是各控制器独立层级，不依赖合并路径
    if is_v2 && !cgroup_path.exists() {
        errors.push(CollectionError {
            code: "CGROUP_V2_NOT_FOUND".into(),
            message: format!("cgroup path does not exist: {}", cgroup_path.display()),
            retryable: Some(false),
            detail: None,
        });
        return build_evidence_from_stats(
            cfg,
            collection_id,
            scope_key,
            scope,
            None,
            None,
            None,
            errors,
        );
    }

    let mut cpu_stats: Option<CpuContentionStats> = None;
    let mut memory_stats: Option<MemoryContentionStats> = None;
    let io_stats: Option<IoContentionStats>;

    // CPU 窗口采样间隔：取配置窗口与 1s 的较小值，至少 1ms
    let window_us = ((cfg
        .time_window
        .end_time_ms
        .saturating_sub(cfg.time_window.start_time_ms)) as u64)
        .saturating_mul(1000)
        .clamp(1_000, 1_000_000);
    let online_cpus = online_cpu_count();

    if is_v2 {
        // CPU：两次采样计算窗口增量
        let sample1 = parse_cpu_sample_v2(&cgroup_path);
        let start = Instant::now();
        thread::sleep(Duration::from_micros(window_us));
        let sample2 = parse_cpu_sample_v2(&cgroup_path);
        let wall_us = start.elapsed().as_micros() as u64;
        match (sample1, sample2) {
            (Some(s1), Some(s2)) => {
                cpu_stats = Some(compute_cpu_stats_v2(&s1, &s2, wall_us, online_cpus));
            }
            _ => {
                errors.push(CollectionError {
                    code: "CGROUP_CPU_FILE_UNREADABLE".into(),
                    message: "Failed to read v2 cpu.stat/cpu.max".into(),
                    retryable: Some(false),
                    detail: None,
                });
            }
        }

        if let Some(mut mem) = read_memory_stats(&cgroup_path) {
            // 如果 cgroup v2 memory.pressure 缺失，回退 /proc/pressure/memory
            if mem.memory_pressure_score == 0.0 && mem.memory_pressure_wait_us == 0 {
                if cgroup_path.join("memory.pressure").exists() {
                    // 已尝试读取但无数据
                } else if let Some((wait, score)) = read_proc_pressure("/proc/pressure/memory") {
                    errors.push(CollectionError {
                        code: "CGROUP_PSI_FALLBACK_USED".into(),
                        message:
                            "cgroup v2 memory.pressure missing, fallback to /proc/pressure/memory"
                                .into(),
                        retryable: Some(false),
                        detail: None,
                    });
                    mem.memory_pressure_wait_us = wait;
                    mem.memory_pressure_score = score;
                }
            }
            memory_stats = Some(mem);
        } else {
            errors.push(CollectionError {
                code: "CGROUP_MEMORY_FILE_UNREADABLE".into(),
                message: "Failed to read v2 memory.current/memory.stat".into(),
                retryable: Some(false),
                detail: None,
            });
        }

        // IO 控制器在很多叶子 cgroup 上不存在，缺失时不记为 error
        io_stats = read_io_stats(&cgroup_path);
    } else {
        // cgroup v1：各控制器为独立层级，路径形如 <root>/<subsystem>/<rel>
        let cpu_subsystem = ["cpu,cpuacct", "cpu"]
            .iter()
            .find(|s| cgroup_root.join(s).is_dir())
            .map(|s| s.to_string());
        let memory_subsystem = "memory";
        let blkio_subsystem = "blkio";

        let cpu_path_v1 = cpu_subsystem
            .as_ref()
            .map(|s| cgroup_root.join(s).join(rel_path));
        let memory_path_v1 = cgroup_root.join(memory_subsystem).join(rel_path);
        let blkio_path_v1 = cgroup_root.join(blkio_subsystem).join(rel_path);

        if let Some(cpu_path) = cpu_path_v1 {
            let sample1 = parse_cpu_sample_v1(&cpu_path);
            let start = Instant::now();
            thread::sleep(Duration::from_micros(window_us));
            let sample2 = parse_cpu_sample_v1(&cpu_path);
            let wall_us = start.elapsed().as_micros() as u64;
            match (sample1, sample2) {
                (Some(s1), Some(s2)) => {
                    cpu_stats = Some(compute_cpu_stats_v1(&s1, &s2, wall_us, online_cpus));
                }
                _ => {
                    errors.push(CollectionError {
                        code: "CGROUP_V1_CPU_FILE_UNREADABLE".into(),
                        message: "Failed to read v1 cpu/cpuacct stats".into(),
                        retryable: Some(false),
                        detail: None,
                    });
                }
            }
        } else {
            errors.push(CollectionError {
                code: "CGROUP_V1_CPU_FILE_UNREADABLE".into(),
                message: "v1 cpu/cpuacct subsystem not found".into(),
                retryable: Some(false),
                detail: None,
            });
        }

        if let Some(mem) = read_memory_stats_v1(&memory_path_v1, &mut errors) {
            memory_stats = Some(mem);
        } else {
            errors.push(CollectionError {
                code: "CGROUP_V1_MEMORY_FILE_UNREADABLE".into(),
                message: "Failed to read v1 memory stats".into(),
                retryable: Some(false),
                detail: None,
            });
        }

        // IO 控制器缺失不记为 error
        io_stats = read_io_stats_v1(&blkio_path_v1);
    }

    build_evidence_from_stats(
        cfg,
        collection_id,
        scope_key,
        scope,
        cpu_stats,
        memory_stats,
        io_stats,
        errors,
    )
}

// Internal helper used once; introducing a builder struct would add churn for a
// single conversion function.
#[allow(clippy::too_many_arguments)]
fn build_evidence_from_stats(
    cfg: &CgroupContentionConfig,
    collection_id: String,
    scope_key: String,
    scope: Scope,
    cpu_stats: Option<CpuContentionStats>,
    memory_stats: Option<MemoryContentionStats>,
    io_stats: Option<IoContentionStats>,
    errors: Vec<CollectionError>,
) -> Result<Evidence, CollectionError> {
    let (contention_score, _primary_type) =
        calculate_contention_score(&cpu_stats, &memory_stats, &io_stats);

    let has_cgroup = cfg.cgroup_id.is_some();
    let attribution = if let Some(ref table) = cfg.nri_table {
        let pod_uid = cfg.pod.as_ref().and_then(|p| p.uid.as_deref());
        let cgroup_id = cfg.cgroup_id.as_deref();
        match table.resolve_attribution(pod_uid, cgroup_id, None) {
            Ok(info) => Attribution {
                status: info.status.to_string(),
                confidence: Some(info.confidence),
                source: Some(match info.source {
                    AttributionSource::Nri => "nri".into(),
                    AttributionSource::PidMap => "pid_map".into(),
                    AttributionSource::Uncertain => "uncertain".into(),
                }),
                mapping_version: Some(info.mapping_version),
            },
            Err(_) => Attribution {
                status: if has_cgroup {
                    "nri_mapped".into()
                } else {
                    "cgroup_fallback".into()
                },
                confidence: Some(if has_cgroup { 0.9 } else { 0.5 }),
                source: if has_cgroup {
                    Some("nri".into())
                } else {
                    Some("cgroup_fs".into())
                },
                mapping_version: None,
            },
        }
    } else {
        Attribution {
            status: if has_cgroup {
                "nri_mapped".into()
            } else {
                "cgroup_fallback".into()
            },
            confidence: Some(if has_cgroup { 0.9 } else { 0.5 }),
            source: if has_cgroup {
                Some("nri".into())
            } else {
                Some("cgroup_fs".into())
            },
            mapping_version: None,
        }
    };

    let mut metric_summary = HashMap::new();
    if let Some(ref cpu) = cpu_stats {
        if !cpu.usage_percent.is_nan() {
            metric_summary.insert("cpu_usage_percent".into(), cpu.usage_percent);
        }
        if !cpu.throttle_rate.is_nan() {
            metric_summary.insert("cpu_throttle_rate".into(), cpu.throttle_rate);
        }
        metric_summary.insert("cpu_nr_throttled".into(), cpu.nr_throttled as f64);
    }
    if let Some(ref mem) = memory_stats {
        metric_summary.insert("memory_usage_percent".into(), mem.usage_percent);
        metric_summary.insert("memory_pressure_score".into(), mem.memory_pressure_score);
    }
    if let Some(ref io) = io_stats {
        metric_summary.insert("io_wait_time_ms".into(), io.io_wait_time_us as f64 / 1000.0);
    }
    // 仅在真正读到 cpu/memory/io 任一统计时才写入 contention_score，
    // 避免 CGROUP_ID_NOT_RESOLVED 早退路径伪造指标。
    if cpu_stats.is_some() || memory_stats.is_some() || io_stats.is_some() {
        metric_summary.insert("contention_score".into(), contention_score);
    }

    let mut events_topology = vec![];
    if let Some(ref cpu) = cpu_stats {
        if cpu.is_high_contention {
            events_topology.push(Event {
                event_type: "cpu_throttle_high".into(),
                event_time_ms: cfg.time_window.start_time_ms,
                severity: Some(8),
                details: Some(json!({
                    "throttle_rate": cpu.throttle_rate,
                    "nr_throttled": cpu.nr_throttled,
                })),
            });
        }
    }
    if let Some(ref mem) = memory_stats {
        if mem.is_high_contention {
            events_topology.push(Event {
                event_type: "memory_pressure_high".into(),
                event_time_ms: cfg.time_window.start_time_ms,
                severity: Some(7),
                details: Some(json!({
                    "usage_percent": mem.usage_percent,
                    "pressure_score": mem.memory_pressure_score,
                })),
            });
        }
    }

    let has_id_error = errors.iter().any(|e| e.code == "CGROUP_ID_NOT_RESOLVED");
    let collection_status = if errors.is_empty() {
        "success"
    } else if cpu_stats.is_some() || memory_stats.is_some() || io_stats.is_some() || has_id_error {
        "partial"
    } else {
        "failed"
    };

    let collection = CollectionMeta {
        collection_id: collection_id.clone(),
        collection_status: collection_status.into(),
        probe_id: "cgroup_contention".into(),
        errors,
    };

    let evidence_id = make_evidence_id(
        &cfg.task_id,
        "cgroup_contention",
        &collection_id,
        &scope_key,
    );

    let collected_metrics: Vec<String> = metric_summary.keys().cloned().collect();
    let collected_events: Vec<String> = events_topology
        .iter()
        .map(|e| e.event_type.clone())
        .collect();

    let selection = Selection {
        requested_metrics: cfg.requested_metrics.clone(),
        collected_metrics,
        requested_events: cfg.requested_events.clone(),
        collected_events,
    };

    Ok(Evidence {
        schema_version: "evidence.v0.2".into(),
        task_id: cfg.task_id.clone(),
        evidence_id,
        evidence_type: "cgroup_contention".into(),
        collection,
        time_window: cfg.time_window.clone(),
        scope,
        selection: Some(selection),
        metric_summary,
        events_topology,
        top_calls: None,
        attribution,
    })
}

/// 运行 cgroup 资源争抢采集
/// 资源争抢采集入口（委托同步核心，便于后续统一 spawn_blocking 包装）
pub async fn run_cgroup_contention_collect_poc(
    cfg: &CgroupContentionConfig,
) -> Result<Evidence, CollectionError> {
    collect_from_base_path(cfg, Path::new(&cfg.cgroup_root))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_contention_score_calculation() {
        let cpu = Some(CpuContentionStats {
            cpu_usage_us: 900000,
            cpu_limit_us: 1000000,
            nr_throttled: 100,
            throttled_time_ns: 1000000000,
            usage_percent: 90.0,
            throttle_rate: 20.0,
            is_high_contention: true,
        });

        let memory = Some(MemoryContentionStats {
            memory_usage_bytes: 950_000_000,
            memory_limit_bytes: 1_000_000_000,
            usage_percent: 95.0,
            memory_pressure_wait_us: 50000,
            memory_pressure_score: 60.0,
            pgpgin: 5000,
            pgpgout: 2000,
            is_high_contention: true,
        });

        let io = None;

        let (score, primary_type) = calculate_contention_score(&cpu, &memory, &io);
        assert!(score > 0.0 && score <= 100.0);
        assert!(primary_type == "cpu" || primary_type == "memory");
    }

    #[test]
    fn test_read_memory_pressure_parsing() {
        let test_content = "some avg10=5.23 avg60=2.10 avg300=1.00 total=123456\nfull avg10=3.00 avg60=1.50 avg300=0.50 total=78901";
        let temp_dir = std::env::temp_dir();
        let test_file = temp_dir.join("test_pressure");
        std::fs::write(&test_file, test_content).unwrap();

        let result = read_memory_pressure(&test_file);
        assert!(result.is_some());

        let (wait, score) = result.unwrap();
        assert_eq!(wait, 123456 + 78901);
        assert_eq!(score, 5.23);

        let _ = std::fs::remove_file(&test_file);
    }

    #[test]
    fn test_cpu_usage_window_delta() {
        let online = 4.0;
        let s1 = CpuStatSample {
            usage_us: 3_600_000_000,
            nr_periods: 1000,
            nr_throttled: 0,
            throttled_time_ns: 0,
            limit_us: u64::MAX,
            period_us: 100_000,
        };
        let s2 = CpuStatSample {
            usage_us: 3_600_000_000 + 10_000,
            nr_periods: 1100,
            nr_throttled: 0,
            throttled_time_ns: 0,
            limit_us: u64::MAX,
            period_us: 100_000,
        };
        let wall_us = 1_000_000;

        let cpu = compute_cpu_stats_v2(&s1, &s2, wall_us, online);
        assert!(cpu.usage_percent < 1.0);
        assert!(!cpu.is_high_contention);
        assert!(cpu.throttle_rate.abs() < 1e-9);
    }

    #[test]
    fn test_read_io_stats_no_wait() {
        let tmp = tempfile::tempdir().unwrap();
        let cgroup_dir = tmp.path().join("test-io");
        fs::create_dir_all(&cgroup_dir).unwrap();
        fs::write(
            cgroup_dir.join("io.stat"),
            "8:0 rbytes=1024 wbytes=2048 rios=10 wios=20",
        )
        .unwrap();
        assert!(read_io_stats(&cgroup_dir).is_none());
    }

    #[test]
    fn test_collect_from_base_path_v2() {
        let tmp = tempfile::tempdir().unwrap();
        let cgroup_root = tmp.path();
        let cgroup_dir = cgroup_root.join("test-v2");
        fs::create_dir_all(&cgroup_dir).unwrap();

        fs::write(
            cgroup_dir.join("cpu.stat"),
            "usage_usec 3600000000\nnr_periods 1000\nnr_throttled 5\nthrottled_usec 100000",
        )
        .unwrap();
        fs::write(cgroup_dir.join("cpu.max"), "950000 1000000").unwrap();

        fs::write(cgroup_dir.join("memory.current"), "900000000").unwrap();
        fs::write(cgroup_dir.join("memory.max"), "1000000000").unwrap();
        fs::write(cgroup_dir.join("memory.stat"), "pgpgin 1000\npgpgout 500").unwrap();
        fs::write(
            cgroup_dir.join("memory.pressure"),
            "some avg10=15.00 avg60=0.00 avg300=0.00 total=10000\nfull avg10=10.00 avg60=0.00 avg300=0.00 total=5000",
        )
        .unwrap();

        fs::write(
            cgroup_dir.join("io.stat"),
            "8:0 rbytes=0 wbytes=0 rios=0 wios=0",
        )
        .unwrap();

        let cfg = CgroupContentionConfig {
            task_id: "test-task".to_string(),
            time_window: TimeWindow {
                start_time_ms: 1000,
                end_time_ms: 1010,
                collection_interval_ms: None,
            },
            pod: Some(PodInfo {
                uid: Some("test-pod".to_string()),
                name: Some("test-pod-name".to_string()),
                namespace: Some("default".to_string()),
            }),
            container_id: Some("ctr-001".to_string()),
            cgroup_id: Some("test-v2".to_string()),
            requested_metrics: vec![],
            requested_events: vec![],
            nri_table: None,
            cgroup_root: "/sys/fs/cgroup".to_string(),
        };

        let evidence = collect_from_base_path(&cfg, cgroup_root).unwrap();
        assert_eq!(evidence.evidence_type, "cgroup_contention");
        assert!(!evidence.metric_summary.contains_key("cpu_usage_percent"));
        assert!(!evidence.metric_summary.contains_key("cpu_throttle_rate"));
        assert!(evidence.metric_summary.contains_key("memory_usage_percent"));
        assert!(evidence
            .metric_summary
            .contains_key("memory_pressure_score"));
        assert!(!evidence.metric_summary.contains_key("io_wait_time_ms"));
        assert_eq!(evidence.collection.collection_status, "success");
        assert!(!evidence
            .events_topology
            .iter()
            .any(|e| e.event_type == "cpu_throttle_high"));
    }

    #[test]
    fn test_collect_from_base_path_v1() {
        let tmp = tempfile::tempdir().unwrap();
        let cgroup_root = tmp.path();

        let rel = "pod-test/ctr-001";
        let cpu_dir = cgroup_root.join("cpu,cpuacct").join(rel);
        let mem_dir = cgroup_root.join("memory").join(rel);
        let blk_dir = cgroup_root.join("blkio").join(rel);
        fs::create_dir_all(&cpu_dir).unwrap();
        fs::create_dir_all(&mem_dir).unwrap();
        fs::create_dir_all(&blk_dir).unwrap();

        fs::write(cpu_dir.join("cpuacct.usage"), "950000000000").unwrap();
        fs::write(cpu_dir.join("cpu.cfs_quota_us"), "950000").unwrap();
        fs::write(cpu_dir.join("cpu.cfs_period_us"), "1000000").unwrap();
        fs::write(
            cpu_dir.join("cpu.stat"),
            "nr_periods 1000\nnr_throttled 5\nthrottled_time 500000000",
        )
        .unwrap();

        fs::write(mem_dir.join("memory.usage_in_bytes"), "900000000").unwrap();
        fs::write(mem_dir.join("memory.limit_in_bytes"), "1000000000").unwrap();
        fs::write(mem_dir.join("memory.stat"), "pgpgin 1000\npgpgout 500").unwrap();
        fs::write(
            mem_dir.join("memory.pressure"),
            "some avg10=15.00 avg60=0.00 avg300=0.00 total=10000\nfull avg10=10.00 avg60=0.00 avg300=0.00 total=5000",
        )
        .unwrap();

        fs::write(blk_dir.join("blkio.io_wait_time"), "8:0 500000").unwrap();
        fs::write(blk_dir.join("blkio.weight"), "200").unwrap();

        let cfg = CgroupContentionConfig {
            task_id: "test-task".to_string(),
            time_window: TimeWindow {
                start_time_ms: 1000,
                end_time_ms: 1010,
                collection_interval_ms: None,
            },
            pod: Some(PodInfo {
                uid: Some("test-pod".to_string()),
                name: Some("test-pod-name".to_string()),
                namespace: Some("default".to_string()),
            }),
            container_id: Some("ctr-001".to_string()),
            cgroup_id: Some(rel.to_string()),
            requested_metrics: vec![],
            requested_events: vec![],
            nri_table: None,
            cgroup_root: "/sys/fs/cgroup".to_string(),
        };

        let evidence = collect_from_base_path(&cfg, cgroup_root).unwrap();
        assert_eq!(evidence.evidence_type, "cgroup_contention");
        assert!(!evidence.metric_summary.contains_key("cpu_usage_percent"));
        assert!(evidence.metric_summary.contains_key("memory_usage_percent"));
        assert!(evidence.metric_summary.contains_key("io_wait_time_ms"));
        assert!((evidence.metric_summary.get("io_wait_time_ms").unwrap() - 0.5).abs() < 0.1);
        assert_eq!(evidence.collection.collection_status, "success");
    }

    #[test]
    fn test_collect_from_base_path_missing_id() {
        let tmp = tempfile::tempdir().unwrap();
        let cgroup_root = tmp.path();

        let cfg = CgroupContentionConfig {
            task_id: "test-task".to_string(),
            time_window: TimeWindow {
                start_time_ms: 1000,
                end_time_ms: 5000,
                collection_interval_ms: None,
            },
            pod: Some(PodInfo {
                uid: Some("test-pod".to_string()),
                name: Some("test-pod-name".to_string()),
                namespace: Some("default".to_string()),
            }),
            container_id: None,
            cgroup_id: None,
            requested_metrics: vec![],
            requested_events: vec![],
            nri_table: None,
            cgroup_root: "/sys/fs/cgroup".to_string(),
        };

        let evidence = collect_from_base_path(&cfg, cgroup_root).unwrap();
        assert_eq!(evidence.evidence_type, "cgroup_contention");
        // 无 cgroup_id 且未读到实际 cpu/memory/io 时，不应伪造 contention_score。
        assert!(!evidence.metric_summary.contains_key("contention_score"));
        assert_eq!(evidence.collection.collection_status, "partial");
        assert!(evidence
            .collection
            .errors
            .iter()
            .any(|e| e.code == "CGROUP_ID_NOT_RESOLVED"));
    }

    #[test]
    fn test_cgroup_id_invalid() {
        let tmp = tempfile::tempdir().unwrap();
        let cgroup_root = tmp.path();

        let cfg = CgroupContentionConfig {
            task_id: "test-task".to_string(),
            time_window: TimeWindow {
                start_time_ms: 1000,
                end_time_ms: 5000,
                collection_interval_ms: None,
            },
            pod: None,
            container_id: None,
            cgroup_id: Some("../etc/passwd".to_string()),
            requested_metrics: vec![],
            requested_events: vec![],
            nri_table: None,
            cgroup_root: "/sys/fs/cgroup".to_string(),
        };

        let evidence = collect_from_base_path(&cfg, cgroup_root).unwrap();
        assert_eq!(evidence.collection.collection_status, "failed");
        assert!(evidence
            .collection
            .errors
            .iter()
            .any(|e| e.code == "CGROUP_ID_INVALID"));
    }

    #[test]
    fn test_cgroup_id_absolute_path_allowed() {
        // NRI 表的 cgroups_path 惯例为绝对路径，如 /kubepods/burstable/podX/ctrY
        let tmp = tempfile::tempdir().unwrap();
        let cgroup_root = tmp.path();
        let rel = "kubepods/burstable/podX/ctrY";
        let cgroup_dir = cgroup_root.join(rel);
        fs::create_dir_all(&cgroup_dir).unwrap();

        fs::write(
            cgroup_dir.join("cpu.stat"),
            "usage_usec 3600000000\nnr_periods 1000\nnr_throttled 5\nthrottled_usec 100000",
        )
        .unwrap();
        fs::write(cgroup_dir.join("cpu.max"), "max 100000").unwrap();
        fs::write(cgroup_dir.join("memory.current"), "900000000").unwrap();
        fs::write(cgroup_dir.join("memory.max"), "1000000000").unwrap();
        fs::write(cgroup_dir.join("memory.stat"), "pgpgin 1000\npgpgout 500").unwrap();
        fs::write(
            cgroup_dir.join("memory.pressure"),
            "some avg10=15.00 avg60=0.00 avg300=0.00 total=10000\nfull avg10=10.00 avg60=0.00 avg300=0.00 total=5000",
        )
        .unwrap();
        fs::write(
            cgroup_dir.join("io.stat"),
            "8:0 rbytes=0 wbytes=0 rios=0 wios=0",
        )
        .unwrap();

        let cfg = CgroupContentionConfig {
            task_id: "test-task".to_string(),
            time_window: TimeWindow {
                start_time_ms: 1000,
                end_time_ms: 1010,
                collection_interval_ms: None,
            },
            pod: Some(PodInfo {
                uid: Some("test-pod".to_string()),
                name: Some("test-pod-name".to_string()),
                namespace: Some("default".to_string()),
            }),
            container_id: Some("ctr-001".to_string()),
            cgroup_id: Some("/kubepods/burstable/podX/ctrY".to_string()),
            requested_metrics: vec![],
            requested_events: vec![],
            nri_table: None,
            cgroup_root: "/sys/fs/cgroup".to_string(),
        };

        let evidence = collect_from_base_path(&cfg, cgroup_root).unwrap();
        assert_eq!(evidence.evidence_type, "cgroup_contention");
        assert!(!evidence
            .collection
            .errors
            .iter()
            .any(|e| e.code == "CGROUP_ID_INVALID"));
        assert!(
            evidence.collection.collection_status == "success"
                || evidence.metric_summary.contains_key("memory_usage_bytes"),
            "collection should succeed or memory metric should be present, got status={:?}, metrics={:?}",
            evidence.collection.collection_status,
            evidence.metric_summary.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn test_subcore_quota_normalization_v2() {
        // quota=50000/period=100000 → 0.5 核；窗口内满载半核 → usage_percent≈100
        let s1 = CpuStatSample {
            usage_us: 0,
            nr_periods: 0,
            nr_throttled: 0,
            throttled_time_ns: 0,
            limit_us: 50_000,
            period_us: 100_000,
        };
        let s2 = CpuStatSample {
            usage_us: 500_000, // 500 ms * 1000 us? 直接用 500_000 us 表示半核 1s
            nr_periods: 10,
            nr_throttled: 0,
            throttled_time_ns: 0,
            limit_us: 50_000,
            period_us: 100_000,
        };
        let wall_us = 1_000_000;

        let cpu = compute_cpu_stats_v2(&s1, &s2, wall_us, 4.0);
        assert!(
            (cpu.usage_percent - 100.0).abs() < 1.0,
            "usage_percent should be ~100 for half-core quota, got {}",
            cpu.usage_percent
        );
    }

    #[test]
    fn test_sub_core_quota_normalization_v1() {
        // v1: quota=50000/period=100000 → 0.5 核；usage_percent 不应被钳到 1 核
        let s1 = CpuStatSampleV1 {
            usage_ns: 0,
            nr_periods: 0,
            nr_throttled: 0,
            throttled_time_ns: 0,
            quota: 50_000,
            period_us: 100_000,
        };
        let s2 = CpuStatSampleV1 {
            usage_ns: 500_000_000, // 500 ms
            nr_periods: 10,
            nr_throttled: 0,
            throttled_time_ns: 0,
            quota: 50_000,
            period_us: 100_000,
        };
        let wall_us = 1_000_000;

        let cpu = compute_cpu_stats_v1(&s1, &s2, wall_us, 4.0);
        assert!(
            (cpu.usage_percent - 100.0).abs() < 1.0,
            "usage_percent should be ~100 for half-core quota, got {}",
            cpu.usage_percent
        );
    }

    #[test]
    fn test_collect_from_base_path_v1_cpu_only() {
        // v1 某些挂载把 cpu 与 cpuacct 分开：仅 cpu 目录存在
        let tmp = tempfile::tempdir().unwrap();
        let cgroup_root = tmp.path();

        let rel = "pod-test/ctr-001";
        let cpu_dir = cgroup_root.join("cpu").join(rel);
        let mem_dir = cgroup_root.join("memory").join(rel);
        let blk_dir = cgroup_root.join("blkio").join(rel);
        fs::create_dir_all(&cpu_dir).unwrap();
        fs::create_dir_all(&mem_dir).unwrap();
        fs::create_dir_all(&blk_dir).unwrap();

        fs::write(cpu_dir.join("cpuacct.usage"), "950000000000").unwrap();
        fs::write(cpu_dir.join("cpu.cfs_quota_us"), "950000").unwrap();
        fs::write(cpu_dir.join("cpu.cfs_period_us"), "1000000").unwrap();
        fs::write(
            cpu_dir.join("cpu.stat"),
            "nr_periods 1000\nnr_throttled 5\nthrottled_time 500000000",
        )
        .unwrap();

        fs::write(mem_dir.join("memory.usage_in_bytes"), "900000000").unwrap();
        fs::write(mem_dir.join("memory.limit_in_bytes"), "1000000000").unwrap();
        fs::write(mem_dir.join("memory.stat"), "pgpgin 1000\npgpgout 500").unwrap();
        fs::write(
            mem_dir.join("memory.pressure"),
            "some avg10=15.00 avg60=0.00 avg300=0.00 total=10000\nfull avg10=10.00 avg60=0.00 avg300=0.00 total=5000",
        )
        .unwrap();

        fs::write(blk_dir.join("blkio.io_wait_time"), "8:0 500000").unwrap();
        fs::write(blk_dir.join("blkio.weight"), "200").unwrap();

        let cfg = CgroupContentionConfig {
            task_id: "test-task".to_string(),
            time_window: TimeWindow {
                start_time_ms: 1000,
                end_time_ms: 1010,
                collection_interval_ms: None,
            },
            pod: Some(PodInfo {
                uid: Some("test-pod".to_string()),
                name: Some("test-pod-name".to_string()),
                namespace: Some("default".to_string()),
            }),
            container_id: Some("ctr-001".to_string()),
            cgroup_id: Some(rel.to_string()),
            requested_metrics: vec![],
            requested_events: vec![],
            nri_table: None,
            cgroup_root: "/sys/fs/cgroup".to_string(),
        };

        let evidence = collect_from_base_path(&cfg, cgroup_root).unwrap();
        assert_eq!(evidence.evidence_type, "cgroup_contention");
        assert!(evidence.metric_summary.contains_key("memory_usage_percent"));
        assert!(evidence.metric_summary.contains_key("io_wait_time_ms"));
    }

    #[test]
    fn test_root_memory_stat_does_not_double_count_shmem() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("memory.max"), "1000").unwrap();
        fs::write(
            tmp.path().join("memory.stat"),
            "anon 100\nfile 200\nshmem 300\nslab 400\nsock 50\n",
        )
        .unwrap();

        let stats = read_memory_stats(tmp.path()).unwrap();
        assert_eq!(stats.memory_usage_bytes, 300);
        assert!((stats.usage_percent - 30.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_cgroup_contention_no_id_no_fake_contention_score() {
        // 没有 cgroup_id 且无法解析时，metric_summary 不应出现伪造的 contention_score。
        let cfg = CgroupContentionConfig {
            task_id: "test-task".to_string(),
            time_window: TimeWindow {
                start_time_ms: 1000,
                end_time_ms: 1010,
                collection_interval_ms: None,
            },
            pod: None,
            container_id: None,
            cgroup_id: None,
            requested_metrics: vec![],
            requested_events: vec![],
            nri_table: None,
            cgroup_root: "/sys/fs/cgroup".to_string(),
        };

        let evidence = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(run_cgroup_contention_collect_poc(&cfg))
            .unwrap();
        assert!(
            !evidence.metric_summary.contains_key("contention_score"),
            "CGROUP_ID_NOT_RESOLVED 时不应伪造 contention_score"
        );
    }
}
