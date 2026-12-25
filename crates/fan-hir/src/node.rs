//! 后端中立的高级中间表示（HIR）节点定义。
//!
//! 设计原则（见变更 `add-fan-hir-crate` design）：
//!
//! - **表面结构化、非 SSA**：贴近源码语义（函数 / 语句 / 表达式树），SSA、
//!   寄存器分配与栈布局交给各后端的低层 IR（字节码 / 未来 Cranelift CLIF）。
//! - **后端中立**：不引用任何运行时注册表，函数调用统一表示为 [`HirExpr::Call`]，
//!   不区分 core 原生与用户函数。
//! - **携带源码位置**：所有节点保留 [`fan_ast::Position`]，为诊断与 LSP 留痕。
//! - 当前覆盖切片：顶层函数、整数字面量、普通调用、返回/表达式语句、局部声明/赋值
//!   （含无初值单变量声明）、控制流（Block/If/While/Repeat/Times/ForEach/Break/Continue）、
//!   Switch 多分支判断、二元运算（含短路逻辑）、基础字面量（字符串/布尔/空值/小数/字符）、
//!   字符串插值、一元运算，成员/下标访问、普通方法调用、Member 分段调用、
//!   无括号零参调用与字段/下标赋值，
//!   以及数组/字典/元组/切片字面量、展开与多目标声明/赋值、标识符目标的复合赋值与自增自减；
//!   另承载原生绑定（`定义 原生("...") 函数`）、顶层可见性/公开导出（`公开`）、模块导入
//!   （`导入 "..." 作为 ...`）、默认参数（`HirParam.default`）与分段/混fix 函数
//!   （`HirMixfix`，定义与调用两处承载）、普通模型声明（含嵌入目标名）与
//!   Composite 字面量、普通模型方法、基本类型/命名类型扩展方法与 `自己` 接收者，
//!   以及 `是`/`转为`、命名类型声明、`通过 模块` 作用域表达式、隐式接收者调用、
//!   非标识符/非成员 callee 的普通间接调用、Spawn 派生表达式/语句、普通
//!   匿名/箭头/局部具名函数表达式（嵌套函数与捕获由后端解析）、Defer
//!   延迟语句（实参提升、合成闭包与 upvalue 由后端生成）、顶层 Interface
//!   签名，native 模型/字段契约，以及函数/模型上的通用标签元数据。
//!   字段/下标目标的读改写、函数表达式 native/mixfix/标签、模型标签、
//!   方法标签及其余构造仍由降级器 fail-fast 拒绝。

use fan_ast::Position;

/// 一个 HIR 程序（对应一个源文件降级后的结果）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HirProgram {
    /// 模块入口（顶层）语句序列，对应字节码的 entry 块。
    pub entry: Vec<HirStmt>,
    /// 顶层函数集合（含原生绑定函数；后者不生成字节码函数体）。
    pub functions: Vec<HirFunction>,
    /// 顶层普通及 native 模型集合，按源码声明顺序排列。
    pub classes: Vec<HirClass>,
    /// 顶层接口声明集合，按源码声明顺序排列。
    pub interfaces: Vec<HirInterface>,
    /// 顶层普通模型方法集合，按源码声明顺序排列。
    pub methods: Vec<HirMethod>,
    /// 顶层基本类型/命名类型扩展方法集合，按源码声明顺序排列。
    pub extension_methods: Vec<HirExtensionMethod>,
    /// 顶层命名类型声明集合，按源码声明顺序排列。
    pub named_types: Vec<HirNamedType>,
    /// 公开导出的顶层绑定名，按源码首次出现顺序去重。
    pub exports: Vec<String>,
    /// 公开原生别名：(凡语函数名, Runtime 原生 spec 名)，按首次出现顺序。
    pub native_exports: Vec<(String, String)>,
    /// 静态导入路径（去重、按首次出现顺序），对齐 ModuleChunk.imports，不含别名。
    pub imports: Vec<String>,
    /// 顶层声明的源码顺序视图：函数、模型、普通/扩展方法、命名类型与入口语句交错排列，
    /// 供后端按源码顺序内联函数/方法绑定与导入等带效果语句，避免声明被统一前置。
    pub top_order: Vec<HirTopItem>,
}

