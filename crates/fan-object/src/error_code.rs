//! 稳定错误码契约（单一事实源）。
//!
//! 错误码是**宿主契约**而非面向人的文案：它用于凡语程序化分支、测试断言与跨引擎
//! 对齐，因此一律采用英文大写、下划线分隔，并集中登记在此处。中文只保留在错误对象的
//! `message` 里。Rust 各引擎与 Go 端 `internal/object` 的同名常量 MUST 逐字一致。
//!
//! 约定：
//! - 错误码一经发布只追加、不重排、不改写既有取值（与字节码操作码同策略）。
//! - 错误码挂在一等错误值 `ErrorValue.code` 上，凡语经 `.错误码`/`.码` 读取；空串表示无码。
//! - 能否被 `稍后/恢复` 接管由宿主错误上的「可恢复」标记单独决定，与是否带码正交。

/// 向已关闭的管道发送数据。可恢复。
pub const CHANNEL_CLOSED: &str = "CHANNEL_CLOSED";

/// 对同一管道重复关闭。可恢复。
pub const CHANNEL_DOUBLE_CLOSE: &str = "CHANNEL_DOUBLE_CLOSE";

/// 无就绪协程但仍有协程等待，调度器判定的死锁。可恢复。
pub const DEADLOCK: &str = "DEADLOCK";

/// 当前执行引擎不支持该特性（如 tree/Go 宿主遇到协程）。可恢复，测试运行器据此跳过。
pub const ENGINE_UNSUPPORTED: &str = "ENGINE_UNSUPPORTED";

/// 内建参数个数或取值非法。本期仅登记常量，默认仍按致命错误处理。
pub const INVALID_ARGUMENT: &str = "INVALID_ARGUMENT";

/// 内建参数类型不符。本期仅登记常量，默认仍按致命错误处理。
pub const TYPE_MISMATCH: &str = "TYPE_MISMATCH";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 错误码取值稳定且唯一() {
        let codes = [
            CHANNEL_CLOSED,
            CHANNEL_DOUBLE_CLOSE,
            DEADLOCK,
            ENGINE_UNSUPPORTED,
            INVALID_ARGUMENT,
            TYPE_MISMATCH,
        ];
        let mut sorted = codes.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), codes.len(), "错误码不得重复");
        // 锁定取值，防止无意改名破坏公开契约。
        assert_eq!(CHANNEL_CLOSED, "CHANNEL_CLOSED");
        assert_eq!(CHANNEL_DOUBLE_CLOSE, "CHANNEL_DOUBLE_CLOSE");
        assert_eq!(DEADLOCK, "DEADLOCK");
        assert_eq!(ENGINE_UNSUPPORTED, "ENGINE_UNSUPPORTED");
        assert_eq!(INVALID_ARGUMENT, "INVALID_ARGUMENT");
        assert_eq!(TYPE_MISMATCH, "TYPE_MISMATCH");
    }
}
