//! 凡语言后端中立的最小 MIR。
//!
//! 当前只提供显式基本块、虚拟值、逻辑绑定引用和结构验证器；没有 HIR→MIR
//! 降级、执行器、字节码发射、SSA、优化、持久化或运行时 ABI。

pub mod lower;
pub mod model;
pub mod validate;

pub use lower::{lower_straight_line_function, MirLowerError, MirLowerResult};
pub use model::{
    MirBlock, MirBlockId, MirConstant, MirFunction, MirFunctionId, MirInstruction,
    MirInstructionKind, MirModule, MirParam, MirTerminator, MirValueId,
};
pub use validate::{validate_module, MirValidationError, MirValidationResult};

// 便于调用方构造参数绑定和解释引用，而不必额外直接依赖 fan-hir。
pub use fan_hir::{AnalysisModuleId, BindingId, DeclarationId, HirVisibility, ReferenceId};