/// 顶层声明顺序项：函数/模型/方法分别引用对应向量中的项，
/// 入口语句以索引引用 [`HirProgram::entry`] 中的语句（按推入顺序）。
#[derive(Debug, Clone, PartialEq)]
pub enum HirTopItem {
    /// 顶层函数（含原生绑定函数）。
    ///
    /// `name` 为源码声明名（用于根作用域槽位绑定/导出，分段函数含连接词）；
    /// `func_index` 为其在 `HirProgram.functions` 中的下标，供后端稳定定位函数表，
    /// 避免同根分段重载（声明名相同）靠名字查表冲突。
    Function {
        /// 源码声明名（分段函数含连接词，与根作用域绑定名一致）。
        name: String,
        /// 在 `HirProgram.functions` 中的下标。
        func_index: usize,
    },
    /// 顶层模型声明，以 `HirProgram.classes` 下标引用对应模型。
    Class {
        /// 在 `HirProgram.classes` 中的下标；不是后端类表索引。
        class_index: usize,
    },
    /// 顶层接口声明，以 `HirProgram.interfaces` 下标引用对应接口。
    Interface {
        /// 在 `HirProgram.interfaces` 中的下标；不是后端接口表索引。
        interface_index: usize,
    },
    /// 顶层普通模型方法声明，以 `HirProgram.methods` 下标引用对应方法。
    Method {
        /// 在 `HirProgram.methods` 中的下标；不是后端函数表或方法表索引。
        method_index: usize,
    },
    /// 顶层扩展方法声明，以 `HirProgram.extension_methods` 下标引用对应方法。
    ExtensionMethod {
        /// 在 `HirProgram.extension_methods` 中的下标；不是后端函数表或方法表索引。
        extension_method_index: usize,
    },
    /// 一条模块入口语句（导入、顶层变量声明、表达式/赋值/返回等），承载其在 entry 的索引。
    Entry(usize),
    /// 顶层命名类型声明，以 `HirProgram.named_types` 下标引用对应类型。
    NamedType {
        /// 在 `HirProgram.named_types` 中的下标；不是后端类型表索引。
        named_type_index: usize,
    },
}

/// 顶层声明的可见性级别，对齐 `fan_ast::stmt::Visibility`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HirVisibility {
    /// 默认：仅当前文件（模块）内可访问。
    #[default]
    File,
    /// `公开`：可跨模块访问。
    Public,
    /// `私有`：模块级等同默认；模型字段/方法仅本模型方法内可访问。
    Private,
}

/// 一个模型字段的源码语义。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HirField {
    /// 字段名。
    pub name: String,
    /// 声明类型名；未标注（动态类型）为空串。
    pub type_name: String,
    /// 字段可见性。
    pub visibility: HirVisibility,
    /// 字段级原生契约键；无 `原生("...")` 声明时为 None。
    pub native_alias: Option<String>,
    /// 字段声明位置。
    pub pos: Position,
}

/// 一个普通或 native 模型声明。
#[derive(Debug, Clone, PartialEq)]
pub struct HirClass {
    /// 模型名。
    pub name: String,
    /// 自身声明字段，严格按源码顺序。
    pub fields: Vec<HirField>,
    /// 嵌入目标名，严格按 AST 中的嵌入声明顺序保存；不解析或展开目标模型。
    pub embeds: Vec<String>,
    /// 模型级原生契约；普通模型为 None。
    pub native: Option<HirNativeDecl>,
    /// 模型可见性。
    pub visibility: HirVisibility,
    /// 模型标签，按源码中的连续声明顺序保存；当前仅作声明元数据。
    pub tags: Vec<HirTag>,
    /// 模型声明位置。
    pub pos: Position,
}

/// 一个顶层接口声明；嵌入和方法签名均不在这里解析或展平。
#[derive(Debug, Clone, PartialEq)]
pub struct HirInterface {
    /// 接口名。
    pub name: String,
    /// 嵌入的接口名，严格按 AST 顺序保存。
    pub embeds: Vec<String>,
    /// 自身声明的方法签名，严格按源码顺序保存。
    pub methods: Vec<HirInterfaceMethod>,
    /// 接口可见性。
    pub visibility: HirVisibility,
    /// 接口声明位置。
    pub pos: Position,
}

/// 接口中的一个方法签名（无函数体）。
#[derive(Debug, Clone, PartialEq)]
pub struct HirInterfaceMethod {
    /// 方法名。
    pub name: String,
    /// 完整形参信息；字节码后端只使用声明类型名。
    pub params: Vec<HirParam>,
    /// 返回类型名列表；未标注时为空。
    pub return_types: Vec<String>,
    /// 方法签名位置。
    pub pos: Position,
}

