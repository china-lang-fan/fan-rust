//! 凡语言后端中立的 MIR 基础模型。
//!
//! 当前提供显式基本块、虚拟值、逻辑绑定引用、结构验证器，以及直线语句、
//! 短路表达式与字符串插值、If/Switch/循环与受限内置容器 ForEach CFG、多值 Return、受限多目标声明/赋值与 Tuple 解构、基本 TypeTest/TypeCast、局部与 Index 读改写、含字面量 Spread 的数组/字典与下标、受限根函数直接调用和显式 native 别名的 HIR→MIR 降级；生产代码没有执行器、
//! 字节码发射、完整控制流降级、SSA 重建、优化、持久化或运行时 ABI。

pub mod lower;
pub mod model;
pub mod validate;

pub use lower::{lower_straight_line_function, MirLowerError, MirLowerResult};
pub use model::{
    MirBlock, MirBlockId, MirCallArg, MirConstant, MirDictEntry, MirFunction, MirFunctionId,
    MirInstruction, MirInstructionKind, MirIterRole, MirModule, MirParam, MirPhiArg,
    MirPrimitiveType, MirTerminator, MirValueId,
};
pub use validate::{validate_module, MirValidationError, MirValidationResult};

// 便于调用方构造参数绑定和解释引用，而不必额外直接依赖 fan-hir。
pub use fan_hir::{AnalysisModuleId, BindingId, DeclarationId, HirVisibility, ReferenceId};
