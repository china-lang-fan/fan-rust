//! AST → HIR 降级错误。
//!
//! H1 采用 fail-fast：降级器遇到首个未支持构造即返回错误，不产出部分 HIR。
//! 这与「VM 暂不支持的特性要显式回退或报错，不静默分歧」的工程铁律一致，
//! 也让后续扩面（H2/H3）时每个新节点都是一次显式决策。

use fan_ast::Position;

/// 降级过程中可能产生的错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LowerError {
    /// 命中 H1 切片未覆盖、或属 EVOLVING（演进中）的 AST 构造。
    UnsupportedConstruct {
        /// 该构造在源码中的起始位置。
        pos: Position,
        /// 节点或构造名（如 `Stmt::Spawn`、`Expr::Member`）。
        what: String,
        /// 一句话原因，含是否属演进中特性的说明。
        reason: String,
    },
}

impl LowerError {
    /// 构造一个「未支持构造」错误。
    pub fn unsupported(pos: Position, what: impl Into<String>, reason: impl Into<String>) -> Self {
        LowerError::UnsupportedConstruct {
            pos,
            what: what.into(),
            reason: reason.into(),
        }
    }
}

impl std::fmt::Display for LowerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LowerError::UnsupportedConstruct { pos, what, reason } => {
                write!(f, "HIR 降级暂不支持 {what}（位置 {pos}）：{reason}")
            }
        }
    }
}

impl std::error::Error for LowerError {}
