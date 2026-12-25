//! 模型复合字面量的共享字节码降级辅助。
//!
//! AST 直降与 HIR 后端都先保存模型值，再按书写顺序求值字段；临时名只在
//! 本次构造的子作用域中可见，不会进入模块根 `top_slots`。

use crate::compiler::scope::ScopeTracker;

const MODEL_SLOT: &str = "$composite_model";

pub(crate) fn allocate_model(scope: &mut ScopeTracker) -> u16 {
    scope.declare(MODEL_SLOT)
}
