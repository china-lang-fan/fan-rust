//! 字节码指令集。
//!
//! 采用栈式虚拟机：绝大多数指令从值栈弹出操作数、把结果压回值栈。每条指令占
//! 一个字节的操作码，后接定宽操作数（小端序）。操作码编号一经发布即固定，
//! 新增指令只能追加在末尾、不得重排，以保证 `.fanc`/`.凡码` 产物的前向兼容。
//!
//! 操作数宽度约定：
//! - `u8`：1 字节，常用于参数个数等小计数；
//! - `u16`：2 字节，常用于常量池/槽位/函数表索引；
//! - `u32`：4 字节，常用于指令流内的绝对跳转偏移。

/// 单条字节码指令。变体上的字段即该指令的定宽操作数。
#[derive(Debug, Clone, PartialEq)]
#[repr(u8)]
pub enum Opcode {
    /// 停止执行，值栈顶即模块/帧的结果。
    Halt = 0,
    /// 把常量池 `[u16]` 处的常量压栈。
    Const(u16) = 1,
    /// 弹出栈顶并丢弃（表达式语句的结果）。
    Pop = 2,
    /// 复制栈顶再压一份。
    Dup = 3,

    /// 压入局部槽位 `[u16]` 的值。
    LoadLocal(u16) = 4,
    /// 弹出栈顶写入局部槽位 `[u16]`。
    StoreLocal(u16) = 5,
    /// 按常量池 `[u16]` 中的名字读取全局/模块绑定。
    LoadGlobal(u16) = 6,
    /// 弹出栈顶，按常量池 `[u16]` 中的名字写入全局/模块绑定。
    StoreGlobal(u16) = 7,
    /// 压入闭包捕获变量（upvalue）`[u16]`。
    LoadUpvalue(u16) = 8,
    /// 弹出栈顶写入 upvalue `[u16]`。
    StoreUpvalue(u16) = 9,

    /// 无条件跳转到绝对偏移 `[u32]`。
    Jump(u32) = 10,
    /// 栈顶为假（假/空）时跳转到 `[u32]`，不弹栈。
    JumpIfFalse(u32) = 11,
    /// 栈顶为真时跳转到 `[u32]`，不弹栈。
    JumpIfTrue(u32) = 12,

    /// 调用栈顶可调用对象，参数个数 `[u8]`（参数已在栈上，顺序入栈）。
    Call(u8) = 13,
    /// 调用原生内建：名字取常量池 `[u16]`，参数个数 `[u8]`。
    CallNative(u16, u8) = 14,
    /// 从当前帧返回，返回值已在栈顶。
    Return = 15,
    /// 用模块函数表 `[u16]` 处的函数体配合 upvalue 构造闭包并压栈。
    MakeClosure(u16) = 16,

    /// 弹出对象，按常量池 `[u16]` 中的成员名取值并压栈。
    GetMember(u16) = 17,
    /// 弹出值与对象，按成员名常量 `[u16]` 写入对象成员。
    SetMember(u16) = 18,
    /// 弹出下标与对象，压入 `对象[下标]`。
    GetIndex = 19,
    /// 弹出值、下标、对象，执行 `对象[下标] = 值`。
    SetIndex = 20,

    /// 弹出 `[u16]` 个元素，构造数组压栈。
    BuildArray(u16) = 21,
    /// 弹出 `[u16]` 对键值，构造字典压栈。
    BuildDict(u16) = 22,
    /// 弹出 `[u16]` 个元素，构造元组压栈。
    BuildTuple(u16) = 23,

    /// 分段（mixfix）函数调用：根段名取常量池 `[u16]`，参数个数 `[u8]`。
    ///
    /// 语法消歧已由 parser 完成；此指令只负责运行时按参数动态类型重建签名、
    /// 在 `mixfix_functions` 表中做重载分派，与树遍历求值器的行为对齐。
    MixfixCall(u16, u8) = 24,
    /// 方法调用：方法名取常量池 `[u16]`，参数个数 `[u8]`（接收者在参数之下）。
    InvokeMethod(u16, u8) = 25,

