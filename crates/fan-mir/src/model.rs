//! 后端中立的最小 MIR 数据模型。
//!
//! 源码变量由 `BindingId` 表示并可反复读写；`ValueId` 只表示参数或一条指令
//! 的单次结果，不是 SSA、物理寄存器、栈槽或 upvalue 索引。

use fan_ast::Position;
use fan_hir::{
    AnalysisModuleId, BindingAnalysis, BindingId, DeclarationId, HirTag, HirVisibility, ReferenceId,
};

/// 模块内函数序号；与调用方提供的逻辑模块共同构成函数身份。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MirFunctionId {
    pub module: AnalysisModuleId,
    pub index: u32,
}

/// 函数内基本块序号。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MirBlockId {
    pub module: AnalysisModuleId,
    pub function: u32,
    pub index: u32,
}

/// 函数内虚拟值序号；只在所属函数的本次 MIR 构建中有效。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MirValueId {
    pub module: AnalysisModuleId,
    pub function: u32,
    pub index: u32,
}

impl std::fmt::Display for MirFunctionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "fn {}:{}", self.module.0, self.index)
    }
}

impl std::fmt::Display for MirBlockId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "block {}:{}:{}",
            self.module.0, self.function, self.index
        )
    }
}

impl std::fmt::Display for MirValueId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "value {}:{}:{}",
            self.module.0, self.function, self.index
        )
    }
}

/// 一个逻辑模块的 MIR 及同一次 E1.1 绑定分析。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MirModule {
    pub module: AnalysisModuleId,
    pub bindings: BindingAnalysis,
    pub functions: Vec<MirFunction>,
}

/// 一个函数或闭包值。首版不表示顶层模块入口和声明元数据。
#[derive(Debug, Clone, PartialEq)]
pub struct MirFunction {
    pub id: MirFunctionId,
    /// 对应同一次 E1.1 分析中的普通顶层函数声明；不是函数表下标。
    pub declaration: DeclarationId,
    pub name: String,
    pub visibility: HirVisibility,
    pub params: Vec<MirParam>,
    pub return_types: Vec<String>,
    /// 原样保留的声明标签；当前不包含标签处理器或求值语义。
    pub tags: Vec<HirTag>,
    /// 函数声明在源码中的起始位置。
    pub pos: Position,
    /// 第一个块是入口块。
    pub blocks: Vec<MirBlock>,
}

/// 函数参数：既有逻辑绑定，也是入口可用的参数值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirParam {
    pub name: String,
    pub type_name: String,
    pub variadic: bool,
    pub binding: BindingId,
    pub value: MirValueId,
    /// 形参声明的源码位置。
    pub pos: Position,
}

/// 基本块；`terminator=None` 是可被验证器诊断的损坏构建期状态。
#[derive(Debug, Clone, PartialEq)]
pub struct MirBlock {
    pub id: MirBlockId,
    pub instructions: Vec<MirInstruction>,
    pub terminator: Option<MirTerminator>,
}

/// 一条 MIR 指令。`result` 与指令类别的匹配由验证器检查。
#[derive(Debug, Clone, PartialEq)]
pub struct MirInstruction {
    pub result: Option<MirValueId>,
    pub kind: MirInstructionKind,
    pub pos: Position,
}

/// 受限基本类型判断目标；不是完整语言类型系统或未来 LIR 类型表示。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirPrimitiveType {
    Integer,
    Float,
    String,
    Boolean,
    Byte,
    Char,
    Array,
    Dict,
}

impl MirPrimitiveType {
    /// 与既有 runtime_type_name 对应的稳定英文种类。
    pub fn runtime_kind(self) -> &'static str {
        match self {
            Self::Integer => "integer",
            Self::Float => "float",
            Self::String => "string",
            Self::Boolean => "boolean",
            Self::Byte => "byte",
            Self::Char => "char",
            Self::Array => "array",
            Self::Dict => "dict",
        }
    }
}