/// 一个普通模型方法声明；方法名与可见性分别保存在 `function.name` 和
/// `function.visibility`，形参仍按源码顺序保留（可能含显式首个接收者）。
#[derive(Debug, Clone, PartialEq)]
pub struct HirMethod {
    /// 所属模型名。
    pub class_name: String,
    /// 接收者名（通常为 `自己`）。
    pub receiver_name: String,
    /// `MethodDef` 语句起始位置；`function.pos` 保留函数字面量位置。
    pub pos: Position,
    /// 方法函数体、形参、返回类型与可见性。
    pub function: HirFunction,
}

/// 一个基本类型或命名类型上的扩展方法声明。
///
/// 目标类型名与接收者名单独保存；方法名、形参、返回类型、可见性和函数体
/// 复用 [`HirFunction`]。它不是普通模型方法，也不携带后端注册信息。
#[derive(Debug, Clone, PartialEq)]
pub struct HirExtensionMethod {
    /// 扩展目标类型名，如 `字符串` 或自定义命名类型 `状态`。
    pub target_name: String,
    /// AST MethodDef.primitive 标记；基本类型扩展通常为 true，命名类型扩展为 false。
    /// 该值仅用于保持后端 MethodChunk 元数据一致，不代表 HIR 引用运行期类型表。
    pub primitive: bool,
    /// 接收者名（通常为 `自己`）。
    pub receiver_name: String,
    /// `MethodDef` 语句起始位置；`function.pos` 保留函数字面量位置。
    pub pos: Position,
    /// 方法函数体、形参、返回类型与可见性。
    pub function: HirFunction,
}

/// 一个顶层命名类型声明（如 `类型 状态 整数` 或其联合底层类型）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HirNamedType {
    /// 类型名。
    pub name: String,
    /// `DeclType.0` 的规范化完整底层类型串；联合成员以 `|` 连接。
    pub base_type: String,
    /// 类型声明可见性。
    pub visibility: HirVisibility,
    /// 类型声明位置。
    pub pos: Position,
}

/// Composite 字面量中的一个具名字段初始化项。
#[derive(Debug, Clone, PartialEq)]
pub struct HirCompositeField {
    /// 字段名。
    pub name: String,
    /// 字段名在源码中的位置。
    pub name_pos: Position,
    /// 字段值；AST 缺省形态为 None，后端按既有规则压入 Nil。
    pub value: Option<HirExpr>,
}

/// `定义 原生("模块.函数") 函数 ...` 的原生绑定（后端中立，只承载契约字符串）。
///
/// 与 `fan_ast::expr::NativeDecl` 同构：`spec` 是源码原始英文契约串，按第一个 `.`
/// 拆出模块前缀（core 组裸名为 `None`）与短名。HIR 不引用任何运行时原生表/Builtin。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HirNativeDecl {
    /// 原始绑定字符串，如 `system.print` 或 `print`。
    pub spec: String,
    /// 模块前缀（`.` 之前的部分）；无模块前缀时为 `None`。
    pub module: Option<String>,
    /// 原生函数名（`.` 之后的部分）。
    pub name: String,
}

/// 一个声明标签 `@标记(...)` 的后端中立源码表示。
#[derive(Debug, Clone, PartialEq)]
pub struct HirTag {
    /// 标签名（`@` 后的标识符），不按内建标签特判。
    pub type_name: String,
    /// 标签位置参数表达式；保持 AST 顺序，数量检查由具体后端按语言规则执行。
    pub positional: Vec<HirExpr>,
    /// 命名参数及其值表达式，保持源码中的命名参数顺序。
    pub named: Vec<HirNamedTagArg>,
    /// 标签在源码中的起始位置。
    pub pos: Position,
}

/// 标签的一个命名参数。
#[derive(Debug, Clone, PartialEq)]
pub struct HirNamedTagArg {
    /// 参数名。
    pub name: String,
    /// 参数值表达式。
    pub value: HirExpr,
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
    /// 原生绑定；`Some` 表示 `定义 原生(...)`，后端不生成函数体、按 spec 改写调用点。
    /// 兜底函数体仍保留在 `body`，供找不到原生实现时回退执行的运行期语义使用。
    pub native: Option<HirNativeDecl>,
    /// 分段（mixfix）函数的段结构；普通函数为 `None`。
    pub mixfix: Option<HirMixfix>,
    /// 函数声明标签，按源码连续顺序保存；不包含后端标签表或绑定槽信息。
    pub tags: Vec<HirTag>,
    /// 顶层声明的可见性（默认文件级）。
    pub visibility: HirVisibility,
    /// 函数在源码中的起始位置。
    pub pos: Position,
}