    /// 抛出栈顶的错误值（对应 `崩溃了`）。
    Throw = 26,
    /// 压入当前待恢复的错误值（对应 `恢复`），无则压入空。
    Recover = 27,
    /// 导入模块：模块路径取常量池 `[u16]`，把模块对象压栈。
    LoadModule(u16) = 28,
    /// 二元运算：运算符文本取常量池 `[u16]`，弹出右、左操作数后压入结果。
    ///
    /// 运算符语义（含中文运算符与字符串/数组拼接等）由 fan-vm 集中实现，避免
    /// 为每个运算符分配一条指令。
    BinOp(u16) = 29,
    /// 一元运算：运算符文本取常量池 `[u16]`，弹出操作数后压入结果。
    UnaryOp(u16) = 30,
    /// 栈顶为函数时零参调用，否则原样保留（对应无括号 `MaybeCall` 的运行期判定）。
    CallIfFunc = 31,
    /// 弹出栈顶元组，取前 `[u16]` 个元素按序压栈（多目标声明/赋值解构）。
    UnpackTuple(u16) = 32,
    /// 把当前函数帧实际收到的实参个数压栈（用于默认参数的缺省判定）。
    ArgCount = 33,
    /// 遍历循环步进：操作数依次为类型标签、可迭代对象槽、计数器槽、
    /// 元素槽、序号槽。由槽内计数器推进并把下一轮元素/序号绑定到指定槽位，
    /// 栈顶压入“是否还有下一轮”的布尔值。
    ForStep(u8, u16, u16, u16, u16) = 36,
    /// 切片：依次弹出 high、low（任一侧为空值表示省略）、target，压入切片结果。
    GetSlice = 37,
    /// 弹出栈顶值，按 inspect 文本规则转为字符串压栈（插值字符串用）。
    ToStr = 38,
    /// 把当前值栈长度压入 VM 的标记栈（展开 `...` 构建数组/字典/调用实参的边界）。
    PushMark = 39,
    /// 弹出栈顶数组，把其元素按原顺序逐个压回值栈（仅支持数组，对齐 tree spread_elements）。
    Spread = 40,
    /// 弹出栈顶字典，把其键值对按 key、value 顺序逐个压回值栈（字典字面量展开）。
    SpreadDict = 41,
    /// 从标记栈顶记录的边界切出值栈元素，构建数组压栈，并弹出该标记。
    BuildArrayMarked = 42,
    /// 从标记栈顶记录的边界切出键值序列，构建字典压栈（后写覆盖同名键），并弹出该标记。
    BuildDictMarked = 43,
    /// 调用栈顶可调用对象：实参个数由标记栈顶边界运行期计算（支持实参展开），随后弹出标记。
    CallMarked = 44,
    /// 原生调用的展开版本：原生 spec 名取常量池 `[u16]`，实参个数由标记边界运行期计算。
    CallNativeMarked(u16) = 45,
    /// 按模块类表 `[u16]` 的元数据创建模型对象（Object::Class）并压栈，随后由常规赋值绑定类名。
    BindClass(u16) = 46,
    /// 复合字面量实例化：类名取常量池 `[u16]`，字段对数 `[u8]`；
    /// 栈布局自下而上为 字段名、字段值 交替，栈顶为类对象。构造零值实例后按名填字段。
    NewInstance(u16, u8) = 47,
    /// 弹出栈顶的零参闭包，登记到当前函数帧的 `稍后` 队列（返回/崩溃时按后进先出执行）。
    RegisterDefer = 48,
    /// 从局部槽 `[u16]` 读取返回值（仅用于 `返回 标识符`）：记录槽位，
    /// 使帧退出时执行的 `稍后` 若改写该局部变量，返回值能反映最新值。
    ReturnLocal(u16) = 49,
    /// `值 是 类型名`：弹出值，按 `[u16]` 字符串常量给出的类型名判定，压入布尔。
    TypeTest(u16) = 50,
    /// `值 转为 类型名`：弹出值，按 `[u16]` 类型名转换，压入二元组 `(结果, 是否成功)`。
    TypeCast(u16) = 51,
    /// 命名类型构造：弹出底层值，按 `[u16]` 字符串常量给出的类型名包装为命名类型值；
    /// 底层类型不满足该命名类型的底层成员时报错（对齐 tree 的 convert_to_named）。
    NewNamed(u16) = 52,
    /// 对刚绑定到局部槽 `[u16]` 的函数应用一个标签：标签元数据取模块 `tags` 表 `[u16]`，
    /// 参数值个数 `[u8]`（已在值栈上，顺序为位置参数至多一个 + 命名参数值）。
    /// 运行时弹出参数构造标签模型实例、查找已注册的凡语言处理器并回调，处理器可经标签
    /// 上下文替换实现；命中替换时把新可调用值写回该局部槽，未注册标签则静默忽略。
    ApplyTag(u16, u16, u8) = 53,
    /// 导入模块并登记其公开成员的裸名回退绑定：模块路径取常量池 `[u16]`，别名取常量池 `[u16]`。
    /// 运行时加载模块对象压栈（随后由 StoreLocal 绑定别名槽），并把模块导出逐名登记到
    /// VM 的 imported 回退表，多模块同名进入歧义状态，裸用时报错提示限定访问。
    ImportNames(u16, u16) = 54,
    /// 派生协程：参数个数 `[u8]`（参数已在栈上、顺序入栈，栈顶之上为可调用对象）。
    /// 运行时构造 fiber 入就绪队尾，并把对应任务句柄压栈、不切换当前执行流。
    Spawn(u8) = 55,
    /// 成员模型复合字面量：字段对数 `[u8]`；栈布局与 NewInstance 相同，
    /// 但不把成员名当作期望类名，只使用栈顶的实际模型类对象。
    NewInstanceDynamic(u8) = 56,
}