/// 首版最小指令集；不包含物理布局或运行时句柄。
#[derive(Debug, Clone, PartialEq)]
pub enum MirInstructionKind {
    Constant(MirConstant),
    Unary {
        op: String,
        operand: MirValueId,
    },
    /// 按现有对象显示约定转为字符串；不是源码一元运算符或自定义格式化分派。
    Stringify {
        operand: MirValueId,
    },
    /// 对 operand 做受限基本运行时种类判断，产生 Bool。
    TypeTest {
        operand: MirValueId,
        target: MirPrimitiveType,
    },
    /// 基本类型转换，产生一个 `(转换值, 是否成功)` 普通 Tuple 值。
    TypeCast {
        operand: MirValueId,
        target: MirPrimitiveType,
    },
    Binary {
        op: String,
        left: MirValueId,
        right: MirValueId,
    },
    /// 按 E1.1 引用读取名字；引用分类保留全局、捕获等事实。
    Load {
        reference: ReferenceId,
    },
    /// 按 E1.1 引用写入名字；不声称 imported/native 一定可写。
    Store {
        reference: ReferenceId,
        value: MirValueId,
    },
    /// 一次源码声明的初始化；声明与实际逻辑绑定分别保留身份。
    Declare {
        declaration: DeclarationId,
        binding: BindingId,
        value: MirValueId,
    },
    /// 普通命名、native、特殊、导入成员或动态分派调用，由 reference 区分。
    Call {
        reference: ReferenceId,
        /// 可证明唯一且不可重写的同模块普通函数目标；None 表示未链接动态调用。
        target: Option<DeclarationId>,
        args: Vec<MirCallArg>,
    },
    /// 被调用值不是静态命名引用的间接调用。
    IndirectCall {
        callee: MirValueId,
        args: Vec<MirValueId>,
    },
    /// 按源码顺序构造数组；元素值已求值，不携带具体宿主数组布局。
    ArrayLiteral {
        elements: Vec<MirValueId>,
    },
    /// 按源码顺序构造字典；每个 entry 的键和值均已求值。
    DictLiteral {
        entries: Vec<MirDictEntry>,
    },
    /// 按 left 后 right 的顺序拼接数组，产生新的顶层数组。
    ArrayConcat {
        left: MirValueId,
        right: MirValueId,
    },
    /// 按 left 后 right 的顺序合并字典，重复键由 right 覆盖。
    DictMerge {
        left: MirValueId,
        right: MirValueId,
    },
    /// 查询 target 容器的当前长度；不表示物理计数器或迭代器。
    ArrayLen {
        target: MirValueId,
    },
    /// 数组左闭右开切片；None 表示源码省略端点，运行时规则限于三方一致子集。
    ArraySlice {
        target: MirValueId,
        low: Option<MirValueId>,
        high: Option<MirValueId>,
    },
    /// 读取 ForEach 当前位置的首绑定值、首绑定键或第二绑定值。
    IterGet {
        target: MirValueId,
        index: MirValueId,
        role: MirIterRole,
    },
    /// 从 target 容器读取 index；测试执行支持数组、字典和字符串字符。
    IndexGet {
        target: MirValueId,
        index: MirValueId,
    },
    /// 检查 target 是长度恰好为 expected 的 Tuple；无结果，不携带运行时错误布局。
    TupleCheckLen {
        target: MirValueId,
        expected: usize,
    },
    /// 从 Tuple target 的静态 index 提取元素；不表示动态下标或生产栈偏移。
    TupleGet {
        target: MirValueId,
        index: u32,
    },
    /// 向 target 容器的 index 写入 value；无结果，不表示名字写回。
    IndexSet {
        target: MirValueId,
        index: MirValueId,
        value: MirValueId,
    },
    /// 在控制流汇合块按直接前驱选择表达式值或合成循环状态；不是源码变量的 SSA 重建。
    Phi {
        inputs: Vec<MirPhiArg>,
    },
}

/// ForEach 迭代绑定的逻辑位置；不表示容器的运行时类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MirIterRole {
    /// 单变量形式的首变量：数组/字符串元素，字典当前值。
    FirstValue,
    /// 双变量形式的首变量：数组/字符串元素，字典当前键。
    FirstKey,
    /// 可选第二变量：数组/字符串序号，字典当前值。
    Second,
}

/// 字典字面量中的一对逻辑键值；不保存宿主哈希或键编码。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirDictEntry {
    pub key: MirValueId,
    pub value: MirValueId,
}

/// 普通调用的一个源码实参；spread 表示运行时将数组元素展开为多个位置实参。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MirCallArg {
    pub value: MirValueId,
    pub spread: bool,
}

/// Phi 的一个直接前驱及其提供的值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirPhiArg {
    pub block: MirBlockId,
    pub value: MirValueId,
}

/// 首版标量/空值常量；浮点保留原始位模式。
#[derive(Debug, Clone, PartialEq)]
pub enum MirConstant {
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(String),
    Char(char),
    Nil,
}

/// 显式块终止符。首版没有 fallthrough、异常边或 Switch 终止符。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MirTerminator {
    Jump {
        target: MirBlockId,
        pos: Position,
    },
    Branch {
        condition: MirValueId,
        then_block: MirBlockId,
        else_block: MirBlockId,
        pos: Position,
    },
    Return {
        values: Vec<MirValueId>,
        pos: Position,
    },
}

impl MirTerminator {
    pub fn pos(&self) -> Position {
        match self {
            Self::Jump { pos, .. } | Self::Branch { pos, .. } | Self::Return { pos, .. } => *pos,
        }
    }
}
