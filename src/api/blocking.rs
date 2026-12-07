//! 阻塞采集辅助模块
//!
//! 将同步采集逻辑通过 tokio::task::spawn_blocking 放到阻塞线程池执行，
//! 避免在 async handler 中直接执行阻塞式子进程 / 文件 IO。

use crate::api::condition::TriggerError;

/// 在 spawn_blocking 中执行同步采集函数，将结果返回到 async 上下文。
///
/// 调用方闭包的返回类型为 `Result<T, TriggerError>`，内部可以通过 `?` 使用已有的
/// `From<PodflowError> for TriggerError` / `From<CollectionError> for TriggerError` 转换。
pub async fn spawn_blocking_collect<T, F>(f: F) -> Result<T, TriggerError>
where
    F: FnOnce() -> Result<T, TriggerError> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| TriggerError::CollectionFailed("blocking task failed".into()))?
}
