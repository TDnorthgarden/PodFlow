//! 环境变量读取工具
//!
//! 提供向后兼容的 env var 读取 helper：优先读取 PODFLOW_ 新名，
//! 未设置时回退到 NUTS_ 旧名，并在回退命中时仅对同一个旧 key 打印一次 deprecation warning。

use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

/// 全局已 warning 的旧 key 集合，保证每个 key 只 warning 一次。
static WARNED_KEYS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

fn warned_keys() -> &'static Mutex<HashSet<String>> {
    WARNED_KEYS.get_or_init(|| Mutex::new(HashSet::new()))
}

/// 内部 helper：将 `key` 标记为已 warning，首次返回 true。
fn mark_warned(key: &str, warned: &mut HashSet<String>) -> bool {
    warned.insert(key.to_string())
}

/// 读取环境变量，优先 `new_key`，未设置时回退到 `legacy_key`。
///
/// 回退命中时会通过 `tracing::warn!` 提示该旧 key 已弃用；
/// 同一个 `legacy_key` 在当前进程生命周期内只会 warning 一次。
pub fn var_legacy(new_key: &str, legacy_key: &str) -> Option<String> {
    if let Ok(value) = std::env::var(new_key) {
        return Some(value);
    }

    std::env::var(legacy_key).ok().inspect(|_value| {
        if let Ok(mut warned) = warned_keys().lock() {
            if mark_warned(legacy_key, &mut warned) {
                tracing::warn!(
                    legacy_key = legacy_key,
                    "Using deprecated environment variable {}, please migrate to {}",
                    legacy_key,
                    new_key
                );
            }
        }
    })
}

/// 与 [`var_legacy`] 相同，但当新旧 key 都未设置时返回 [`std::env::VarError::NotPresent`]。
pub fn var_legacy_required(new_key: &str, legacy_key: &str) -> Result<String, std::env::VarError> {
    std::env::var(new_key).or_else(|_| {
        std::env::var(legacy_key).inspect(|_value| {
            if let Ok(mut warned) = warned_keys().lock() {
                if mark_warned(legacy_key, &mut warned) {
                    tracing::warn!(
                        legacy_key = legacy_key,
                        "Using deprecated environment variable {}, please migrate to {}",
                        legacy_key,
                        new_key
                    );
                }
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    /// 生成测试中唯一的 key 名，避免并行测试互相干扰。
    fn unique_keys(prefix: &str) -> (String, String) {
        let suffix = uuid::Uuid::new_v4().to_string().replace('-', "");
        (
            format!("PODFLOW_{}_{}", prefix, suffix),
            format!("NUTS_{}_{}", prefix, suffix),
        )
    }

    unsafe fn set_env(key: &str, value: &str) {
        env::set_var(key, value);
    }

    unsafe fn remove_env(key: &str) {
        env::remove_var(key);
    }

    #[test]
    fn new_key_takes_precedence() {
        let (new_key, legacy_key) = unique_keys("NEW_KEY");
        unsafe {
            set_env(&new_key, "new_value");
            set_env(&legacy_key, "legacy_value");
        }
        let result = var_legacy(&new_key, &legacy_key);
        unsafe {
            remove_env(&new_key);
            remove_env(&legacy_key);
        }
        assert_eq!(result, Some("new_value".to_string()));
    }

    #[test]
    fn fallback_to_legacy_key() {
        let (new_key, legacy_key) = unique_keys("FB_KEY");
        unsafe {
            // 确保新 key 不存在
            remove_env(&new_key);
            set_env(&legacy_key, "legacy_value");
        }
        let result = var_legacy(&new_key, &legacy_key);
        unsafe {
            remove_env(&legacy_key);
        }
        assert_eq!(result, Some("legacy_value".to_string()));
    }

    #[test]
    fn missing_keys_return_none() {
        let (new_key, legacy_key) = unique_keys("MISSING");
        unsafe {
            remove_env(&new_key);
            remove_env(&legacy_key);
        }
        let result = var_legacy(&new_key, &legacy_key);
        assert!(result.is_none());
    }

    #[test]
    fn required_returns_error_when_missing() {
        let (new_key, legacy_key) = unique_keys("REQUIRED_MISSING");
        unsafe {
            remove_env(&new_key);
            remove_env(&legacy_key);
        }
        let result = var_legacy_required(&new_key, &legacy_key);
        assert!(result.is_err());
    }

    #[test]
    fn required_returns_value_from_new_key() {
        let (new_key, legacy_key) = unique_keys("REQUIRED_NEW");
        unsafe {
            set_env(&new_key, "new_value");
            remove_env(&legacy_key);
        }
        let result = var_legacy_required(&new_key, &legacy_key);
        unsafe {
            remove_env(&new_key);
        }
        assert_eq!(result.unwrap(), "new_value");
    }

    #[test]
    fn mark_warned_deduplicates() {
        let mut warned = HashSet::new();
        assert!(mark_warned("NUTS_X", &mut warned));
        assert!(!mark_warned("NUTS_X", &mut warned));
        assert!(mark_warned("NUTS_Y", &mut warned));
        assert_eq!(warned.len(), 2);
    }
}