/// 函数形参。
#[derive(Debug, Clone, PartialEq)]
pub struct HirParam {
    /// 形参名。
    pub name: String,
    /// 类型名；未标注（动态类型 `任意`）为空串。
    pub type_name: String,
    /// 是否为可变参数。
    pub variadic: bool,
    /// 默认值表达式；无默认值为 `None`。序言代码生成（ArgCount/跳转/槽位）属后端职责。
    pub default: Option<Box<HirExpr>>,
}

/// 分段（mixfix）函数的后端中立段结构，函数定义与调用共用。
///
/// 不含注册签名串（派生产物）与模块表索引（后端代码生成细节）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HirMixfix {
    /// 根段名（即 `segments[0]`）。
    pub root: String,
    /// 各段名，`segments[0]` 即根段名。
    pub segments: Vec<String>,
    /// 各段连接词，`connectors[0]` 恒为空串。
    pub connectors: Vec<String>,
    /// 各段参数个数，长度与 `segments` 一致。
    pub group_sizes: Vec<usize>,
}

/// `如果` 语句的一个分支（条件 + 块体语句序列）。
#[derive(Debug, Clone, PartialEq)]
pub struct HirBranch {
    /// 分支条件表达式。
    pub condition: HirExpr,
    /// 分支块体语句序列。
    pub body: Vec<HirStmt>,
}

