//! HIR 版本号。
//!
//! 三套版本号职责平行、互不混用（见 `language-stability` 规格）：
//!
//! - **语言契约版本**：管对外语言接口的稳定性（FROZEN/EVOLVING）。
//! - **`HirVersion`（本模块）**：管 HIR 数据结构自身的兼容性。
//! - **`BYTECODE_VERSION`**：管字节码产物的兼容（魔数 + 版本头）。
//!
//! H1 阶段 HIR 仅在内存中传递、不做序列化，版本号先作为常量与未来序列化的
//! 兼容锚点：结构不兼容变更提升 `major`，仅追加节点的兼容变更提升 `minor`。

/// HIR 结构版本。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HirVersion {
    /// 主版本：HIR 结构不兼容变更时递增。
    pub major: u16,
    /// 次版本：仅追加节点、向后兼容时递增。
    pub minor: u16,
}

impl HirVersion {
    pub const fn new(major: u16, minor: u16) -> Self {
        HirVersion { major, minor }
    }
}

impl std::fmt::Display for HirVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// 当前 HIR 版本。
///
/// - `0.1`（H1）：最小垂直切片（Int/Call/Return/Expr + 顶层函数）。
/// - `0.2`（H2-1）：minor 追加 `Ident` 表达式与 `Let`/`Assign` 语句、模块入口 entry，
///   仅追加节点、不改既有语义，故 major 不变。
/// - `0.3`（H2-2 控制流档）：minor 追加控制流语句（Block/If/While/Repeat/Break/Continue）、
///   `HirBranch` 与 `Binary` 表达式，仍为兼容追加，major 不变。
/// - `0.4`（H2-2 判断档）：minor 追加 `Switch` 语句、`HirSwitchBranch` 与
///   `HirSwitchKind`（守卫/值匹配/默认三态），major 不变。
/// - `0.5`（H2-2 计数循环档）：minor 追加 `Times` 定次循环语句，major 不变。
/// - `0.6`（H2-2 遍历循环档）：minor 追加 `ForEach` 遍历循环语句，H2-2 控制流收官，
///   major 不变。
/// - `0.7`（表达式字面量档）：minor 追加五类基础字面量（Str/Bool/Nil/Float/Char）
///   与一元运算 `Unary` 表达式，major 不变。
/// - `0.8`（成员方法档）：minor 追加 Member/Index/MethodCall/MaybeCall 表达式与
///   FieldAssign/IndexAssign 语句，major 不变。
/// - `0.9`（复合量档）：minor 追加 Array/Tuple/Dict/Slice/Spread 表达式与
///   MultiDecl/MultiAssign 语句，major 不变。
/// - `0.10`（原生可见性档）：minor 追加 HirNativeDecl、HirVisibility 与 HirProgram 的
///   exports/native_exports 模块导出承载，major 不变。
/// - `0.11`（导入档）：minor 追加 HirStmt::Import 与 HirProgram.imports 静态路径承载，
///   major 不变。
/// - `0.12`（默认参数分段档）：minor 追加 HirParam.default、HirMixfix 与 HirFunction/
///   HirExpr::Call 的 mixfix 承载，major 不变。
/// - `0.13`（读改写档）：minor 追加 HirStmt::CompoundAssign 与 HirExpr::Update，
///   major 不变。
/// - `0.14`（普通模型数据面档）：minor 追加 HirClass/HirField/HirCompositeField、
///   HirProgram.classes、HirTopItem::Class 与 HirExpr::Composite，major 不变。
/// - `0.15`（模型方法与初始化档）：minor 追加 HirMethod、HirProgram.methods 与
///   HirTopItem::Method，major 不变。
/// - `0.16`（类型判断、转换及命名类型档）：minor 追加 TypeTest/TypeCast、
///   HirNamedType、HirProgram.named_types 与 HirTopItem::NamedType，major 不变。
/// - `0.17`（扩展方法档）：minor 追加 HirExtensionMethod、
///   HirProgram.extension_methods 与 HirTopItem::ExtensionMethod，major 不变。
/// - `0.18`（模型嵌入档）：minor 为 HirClass 追加 embeds 目标名列表，
///   不解析或展平目标模型，major 不变。
/// - `0.19`（字符串插值档）：minor 追加 HirExpr::InterpStr，
///   保留文本片段与递归表达式，major 不变。
/// - `0.20`（无初值单变量声明档）：minor 追加 HirStmt::NoInitDecl，
///   显式保留 value=None 的声明形态，major 不变。
/// - `0.21`（Through 模块作用域档）：minor 追加 HirExpr::Through，
///   保留模块别名与递归内部表达式，major 不变。
/// - `0.22`（隐式接收者调用档）：minor 追加 HirExpr::ImplicitReceiverCall，
///   保留接收者、成员名、实参与源码间隔标记，major 不变。
/// - `0.23`（Spawn 派生档）：minor 追加 HirExpr::Spawn 与 HirStmt::Spawn，
///   分别保留表达式位置和独立语句的内部调用，major 不变。
/// - `0.24`（普通间接调用档）：minor 追加 HirExpr::IndirectCall，
///   递归保留非标识符/非成员 callee 与实参，major 不变。
/// - `0.25`（函数表达式与闭包档）：minor 追加 HirExpr::Function 与
///   HirStmt::ImplicitAssign；前者递归承载嵌套函数签名与函数体，后者保留
///   无关键字 VarDecl 的赋值语义，均不携带后端槽位或捕获信息，major 不变。
/// - `0.26`（Defer 延迟语句档）：minor 追加 HirStmt::Defer，递归保留延迟调用
///   或函数字面量及源码位置；实参提升、合成闭包索引与 upvalue 由后端生成，
///   不进入 HIR，major 不变。
/// - `0.27`（Interface 与 native 模型档）：minor 追加 HirInterface、
///   HirInterfaceMethod、HirProgram.interfaces 与 HirTopItem::Interface，
///   并为 HirClass/HirField 追加可选 native 契约字段，major 不变。
/// - `0.28`（Member 分段调用档）：minor 追加 HirExpr::MemberMixfixCall，
///   保留 Member callee 的 receiver/name 与完整分段结构；既有 Call/MethodCall
///   形状及普通调用语义不变，major 不变。
/// - `0.29`（通用标签档）：minor 追加 HirTag/HirNamedTagArg，并为
///   HirFunction/HirClass 保留声明标签及参数表达式；不包含后端标签表、
///   ApplyTag 索引或运行期处理器信息，major 不变。
pub const HIR_VERSION: HirVersion = HirVersion::new(0, 29);
