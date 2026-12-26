//! 凡语言后端中立的 MIR 基础模型。
//!
//! 当前提供显式基本块、虚拟值、逻辑绑定引用、结构验证器，以及直线语句和
//! 短路表达式与 If/ElseIf/Else 的 HIR→MIR 降级；没有执行器、字节码发射、完整控制流降级、
//! SSA 重建、优化、持久化或运行时 ABI。

pub mod lower;
pub mod model;
pub mod validate;

pub use lower::{lower_straight_line_function, MirLowerError, MirLowerResult};
pub use model::{
    MirBlock, MirBlockId, MirConstant, MirFunction, MirFunctionId, MirInstruction,
    MirInstructionKind, MirModule, MirParam, MirPhiArg, MirTerminator, MirValueId,
};
pub use validate::{validate_module, MirValidationError, MirValidationResult};

// 便于调用方构造参数绑定和解释引用，而不必额外直接依赖 fan-hir。
pub use fan_hir::{AnalysisModuleId, BindingId, DeclarationId, HirVisibility, ReferenceId};