/// HIR 语句。
#[derive(Debug, Clone, PartialEq)]
pub enum HirStmt {
    /// `返回 ...`，支持多返回值。
    Return(Vec<HirExpr>, Position),
    /// 单独的表达式语句。
    Expr(HirExpr),
    /// 独立 `启动 调用(...)` 语句；后端不得再按普通表达式语句补发 Pop。
    Spawn {
        /// 内部调用，仅为 HirExpr::Call 或 HirExpr::MethodCall。
        call: Box<HirExpr>,
        /// `启动` 语句位置。
        pos: Position,
    },
    /// `稍后 调用(...)` 或 `稍后 函数() ... 结束`。
    ///
    /// 仅保留原始延迟目标；实参临时名/槽位、合成 `<稍后>` 函数索引、upvalue
    /// 与 RegisterDefer 等后端细节均不进入 HIR。
    Defer {
        /// 延迟调用或函数字面量。
        call: Box<HirExpr>,
        /// `稍后` 语句位置。
        pos: Position,
    },
    /// 显式局部声明 `变量 名 = 值`（HIR 不预判绑定层级，槽位由后端分配）。
    Let {
        /// 被声明的名字。
        name: String,
        /// 初值表达式。
        value: HirExpr,
        /// 声明位置。
        pos: Position,
    },
    /// 无初值单变量声明 `变量 名`；后端按既有规则初始化为空。
    NoInitDecl {
        /// 被声明的名字。
        name: String,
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
    /// 复合赋值 `目标 op= 右值`。
    ///
    /// 目标保留为表达式树；本档 lowerer 仅产出 [`HirExpr::Ident`]，
    /// 字段/下标目标留待后续独立扩展。读取、运算与写回指令属后端细节。
    CompoundAssign {
        /// 被读写的目标；本档仅支持标识符。
        target: Box<HirExpr>,
        /// 运算动词（`加`/`减`/`乘`/`除`），如实保留 AST 映射结果。
        op: String,
        /// 右侧值表达式。
        value: HirExpr,
        /// 复合赋值位置。
        pos: Position,
    },
    /// 独立块作用域，携带块内语句序列；作用域开闭由后端据块结构推导。
    Block(Vec<HirStmt>),
    /// 条件分支 `如果 ... 那么 ... [否则如果 ...] [否则 ...] 结束`。
    If {
        /// 顺序排列的 `如果`/`否则如果` 分支。
        branches: Vec<HirBranch>,
        /// 可选的 `否则` 默认块体。
        else_: Option<Vec<HirStmt>>,
        /// 语句位置。
        pos: Position,
    },
    /// 当型循环 `当 条件 循环 ... 结束`。
    While {
        /// 循环条件。
        condition: HirExpr,
        /// 循环体语句序列。
        body: Vec<HirStmt>,
        /// 语句位置。
        pos: Position,
    },
    /// 后判断循环 `重复 ... 直到 条件 结束`，体至少执行一次。
    Repeat {
        /// 循环体语句序列。
        body: Vec<HirStmt>,
        /// 停止条件，为真时退出。
        until: HirExpr,
        /// 语句位置。
        pos: Position,
    },
    /// `跳出`：跳出最内层循环（合法性由后端按循环上下文判定）。
    Break(Position),
    /// `继续`：进入最内层循环的下一轮。
    Continue(Position),
    /// 定次循环 `重复 N 次 ... 结束`。
    ///
    /// 隐藏计数器、`<=0` 退出判断与 `-1` 递减均属后端降级细节，
    /// HIR 仅保留次数表达式与循环体。
    Times {
        /// 次数表达式（运行期须求值为整数）。
        count: HirExpr,
        /// 循环体语句序列。
        body: Vec<HirStmt>,
        /// 语句位置。
        pos: Position,
    },
    /// 遍历循环 `遍历 集合 中的 元素 [序号] ... 结束`。
    ///
    /// ForStep 类型标签、迭代/计数/元素/序号槽与作用域推进均属后端降级细节，
    /// HIR 仅保留可迭代表达式、元素变量名、可选序号变量名与循环体。
    ForEach {
        /// 可迭代表达式（数组/字符串/字典，运行期按实际类型分派）。
        iterable: HirExpr,
        /// 元素变量名（字典单变量时为值）。
        element: String,
        /// 可选序号/键变量名；无第二迭代变量时为 `None`。
        index: Option<String>,
        /// 循环体语句序列。
        body: Vec<HirStmt>,
        /// 语句位置。
        pos: Position,
    },
    /// 多分支判断 `判断 [subject] ... 结束`。
    ///
    /// subject 只求值一次的缓存、`等于` 比较与跳转回填均属后端降级细节，
    /// HIR 仅保留可选匹配目标与结构化分支列表。
    Switch {
        /// 匹配目标；纯守卫判断为 `None`。
        subject: Option<HirExpr>,
        /// 顺序排列的判断分支（default 按源码位置置于最后）。
        branches: Vec<HirSwitchBranch>,
        /// 语句位置。
        pos: Position,
    },
    /// 字段赋值 `obj.f = v`。
    ///
    /// 栈布局（object 先、value 后）与 SetMember 指令属后端降级细节。
    FieldAssign {
        /// 被写字段的对象表达式。
        object: Box<HirExpr>,
        /// 字段名。
        name: String,
        /// 待写入的值表达式。
        value: HirExpr,
        /// 语句位置。
        pos: Position,
    },
    /// 下标赋值 `a[i] = v`。
    IndexAssign {
        /// 被下标的目标表达式。
        target: Box<HirExpr>,
        /// 下标表达式。
        index: HirExpr,
        /// 待写入的值表达式。
        value: HirExpr,
        /// 语句位置。
        pos: Position,
    },
    /// 多目标声明 `变量 甲、乙 = 值`；空元组 value 表达无初值多声明。
    MultiDecl {
        /// 被声明的名字（按源码顺序）。
        names: Vec<String>,
        /// 右侧值表达式（多返回值调用、元组或空元组）。
        value: HirExpr,
        /// 语句位置。
        pos: Position,
    },
    /// 多目标赋值 `甲、乙 = 值`。
    MultiAssign {
        /// 被赋值的名字（按源码顺序）。
        names: Vec<String>,
        /// 右侧值表达式。
        value: HirExpr,
        /// 语句位置。
        pos: Position,
    },
    /// 模块导入 `导入 "path" 作为 name`（仅顶层）。
    ///
    /// 常量池索引、别名槽位与 ImportNames 指令属后端降级细节，HIR 只存路径与别名字符串。
    Import {
        /// 模块路径字符串。
        path: String,
        /// 绑定别名（未写 `作为` 时为路径末段，由 parser 决定）。
        name: String,
        /// 导入位置。
        pos: Position,
    },
    /// 无 `变量`/`常量`/类型关键字的单变量赋值 `名 = 值`。
    ///
    /// parser 仍以 VarDecl 承载该形态；独立节点保留 `is_explicit=false` 语义，
    /// 后端必须先解析已有局部/upvalue，都未命中时才声明新槽。HIR 本身不预判层级。
    ImplicitAssign {
        /// 被赋值或隐式声明的名字。
        name: String,
        /// 右值表达式。
        value: HirExpr,
        /// 赋值位置。
        pos: Position,
    },
}

/// `判断` 语句的一个分支：分支种类 + 块体语句序列。
#[derive(Debug, Clone, PartialEq)]
pub struct HirSwitchBranch {
    /// 分支种类（守卫/值匹配/默认）。
    pub kind: HirSwitchKind,
    /// 分支块体语句序列。
    pub body: Vec<HirStmt>,
    /// 分支位置。
    pub pos: Position,
}

/// `判断` 分支的三种互斥种类。
#[derive(Debug, Clone, PartialEq)]
pub enum HirSwitchKind {
    /// `当 布尔条件` 守卫分支。
    Guard(HirExpr),
    /// `为 候选1、候选2 ...` 值匹配分支（任一候选与 subject 相等即命中）。
    Match(Vec<HirExpr>),
    /// `其他` 默认分支，不携带条件或候选值。
    Default,
}

/// 字典字面量中的一个键值对。`spread` 为真时表示 `...值` 展开，此时 key 恒为 `None`。
#[derive(Debug, Clone, PartialEq)]
pub struct HirDictPair {
    /// 键表达式；展开对为 `None`。
    pub key: Option<Box<HirExpr>>,
    /// 值表达式（普通对为值，展开对为被展开的字典）。
    pub value: HirExpr,
    /// 是否为字典展开对。
    pub spread: bool,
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
        /// 分段（mixfix）调用的段结构；普通调用为 `None`。
        mixfix: Option<Box<HirMixfix>>,
        /// 调用起始位置。
        pos: Position,
    },
    /// 普通间接调用 `callee(args...)`，callee 不是可静态命名的 Ident/Member。
    ///
    /// 例如 `回调表[0](41)` 或 `取回调()(41)`；callee 与实参均为后端中立表达式。
    IndirectCall {
        /// 待求值为函数值的 callee 表达式。
        callee: Box<HirExpr>,
        /// 显式实参表达式。
        args: Vec<HirExpr>,
        /// 调用起始位置。
        pos: Position,
    },
    /// 普通函数字面量、箭头 lambda 或局部具名函数。
    ///
    /// 函数签名与函数体递归保存在 [`HirFunction`] 中；它是表达式树中的函数值，
    /// 不进入 [`HirProgram::functions`]。函数表索引、upvalue 与指令均由后端决定。
    Function {
        /// 嵌套函数的源码语义。
        function: Box<HirFunction>,
        /// 函数表达式位置。
        pos: Position,
    },
    /// `启动 调用(...)` 表达式，求值为任务句柄。
    ///
    /// 内部调用保留 Call/MethodCall 结构；Spawn 指令、argc 与栈布局属后端细节。
    Spawn {
        /// 被派生执行的调用，仅为 Call 或 MethodCall。
        call: Box<HirExpr>,
        /// Spawn 表达式位置（AST 中为内部调用位置）。
        pos: Position,
    },
    /// 二元运算 `左 op 右`。
    ///
    /// `op` 如实保留源码运算符字符串（算术/比较/逻辑，含短路 `且`/`或`、`&&`/`||`）；
    /// HIR 不预标是否短路，短路判定交由后端按运算符完成。
    Binary {
        /// 运算符字符串。
        op: String,
        /// 左操作数。
        left: Box<HirExpr>,
        /// 右操作数。
        right: Box<HirExpr>,
        /// 运算起始位置。
        pos: Position,
    },
    /// 字符串字面量（parser 已解析转义后的 Rust 值）。
    Str(String, Position),
    /// 插值字符串；parts 保留全部文本片段（含空串），exprs 按出现顺序保存插值表达式。
    InterpStr {
        /// 文本片段；合法结构长度为 `exprs.len() + 1`。
        parts: Vec<String>,
        /// 插值表达式，与 parts 交错。
        exprs: Vec<HirExpr>,
        /// 插值字符串起始位置。
        pos: Position,
    },
    /// 布尔字面量（`真`/`假`）。
    Bool(bool, Position),
    /// 空值字面量（`空`）。
    Nil(Position),
    /// 小数字面量（保留同一 f64 位模式，不做格式化）。
    Float(f64, Position),
    /// 字符字面量（单个 Unicode 字符）。
    Char(char, Position),
    /// 一元运算 `-x`、`非 x`、`!x`、`位取反 x` 等。
    ///
    /// `op` 如实保留源码运算符串，HIR 不预标语义或前缀形态；
    /// 求值顺序（先 operand 后运算）由表达式树结构表达。
    Unary {
        /// 运算符字符串。
        op: String,
        /// 操作数表达式。
        operand: Box<HirExpr>,
        /// 运算起始位置。
        pos: Position,
    },
    /// 自增/自减表达式 `++目标` / `目标++`（`--` 同理）。
    ///
    /// `prefix` 决定表达式结果是新值还是旧值；Dup、常量 1、写回与重新读取
    /// 等栈序列均由后端生成。本档目标仅支持标识符。
    Update {
        /// 被读写的目标表达式。
        target: Box<HirExpr>,
        /// 运算动词：`加`（`++`）或 `减`（`--`）。
        op: String,
        /// 是否为前缀形态；`false` 表示后缀形态。
        prefix: bool,
        /// 表达式起始位置（前缀为运算符位置，后缀为目标之后的运算符位置）。
        pos: Position,
    },
    /// 成员访问 `obj 的 x` / `obj.x`。
    ///
    /// object 为任意已纳管表达式，链式访问（`a.b.c`）由嵌套 Member 递归表达；
    /// 成员名入池与 GetMember 指令属后端降级细节，不进 HIR。
    Member {
        /// 被访问的对象表达式。
        object: Box<HirExpr>,
        /// 成员名。
        name: String,
        /// 访问起始位置。
        pos: Position,
    },
    /// 下标访问 `a[i]`。
    Index {
        /// 被下标的目标表达式。
        target: Box<HirExpr>,
        /// 下标表达式。
        index: Box<HirExpr>,
        /// 访问起始位置。
        pos: Position,
    },
    /// 普通方法调用 `obj.m(args)`（callee 为成员访问且不带分段结构）。
    ///
    /// 与按名 [`HirExpr::Call`] 区分：本节点显式携带接收者；后端按
    /// 「实参压栈 → 接收者压栈 → GetMember 取可调用值 → Call」降级。
    MethodCall {
        /// 接收者表达式。
        receiver: Box<HirExpr>,
        /// 方法名（成员名）。
        name: String,
        /// 显式实参（不含接收者）。
        args: Vec<HirExpr>,
        /// 调用起始位置。
        pos: Position,
    },
    /// callee 为成员访问的分段调用 `工具.求(x)的最大值()`。
    ///
    /// receiver/name 保留源码中的 Member callee 结构，完整段信息由 mixfix 承载。
    /// 当前字节码后端沿用 AST 直降契约：只降低 args，不额外求值 receiver。
    MemberMixfixCall {
        /// Member callee 的接收者表达式。
        receiver: Box<HirExpr>,
        /// parser 写入 Member 的首段或完整连接名。
        name: String,
        /// 按源码顺序排列的全部分段实参。
        args: Vec<HirExpr>,
        /// 完整分段调用结构。
        mixfix: Box<HirMixfix>,
        /// 调用起始位置。
        pos: Position,
    },
    /// 隐式接收者调用 `名单 追加 "张三"`，语义等价于 `名单.追加("张三")`。
    ///
    /// 保留独立源码形态与 `spaced`；后端按「实参 → 接收者 → GetMember → 调用」降级。
    ImplicitReceiverCall {
        /// 接收者表达式。
        receiver: Box<HirExpr>,
        /// 被读取并调用的成员名。
        name: String,
        /// 显式实参（不含接收者），可包含 Spread。
        args: Vec<HirExpr>,
        /// 本段与前一段之间是否存在空白，供源码链分析使用。
        spaced: bool,
        /// 调用起始位置。
        pos: Position,
    },
    /// 无括号零参调用：运行期值为函数时才零参调用，否则原样保留。
    MaybeCall {
        /// 被引用的表达式。
        callee: Box<HirExpr>,
        /// 引用起始位置。
        pos: Position,
    },
    /// 数组字面量 `[元素, ...]`；元素可为 [`HirExpr::Spread`] 展开项。
    Array {
        /// 按源码顺序排列的元素。
        elements: Vec<HirExpr>,
        /// 字面量起始位置。
        pos: Position,
    },
    /// 元组表达式 `(元素, ...)`，亦作多目标右侧的逗号序列；空元组表达无初值多声明。
    Tuple {
        /// 按源码顺序排列的元素。
        elements: Vec<HirExpr>,
        /// 表达式起始位置。
        pos: Position,
    },
    /// 字典字面量 `{键: 值, ...}`；展开对以 `spread=true、key=None` 表达。
    Dict {
        /// 键值对/展开对序列。
        pairs: Vec<HirDictPair>,
        /// 字面量起始位置。
        pos: Position,
    },
    /// 切片 `target[low:high]`；缺省边界为 `None`，Nil 哨兵压栈属后端细节。
    Slice {
        /// 被切片的目标表达式。
        target: Box<HirExpr>,
        /// 下界；省略为 `None`。
        low: Option<Box<HirExpr>>,
        /// 上界；省略为 `None`。
        high: Option<Box<HirExpr>>,
        /// 切片起始位置。
        pos: Position,
    },
    /// 模型复合字面量 `模型{字段: 值, ...}`；本档 model 仅降级标识符或成员表达式。
    Composite {
        /// 模型表达式；保留表达式树，当前降级边界为 Ident 或 Member。
        model: Box<HirExpr>,
        /// 按源码顺序排列的具名字段。
        fields: Vec<HirCompositeField>,
        /// 字面量起始位置。
        pos: Position,
    },
    /// 展开 `...值`，作数组元素或按名调用实参；标记栈摊平属后端细节。
    Spread {
        /// 被展开的表达式。
        value: Box<HirExpr>,
        /// 展开起始位置。
        pos: Position,
    },
    /// 类型判断 `值 是 类型名`；目标类型名不求值。
    TypeTest {
        /// 被检查的值表达式。
        object: Box<HirExpr>,
        /// 目标类型名（基本类型、模型、命名类型或接口名）。
        type_name: String,
        /// 表达式起始位置。
        pos: Position,
    },
    /// 类型转换 `值 转为 类型名`；运行期产生 `(结果, 是否成功)`。
    TypeCast {
        /// 被转换的值表达式。
        object: Box<HirExpr>,
        /// 目标类型名（基本类型、命名类型、模型或接口名）。
        type_name: String,
        /// 表达式起始位置。
        pos: Position,
    },
    /// `通过 模块 表达式`：内部裸名在后端按该模块的公开成员解析。
    Through {
        /// 模块别名（不解析为模块路径或槽位）。
        module_name: String,
        /// 受模块作用域影响的内部表达式。
        expr: Box<HirExpr>,
        /// 表达式起始位置。
        pos: Position,
    },
}