/// [`Opcode::ForStep`] 的可迭代对象类型标签。
pub const FOR_TAG_ARRAY: u8 = 0;
pub const FOR_TAG_STRING: u8 = 1;
pub const FOR_TAG_DICT: u8 = 2;
/// 动态标签：编译期无法确定类型（函数调用返回值等复杂表达式），运行期按实际类型分派。
pub const FOR_TAG_DYNAMIC: u8 = 3;
/// [`Opcode::ForStep`] 序号/键槽的哨兵：表示该遍历没有第二个迭代变量。
pub const FOR_NO_INDEX_SLOT: u16 = u16::MAX;

impl Opcode {
    /// 该指令（不含操作码本身）的操作数字节数。
    pub fn operand_size(&self) -> usize {
        match self {
            Opcode::Halt
            | Opcode::Pop
            | Opcode::Dup
            | Opcode::GetIndex
            | Opcode::SetIndex
            | Opcode::Return
            | Opcode::Throw
            | Opcode::Recover
            | Opcode::CallIfFunc
            | Opcode::ArgCount
            | Opcode::GetSlice
            | Opcode::ToStr
            | Opcode::PushMark
            | Opcode::Spread
            | Opcode::SpreadDict
            | Opcode::BuildArrayMarked
            | Opcode::BuildDictMarked
            | Opcode::CallMarked
            | Opcode::RegisterDefer => 0,
            Opcode::Const(_)
            | Opcode::LoadLocal(_)
            | Opcode::StoreLocal(_)
            | Opcode::LoadGlobal(_)
            | Opcode::StoreGlobal(_)
            | Opcode::LoadUpvalue(_)
            | Opcode::StoreUpvalue(_)
            | Opcode::MakeClosure(_)
            | Opcode::GetMember(_)
            | Opcode::SetMember(_)
            | Opcode::BuildArray(_)
            | Opcode::BuildDict(_)
            | Opcode::BuildTuple(_)
            | Opcode::LoadModule(_)
            | Opcode::BinOp(_)
            | Opcode::UnaryOp(_)
            | Opcode::UnpackTuple(_)
            | Opcode::CallNativeMarked(_)
            | Opcode::BindClass(_)
            | Opcode::ReturnLocal(_)
            | Opcode::TypeTest(_)
            | Opcode::TypeCast(_)
            | Opcode::NewNamed(_) => 2,
            Opcode::Jump(_) | Opcode::JumpIfFalse(_) | Opcode::JumpIfTrue(_) => 4,

            Opcode::Call(_) | Opcode::Spawn(_) | Opcode::NewInstanceDynamic(_) => 1,
            Opcode::ForStep(..) => 9,
            Opcode::CallNative(_, argc)
            | Opcode::MixfixCall(_, argc)
            | Opcode::InvokeMethod(_, argc)
            | Opcode::NewInstance(_, argc) => {
                let _ = argc;
                3
            }
            Opcode::ApplyTag(..) => 5,
            Opcode::ImportNames(..) => 4,
        }
    }

