//! 后端中立的高级中间表示（HIR）节点定义。
//!
//! 设计原则（见变更 `add-fan-hir-crate` design）：
//!
//! - **表面结构化、非 SSA**：贴近源码语义（函数 / 语句 / 表达式树），SSA、
//!   寄存器分配与栈布局交给各后端的低层 IR（字节码 / 未来 Cranelift CLIF）。
//! - **后端中立**：不引用任何运行时注册表，函数调用统一表示为 [`HirExpr::Call`]，
//!   不区分 core 原生与用户函数。
//! - **携带源码位置**：所有节点保留 [`fan_ast::Position`]，为诊断与 LSP 留痕。
//! - H1 仅覆盖最小 FROZEN 切片：顶层函数、整数字面量、普通调用、返回/表达式语句。

use fan_ast::Position;

/// 一个 HIR 程序（对应一个源文件降级后的结果）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HirProgram {
    /// 模块入口（顶层）语句序列，对应字节码的 entry 块。
    pub entry: Vec<HirStmt>,
    /// 顶层函数集合。
    pub functions: Vec<HirFunction>,
}

/// 一个函数定义。
#[derive(Debug, Clone, PartialEq)]
pub struct HirFunction {
    /// 函数名（具名函数非空）。
    pub name: String,
    /// 形参列表。
    pub params: Vec<HirParam>,
    /// 函数体语句序列。
    pub body: Vec<HirStmt>,
    /// 声明的返回类型名；未标注或无返回值为空向量/空串成员。
    pub return_types: Vec<String>,
    /// 函数在源码中的起始位置。
    pub pos: Position,
}

/// 函数形参。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HirParam {
    /// 形参名。
    pub name: String,
    /// 类型名；未标注（动态类型 `任意`）为空串。
    pub type_name: String,
    /// 是否为可变参数。
    pub variadic: bool,
}

/// HIR 语句。
#[derive(Debug, Clone, PartialEq)]
pub enum HirStmt {
    /// `返回 ...`，支持多返回值。
    Return(Vec<HirExpr>, Position),
    /// 单独的表达式语句。
    Expr(HirExpr),
    /// 显式局部声明 `变量 名 = 值`（HIR 不预判绑定层级，槽位由后端分配）。
    Let {
        /// 被声明的名字。
        name: String,
        /// 初值表达式。
        value: HirExpr,
        /// 声明位置。
        pos: Position,
    },
    /// 对已声明名字的赋值 `名 = 值`。
    Assign {
        /// 被赋值的名字。
        name: String,
        /// 值表达式。
        value: HirExpr,
        /// 赋值位置。
        pos: Position,
    },
}

/// HIR 表达式。
#[derive(Debug, Clone, PartialEq)]
pub enum HirExpr {
    /// 整数字面量。
    Int(i64, Position),
    /// 标识符引用（局部/参数/全局名；HIR 只存名字，绑定层级由后端解析）。
    Ident {
        /// 名字。
        name: String,
        /// 引用位置。
        pos: Position,
    },
    /// 普通函数调用 `名字(参数...)`。
    ///
    /// 不标记 callee 是否为原生函数——该判定属于后续名字解析阶段，
    /// HIR 保持后端中立。
    Call {
        /// 被调用函数名（H2-1 仅接受标识符 callee）。
        name: String,
        /// 实参表达式。
        args: Vec<HirExpr>,
        /// 调用起始位置。
        pos: Position,
    },
}

impl HirExpr {
    /// 节点起始位置。
    pub fn pos(&self) -> Position {
        match self {
            HirExpr::Int(_, pos) => *pos,
            HirExpr::Ident { pos, .. } => *pos,
            HirExpr::Call { pos, .. } => *pos,
        }
    }
}