impl HirExpr {
    /// 节点起始位置。
    pub fn pos(&self) -> Position {
        match self {
            HirExpr::Int(_, pos) => *pos,
            HirExpr::Ident { pos, .. } => *pos,
            HirExpr::Call { pos, .. }
            | HirExpr::IndirectCall { pos, .. }
            | HirExpr::Function { pos, .. }
            | HirExpr::Spawn { pos, .. } => *pos,
            HirExpr::Binary { pos, .. } => *pos,
            HirExpr::Str(_, pos) => *pos,
            HirExpr::InterpStr { pos, .. } => *pos,
            HirExpr::Bool(_, pos) => *pos,
            HirExpr::Nil(pos) => *pos,
            HirExpr::Float(_, pos) => *pos,
            HirExpr::Char(_, pos) => *pos,
            HirExpr::Unary { pos, .. } => *pos,
            HirExpr::Update { pos, .. } => *pos,
            HirExpr::Member { pos, .. } => *pos,
            HirExpr::Index { pos, .. } => *pos,
            HirExpr::MethodCall { pos, .. }
            | HirExpr::MemberMixfixCall { pos, .. }
            | HirExpr::ImplicitReceiverCall { pos, .. } => *pos,
            HirExpr::MaybeCall { pos, .. } => *pos,
            HirExpr::Array { pos, .. } => *pos,
            HirExpr::Tuple { pos, .. } => *pos,
            HirExpr::Dict { pos, .. } => *pos,
            HirExpr::Slice { pos, .. } => *pos,
            HirExpr::Composite { pos, .. } => *pos,
            HirExpr::Spread { pos, .. } => *pos,
            HirExpr::TypeTest { pos, .. } | HirExpr::TypeCast { pos, .. } => *pos,
            HirExpr::Through { pos, .. } => *pos,
        }
    }
}