    /// 操作码的固定字节编号。
    pub fn code(&self) -> u8 {
        // 安全：枚举带显式 `#[repr(u8)]` 且所有变体都有 discriminant。
        unsafe { *<*const _>::from(self).cast::<u8>() }
    }

    /// 按编号读取操作码，再由调用方按 `operand_size` 读取后续操作数。
    pub fn from_code(code: u8) -> Option<Opcode> {
        match code {
            0 => Some(Opcode::Halt),
            1 => Some(Opcode::Const(0)),
            2 => Some(Opcode::Pop),
            3 => Some(Opcode::Dup),
            4 => Some(Opcode::LoadLocal(0)),
            5 => Some(Opcode::StoreLocal(0)),
            6 => Some(Opcode::LoadGlobal(0)),
            7 => Some(Opcode::StoreGlobal(0)),
            8 => Some(Opcode::LoadUpvalue(0)),
            9 => Some(Opcode::StoreUpvalue(0)),
            10 => Some(Opcode::Jump(0)),
            11 => Some(Opcode::JumpIfFalse(0)),
            12 => Some(Opcode::JumpIfTrue(0)),
            13 => Some(Opcode::Call(0)),
            14 => Some(Opcode::CallNative(0, 0)),
            15 => Some(Opcode::Return),
            16 => Some(Opcode::MakeClosure(0)),
            17 => Some(Opcode::GetMember(0)),
            18 => Some(Opcode::SetMember(0)),
            19 => Some(Opcode::GetIndex),
            20 => Some(Opcode::SetIndex),
            21 => Some(Opcode::BuildArray(0)),
            22 => Some(Opcode::BuildDict(0)),
            23 => Some(Opcode::BuildTuple(0)),
            24 => Some(Opcode::MixfixCall(0, 0)),
            25 => Some(Opcode::InvokeMethod(0, 0)),
            26 => Some(Opcode::Throw),
            27 => Some(Opcode::Recover),
            28 => Some(Opcode::LoadModule(0)),
            29 => Some(Opcode::BinOp(0)),
            30 => Some(Opcode::UnaryOp(0)),
            31 => Some(Opcode::CallIfFunc),
            32 => Some(Opcode::UnpackTuple(0)),
            33 => Some(Opcode::ArgCount),
            36 => Some(Opcode::ForStep(0, 0, 0, 0, 0)),
            37 => Some(Opcode::GetSlice),
            38 => Some(Opcode::ToStr),
            39 => Some(Opcode::PushMark),
            40 => Some(Opcode::Spread),
            41 => Some(Opcode::SpreadDict),
            42 => Some(Opcode::BuildArrayMarked),
            43 => Some(Opcode::BuildDictMarked),
            44 => Some(Opcode::CallMarked),
            45 => Some(Opcode::CallNativeMarked(0)),
            46 => Some(Opcode::BindClass(0)),
            47 => Some(Opcode::NewInstance(0, 0)),
            48 => Some(Opcode::RegisterDefer),
            49 => Some(Opcode::ReturnLocal(0)),
            50 => Some(Opcode::TypeTest(0)),
            51 => Some(Opcode::TypeCast(0)),
            52 => Some(Opcode::NewNamed(0)),
            53 => Some(Opcode::ApplyTag(0, 0, 0)),
            54 => Some(Opcode::ImportNames(0, 0)),
            55 => Some(Opcode::Spawn(0)),
            56 => Some(Opcode::NewInstanceDynamic(0)),
            _ => None,
        }
    }
}
