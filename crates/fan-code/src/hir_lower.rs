//! HIR → 字节码降级（与 AST 直降编译器并行的新路径）。
//!
//! 本模块是 H2-1 引入的**并行**降级器：输入后端中立的 [`fan_hir::HirProgram`]，
//! 产出与现有 [`crate::compiler::compile_program`] 同构的 [`ModuleChunk`]。它复用
//! 既有 [`ChunkBuilder`]、[`ScopeTracker`] 与 [`Opcode`] 契约，不修改老路径，且在
//! H2-1 中仅由对拍测试可达（生产仍走 AST 直降）。
//!
//! 设计约束（见变更 `add-hir-bytecode-lowering`）：
//!
//! - HIR 只存名字、不预判绑定层级；局部/upvalue/模块根/全局解析在此处用
//!   `LexicalScopes` 完成，规则与老编译器一致。
//! - 支持顶层与嵌套函数、闭包捕获及既有控制流/模型/类型构造；未承接的复杂
//!   构造在 AST→HIR 阶段拒绝，非法内部 HIR 由本后端显式报错。

use fan_ast::DeclType;
use fan_hir::{HirExpr, HirMixfix, HirProgram, HirStmt, HirSwitchKind};

use crate::chunk::{
    Arity, ChunkBuilder, ClassChunk, FunctionChunk, InterfaceChunk, InterfaceMethodChunk,
    MethodChunk, MixfixChunk, ModuleChunk, NamedTypeChunk, TagChunk, UpvalueDesc,
};
use crate::compiler::scope::ScopeTracker;
use crate::composite::allocate_model;
use crate::opcode::{
    Opcode, FOR_NO_INDEX_SLOT, FOR_TAG_ARRAY, FOR_TAG_DICT, FOR_TAG_DYNAMIC, FOR_TAG_STRING,
};
use crate::rmw::{allocate_new, allocate_old, AddressSlots};
use crate::ConstValue;
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

/// HIR 降级结果。
pub type HirLowerResult<T> = Result<T, String>;

/// 把一份 HIR 程序降级为模块字节码块。
pub fn lower_hir(program: &HirProgram) -> HirLowerResult<ModuleChunk> {
    let functions = Rc::new(RefCell::new(Vec::with_capacity(
        program.functions.len() + program.methods.len() + program.extension_methods.len(),
    )));
    let mut methods = Vec::with_capacity(program.methods.len() + program.extension_methods.len());
    let mut classes = Vec::with_capacity(program.classes.len());
    let mut interfaces = Vec::with_capacity(program.interfaces.len());
    let named_types: Vec<NamedTypeChunk> = program
        .named_types
        .iter()
        .map(|named_type| {
            let base_type = DeclType(named_type.base_type.clone());
            NamedTypeChunk {
                name: named_type.name.clone(),
                base_members: base_type.members().into_iter().map(str::to_owned).collect(),
                is_union: base_type.is_union(),
            }
        })
        .collect();
    let mut entry = ChunkBuilder::new();
    let mut scopes = LexicalScopes::new();

    // 预扫描：native 别名表（凡语名 → spec）。native 函数不生成函数体、不发
    // MakeClosure，仅在根作用域占槽；普通函数照常编译进函数表。
    let mut native_aliases: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for func in &program.functions {
        if let Some(native) = &func.native {
            native_aliases.insert(func.name.clone(), native.spec.clone());
        }
    }

    // 模块级分段调用段结构表，跨全部函数共享，MixfixCall 以索引引用（对齐老编译器）。
    let mixfix_calls: Rc<RefCell<Vec<MixfixChunk>>> = Rc::new(RefCell::new(Vec::new()));

    // 函数声明标签表；ApplyTag 以追加顺序引用，重复标签也保留每次出现。
    let tags: Rc<RefCell<Vec<TagChunk>>> = Rc::new(RefCell::new(Vec::new()));

    // 第一遍只校验 top_order 的索引、重复与完整性；实际代码生成在第二遍随同一顺序推进。
    let mut seen_functions = vec![false; program.functions.len()];
    let mut seen_methods = vec![false; program.methods.len()];
    let mut seen_extension_methods = vec![false; program.extension_methods.len()];
    let mut seen_classes = vec![false; program.classes.len()];
    let mut seen_interfaces = vec![false; program.interfaces.len()];
    let mut seen_named_types = vec![false; program.named_types.len()];
    let mut seen_entries = vec![false; program.entry.len()];
    // AST 直降按顶层语句编译顺序追加 named_types。函数只看到其声明点之前的类型，
    // 因此第一遍必须随 top_order 推进，而不能使用全程序预注册表。
    let mut available_named_types = HashSet::new();

    for item in &program.top_order {
        match item {
            fan_hir::HirTopItem::Function { func_index, .. } => {
                program.functions.get(*func_index).ok_or_else(|| {
                    format!("top_order 的函数下标 {func_index} 超出 functions 范围")
                })?;
                if seen_functions[*func_index] {
                    return Err(format!("top_order 重复引用函数下标 {func_index}"));
                }
                seen_functions[*func_index] = true;
            }
            fan_hir::HirTopItem::Method { method_index } => {
                program.methods.get(*method_index).ok_or_else(|| {
                    format!("top_order 的方法下标 {method_index} 超出 methods 范围")
                })?;
                if seen_methods[*method_index] {
                    return Err(format!("top_order 重复引用方法下标 {method_index}"));
                }
                seen_methods[*method_index] = true;
            }
            fan_hir::HirTopItem::ExtensionMethod {
                extension_method_index,
            } => {
                program
                    .extension_methods
                    .get(*extension_method_index)
                    .ok_or_else(|| {
                        format!(
                            "top_order 的扩展方法下标 {extension_method_index} 超出 extension_methods 范围"
                        )
                    })?;
                if seen_extension_methods[*extension_method_index] {
                    return Err(format!(
                        "top_order 重复引用扩展方法下标 {extension_method_index}"
                    ));
                }
                seen_extension_methods[*extension_method_index] = true;
            }
            fan_hir::HirTopItem::Class { class_index } => {
                if *class_index >= seen_classes.len() {
                    return Err(format!(
                        "top_order 的模型下标 {class_index} 超出 classes 范围"
                    ));
                }
                if seen_classes[*class_index] {
                    return Err(format!("top_order 重复引用模型下标 {class_index}"));
                }
                seen_classes[*class_index] = true;
            }
            fan_hir::HirTopItem::Interface { interface_index } => {
                if *interface_index >= seen_interfaces.len() {
                    return Err(format!(
                        "top_order 的接口下标 {interface_index} 超出 interfaces 范围"
                    ));
                }
                if seen_interfaces[*interface_index] {
                    return Err(format!("top_order 重复引用接口下标 {interface_index}"));
                }
                seen_interfaces[*interface_index] = true;
            }
            fan_hir::HirTopItem::NamedType { named_type_index } => {
                let named_type = program.named_types.get(*named_type_index).ok_or_else(|| {
                    format!("top_order 的命名类型下标 {named_type_index} 超出 named_types 范围")
                })?;
                if seen_named_types[*named_type_index] {
                    return Err(format!("top_order 重复引用命名类型下标 {named_type_index}"));
                }
                seen_named_types[*named_type_index] = true;
                available_named_types.insert(named_type.name.clone());
            }
            fan_hir::HirTopItem::Entry(index) => {
                if *index >= seen_entries.len() {
                    return Err(format!("top_order 的 entry 下标 {index} 超出 entry 范围"));
                }
                if seen_entries[*index] {
                    return Err(format!("top_order 重复引用 entry 下标 {index}"));
                }
                seen_entries[*index] = true;
            }
        }
    }

    for (index, seen) in seen_functions.iter().enumerate() {
        if !seen {
            return Err(format!("functions[{index}] 未在 top_order 中登记"));
        }
    }
    for (index, seen) in seen_methods.iter().enumerate() {
        if !seen {
            return Err(format!("methods[{index}] 未在 top_order 中登记"));
        }
    }
    for (index, seen) in seen_extension_methods.iter().enumerate() {
        if !seen {
            return Err(format!("extension_methods[{index}] 未在 top_order 中登记"));
        }
    }
    for (index, seen) in seen_classes.iter().enumerate() {
        if !seen {
            return Err(format!("classes[{index}] 未在 top_order 中登记"));
        }
    }
    for (index, seen) in seen_interfaces.iter().enumerate() {
        if !seen {
            return Err(format!("interfaces[{index}] 未在 top_order 中登记"));
        }
    }
    for (index, seen) in seen_named_types.iter().enumerate() {
        if !seen {
            return Err(format!("named_types[{index}] 未在 top_order 中登记"));
        }
    }
    for (index, seen) in seen_entries.iter().enumerate() {
        if !seen {
            return Err(format!("entry[{index}] 未在 top_order 中登记"));
        }
    }

    // 槽位对齐 AST 直降的函数提升：先预扫描让全部顶层普通函数（含 native）在根作用域
    // 占槽，导入/顶层变量再续号；方法名不占模块根槽。
    for func in &program.functions {
        scopes.declare_or_reuse_root(&func.name);
    }

    let mut ctx = LowerCtx::new(
        true,
        Rc::new(native_aliases),
        Rc::clone(&functions),
        Rc::clone(&mixfix_calls),
        Rc::clone(&tags),
        HashSet::new(),
    );
    for item in &program.top_order {
        match item {
            fan_hir::HirTopItem::Function { name, func_index } => {
                let slot = scopes.declare_or_reuse_root(name);
                let func = program
                    .functions
                    .get(*func_index)
                    .expect("top_order 的函数下标应有效");
                // native 函数栈上无函数值，仅占槽，不发 MakeClosure；标签无法
                // 通过现有槽位 ApplyTag 替换 native alias 分派，必须显式失败。
                if func.native.is_some() {
                    if !func.tags.is_empty() {
                        return Err(format!("native 函数 {} 的标签暂不支持", func.name));
                    }
                    continue;
                }
                let function_index = compile_function(
                    func,
                    None,
                    &ctx.native_aliases,
                    &functions,
                    Rc::clone(&mixfix_calls),
                    Rc::clone(&tags),
                    &ctx.available_named_types,
                    &mut scopes,
                )?;
                entry.emit(Opcode::MakeClosure(function_index));
                entry.emit(Opcode::StoreLocal(slot));
                // 与老编译器一致：具名函数绑定后再把函数值留在栈上（声明表达式有值）。
                entry.emit(Opcode::LoadLocal(slot));
                // 模块入口对函数声明不保留该临时值，再存回同一槽位使栈净空（对齐 AST 直降）。
                entry.emit(Opcode::StoreLocal(slot));
                ctx.emit_apply_tags(&func.tags, slot, &mut entry, &mut scopes)?;
            }
            fan_hir::HirTopItem::Class { class_index } => {
                let class = program.classes.get(*class_index).ok_or_else(|| {
                    format!("top_order 的模型下标 {class_index} 超出 classes 范围")
                })?;
                let index = classes.len() as u16;
                classes.push(ClassChunk {
                    name: class.name.clone(),
                    fields: class
                        .fields
                        .iter()
                        .map(|field| field.name.clone())
                        .collect(),
                    embeds: class.embeds.clone(),
                    native_name: class.native.as_ref().map(|native| native.spec.clone()),
                    field_aliases: class
                        .fields
                        .iter()
                        .map(|field| field.native_alias.clone())
                        .collect(),
                });
                entry.emit(Opcode::BindClass(index));
                let slot = scopes.declare_or_reuse_root(&class.name);
                entry.emit(Opcode::StoreLocal(slot));
            }
            fan_hir::HirTopItem::Interface { interface_index } => {
                let interface = program.interfaces.get(*interface_index).ok_or_else(|| {
                    format!("top_order 的接口下标 {interface_index} 超出 interfaces 范围")
                })?;
                let methods = interface
                    .methods
                    .iter()
                    .map(|method| InterfaceMethodChunk {
                        name: method.name.clone(),
                        param_types: method
                            .params
                            .iter()
                            .map(|param| param.type_name.clone())
                            .collect(),
                        return_types: method.return_types.clone(),
                    })
                    .collect();
                interfaces.push(InterfaceChunk {
                    name: interface.name.clone(),
                    embeds: interface.embeds.clone(),
                    methods,
                });
                let nil = entry.add_constant(ConstValue::Nil);
                entry.emit(Opcode::Const(nil));
                let slot = scopes.declare_or_reuse_root(&interface.name);
                entry.emit(Opcode::StoreLocal(slot));
            }
            fan_hir::HirTopItem::Method { method_index } => {
                let method = program.methods.get(*method_index).ok_or_else(|| {
                    format!("top_order 的方法下标 {method_index} 超出 methods 范围")
                })?;
                let function_index = compile_function(
                    &method.function,
                    Some((&method.class_name, &method.receiver_name)),
                    &ctx.native_aliases,
                    &functions,
                    Rc::clone(&mixfix_calls),
                    Rc::clone(&tags),
                    &ctx.available_named_types,
                    &mut scopes,
                )?;
                methods.push(MethodChunk {
                    class_name: method.class_name.clone(),
                    method_name: method.function.name.clone(),
                    function_index,
                    primitive: false,
                });
                // 与 AST 直降一致：方法闭包只用于捕获/方法表关联，不绑定模块槽，随即丢弃。
                entry.emit(Opcode::MakeClosure(function_index));
                entry.emit(Opcode::Pop);
            }
            fan_hir::HirTopItem::ExtensionMethod {
                extension_method_index,
            } => {
                let method = program.extension_methods.get(*extension_method_index).ok_or_else(|| {
                    format!(
                        "top_order 的扩展方法下标 {extension_method_index} 超出 extension_methods 范围"
                    )
                })?;
                let function_index = compile_function(
                    &method.function,
                    Some((&method.target_name, &method.receiver_name)),
                    &ctx.native_aliases,
                    &functions,
                    Rc::clone(&mixfix_calls),
                    Rc::clone(&tags),
                    &ctx.available_named_types,
                    &mut scopes,
                )?;
                methods.push(MethodChunk {
                    class_name: method.target_name.clone(),
                    method_name: method.function.name.clone(),
                    function_index,
                    primitive: method.primitive,
                });
                // 扩展方法共用相同入口；VM 链接时依据 MethodChunk.primitive 与命名类型登记。
                entry.emit(Opcode::MakeClosure(function_index));
                entry.emit(Opcode::Pop);
            }
            fan_hir::HirTopItem::NamedType { named_type_index } => {
                let named_type = program
                    .named_types
                    .get(*named_type_index)
                    .expect("第一遍已确认命名类型下标有效");
                // 类型声明不发指令、不占根槽；只推进后续入口表达式的构造识别时序。
                ctx.available_named_types.insert(named_type.name.clone());
            }
            fan_hir::HirTopItem::Entry(index) => {
                let stmt = program
                    .entry
                    .get(*index)
                    .expect("top_order 的 entry 索引应有效");
                ctx.lower_entry_stmt(stmt, &mut entry, &mut scopes)?;
            }
        }
    }
    entry.emit(Opcode::Halt);

    let top_slots = scopes.root_slots();
    // 各 compile_function/LowerCtx 持有的 Rc clone 在此后随函数结束释放；直接借表克隆取出，
    // 避免 try_unwrap 对存活弱/强引用计数的依赖（表内容即最终模块段结构）。
    let functions = functions.borrow().clone();
    let mixfix_calls = mixfix_calls.borrow().clone();
    let tag_chunks = tags.borrow().clone();
    Ok(ModuleChunk {
        entry: entry.build(),
        functions,
        classes,
        methods,
        interfaces,
        named_types,
        top_slots,
        exports: program.exports.clone(),
        native_exports: program.native_exports.clone(),
        imports: program.imports.clone(),
        mixfix_calls,
        tags: tag_chunks,
    })
}

/// 编译单个 HIR 函数为 FunctionChunk；`method` 为 `(目标类型名, 接收者名)` 时
/// 额外前置接收者槽，普通模型方法与扩展方法共用该布局。
#[allow(clippy::too_many_arguments)]
fn compile_function(
    func: &fan_hir::HirFunction,
    method: Option<(&str, &str)>,
    native_aliases: &Rc<std::collections::HashMap<String, String>>,
    functions: &Rc<RefCell<Vec<FunctionChunk>>>,
    mixfix_calls: Rc<RefCell<Vec<MixfixChunk>>>,
    tags: Rc<RefCell<Vec<TagChunk>>>,
    available_named_types: &HashSet<String>,
    scopes: &mut LexicalScopes,
) -> HirLowerResult<u16> {
    if method.is_some() && !func.tags.is_empty() {
        return Err("方法标签暂不支持：现有 ApplyTag 不能替换方法表实现".to_string());
    }
    if method.is_some() && (func.native.is_some() || func.mixfix.is_some()) {
        return Err("方法不能是 native 或分段函数".to_string());
    }

    let mut builder = ChunkBuilder::new();
    scopes.begin_function();

    // 显式首参接收者复用槽 0，不占调用实参位；否则保留全部原参数并隐式前置接收者。
    let explicit_self = method
        .and_then(|(_, receiver_name)| func.params.first().map(|p| p.name == receiver_name))
        .unwrap_or(false);
    let body_params: Vec<&fan_hir::HirParam> = if explicit_self {
        func.params.iter().skip(1).collect()
    } else {
        func.params.iter().collect()
    };
    let receiver_name = method.map(|(_, receiver_name)| receiver_name);
    let offset = usize::from(receiver_name.is_some());

    // 参数前置占槽：普通函数从 0 开始；方法槽 0 固定给接收者，其余参数从 1 开始。
    if let Some(name) = receiver_name {
        scopes.declare_at(name, 0);
    }
    let mut fixed_index = offset as u16;
    for param in &body_params {
        if param.variadic {
            let slot = (offset + body_params.len() - 1) as u16;
            scopes.declare_at(&param.name, slot);
        } else {
            scopes.declare_at(&param.name, fixed_index);
            fixed_index += 1;
        }
    }

    // 默认值序言：与 AST 直降逐条同构。方法的 argc 比较与槽位均因接收者偏移 1。
    let mut ctx = LowerCtx::new(
        false,
        Rc::clone(native_aliases),
        Rc::clone(functions),
        mixfix_calls,
        tags,
        available_named_types.clone(),
    );
    for (body_index, param) in body_params.iter().enumerate() {
        if let Some(default) = &param.default {
            let arg_index = offset + body_index;
            builder.emit(Opcode::ArgCount);
            let idx_const = builder.add_constant(ConstValue::Int(arg_index as i64));
            builder.emit(Opcode::Const(idx_const));
            let op = builder.add_constant(ConstValue::Str("小于等于".to_string()));
            builder.emit(Opcode::BinOp(op));
            builder.emit(Opcode::Dup);
            let skip_default = builder.emit(Opcode::JumpIfFalse(0));
            builder.emit(Opcode::Pop); // 缺省路径：弹出比较值副本
            ctx.lower_expr(default, &mut builder, scopes)?;
            let slot = if param.variadic {
                (offset + body_params.len() - 1) as u16
            } else {
                arg_index as u16
            };
            builder.emit(Opcode::StoreLocal(slot));
            builder.patch_jump(skip_default);
            builder.emit(Opcode::Pop); // 已传参路径：弹出原始比较值
        }
    }

    for stmt in &func.body {
        ctx.lower_func_stmt(stmt, &mut builder, scopes)?;
    }

    // 老编译器在函数体末尾补「压入空 + Return」，保证无显式返回也有返回值。
    let nil = builder.add_constant(ConstValue::Nil);
    builder.emit(Opcode::Const(nil));
    builder.emit(Opcode::Return);

    // 分段函数：定义侧签名用于 VM 重载注册；调用侧 MixfixChunk 的签名才留空。
    let mixfix = if method.is_some() {
        None
    } else {
        func.mixfix.as_ref().map(|m| MixfixChunk {
            root: m.root.clone(),
            segments: m.segments.clone(),
            connectors: m.connectors.clone(),
            group_sizes: m.group_sizes.clone(),
            signature: build_mixfix_definition_signature(m, &func.params),
        })
    };

    // 普通函数名对齐 AST 直降：分段函数取各段名拼接；方法使用 `类名#方法名`。
    let chunk_name = if let Some((target_name, _)) = method {
        format!("{}#{}", target_name, func.name)
    } else {
        match &func.mixfix {
            Some(m) => m.segments.join(""),
            None if func.name.is_empty() => "<匿名>".to_string(),
            None => func.name.clone(),
        }
    };

    let fixed_count = offset + body_params.iter().filter(|p| !p.variadic).count();
    let mut params = Vec::with_capacity(body_params.len() + offset);
    let mut param_types = Vec::with_capacity(body_params.len() + offset);
    if let Some(receiver_name) = receiver_name {
        params.push(receiver_name.to_string());
        // 接收者未标注类型（any），接口签名比对时不计入显式参数。
        param_types.push(String::new());
    }
    params.extend(body_params.iter().map(|p| p.name.clone()));
    param_types.extend(body_params.iter().map(|p| p.type_name.clone()));

    let chunk = FunctionChunk {
        name: chunk_name,
        arity: Arity {
            fixed: fixed_count,
            variadic: body_params.iter().any(|p| p.variadic),
            optional: body_params.iter().filter(|p| p.default.is_some()).count(),
        },
        params,
        param_types,
        return_types: func.return_types.clone(),
        body: builder.build(),
        upvalues: scopes.end_function(),
        mixfix,
    };
    // 后序追加：函数体（及其中的嵌套函数）完成后才登记父 chunk。
    let mut table = functions.borrow_mut();
    let index = table.len() as u16;
    table.push(chunk);
    Ok(index)
}

/// 重建分段函数定义的声明期签名，与 parser 的 `build_mixfix_signature` 同构。
/// 参数按各段 group_sizes 依次分组，类型名使用 HIR 已保留的显式声明类型。
fn build_mixfix_definition_signature(
    mixfix: &fan_hir::HirMixfix,
    params: &[fan_hir::HirParam],
) -> String {
    let mut out = String::new();
    let mut index = 0usize;
    for (segment_index, segment) in mixfix.segments.iter().enumerate() {
        out.push_str(&mixfix.connectors[segment_index]);
        out.push_str(segment);
        out.push('(');
        let group_size = mixfix.group_sizes[segment_index];
        for offset in 0..group_size {
            if offset > 0 {
                out.push_str(", ");
            }
            out.push_str(&params[index + offset].type_name);
        }
        out.push(')');
        index += group_size;
    }
    out
}

/// 一个编译中函数的局部作用域与 upvalue 列表；帧 0 是模块入口。
struct LexicalFrame {
    scope: ScopeTracker,
    upvalues: Vec<UpvalueDesc>,
}

/// HIR 后端的跨函数词法栈。块作用域操作只影响当前帧，函数帧提供 parent 捕获链。
struct LexicalScopes {
    frames: Vec<LexicalFrame>,
}

impl LexicalScopes {
    fn new() -> Self {
        Self {
            frames: vec![LexicalFrame {
                scope: ScopeTracker::new(),
                upvalues: Vec::new(),
            }],
        }
    }

    fn begin_function(&mut self) {
        self.frames.push(LexicalFrame {
            scope: ScopeTracker::new(),
            upvalues: Vec::new(),
        });
    }

    fn end_function(&mut self) -> Vec<UpvalueDesc> {
        self.frames.pop().expect("函数帧必须成对结束").upvalues
    }

    fn current(&self) -> &LexicalFrame {
        self.frames.last().expect("至少存在模块根帧")
    }

    fn push_block(&mut self) {
        self.frames.last_mut().expect("根帧存在").scope.push();
    }

    fn current_scope_mut(&mut self) -> &mut ScopeTracker {
        &mut self.frames.last_mut().expect("根帧存在").scope
    }

    fn pop_block(&mut self) {
        self.frames.last_mut().expect("根帧存在").scope.pop();
    }

    fn declare(&mut self, name: &str) -> u16 {
        self.frames
            .last_mut()
            .expect("根帧存在")
            .scope
            .declare(name)
    }

    fn declare_at(&mut self, name: &str, slot: u16) {
        self.frames
            .last_mut()
            .expect("根帧存在")
            .scope
            .declare_at(name, slot);
    }

    fn declare_or_reuse_root(&mut self, name: &str) -> u16 {
        self.frames
            .last_mut()
            .expect("根帧存在")
            .scope
            .declare_or_reuse_root(name)
    }

    /// 只解析当前函数的局部/块作用域，不沿 parent 捕获链查找。
    fn resolve(&self, name: &str) -> Option<u16> {
        self.current().scope.resolve(name)
    }

    fn root_slots(&self) -> Vec<(String, u16)> {
        self.frames[0].scope.root_slots()
    }

    /// 在当前函数登记或复用同名 upvalue，并按需向父帧递归补描述。
    fn resolve_upvalue(&mut self, name: &str) -> Option<u16> {
        let current = self.frames.len() - 1;
        Self::resolve_upvalue_at(&mut self.frames, current, name)
    }

    fn resolve_upvalue_at(frames: &mut [LexicalFrame], current: usize, name: &str) -> Option<u16> {
        if let Some(existing) = frames[current]
            .upvalues
            .iter()
            .position(|up| up.name == name)
        {
            return Some(existing as u16);
        }
        if current == 0 {
            return None;
        }
        let parent = current - 1;
        let (from_local, index) = if let Some(slot) = frames[parent].scope.resolve(name) {
            (true, slot)
        } else {
            (false, Self::resolve_upvalue_at(frames, parent, name)?)
        };
        let index_in_current = frames[current].upvalues.len() as u16;
        frames[current].upvalues.push(UpvalueDesc {
            name: name.to_string(),
            from_local,
            index,
        });
        Some(index_in_current)
    }
}

/// 降级上下文：区分模块入口与函数体（决定表达式语句是否 Pop）。
struct LowerCtx {
    in_module: bool,
    /// native 别名表（凡语名 → Runtime 原生 spec），按名调用命中时改写为 CallNative。
    native_aliases: Rc<std::collections::HashMap<String, String>>,
    /// 模块内共享函数表；嵌套函数先于父函数入表。
    functions: Rc<RefCell<Vec<FunctionChunk>>>,
    /// 模块级分段调用段结构表，跨全部函数共享，MixfixCall 以索引引用（与老编译器同构）。
    mixfix_calls: Rc<RefCell<Vec<MixfixChunk>>>,
    /// 模块级标签表，跨函数与声明共享，ApplyTag 以索引引用。
    tags: Rc<RefCell<Vec<TagChunk>>>,
    /// 当前编译点之前已经声明的命名类型；函数保存顶层时序快照，入口随声明逐项推进。
    available_named_types: HashSet<String>,
    /// 嵌套循环的跳转回填栈，与 AST 直降编译器的 LoopCtx 同构。
    loops: Vec<LoopCtx>,
    /// `通过 模块` 的嵌套作用域栈，仅影响裸名字读取。
    through_modules: Vec<String>,
}

/// 一个循环的控制流回填点（待回填跳转指令的字节偏移）。
struct LoopCtx {
    /// 循环内 `跳出` 的跳转偏移，循环结束时统一回填到出口。
    breaks: Vec<usize>,
    /// `继续` 的跳转偏移，回填到循环的条件/步进起点。
    continues: Vec<usize>,
}

/// Defer 调用在执行期重新降级的 callee；实参已在外层帧提前提升。
enum DeferCallee<'a> {
    Ident(&'a str),
    Member {
        object: &'a HirExpr,
        name: &'a str,
        pos: fan_ast::Position,
    },
    Expr(&'a HirExpr),
}

impl LowerCtx {
    fn new(
        in_module: bool,
        native_aliases: Rc<std::collections::HashMap<String, String>>,
        functions: Rc<RefCell<Vec<FunctionChunk>>>,
        mixfix_calls: Rc<RefCell<Vec<MixfixChunk>>>,
        tags: Rc<RefCell<Vec<TagChunk>>>,
        available_named_types: HashSet<String>,
    ) -> Self {
        LowerCtx {
            in_module,
            native_aliases,
            functions,
            mixfix_calls,
            tags,
            available_named_types,
            loops: Vec::new(),
            through_modules: Vec::new(),
        }
    }

    /// 模块入口语句降级。
    fn lower_entry_stmt(
        &mut self,
        stmt: &HirStmt,
        builder: &mut ChunkBuilder,
        scope: &mut LexicalScopes,
    ) -> HirLowerResult<()> {
        self.lower_stmt(stmt, builder, scope)
    }

    /// 函数体语句降级。
    fn lower_func_stmt(
        &mut self,
        stmt: &HirStmt,
        builder: &mut ChunkBuilder,
        scope: &mut LexicalScopes,
    ) -> HirLowerResult<()> {
        self.lower_stmt(stmt, builder, scope)
    }

    /// 把函数声明上的全部标签按顺序登记并应用到已绑定槽位。
    fn emit_apply_tags(
        &mut self,
        tags: &[fan_hir::HirTag],
        slot: u16,
        builder: &mut ChunkBuilder,
        scope: &mut LexicalScopes,
    ) -> HirLowerResult<()> {
        for tag in tags {
            if tag.positional.len() > 1 {
                return Err("标签未命名参数最多一个".to_string());
            }
            let mut argc: u8 = 0;
            if let Some(first) = tag.positional.first() {
                self.lower_expr(first, builder, scope)?;
                argc += 1;
            }
            for arg in &tag.named {
                self.lower_expr(&arg.value, builder, scope)?;
                argc += 1;
            }
            let index = {
                let mut table = self.tags.borrow_mut();
                let index = table.len() as u16;
                table.push(TagChunk {
                    name: tag.type_name.clone(),
                    named_names: tag.named.iter().map(|arg| arg.name.clone()).collect(),
                    has_positional: !tag.positional.is_empty(),
                });
                index
            };
            builder.emit(Opcode::ApplyTag(index, slot, argc));
        }
        Ok(())
    }

    /// 降低单变量显式声明或无关键字隐式赋值。
    fn lower_single_declaration(
        &mut self,
        name: &str,
        value: &HirExpr,
        is_explicit: bool,
        builder: &mut ChunkBuilder,
        scope: &mut LexicalScopes,
    ) -> HirLowerResult<()> {
        let declaration_tags = if let HirExpr::Function { function, .. } = value {
            self.lower_function_value(function, builder, scope, true)?;
            function.tags.as_slice()
        } else {
            self.lower_expr(value, builder, scope)?;
            &[]
        };
        // 与 AST VarDecl 一致：隐式赋值先写已有局部或 upvalue，两者都未命中时
        // 才声明新槽；显式声明始终走 declare_or_reuse_root。
        if !is_explicit {
            if let Some(slot) = scope.resolve(name) {
                builder.emit(Opcode::StoreLocal(slot));
                self.emit_apply_tags(declaration_tags, slot, builder, scope)?;
                return Ok(());
            }
            if let Some(upvalue) = scope.resolve_upvalue(name) {
                if !declaration_tags.is_empty() {
                    return Err(format!(
                        "带标签函数 {name} 命中外层 upvalue：ApplyTag 暂不能写回 upvalue"
                    ));
                }
                builder.emit(Opcode::StoreUpvalue(upvalue));
                return Ok(());
            }
        }
        let slot = scope.declare_or_reuse_root(name);
        builder.emit(Opcode::StoreLocal(slot));
        self.emit_apply_tags(declaration_tags, slot, builder, scope)?;
        Ok(())
    }

    fn lower_stmt(
        &mut self,
        stmt: &HirStmt,
        builder: &mut ChunkBuilder,
        scope: &mut LexicalScopes,
    ) -> HirLowerResult<()> {
        match stmt {
            HirStmt::Let { name, value, .. } => {
                self.lower_single_declaration(name, value, true, builder, scope)
            }
            HirStmt::ImplicitAssign { name, value, .. } => {
                self.lower_single_declaration(name, value, false, builder, scope)
            }
            HirStmt::NoInitDecl { name, .. } => {
                let nil = builder.add_constant(ConstValue::Nil);
                builder.emit(Opcode::Const(nil));
                let slot = scope.declare_or_reuse_root(name);
                builder.emit(Opcode::StoreLocal(slot));
                Ok(())
            }
            HirStmt::Assign { name, value, .. } => {
                self.lower_expr(value, builder, scope)?;
                self.emit_store_name(name, builder, scope);
                Ok(())
            }
            HirStmt::CompoundAssign {
                target, op, value, ..
            } => {
                match op.as_str() {
                    "加" | "减" | "乘" | "除" => {}
                    other => return Err(format!("未知复合赋值运算符：{other}")),
                }
                match &**target {
                    HirExpr::Ident { name, .. } => {
                        // 标识符保持原有名字读写：先读旧值，再降级右值并运算，最后写回。
                        self.emit_load_name(name, builder, scope);
                        self.lower_expr(value, builder, scope)?;
                        let op_idx = builder.add_constant(ConstValue::Str(op.clone()));
                        builder.emit(Opcode::BinOp(op_idx));
                        self.emit_store_name(name, builder, scope);
                        Ok(())
                    }
                    HirExpr::Member { .. } | HirExpr::Index { .. } => {
                        scope.push_block();
                        let result =
                            self.lower_addressed_compound_assign(target, op, value, builder, scope);
                        scope.pop_block();
                        result
                    }
                    _ => Err("复合赋值读改写仅支持标识符、字段或下标目标".to_string()),
                }
            }
            HirStmt::Expr(expr) => {
                self.lower_expr(expr, builder, scope)?;
                // 函数体内表达式值丢弃；模块入口保留末值（与老编译器 in_module 规则一致）。
                if !self.in_module {
                    builder.emit(Opcode::Pop);
                }
                Ok(())
            }
            // AST 的 Stmt::Spawn 不经过 Stmt::Expr，因此这里不补 Pop。
            HirStmt::Spawn { call, .. } => self.lower_spawn_call(call, builder, scope),
            HirStmt::Defer { call, pos } => self.lower_defer(call, *pos, builder, scope),
            HirStmt::Return(values, _pos) => {
                match values.as_slice() {
                    [] => {
                        let nil = builder.add_constant(ConstValue::Nil);
                        builder.emit(Opcode::Const(nil));
                        builder.emit(Opcode::Return);
                    }
                    // 单值：局部标识符走 ReturnLocal（对齐老编译器的 defer 语义）。
                    [HirExpr::Ident { name, .. }] => {
                        if let Some(slot) = scope.resolve(name) {
                            builder.emit(Opcode::ReturnLocal(slot));
                        } else {
                            self.emit_load_name(name, builder, scope);
                            builder.emit(Opcode::Return);
                        }
                    }
                    [single] => {
                        self.lower_expr(single, builder, scope)?;
                        builder.emit(Opcode::Return);
                    }
                    many => {
                        for e in many {
                            self.lower_expr(e, builder, scope)?;
                        }
                        builder.emit(Opcode::BuildTuple(many.len() as u16));
                        builder.emit(Opcode::Return);
                    }
                }
                Ok(())
            }
            // 独立块：进块 push 作用域、逐条降级、出块 pop（槽位只增不复用）。
            HirStmt::Block(stmts) => self.lower_block(stmts, builder, scope),
            HirStmt::If {
                branches,
                else_,
                pos: _,
            } => {
                let mut end_jumps = Vec::new();
                let branch_count = branches.len();
                for (idx, branch) in branches.iter().enumerate() {
                    self.lower_expr(&branch.condition, builder, scope)?;
                    let jump_if_false = builder.emit(Opcode::JumpIfFalse(0));
                    builder.emit(Opcode::Pop); // 弹出条件值
                    self.lower_block(&branch.body, builder, scope)?;
                    if idx + 1 < branch_count || else_.is_some() {
                        end_jumps.push(builder.emit(Opcode::Jump(0)));
                    }
                    builder.patch_jump(jump_if_false);
                }
                if let Some(else_block) = else_ {
                    self.lower_block(else_block, builder, scope)?;
                }
                for jump in end_jumps {
                    builder.patch_jump(jump);
                }
                Ok(())
            }
            HirStmt::While {
                condition,
                body,
                pos: _,
            } => {
                let loop_start = builder.code_len();
                self.loops.push(LoopCtx {
                    breaks: Vec::new(),
                    continues: Vec::new(),
                });
                self.lower_expr(condition, builder, scope)?;
                let exit = builder.emit(Opcode::JumpIfFalse(0));
                builder.emit(Opcode::Pop);
                self.lower_block(body, builder, scope)?;
                builder.emit(Opcode::Jump(loop_start as u32));
                builder.patch_jump(exit);
                builder.emit(Opcode::Pop); // 退出时弹出条件假值
                let after_pop = builder.code_len();
                let ctx = self.loops.pop().expect("循环上下文存在");
                for jump in ctx.continues {
                    builder.patch_jump_to(jump, loop_start);
                }
                for jump in ctx.breaks {
                    builder.patch_jump_to(jump, after_pop);
                }
                Ok(())
            }
            HirStmt::Repeat {
                body,
                until,
                pos: _,
            } => {
                let loop_start = builder.code_len();
                self.loops.push(LoopCtx {
                    breaks: Vec::new(),
                    continues: Vec::new(),
                });
                // 体先执行；体（含 break）运行时栈上尚无布尔残留。
                self.lower_block(body, builder, scope)?;
                let cond_start = builder.code_len();
                self.lower_expr(until, builder, scope)?;
                let exit = builder.emit(Opcode::JumpIfTrue(0));
                builder.emit(Opcode::Pop);
                builder.emit(Opcode::Jump(loop_start as u32));
                builder.patch_jump(exit);
                builder.emit(Opcode::Pop);
                let after_pop = builder.code_len();
                let ctx = self.loops.pop().expect("循环上下文存在");
                for jump in ctx.continues {
                    builder.patch_jump_to(jump, cond_start);
                }
                for jump in ctx.breaks {
                    builder.patch_jump_to(jump, after_pop);
                }
                Ok(())
            }
            HirStmt::Break(_) => {
                let ctx = self
                    .loops
                    .last_mut()
                    .ok_or_else(|| "跳出 只能出现在循环内".to_string())?;
                ctx.breaks.push(builder.emit(Opcode::Jump(0)));
                Ok(())
            }
            HirStmt::Continue(_) => {
                let ctx = self
                    .loops
                    .last_mut()
                    .ok_or_else(|| "继续 只能出现在循环内".to_string())?;
                ctx.continues.push(builder.emit(Opcode::Jump(0)));
                Ok(())
            }
            HirStmt::Times {
                count,
                body,
                pos: _,
            } => self.lower_times(count, body, builder, scope),
            HirStmt::Switch {
                subject,
                branches,
                pos: _,
            } => self.lower_switch(subject, branches, builder, scope),
            HirStmt::ForEach {
                iterable,
                element,
                index,
                body,
                pos: _,
            } => self.lower_foreach(iterable, element, index.as_deref(), body, builder, scope),
            HirStmt::FieldAssign {
                object,
                name,
                value,
                pos: _,
            } => {
                // 栈序对齐 compile_stmt：object 先、value 后，发 SetMember。
                self.lower_expr(object, builder, scope)?;
                self.lower_expr(value, builder, scope)?;
                let idx = builder.add_constant(ConstValue::Str(name.clone()));
                builder.emit(Opcode::SetMember(idx));
                Ok(())
            }
            HirStmt::IndexAssign {
                target,
                index,
                value,
                pos: _,
            } => {
                // target、index、value 依次压栈，发无操作数 SetIndex。
                self.lower_expr(target, builder, scope)?;
                self.lower_expr(index, builder, scope)?;
                self.lower_expr(value, builder, scope)?;
                builder.emit(Opcode::SetIndex);
                Ok(())
            }
            HirStmt::MultiDecl { names, value, .. } => {
                // 空元组无初值：逐名逆序压 Nil + 声明槽位 + StoreLocal（对齐老 is_empty_tuple）。
                let is_empty_tuple = matches!(
                    value,
                    HirExpr::Tuple { elements, .. } if elements.is_empty()
                );
                if is_empty_tuple {
                    let nil = builder.add_constant(ConstValue::Nil);
                    for name in names.iter().rev() {
                        let slot = scope.declare(name);
                        builder.emit(Opcode::Const(nil));
                        builder.emit(Opcode::StoreLocal(slot));
                    }
                    return Ok(());
                }
                // 有值：降级右侧后 UnpackTuple，再逆序声明并 StoreLocal。
                self.lower_expr(value, builder, scope)?;
                builder.emit(Opcode::UnpackTuple(names.len() as u16));
                for name in names.iter().rev() {
                    let slot = scope.declare(name);
                    builder.emit(Opcode::StoreLocal(slot));
                }
                Ok(())
            }
            HirStmt::MultiAssign { names, value, .. } => {
                // 降级右侧后 UnpackTuple，逆序按名写入（命中局部 StoreLocal，否则 StoreGlobal）。
                self.lower_expr(value, builder, scope)?;
                builder.emit(Opcode::UnpackTuple(names.len() as u16));
                for name in names.iter().rev() {
                    self.emit_store_name(name, builder, scope);
                }
                Ok(())
            }
            HirStmt::Import { path, name, .. } => {
                // 与 AST 直降 compile_stmt 的 Import 臂逐条同构：path/name 入常量池，
                // 发 ImportNames，再声明别名槽并 StoreLocal；无 Pop（模块对象被 StoreLocal 消费）。
                let path_idx = builder.add_constant(ConstValue::Str(path.clone()));
                let name_idx = builder.add_constant(ConstValue::Str(name.clone()));
                builder.emit(Opcode::ImportNames(path_idx, name_idx));
                let slot = scope.declare(name);
                builder.emit(Opcode::StoreLocal(slot));
                Ok(())
            }
        }
    }

    /// 降级 `重复 N 次`：计数存入当前作用域的隐藏槽，每轮 `<=0` 判断、`-1` 递减
    /// （与 AST 直降 compile_times 逐指令同构，不额外 push 作用域、不新增 opcode）。
    fn lower_times(
        &mut self,
        count: &HirExpr,
        body: &[HirStmt],
        builder: &mut ChunkBuilder,
        scope: &mut LexicalScopes,
    ) -> HirLowerResult<()> {
        // 次数只求值一次，存入当前作用域的固定名隐藏槽（对用户不可见）。
        self.lower_expr(count, builder, scope)?;
        let counter = scope.declare("__times_counter__");
        builder.emit(Opcode::StoreLocal(counter));

        let loop_start = builder.code_len();
        self.loops.push(LoopCtx {
            breaks: Vec::new(),
            continues: Vec::new(),
        });
        // 退出判断：counter <= 0。
        builder.emit(Opcode::LoadLocal(counter));
        let zero = builder.add_constant(ConstValue::Int(0));
        builder.emit(Opcode::Const(zero));
        let le_op = builder.add_constant(ConstValue::Str("小于等于".to_string()));
        builder.emit(Opcode::BinOp(le_op));
        let exit = builder.emit(Opcode::JumpIfTrue(0));
        builder.emit(Opcode::Pop);

        self.lower_block(body, builder, scope)?;

        // Continue 跳过 body 剩余语句，但仍须消耗本轮计数。
        let continue_target = builder.code_len();
        // 递减：counter = counter - 1。
        builder.emit(Opcode::LoadLocal(counter));
        let one = builder.add_constant(ConstValue::Int(1));
        builder.emit(Opcode::Const(one));
        let sub_op = builder.add_constant(ConstValue::Str("减".to_string()));
        builder.emit(Opcode::BinOp(sub_op));
        builder.emit(Opcode::StoreLocal(counter));
        builder.emit(Opcode::Jump(loop_start as u32));

        builder.patch_jump(exit);
        builder.emit(Opcode::Pop); // 退出时弹出条件真值
        let after_pop = builder.code_len();
        let ctx = self.loops.pop().expect("循环上下文存在");
        for jump in ctx.continues {
            builder.patch_jump_to(jump, continue_target);
        }
        for jump in ctx.breaks {
            builder.patch_jump_to(jump, after_pop);
        }
        Ok(())
    }

    /// 降级 `遍历 集合 中的 元素 [序号]`：可迭代对象与计数器存隐藏槽，ForStep 在
    /// 运行期按动态类型推进并绑定迭代变量（与 AST 直降 compile_foreach 逐指令同构）。
    fn lower_foreach(
        &mut self,
        iterable: &HirExpr,
        element: &str,
        index: Option<&str>,
        body: &[HirStmt],
        builder: &mut ChunkBuilder,
        scope: &mut LexicalScopes,
    ) -> HirLowerResult<()> {
        // 按 iterable 的 HIR 变体选静态类型标签，与 AST 直降 compile_foreach 同规则：
        // 数组字面量→ARRAY、字符串/字符→STRING、字典→DICT，其余（标识符/调用等）→DYNAMIC。
        let tag = match iterable {
            HirExpr::Array { .. } => FOR_TAG_ARRAY,
            HirExpr::Str(..) | HirExpr::Char(..) => FOR_TAG_STRING,
            HirExpr::Dict { .. } => FOR_TAG_DICT,
            _ => FOR_TAG_DYNAMIC,
        };

        // 求值可迭代对象并保存到隐藏槽。
        self.lower_expr(iterable, builder, scope)?;
        let iter_slot = scope.declare("__foreach_iter__");
        builder.emit(Opcode::StoreLocal(iter_slot));
        let counter_slot = scope.declare("__foreach_counter__");
        let zero = builder.add_constant(ConstValue::Int(0));
        builder.emit(Opcode::Const(zero));
        builder.emit(Opcode::StoreLocal(counter_slot));

        // 先在当前作用域分配迭代变量槽位，再推进循环体作用域让名字在体内可见，
        // 退出循环后这些名字不可见（与树遍历求值器的作用域一致）。
        let elem_slot = scope.declare(element);
        let index_slot = match index {
            Some(name) => scope.declare(name),
            None => FOR_NO_INDEX_SLOT,
        };
        scope.push_block();
        scope.declare_at(element, elem_slot);
        if let Some(name) = index {
            scope.declare_at(name, index_slot);
        }

        let loop_start = builder.code_len();
        self.loops.push(LoopCtx {
            breaks: Vec::new(),
            continues: Vec::new(),
        });
        builder.emit(Opcode::ForStep(
            tag,
            iter_slot,
            counter_slot,
            elem_slot,
            index_slot,
        ));
        let exit = builder.emit(Opcode::JumpIfFalse(0));
        builder.emit(Opcode::Pop); // 弹出“还有下一轮”的真值
                                   // 作用域 push/pop 已由 ForEach 手动管理，body 不走 lower_block。
        for stmt in body {
            self.lower_stmt(stmt, builder, scope)?;
        }
        scope.pop_block();
        builder.emit(Opcode::Jump(loop_start as u32));

        builder.patch_jump(exit);
        builder.emit(Opcode::Pop); // 退出时弹出假值
        let after_pop = builder.code_len();
        let ctx = self.loops.pop().expect("循环上下文存在");
        for jump in ctx.continues {
            builder.patch_jump_to(jump, loop_start);
        }
        for jump in ctx.breaks {
            builder.patch_jump_to(jump, after_pop);
        }
        Ok(())
    }

    /// 降级 `判断`：subject 只求值一次存入合成槽，三类分支翻译为线性分支链
    /// （与 AST 直降 compile_switch 逐指令同构）。
    fn lower_switch(
        &mut self,
        subject: &Option<HirExpr>,
        branches: &[fan_hir::HirSwitchBranch],
        builder: &mut ChunkBuilder,
        scope: &mut LexicalScopes,
    ) -> HirLowerResult<()> {
        // subject 只求值一次，存入编译器合成局部槽（独立作用域，名字对用户不可见）。
        scope.push_block();
        let subject_name = match subject {
            Some(expr) => {
                let name = format!("$判断目标@{:x}", builder.code_len());
                let slot = scope.declare(&name);
                self.lower_expr(expr, builder, scope)?;
                builder.emit(Opcode::StoreLocal(slot));
                Some(name)
            }
            None => None,
        };

        let has_default = branches
            .iter()
            .any(|b| matches!(b.kind, HirSwitchKind::Default));
        let mut end_jumps = Vec::new();

        for branch in branches {
            if matches!(branch.kind, HirSwitchKind::Default) {
                continue;
            }
            match &branch.kind {
                HirSwitchKind::Guard(condition) => {
                    self.lower_expr(condition, builder, scope)?;
                }
                HirSwitchKind::Match(candidates) => {
                    let subject_name = subject_name
                        .as_ref()
                        .ok_or_else(|| "判断 值匹配分支缺少匹配对象".to_string())?;
                    let eq_op = builder.add_constant(ConstValue::Str("等于".to_string()));
                    let mut short_circuit = Vec::new();
                    for (i, candidate) in candidates.iter().enumerate() {
                        if i > 0 {
                            // 前一个比较为假时弹出假值继续算下一候选；为真则跳过后续比较。
                            short_circuit.push(builder.emit(Opcode::JumpIfTrue(0)));
                            builder.emit(Opcode::Pop);
                        }
                        self.emit_load_name(subject_name, builder, scope);
                        self.lower_expr(candidate, builder, scope)?;
                        builder.emit(Opcode::BinOp(eq_op));
                    }
                    // 短路真跳转全部落到栈顶这个最终布尔上。
                    for j in short_circuit {
                        builder.patch_jump(j);
                    }
                }
                HirSwitchKind::Default => unreachable!("default 已在上方跳过"),
            }
            let skip_body = builder.emit(Opcode::JumpIfFalse(0));
            builder.emit(Opcode::Pop);
            self.lower_block(&branch.body, builder, scope)?;
            end_jumps.push(builder.emit(Opcode::Jump(0)));
            builder.patch_jump(skip_body);
            builder.emit(Opcode::Pop);
        }

        if has_default {
            let default = branches
                .iter()
                .find(|b| matches!(b.kind, HirSwitchKind::Default))
                .expect("已确认存在 default 分支");
            self.lower_block(&default.body, builder, scope)?;
        }
        for j in end_jumps {
            builder.patch_jump(j);
        }
        scope.pop_block();
        Ok(())
    }

    /// 块降级：进入 push 作用域、逐条降级、退出 pop（与 AST 直降 compile_block 同构）。
    fn lower_block(
        &mut self,
        stmts: &[HirStmt],
        builder: &mut ChunkBuilder,
        scope: &mut LexicalScopes,
    ) -> HirLowerResult<()> {
        scope.push_block();
        for s in stmts {
            self.lower_stmt(s, builder, scope)?;
        }
        scope.pop_block();
        Ok(())
    }

    /// 降级 `启动 调用(...)`：与 AST compile_spawn_expr 一致，实参先入栈，
    /// 再压 callee，最后发 Spawn(argc)。不能复用普通 Call 的 native/mixfix/
    /// 命名类型构造分派，也不能以 Call 或 CallMarked 收尾。
    fn lower_spawn_call(
        &mut self,
        call: &HirExpr,
        builder: &mut ChunkBuilder,
        scope: &mut LexicalScopes,
    ) -> HirLowerResult<()> {
        let argc = match call {
            HirExpr::Call { name, args, .. } => {
                if args.iter().any(|a| matches!(a, HirExpr::Spread { .. })) {
                    return Err("启动 派生协程暂不支持展开实参 ...".to_string());
                }
                for arg in args {
                    self.lower_expr(arg, builder, scope)?;
                }
                self.emit_load_name(name, builder, scope);
                args.len()
            }
            HirExpr::MethodCall {
                receiver,
                name,
                args,
                ..
            } => {
                if args.iter().any(|a| matches!(a, HirExpr::Spread { .. })) {
                    return Err("启动 派生协程暂不支持展开实参 ...".to_string());
                }
                for arg in args {
                    self.lower_expr(arg, builder, scope)?;
                }
                self.lower_expr(receiver, builder, scope)?;
                let idx = builder.add_constant(ConstValue::Str(name.clone()));
                builder.emit(Opcode::GetMember(idx));
                args.len()
            }
            _ => return Err("启动 后必须是函数调用".to_string()),
        };
        builder.emit(Opcode::Spawn(argc as u8));
        Ok(())
    }

    /// 分段调用的共同降级：只按源码顺序编译实参，登记模块级段结构表，
    /// 最后发 MixfixCall。Ident 与 Member callee 共用；Member receiver 不编译，
    /// 与 AST 直降 compile_call 在普通 callee 分派前返回的行为一致。
    fn lower_mixfix_call(
        &mut self,
        info: &HirMixfix,
        args: &[HirExpr],
        builder: &mut ChunkBuilder,
        scope: &mut LexicalScopes,
    ) -> HirLowerResult<()> {
        if args.iter().any(|a| matches!(a, HirExpr::Spread { .. })) {
            return Err("分段函数调用不支持展开参数 ...".to_string());
        }
        let chunk_info = MixfixChunk {
            root: info.root.clone(),
            segments: info.segments.clone(),
            connectors: info.connectors.clone(),
            group_sizes: info.group_sizes.clone(),
            signature: String::new(),
        };
        let info_index = {
            let mut table = self.mixfix_calls.borrow_mut();
            if let Some(existing) = table.iter().position(|m| {
                m.segments == chunk_info.segments
                    && m.connectors == chunk_info.connectors
                    && m.group_sizes == chunk_info.group_sizes
            }) {
                existing as u16
            } else {
                let idx = table.len() as u16;
                table.push(chunk_info);
                idx
            }
        };
        for arg in args {
            self.lower_expr(arg, builder, scope)?;
        }
        builder.emit(Opcode::MixfixCall(info_index, args.len() as u8));
        Ok(())
    }

    /// 在临时子作用域中降低 Member/Index 复合赋值；作用域由调用方弹出。
    fn lower_addressed_compound_assign(
        &mut self,
        target: &HirExpr,
        op: &str,
        value: &HirExpr,
        builder: &mut ChunkBuilder,
        scope: &mut LexicalScopes,
    ) -> HirLowerResult<()> {
        let (address, member_name) = self.lower_rmw_address(target, builder, scope)?;
        address.emit_get(builder, member_name);
        self.lower_expr(value, builder, scope)?;
        let op_idx = builder.add_constant(ConstValue::Str(op.to_string()));
        builder.emit(Opcode::BinOp(op_idx));
        let new_slot = allocate_new(scope.current_scope_mut());
        builder.emit(Opcode::StoreLocal(new_slot));
        address.emit_set(builder, new_slot, member_name);
        Ok(())
    }

    /// 在临时子作用域中降低 Member/Index Update；作用域由调用方弹出。
    fn lower_addressed_update(
        &mut self,
        target: &HirExpr,
        op: &str,
        prefix: bool,
        builder: &mut ChunkBuilder,
        scope: &mut LexicalScopes,
    ) -> HirLowerResult<()> {
        let (address, member_name) = self.lower_rmw_address(target, builder, scope)?;
        address.emit_get(builder, member_name);
        let old_slot = allocate_old(scope.current_scope_mut());
        builder.emit(Opcode::StoreLocal(old_slot));

        builder.emit(Opcode::LoadLocal(old_slot));
        let one = builder.add_constant(ConstValue::Int(1));
        builder.emit(Opcode::Const(one));
        let op_idx = builder.add_constant(ConstValue::Str(op.to_string()));
        builder.emit(Opcode::BinOp(op_idx));
        let new_slot = allocate_new(scope.current_scope_mut());
        builder.emit(Opcode::StoreLocal(new_slot));

        address.emit_set(builder, new_slot, member_name);
        builder.emit(Opcode::LoadLocal(if prefix { new_slot } else { old_slot }));
        Ok(())
    }

    /// 只求值一次目标地址并保存到与 AST 直降相同顺序的合成槽。
    fn lower_rmw_address(
        &mut self,
        target: &HirExpr,
        builder: &mut ChunkBuilder,
        scope: &mut LexicalScopes,
    ) -> HirLowerResult<(AddressSlots, Option<u16>)> {
        match target {
            HirExpr::Member { object, name, .. } => {
                let address = AddressSlots::allocate(scope.current_scope_mut(), false);
                let AddressSlots::Member { object: slot } = address else {
                    unreachable!("Member 目标必须分配 object 槽");
                };
                self.lower_expr(object, builder, scope)?;
                builder.emit(Opcode::StoreLocal(slot));
                let name_idx = builder.add_constant(ConstValue::Str(name.clone()));
                Ok((address, Some(name_idx)))
            }
            HirExpr::Index { target, index, .. } => {
                let address = AddressSlots::allocate(scope.current_scope_mut(), true);
                let AddressSlots::Index {
                    container,
                    index: index_slot,
                } = address
                else {
                    unreachable!("Index 目标必须分配 container/index 槽");
                };
                self.lower_expr(target, builder, scope)?;
                builder.emit(Opcode::StoreLocal(container));
                self.lower_expr(index, builder, scope)?;
                builder.emit(Opcode::StoreLocal(index_slot));
                Ok((address, None))
            }
            _ => Err("读改写地址仅支持字段或下标目标".to_string()),
        }
    }

    fn lower_expr(
        &mut self,
        expr: &HirExpr,
        builder: &mut ChunkBuilder,
        scope: &mut LexicalScopes,
    ) -> HirLowerResult<()> {
        match expr {
            HirExpr::Int(value, _pos) => {
                let idx = builder.add_constant(ConstValue::Int(*value));
                builder.emit(Opcode::Const(idx));
                Ok(())
            }
            HirExpr::Ident { name, .. } => {
                self.emit_load_name(name, builder, scope);
                Ok(())
            }
            HirExpr::Call {
                name, args, mixfix, ..
            } => {
                // 分段（mixfix）调用最优先：段结构在编译期确定，登记模块表后发 MixfixCall，
                // 不走 native/普通分派。与 AST 直降 compile_call 的 mixfix 臂同构。
                if let Some(info) = mixfix {
                    return self.lower_mixfix_call(info, args, builder, scope);
                }
                // AST 在命名类型/native 分派前先判断名字是否已绑定；这个查询也会
                // 为顶层函数等根绑定登记 upvalue，即使随后走 CallNative 而不压 callee。
                let bound = scope.resolve(name).is_some() || scope.resolve_upvalue(name).is_some();
                // 异常控制流关键字与 AST compile_call 同构：仅在名字未被局部/upvalue
                // 绑定时生效，用户自定义同名函数优先。Defer 的专用 callee 路径不经过这里。
                if !bound && name == "恢复" {
                    if !args.is_empty() {
                        return Err("恢复 不接受参数".to_string());
                    }
                    builder.emit(Opcode::Recover);
                    return Ok(());
                }
                if !bound && name == "崩溃了" {
                    if args.len() != 1 {
                        return Err(format!(
                            "崩溃了 需要 1 个参数（错误描述），实际 {} 个",
                            args.len()
                        ));
                    }
                    self.lower_expr(&args[0], builder, scope)?;
                    builder.emit(Opcode::Throw);
                    return Ok(());
                }
                // 命名类型构造：类型名不是运行期 callee。参数/局部/捕获绑定优先；
                // native 别名在 AST 根作用域中已函数提升，也属于同名值绑定。
                if self.available_named_types.contains(name)
                    && !bound
                    && !self.native_aliases.contains_key(name)
                {
                    if args.len() != 1 {
                        return Err(format!(
                            "命名类型 {name} 构造需要恰好 1 个参数，实际 {} 个",
                            args.len()
                        ));
                    }
                    if matches!(&args[0], HirExpr::Spread { .. }) {
                        return Err("命名类型构造暂不支持展开实参 ...".to_string());
                    }
                    self.lower_expr(&args[0], builder, scope)?;
                    let name_idx = builder.add_constant(ConstValue::Str(name.clone()));
                    builder.emit(Opcode::NewNamed(name_idx));
                    return Ok(());
                }
                let has_spread = args.iter().any(|a| matches!(a, HirExpr::Spread { .. }));
                // 与 AST 直降 compile_call 一致：native 别名查询无条件、不检查局部遮蔽
                // （别名表只登记顶层 定义 原生 名；遮蔽语义由运行期名字解析负责）。
                let native_spec = self.native_aliases.get(name).cloned();
                if let Some(spec) = native_spec {
                    // 原生别名：spec 入常量池，发 CallNative(/Marked)，不压 callee。
                    if has_spread {
                        builder.emit(Opcode::PushMark);
                        for arg in args {
                            match arg {
                                HirExpr::Spread { value, .. } => {
                                    self.lower_expr(value, builder, scope)?;
                                    builder.emit(Opcode::Spread);
                                }
                                other => self.lower_expr(other, builder, scope)?,
                            }
                        }
                        let spec_idx = builder.add_constant(ConstValue::Str(spec));
                        builder.emit(Opcode::CallNativeMarked(spec_idx));
                    } else {
                        for arg in args {
                            self.lower_expr(arg, builder, scope)?;
                        }
                        let spec_idx = builder.add_constant(ConstValue::Str(spec));
                        builder.emit(Opcode::CallNative(spec_idx, args.len() as u8));
                    }
                } else if has_spread {
                    // 含展开实参：压标记，逐项摊平，压 callee，最后 CallMarked（无 argc）。
                    builder.emit(Opcode::PushMark);
                    for arg in args {
                        match arg {
                            HirExpr::Spread { value, .. } => {
                                self.lower_expr(value, builder, scope)?;
                                builder.emit(Opcode::Spread);
                            }
                            other => self.lower_expr(other, builder, scope)?,
                        }
                    }
                    self.emit_load_name(name, builder, scope);
                    builder.emit(Opcode::CallMarked);
                } else {
                    // 参数先压栈，再压 callee，最后发 Call（与老编译器普通调用一致）。
                    for arg in args {
                        self.lower_expr(arg, builder, scope)?;
                    }
                    // callee 标识符走与裸标识符相同的名字解析（命中局部发 LoadLocal）。
                    self.emit_load_name(name, builder, scope);
                    builder.emit(Opcode::Call(args.len() as u8));
                }
                Ok(())
            }
            HirExpr::MemberMixfixCall { args, mixfix, .. } => {
                // receiver/name 是 HIR 源码信息；当前 AST 直降不编译 Member callee。
                self.lower_mixfix_call(mixfix, args, builder, scope)
            }
            HirExpr::IndirectCall { callee, args, .. } => {
                // 与 AST compile_call 的普通间接 callee 路径同构：实参先入栈，
                // 再降低任意 callee；不查询 native 别名、命名类型或 mixfix 表。
                let has_spread = args.iter().any(|a| matches!(a, HirExpr::Spread { .. }));
                if has_spread {
                    builder.emit(Opcode::PushMark);
                    for arg in args {
                        match arg {
                            HirExpr::Spread { value, .. } => {
                                self.lower_expr(value, builder, scope)?;
                                builder.emit(Opcode::Spread);
                            }
                            other => self.lower_expr(other, builder, scope)?,
                        }
                    }
                    self.lower_expr(callee, builder, scope)?;
                    builder.emit(Opcode::CallMarked);
                } else {
                    for arg in args {
                        self.lower_expr(arg, builder, scope)?;
                    }
                    self.lower_expr(callee, builder, scope)?;
                    builder.emit(Opcode::Call(args.len() as u8));
                }
                Ok(())
            }
            HirExpr::Spawn { call, .. } => self.lower_spawn_call(call, builder, scope),
            HirExpr::Binary {
                op,
                left,
                right,
                pos: _,
            } => {
                // 短路逻辑：左值保留在栈上，满足条件时直接作为结果，不计算右值。
                if op == "且" || op == "&&" {
                    self.lower_expr(left, builder, scope)?;
                    let skip = builder.emit(Opcode::JumpIfFalse(0));
                    builder.emit(Opcode::Pop); // 左值为真：弹出后求右值
                    self.lower_expr(right, builder, scope)?;
                    builder.patch_jump(skip);
                    Ok(())
                } else if op == "或" || op == "||" {
                    self.lower_expr(left, builder, scope)?;
                    let skip = builder.emit(Opcode::JumpIfTrue(0));
                    builder.emit(Opcode::Pop); // 左值为假：弹出后求右值
                    self.lower_expr(right, builder, scope)?;
                    builder.patch_jump(skip);
                    Ok(())
                } else {
                    self.lower_expr(left, builder, scope)?;
                    self.lower_expr(right, builder, scope)?;
                    let idx = builder.add_constant(ConstValue::Str(op.clone()));
                    builder.emit(Opcode::BinOp(idx));
                    Ok(())
                }
            }
            HirExpr::Str(s, _pos) => {
                let idx = builder.add_constant(ConstValue::Str(s.clone()));
                builder.emit(Opcode::Const(idx));
                Ok(())
            }
            HirExpr::InterpStr { parts, exprs, .. } => {
                if parts.len() != exprs.len() + 1 {
                    return Err(format!(
                        "插值字符串 parts 数量 {} 必须为 exprs 数量 {} 加 1",
                        parts.len(),
                        exprs.len()
                    ));
                }
                // 与 AST 直降一致：即使最终未使用 BinOp，也先登记“加”常量。
                let add_op = builder.add_constant(ConstValue::Str("加".to_string()));
                let mut emitted = false;
                for (i, part) in parts.iter().enumerate() {
                    if !part.is_empty() {
                        let idx = builder.add_constant(ConstValue::Str(part.clone()));
                        builder.emit(Opcode::Const(idx));
                        if emitted {
                            builder.emit(Opcode::BinOp(add_op));
                        }
                        emitted = true;
                    }
                    if let Some(expr) = exprs.get(i) {
                        self.lower_expr(expr, builder, scope)?;
                        builder.emit(Opcode::ToStr);
                        if emitted {
                            builder.emit(Opcode::BinOp(add_op));
                        }
                        emitted = true;
                    }
                }
                if !emitted {
                    let empty = builder.add_constant(ConstValue::Str(String::new()));
                    builder.emit(Opcode::Const(empty));
                }
                Ok(())
            }
            HirExpr::Bool(b, _pos) => {
                let idx = builder.add_constant(ConstValue::Bool(*b));
                builder.emit(Opcode::Const(idx));
                Ok(())
            }
            HirExpr::Nil(_pos) => {
                let idx = builder.add_constant(ConstValue::Nil);
                builder.emit(Opcode::Const(idx));
                Ok(())
            }
            HirExpr::Float(f, _pos) => {
                let idx = builder.add_constant(ConstValue::Float(*f));
                builder.emit(Opcode::Const(idx));
                Ok(())
            }
            HirExpr::Char(c, _pos) => {
                let idx = builder.add_constant(ConstValue::Char(*c));
                builder.emit(Opcode::Const(idx));
                Ok(())
            }
            HirExpr::Unary {
                op,
                operand,
                pos: _,
            } => {
                // 先压操作数，再发一元运算（与 AST 直降 compile_expr 的 Unary 序列同构）。
                self.lower_expr(operand, builder, scope)?;
                let idx = builder.add_constant(ConstValue::Str(op.clone()));
                builder.emit(Opcode::UnaryOp(idx));
                Ok(())
            }
            HirExpr::Update {
                target, op, prefix, ..
            } => {
                match op.as_str() {
                    "加" | "减" => {}
                    other => return Err(format!("未知自增运算符：{other}")),
                }
                match &**target {
                    HirExpr::Ident { name, .. } => {
                        // 标识符路径读取当前值并 Dup 一份作为表达式结果。
                        self.emit_load_name(name, builder, scope);
                        builder.emit(Opcode::Dup);
                        let one = builder.add_constant(ConstValue::Int(1));
                        builder.emit(Opcode::Const(one));
                        let op_idx = builder.add_constant(ConstValue::Str(op.clone()));
                        builder.emit(Opcode::BinOp(op_idx));
                        self.emit_store_name(name, builder, scope);
                        if *prefix {
                            // 前缀结果为新值：弹出保留的旧值，再读取写回后的名字。
                            builder.emit(Opcode::Pop);
                            self.emit_load_name(name, builder, scope);
                        }
                        Ok(())
                    }
                    HirExpr::Member { .. } | HirExpr::Index { .. } => {
                        scope.push_block();
                        let result =
                            self.lower_addressed_update(target, op, *prefix, builder, scope);
                        scope.pop_block();
                        result
                    }
                    _ => Err("自增自减读改写仅支持标识符、字段或下标目标".to_string()),
                }
            }
            HirExpr::Member { object, name, .. } => {
                // object 压栈，成员名入池，发 GetMember（与 compile_expr 的 Member 同构）。
                self.lower_expr(object, builder, scope)?;
                let idx = builder.add_constant(ConstValue::Str(name.clone()));
                builder.emit(Opcode::GetMember(idx));
                Ok(())
            }
            HirExpr::Index {
                target,
                index,
                pos: _,
            } => {
                // target、index 依次压栈，发无操作数 GetIndex。
                self.lower_expr(target, builder, scope)?;
                self.lower_expr(index, builder, scope)?;
                builder.emit(Opcode::GetIndex);
                Ok(())
            }
            HirExpr::MethodCall {
                receiver,
                name,
                args,
                pos: _,
            } => {
                // 栈序对齐 compile_call：实参先压栈，再压接收者，GetMember 取可调用值。
                // 含展开实参时使用标记栈和 CallMarked，不能按 HIR 参数个数发 Call(argc)。
                let has_spread = args.iter().any(|a| matches!(a, HirExpr::Spread { .. }));
                if has_spread {
                    builder.emit(Opcode::PushMark);
                    for arg in args {
                        match arg {
                            HirExpr::Spread { value, .. } => {
                                self.lower_expr(value, builder, scope)?;
                                builder.emit(Opcode::Spread);
                            }
                            other => self.lower_expr(other, builder, scope)?,
                        }
                    }
                } else {
                    for arg in args {
                        self.lower_expr(arg, builder, scope)?;
                    }
                }
                self.lower_expr(receiver, builder, scope)?;
                let idx = builder.add_constant(ConstValue::Str(name.clone()));
                builder.emit(Opcode::GetMember(idx));
                if has_spread {
                    builder.emit(Opcode::CallMarked);
                } else {
                    builder.emit(Opcode::Call(args.len() as u8));
                }
                Ok(())
            }
            HirExpr::ImplicitReceiverCall {
                receiver,
                name,
                args,
                pos: _,
                spaced: _,
            } => {
                // 对齐 AST compile_implicit_receiver_call：实参先于接收者求值。
                let has_spread = args.iter().any(|a| matches!(a, HirExpr::Spread { .. }));
                if has_spread {
                    builder.emit(Opcode::PushMark);
                    for arg in args {
                        match arg {
                            HirExpr::Spread { value, .. } => {
                                self.lower_expr(value, builder, scope)?;
                                builder.emit(Opcode::Spread);
                            }
                            other => self.lower_expr(other, builder, scope)?,
                        }
                    }
                } else {
                    for arg in args {
                        self.lower_expr(arg, builder, scope)?;
                    }
                }
                self.lower_expr(receiver, builder, scope)?;
                let idx = builder.add_constant(ConstValue::Str(name.clone()));
                builder.emit(Opcode::GetMember(idx));
                if has_spread {
                    builder.emit(Opcode::CallMarked);
                } else {
                    builder.emit(Opcode::Call(args.len() as u8));
                }
                Ok(())
            }
            HirExpr::MaybeCall { callee, pos: _ } => {
                // 压入被引用值，运行期是函数才零参调用，否则原样保留。
                self.lower_expr(callee, builder, scope)?;
                builder.emit(Opcode::CallIfFunc);
                Ok(())
            }
            HirExpr::Array { elements, .. } => {
                let has_spread = elements.iter().any(|e| matches!(e, HirExpr::Spread { .. }));
                if has_spread {
                    // 含展开：压标记，逐项摊平，最后按标记结算数组。
                    builder.emit(Opcode::PushMark);
                    for element in elements {
                        match element {
                            HirExpr::Spread { value, .. } => {
                                self.lower_expr(value, builder, scope)?;
                                builder.emit(Opcode::Spread);
                            }
                            other => self.lower_expr(other, builder, scope)?,
                        }
                    }
                    builder.emit(Opcode::BuildArrayMarked);
                } else {
                    for element in elements {
                        self.lower_expr(element, builder, scope)?;
                    }
                    builder.emit(Opcode::BuildArray(elements.len() as u16));
                }
                Ok(())
            }
            HirExpr::Tuple { elements, .. } => {
                for element in elements {
                    self.lower_expr(element, builder, scope)?;
                }
                builder.emit(Opcode::BuildTuple(elements.len() as u16));
                Ok(())
            }
            HirExpr::Dict { pairs, .. } => {
                let has_spread = pairs.iter().any(|p| p.spread);
                if has_spread {
                    // 含字典展开：压标记，普通对压 key/value，展开对压 value 后 SpreadDict。
                    builder.emit(Opcode::PushMark);
                    for pair in pairs {
                        if pair.spread {
                            self.lower_expr(&pair.value, builder, scope)?;
                            builder.emit(Opcode::SpreadDict);
                        } else {
                            let key = pair.key.as_ref().expect("非展开字典对必须有键表达式");
                            self.lower_expr(key, builder, scope)?;
                            self.lower_expr(&pair.value, builder, scope)?;
                        }
                    }
                    builder.emit(Opcode::BuildDictMarked);
                } else {
                    for pair in pairs {
                        let key = pair.key.as_ref().expect("非展开字典对必须有键表达式");
                        self.lower_expr(key, builder, scope)?;
                        self.lower_expr(&pair.value, builder, scope)?;
                    }
                    builder.emit(Opcode::BuildDict(pairs.len() as u16));
                }
                Ok(())
            }
            HirExpr::Slice {
                target,
                low,
                high,
                pos: _,
            } => {
                // target、low、high 依次压栈；缺省边界压 Nil 哨兵，最后 GetSlice。
                self.lower_expr(target, builder, scope)?;
                match low {
                    Some(e) => self.lower_expr(e, builder, scope)?,
                    None => {
                        let nil = builder.add_constant(ConstValue::Nil);
                        builder.emit(Opcode::Const(nil));
                    }
                }
                match high {
                    Some(e) => self.lower_expr(e, builder, scope)?,
                    None => {
                        let nil = builder.add_constant(ConstValue::Nil);
                        builder.emit(Opcode::Const(nil));
                    }
                }
                builder.emit(Opcode::GetSlice);
                Ok(())
            }
            HirExpr::Composite { model, fields, .. } => {
                // 与 AST 直降一致：先保存模型值，再按字段顺序生成名称/值，最后恢复模型。
                let class_name = match model.as_ref() {
                    HirExpr::Ident { name, .. } => Some(name.clone()),
                    HirExpr::Member { .. } => None,
                    other => {
                        return Err(format!(
                            "复合字面量本档仅支持标识符或成员模型，实际 HIR 为 {other:?}"
                        ));
                    }
                };
                scope.push_block();
                let model_slot = allocate_model(scope.current_scope_mut());
                self.lower_expr(model, builder, scope)?;
                builder.emit(Opcode::StoreLocal(model_slot));

                for field in fields {
                    let name_idx = builder.add_constant(ConstValue::Str(field.name.clone()));
                    builder.emit(Opcode::Const(name_idx));
                    match &field.value {
                        Some(value) => self.lower_expr(value, builder, scope)?,
                        None => {
                            let nil = builder.add_constant(ConstValue::Nil);
                            builder.emit(Opcode::Const(nil));
                        }
                    }
                }
                scope.pop_block();

                builder.emit(Opcode::LoadLocal(model_slot));
                let field_count = fields.len() as u8;
                if let Some(class_name) = class_name {
                    let name_idx = builder.add_constant(ConstValue::Str(class_name));
                    builder.emit(Opcode::NewInstance(name_idx, field_count));
                } else {
                    builder.emit(Opcode::NewInstanceDynamic(field_count));
                }
                Ok(())
            }
            HirExpr::TypeTest {
                object, type_name, ..
            } => {
                self.lower_expr(object, builder, scope)?;
                let name_idx = builder.add_constant(ConstValue::Str(type_name.clone()));
                builder.emit(Opcode::TypeTest(name_idx));
                Ok(())
            }
            HirExpr::TypeCast {
                object, type_name, ..
            } => {
                self.lower_expr(object, builder, scope)?;
                let name_idx = builder.add_constant(ConstValue::Str(type_name.clone()));
                builder.emit(Opcode::TypeCast(name_idx));
                Ok(())
            }
            HirExpr::Function { function, .. } => {
                self.lower_function_value(function, builder, scope, false)
            }
            HirExpr::Through {
                module_name, expr, ..
            } => {
                self.through_modules.push(module_name.clone());
                let result = self.lower_expr(expr, builder, scope);
                self.through_modules.pop();
                result
            }
            HirExpr::Spread { value, .. } => {
                // 独立展开（数组元素/实参上下文已由父节点处理）；兜底压 value 后 Spread。
                self.lower_expr(value, builder, scope)?;
                builder.emit(Opcode::Spread);
                Ok(())
            }
        }
    }

    /// 降低表达式位置的函数值。只有直接 VarDecl 初值允许携带标签，且标签会在
    /// 外层 StoreLocal 之后由 `emit_apply_tags` 应用到同一绑定槽。
    fn lower_function_value(
        &mut self,
        function: &fan_hir::HirFunction,
        builder: &mut ChunkBuilder,
        scope: &mut LexicalScopes,
        allow_tags: bool,
    ) -> HirLowerResult<()> {
        // 正常 AST→HIR 已拒绝这些形态；手工构造的内部 HIR 也不能静默
        // 把 native/mixfix/标签表达式当成普通函数体编译。
        if function.native.is_some() {
            return Err("表达式位置的 native 函数暂不支持".to_string());
        }
        if function.mixfix.is_some() {
            return Err("表达式位置的分段/mixfix 函数暂不支持".to_string());
        }
        if !allow_tags && !function.tags.is_empty() {
            return Err("非直接变量声明位置的函数标签暂不支持".to_string());
        }
        if allow_tags && function.native.is_some() {
            return Err("native 函数标签暂不支持".to_string());
        }
        let function_index = compile_function(
            function,
            None,
            &self.native_aliases,
            &self.functions,
            Rc::clone(&self.mixfix_calls),
            Rc::clone(&self.tags),
            &self.available_named_types,
            scope,
        )?;
        builder.emit(Opcode::MakeClosure(function_index));
        // 与 AST compile_function_literal 一致：具名函数表达式先自绑定并留值，
        // 外层 VarDecl 随后还会再 StoreLocal 一次；此处不做局部递归预声明。
        if !function.name.is_empty() {
            let slot = scope.declare_or_reuse_root(&function.name);
            builder.emit(Opcode::StoreLocal(slot));
            builder.emit(Opcode::LoadLocal(slot));
        }
        Ok(())
    }

    /// 编译 `稍后`：调用实参在外层提前提升，callee 与函数体在零参子帧执行期降级。
    fn lower_defer(
        &mut self,
        call: &HirExpr,
        defer_pos: fan_ast::Position,
        builder: &mut ChunkBuilder,
        scope: &mut LexicalScopes,
    ) -> HirLowerResult<()> {
        let mut args: &[HirExpr] = &[];
        let mut callee: Option<DeferCallee<'_>> = None;
        let mut is_function = false;
        match call {
            HirExpr::Call {
                name,
                args: call_args,
                ..
            } => {
                args = call_args;
                callee = Some(DeferCallee::Ident(name));
            }
            HirExpr::MethodCall {
                receiver,
                name,
                args: call_args,
                pos,
            } => {
                args = call_args;
                callee = Some(DeferCallee::Member {
                    object: receiver,
                    name,
                    pos: *pos,
                });
            }
            HirExpr::IndirectCall {
                callee: call_callee,
                args: call_args,
                ..
            } => {
                args = call_args;
                callee = Some(DeferCallee::Expr(call_callee));
            }
            HirExpr::Function { .. } => is_function = true,
            _ => return Err("稍后 只支持函数调用或函数字面量".to_string()),
        }

        if !is_function {
            if args.iter().any(|arg| matches!(arg, HirExpr::Spread { .. })) {
                return Err("稍后 调用暂不支持展开实参 ...".to_string());
            }
            for (index, arg) in args.iter().enumerate() {
                self.lower_expr(arg, builder, scope)?;
                let temp = format!("__稍后实参{}_{}__", defer_pos.line, index);
                let slot = scope.declare(&temp);
                builder.emit(Opcode::StoreLocal(slot));
            }
        }

        scope.begin_function();
        let mut child = LowerCtx::new(
            false,
            Rc::clone(&self.native_aliases),
            Rc::clone(&self.functions),
            Rc::clone(&self.mixfix_calls),
            Rc::clone(&self.tags),
            self.available_named_types.clone(),
        );
        let mut child_builder = ChunkBuilder::new();
        let body_result: HirLowerResult<()> = (|| {
            if is_function {
                child.lower_expr(call, &mut child_builder, scope)?;
                child_builder.emit(Opcode::Call(0));
            } else {
                for index in 0..args.len() {
                    let temp = format!("__稍后实参{}_{}__", defer_pos.line, index);
                    let upvalue = scope
                        .resolve_upvalue(&temp)
                        .ok_or_else(|| format!("稍后 实参 {temp} 提升为 upvalue 失败"))?;
                    child_builder.emit(Opcode::LoadUpvalue(upvalue));
                }
                let callee = callee.ok_or_else(|| "稍后 调用缺少 callee".to_string())?;
                match callee {
                    DeferCallee::Ident(name) => {
                        if let Some(spec) = child.native_aliases.get(name).cloned() {
                            let spec_idx = child_builder.add_constant(ConstValue::Str(spec));
                            child_builder.emit(Opcode::CallNative(spec_idx, args.len() as u8));
                            child_builder.emit(Opcode::Pop);
                            return Ok(());
                        }
                        child.emit_load_name(name, &mut child_builder, scope);
                    }
                    DeferCallee::Member { object, name, pos } => {
                        let member = HirExpr::Member {
                            object: Box::new(object.clone()),
                            name: name.to_string(),
                            pos,
                        };
                        child.lower_expr(&member, &mut child_builder, scope)?;
                    }
                    DeferCallee::Expr(callee) => {
                        child.lower_expr(callee, &mut child_builder, scope)?;
                    }
                }
                child_builder.emit(Opcode::Call(args.len() as u8));
            }
            child_builder.emit(Opcode::Pop);
            Ok(())
        })();
        let upvalues = scope.end_function();
        body_result?;

        let nil = child_builder.add_constant(ConstValue::Nil);
        child_builder.emit(Opcode::Const(nil));
        child_builder.emit(Opcode::Return);
        let chunk = FunctionChunk {
            name: "<稍后>".to_string(),
            arity: Arity {
                fixed: 0,
                variadic: false,
                optional: 0,
            },
            params: Vec::new(),
            param_types: Vec::new(),
            return_types: Vec::new(),
            body: child_builder.build(),
            upvalues,
            mixfix: None,
        };
        let function_index = {
            let mut table = self.functions.borrow_mut();
            let index = table.len() as u16;
            table.push(chunk);
            index
        };
        builder.emit(Opcode::MakeClosure(function_index));
        builder.emit(Opcode::RegisterDefer);
        Ok(())
    }

    /// 按名读取：Through 模块作用域优先，其次局部槽/upvalue/全局名。
    fn emit_load_name(&self, name: &str, builder: &mut ChunkBuilder, scope: &mut LexicalScopes) {
        if let Some(module_name) = self.through_modules.last() {
            // 模块别名自身必须走 unscoped，避免递归套用同一个 Through。
            self.emit_load_name_unscoped(module_name, builder, scope);
            let name_idx = builder.add_constant(ConstValue::Str(name.to_string()));
            builder.emit(Opcode::GetMember(name_idx));
            return;
        }
        self.emit_load_name_unscoped(name, builder, scope);
    }

    /// 不经过 Through 覆盖的名字读取：局部 → upvalue → 全局。
    fn emit_load_name_unscoped(
        &self,
        name: &str,
        builder: &mut ChunkBuilder,
        scope: &mut LexicalScopes,
    ) {
        if let Some(slot) = scope.resolve(name) {
            builder.emit(Opcode::LoadLocal(slot));
        } else if let Some(upvalue) = scope.resolve_upvalue(name) {
            builder.emit(Opcode::LoadUpvalue(upvalue));
        } else {
            let idx = builder.add_constant(ConstValue::Str(name.to_string()));
            builder.emit(Opcode::LoadGlobal(idx));
        }
    }

    /// 按名写入：局部 → upvalue → 全局。
    fn emit_store_name(&self, name: &str, builder: &mut ChunkBuilder, scope: &mut LexicalScopes) {
        if let Some(slot) = scope.resolve(name) {
            builder.emit(Opcode::StoreLocal(slot));
        } else if let Some(upvalue) = scope.resolve_upvalue(name) {
            builder.emit(Opcode::StoreUpvalue(upvalue));
        } else {
            let idx = builder.add_constant(ConstValue::Str(name.to_string()));
            builder.emit(Opcode::StoreGlobal(idx));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::compile_program;
    use crate::disasm::disassemble;
    use crate::ModuleChunk;
    use fan_hir::lower_program;
    use fan_parser::parse_program;

    /// 反汇编一个块，仅保留指令文本（已把常量索引渲染成值），忽略源码行，
    /// 从而消除两路径常量池索引/插入顺序差异造成的噪音。
    ///
    /// 控制流档额外把跳转目标从**字节偏移**归一为**目标指令序号（0-based）**：
    /// 等价程序可能因常量池/布局差异具有不同字节偏移，但跳转连到的「第几条指令」
    /// 必须相同。渲染形如 `JUMP => 标号#7`。
    fn op_texts(chunk: &crate::Chunk) -> Vec<String> {
        let lines = disassemble(chunk).expect("反汇编应成功");
        // 字节偏移 → 指令序号映射（跳转操作数存的是目标指令的字节偏移）。
        let mut offset_to_index = std::collections::HashMap::new();
        for (index, line) in lines.iter().enumerate() {
            offset_to_index.insert(line.offset, index);
        }
        lines
            .into_iter()
            .map(|line| normalize_jump(&line.text, &offset_to_index))
            .collect()
    }

    /// 把单条反汇编文本中的跳转字节偏移替换为目标指令序号；非跳转指令原样返回。
    fn normalize_jump(
        text: &str,
        offset_to_index: &std::collections::HashMap<usize, usize>,
    ) -> String {
        for (mnemonic, arrow) in [
            ("JUMP -> ", "JUMP => 标号#"),
            ("JUMP_IF_FALSE -> ", "JUMP_IF_FALSE => 标号#"),
            ("JUMP_IF_TRUE -> ", "JUMP_IF_TRUE => 标号#"),
        ] {
            if let Some(rest) = text.strip_prefix(mnemonic) {
                let byte_offset: usize = rest
                    .trim()
                    .parse()
                    .unwrap_or_else(|_| panic!("跳转目标应解析为字节偏移，实际文本：{text}"));
                let target = offset_to_index
                    .get(&byte_offset)
                    .copied()
                    .unwrap_or_else(|| panic!("跳转目标偏移 {byte_offset} 未命中任何指令"));
                return format!("{arrow}{target}");
            }
        }
        text.to_string()
    }

    /// 剥离全部操作数，仅保留操作码助记符序列，兜底捕捉指令形态/数量/顺序差异。
    fn mnemonics(chunk: &crate::Chunk) -> Vec<String> {
        op_texts(chunk)
            .into_iter()
            .map(|text| text.split([' ', '；']).next().unwrap_or("").to_string())
            .collect()
    }

    /// 确认测试源码确实解析出指定数量的隐式接收者调用，而非普通 Call/MaybeCall。
    fn assert_ast_implicit_count(source: &str, expected: usize) {
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "测试源码应无解析错误：{errors:?}");
        let count = format!("{program:?}")
            .matches("ImplicitReceiverCallExpr")
            .count();
        assert_eq!(count, expected, "AST 中隐式接收者调用数量不符");
    }

    /// 双路径对拍：同一源码分别走 AST 直降与 AST→HIR→字节码，断言结构等价。
    fn assert_parity(source: &str) {
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "测试源码应无解析错误：{errors:?}");

        let ast_chunk: ModuleChunk = compile_program(&program).expect("AST 直降应成功");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        assert_chunks_parity(ast_chunk, hir_chunk);
    }

    /// 比较两份已生成模块的完整结构；也供手工调整 HIR 的边界测试复用。
    fn assert_chunks_parity(ast_chunk: ModuleChunk, hir_chunk: ModuleChunk) {
        // 入口块指令序列等价（忽略行号/偏移/常量索引数值，跳转归一为目标指令序号）。
        assert_eq!(
            op_texts(&ast_chunk.entry),
            op_texts(&hir_chunk.entry),
            "入口块指令不等价\nAST: {:?}\nHIR: {:?}",
            op_texts(&ast_chunk.entry),
            op_texts(&hir_chunk.entry)
        );
        // 助记符序列兜底：剥去操作数后操作码形态/数量/顺序必须一致。
        assert_eq!(
            mnemonics(&ast_chunk.entry),
            mnemonics(&hir_chunk.entry),
            "入口块助记符序列不一致"
        );

        // 函数表：数量、名字、arity、参数与每函数指令序列等价。
        assert_eq!(
            ast_chunk.functions.len(),
            hir_chunk.functions.len(),
            "函数数量不一致"
        );
        for (a, h) in ast_chunk.functions.iter().zip(hir_chunk.functions.iter()) {
            assert_eq!(a.name, h.name, "函数名不一致");
            assert_eq!(a.arity, h.arity, "{} arity 不一致", a.name);
            assert_eq!(a.params, h.params, "{} 参数表不一致", a.name);
            assert_eq!(a.param_types, h.param_types, "{} 参数类型不一致", a.name);
            assert_eq!(a.return_types, h.return_types, "{} 返回类型不一致", a.name);
            assert_eq!(a.upvalues, h.upvalues, "{} upvalues 不一致", a.name);
            // 定义侧声明签名参与 VM 重载注册，必须与段结构一起完整一致。
            assert_eq!(
                a.mixfix.as_ref().map(|m| (
                    &m.root,
                    &m.segments,
                    &m.connectors,
                    &m.group_sizes,
                    &m.signature
                )),
                h.mixfix.as_ref().map(|m| (
                    &m.root,
                    &m.segments,
                    &m.connectors,
                    &m.group_sizes,
                    &m.signature
                )),
                "{} mixfix 段结构或定义签名不一致",
                a.name
            );
            assert_eq!(
                op_texts(&a.body),
                op_texts(&h.body),
                "{} 函数体指令不等价\nAST: {:?}\nHIR: {:?}",
                a.name,
                op_texts(&a.body),
                op_texts(&h.body)
            );
            assert_eq!(
                mnemonics(&a.body),
                mnemonics(&h.body),
                "{} 函数体助记符序列不一致",
                a.name
            );
            let mut a_consts = a.body.constants.clone();
            let mut h_consts = h.body.constants.clone();
            a_consts.sort_by_key(|c| format!("{c:?}"));
            h_consts.sort_by_key(|c| format!("{c:?}"));
            assert_eq!(a_consts, h_consts, "{} 函数常量池值集合不一致", a.name);
        }

        // 模型与方法元数据完整比较；methods 中的 function_index 同时锁定混合函数表顺序。
        assert_eq!(ast_chunk.classes, hir_chunk.classes, "classes 元数据不一致");
        assert_eq!(
            ast_chunk.interfaces, hir_chunk.interfaces,
            "interfaces 元数据不一致"
        );
        assert_eq!(ast_chunk.methods, hir_chunk.methods, "methods 元数据不一致");
        assert_eq!(
            ast_chunk.named_types, hir_chunk.named_types,
            "named_types 元数据不一致"
        );

        // 顶层槽位与导出一致。
        assert_eq!(ast_chunk.top_slots, hir_chunk.top_slots, "top_slots 不一致");
        assert_eq!(ast_chunk.exports, hir_chunk.exports, "exports 不一致");
        assert_eq!(
            ast_chunk.native_exports, hir_chunk.native_exports,
            "native_exports 不一致"
        );
        assert_eq!(ast_chunk.imports, hir_chunk.imports, "imports 不一致");
        assert_eq!(ast_chunk.tags, hir_chunk.tags, "tags 元数据或顺序不一致");

        // 分段调用段结构表：按确定性四字段排序后比对内容集合（表索引经助记符归一消除噪音）。
        let mixfix_key = |m: &crate::chunk::MixfixChunk| {
            (
                m.root.clone(),
                m.segments.clone(),
                m.connectors.clone(),
                m.group_sizes.clone(),
            )
        };
        let mut a_mix: Vec<_> = ast_chunk.mixfix_calls.iter().map(mixfix_key).collect();
        let mut h_mix: Vec<_> = hir_chunk.mixfix_calls.iter().map(mixfix_key).collect();
        a_mix.sort();
        h_mix.sort();
        assert_eq!(a_mix, h_mix, "mixfix_calls 段结构表不一致");

        // 常量池：去重后的值集合相等（不要求索引/顺序一致）。
        let mut a_consts = ast_chunk.entry.constants.clone();
        let mut h_consts = hir_chunk.entry.constants.clone();
        a_consts.sort_by_key(|c| format!("{c:?}"));
        h_consts.sort_by_key(|c| format!("{c:?}"));
        assert_eq!(a_consts, h_consts, "入口常量池值集合不一致");
    }

    #[test]
    fn 仅顶层函数的最小程序对拍() {
        let source = "\
定义 函数 加倍(整数 数)
    返回 数
结束
";
        assert_parity(source);
    }

    #[test]
    fn 含局部变量标识符与返回的函数对拍() {
        let source = "\
定义 函数 计算(整数 甲)
    变量 乙 = 1
    变量 丙 = 甲
    返回 丙
结束
";
        assert_parity(source);
    }

    #[test]
    fn 含普通调用的函数对拍() {
        let source = "\
定义 函数 答()
    print(1)
    返回 42
结束
";
        assert_parity(source);
    }

    #[test]
    fn 模块入口保留顶层表达式末值对拍() {
        let source = "\
定义 函数 加倍(整数 数)
    返回 数
结束

变量 结果 = 加倍(2)
";
        assert_parity(source);
    }

    #[test]
    fn 多函数与顶层槽位顺序对拍() {
        let source = "\
定义 函数 甲()
    返回 1
结束

定义 函数 乙()
    返回 2
结束
";
        assert_parity(source);
    }

    #[test]
    fn 单分支if对拍() {
        let source = "\
定义 函数 选(整数 甲) -> 整数
    变量 乙 = 0
    如果 甲 大于 0 那么
        乙 = 甲
    结束
    返回 乙
结束
";
        assert_parity(source);
    }

    #[test]
    fn if_else与否则如果链对拍() {
        let source = "\
定义 函数 选(整数 甲) -> 整数
    变量 乙 = 0
    如果 甲 大于 10 那么
        乙 = 1
    否则如果 甲 大于 0 那么
        乙 = 2
    否则
        乙 = 3
    结束
    返回 乙
结束
";
        assert_parity(source);
    }

    #[test]
    fn 嵌套if与块作用域槽位对拍() {
        let source = "\
定义 函数 选(整数 甲) -> 整数
    变量 外 = 1
    如果 甲 大于 0 那么
        变量 内 = 甲
        外 = 内
    结束
    变量 尾 = 外
    返回 尾
结束
";
        assert_parity(source);
    }

    #[test]
    fn while加break对拍() {
        let source = "\
定义 函数 数到三(整数 甲) -> 整数
    变量 计数 = 甲
    当 计数 小于 10 循环
        如果 计数 等于 3 那么
            跳出
        结束
        计数 = 计数 + 1
    结束
    返回 计数
结束
";
        assert_parity(source);
    }

    #[test]
    fn while加continue对拍() {
        let source = "\
定义 函数 跳过偶数(整数 甲) -> 整数
    变量 和 = 0
    变量 计数 = 0
    当 计数 小于 甲 循环
        计数 = 计数 + 1
        如果 计数 等于 2 那么
            继续
        结束
        和 = 和 + 计数
    结束
    返回 和
结束
";
        assert_parity(source);
    }

    #[test]
    fn repeat_until对拍() {
        let source = "\
定义 函数 至少一次() -> 整数
    变量 乙 = 0
    重复
        乙 = 乙 + 1
    直到 乙 大于 3 结束
    返回 乙
结束
";
        assert_parity(source);
    }

    #[test]
    fn repeat加continue与break对拍() {
        let source = "\
定义 函数 混跳() -> 整数
    变量 乙 = 0
    重复
        乙 = 乙 + 1
        如果 乙 等于 1 那么
            继续
        结束
        如果 乙 大于 4 那么
            跳出
        结束
    直到 乙 大于 10 结束
    返回 乙
结束
";
        assert_parity(source);
    }

    #[test]
    fn 嵌套循环break只打内层对拍() {
        let source = "\
定义 函数 嵌套(整数 上限) -> 整数
    变量 外 = 0
    当 外 小于 3 循环
        变量 内 = 0
        当 内 小于 上限 循环
            如果 内 等于 1 那么
                跳出
            结束
            内 = 内 + 1
        结束
        外 = 外 + 1
    结束
    返回 外
结束
";
        assert_parity(source);
    }

    #[test]
    fn 且或短路逻辑对拍() {
        let source = "\
定义 函数 判(整数 甲, 整数 乙) -> 布尔
    变量 果 = 甲 大于 0 且 乙 大于 0
    变量 另 = 甲 等于 0 或 乙 等于 0
    返回 果 或 另
结束
";
        assert_parity(source);
    }

    #[test]
    fn 符号形式短路与算术比较对拍() {
        let source = "\
定义 函数 算(整数 甲, 整数 乙) -> 整数
    变量 和 = 甲 + 乙
    如果 甲 > 0 && 乙 > 0 或 甲 == 0 那么
        和 = 和 - 1
    结束
    返回 和
结束
";
        assert_parity(source);
    }

    #[test]
    fn 循环外跳转两路径都报错() {
        let source = "\
定义 函数 越界()
    跳出
结束
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        // AST 直降与 HIR 路径都应拒绝循环外的 跳出，且错误文案对齐。
        let ast_err = compile_program(&program).expect_err("AST 直降应拒绝循环外 跳出");
        let hir = lower_program(&program).expect("AST→HIR 纯结构翻译应成功");
        let hir_err = lower_hir(&hir).expect_err("HIR 降级应拒绝循环外 跳出");
        assert_eq!(ast_err, hir_err, "两路径循环外跳转错误文案应一致");
        assert!(hir_err.contains("跳出 只能出现在循环内"));
    }

    #[test]
    fn 块内接口声明仍在ast到hir阶段被拒绝() {
        let source = "\
定义 函数 内部()
    接口 说话者
        方法 说话() -> 字符串
    结束
结束
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(lower_program(&program).is_err());
    }

    #[test]
    fn 跳转偏移归一为目标指令序号() {
        // 构造含前向跳转的块：JUMP 越过一条 CONST 落到 HALT。
        let mut builder = crate::chunk::ChunkBuilder::new();
        let jump = builder.emit(Opcode::Jump(0));
        let const_idx = builder.add_constant(ConstValue::Int(7));
        builder.emit(Opcode::Const(const_idx));
        builder.patch_jump(jump); // 回填到当前末尾（HALT 的偏移）
        builder.emit(Opcode::Halt);
        let chunk = builder.build();

        let texts = op_texts(&chunk);
        // 指令序号：0=JUMP，1=CONST，2=Halt；JUMP 目标是 Halt（序号 2）。
        assert_eq!(texts[0], "JUMP => 标号#2");
        assert_eq!(texts[2], "Halt");
        // 助记符序列剥去操作数。
        assert_eq!(mnemonics(&chunk), vec!["JUMP", "CONST", "Halt"]);
    }

    #[test]
    fn 判断纯值匹配含多候选短路对拍() {
        let source = "\
定义 函数 分类(整数 甲) -> 整数
    变量 结果 = 0
    判断 甲
        为 1
            结果 = 10
        为 2、3
            结果 = 20
        其他
            结果 = 99
    结束
    返回 结果
结束
";
        assert_parity(source);
    }

    #[test]
    fn 判断无subject纯守卫对拍() {
        let source = "\
定义 函数 评级(整数 分) -> 整数
    变量 档 = 0
    判断
        当 分 大于等于 90
            档 = 1
        当 分 大于等于 60
            档 = 2
        其他
            档 = 3
    结束
    返回 档
结束
";
        assert_parity(source);
    }

    #[test]
    fn 判断守卫与值匹配混合对拍() {
        let source = "\
定义 函数 混判(整数 甲) -> 整数
    变量 结果 = 0
    判断 甲
        为 200
            结果 = 1
        当 甲 大于等于 500
            结果 = 2
        为 404
            结果 = 3
    结束
    返回 结果
结束
";
        assert_parity(source);
    }

    #[test]
    fn 判断无default落空对拍() {
        let source = "\
定义 函数 可落空(整数 甲) -> 整数
    变量 结果 = 0
    判断 甲
        为 1
            结果 = 10
        为 2
            结果 = 20
    结束
    返回 结果
结束
";
        assert_parity(source);
    }

    #[test]
    fn 判断缺subject值匹配两路径同文报错() {
        // 无 subject 却出现值匹配（Match）分支：parser 通常已拦，这里直接构造 HIR
        // 验证 lower_hir 后端的 fail-fast 与 AST 直降错误文案对齐。
        use fan_hir::{HirProgram, HirStmt, HirSwitchBranch, HirSwitchKind};
        let switch = HirStmt::Switch {
            subject: None,
            branches: vec![HirSwitchBranch {
                kind: HirSwitchKind::Match(vec![HirExpr::Int(1, fan_ast::Position::new(1, 1))]),
                body: Vec::new(),
                pos: fan_ast::Position::new(1, 1),
            }],
            pos: fan_ast::Position::new(1, 1),
        };
        let program = HirProgram {
            entry: vec![switch],
            functions: Vec::new(),
            top_order: vec![fan_hir::HirTopItem::Entry(0)],
            ..Default::default()
        };
        let hir_err = lower_hir(&program).expect_err("缺 subject 的值匹配应报错");
        assert!(
            hir_err.contains("判断 值匹配分支缺少匹配对象"),
            "实际错误：{hir_err}"
        );
    }

    #[test]
    fn 定次循环字面量次数对拍() {
        let source = "\
定义 函数 数到五() -> 整数
    变量 和 = 0
    重复 5 次
        和 = 和 + 1
    结束
    返回 和
结束
";
        assert_parity(source);
    }

    #[test]
    fn 次数为标识符与表达式对拍() {
        let source = "\
定义 函数 计次(整数 上限) -> 整数
    变量 和 = 0
    重复 上限 次
        和 = 和 + 1
    结束
    重复 上限 加 1 次
        和 = 和 + 1
    结束
    返回 和
结束
";
        assert_parity(source);
    }

    #[test]
    fn times内break与continue对拍() {
        let source = "\
定义 函数 跳次(整数 上限) -> 整数
    变量 和 = 0
    变量 计数 = 0
    重复 上限 次
        计数 = 计数 + 1
        如果 计数 等于 2 那么
            继续
        结束
        如果 计数 大于 4 那么
            跳出
        结束
        和 = 和 + 计数
    结束
    返回 和
结束
";
        assert_parity(source);
        assert_times_continue_target(source);
    }

    /// Continue 的 Jump 必须落到计数器递减，而不是绕过它回到条件起点。
    /// 循环末尾正常回跳也指向条件，因此这里只检查目标为递减序列的那个 Jump。
    fn assert_times_continue_target(source: &str) {
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let ast_chunk = compile_program(&program).expect("AST 直降应成功");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");

        for module in [ast_chunk, hir_chunk] {
            let function = module
                .functions
                .iter()
                .find(|function| function.name == "跳次")
                .expect("缺少跳次函数");
            let texts = op_texts(&function.body);
            let mut checked = 0;
            for text in &texts {
                let Some(target) = text
                    .strip_prefix("JUMP => 标号#")
                    .and_then(|target| target.parse::<usize>().ok())
                else {
                    continue;
                };
                if texts[target].starts_with("LOAD_LOCAL")
                    && texts[target + 1].contains("Int(1)")
                    && texts[target + 2].contains("减")
                {
                    checked += 1;
                    assert!(texts[target + 3].starts_with("STORE_LOCAL"), "{texts:?}");
                    let condition = texts[target + 4]
                        .strip_prefix("JUMP => 标号#")
                        .and_then(|target| target.parse::<usize>().ok())
                        .unwrap_or_else(|| panic!("递减后应回跳条件：{texts:?}"));
                    assert!(texts[condition].starts_with("LOAD_LOCAL"), "{texts:?}");
                    assert!(texts[condition + 1].contains("Int(0)"), "{texts:?}");
                    assert!(texts[condition + 2].contains("小于等于"), "{texts:?}");
                    assert!(
                        texts[condition + 3].starts_with("JUMP_IF_TRUE"),
                        "{texts:?}"
                    );
                }
            }
            assert_eq!(checked, 1, "Continue 应恰好回填到一次递减：{texts:?}");
        }
    }

    #[test]
    fn 嵌套times同名计数器独立槽对拍() {
        let source = "\
定义 函数 嵌套() -> 整数
    变量 和 = 0
    重复 3 次
        重复 2 次
            和 = 和 + 1
        结束
    结束
    返回 和
结束
";
        assert_parity(source);
    }

    #[test]
    fn 零次与非正次数首判即退对拍() {
        // 注：负数字面量 `-3` 解析为 Expr::Unary，尚未纳入 HIR 切片，
        // 这里用次数 0 与「甲 减 100」这类求值为非正的二元表达式覆盖首判即退。
        let source = "\
定义 函数 边界(整数 甲) -> 整数
    变量 和 = 0
    重复 0 次
        和 = 和 + 100
    结束
    重复 甲 减 100 次
        和 = 和 + 1
    结束
    返回 和
结束
";
        assert_parity(source);
    }

    #[test]
    fn 单变量遍历对拍() {
        let source = "\
定义 函数 求和(数组 数据) -> 整数
    变量 和 = 0
    遍历 数据 中的 元素
        和 = 和 + 元素
    结束
    返回 和
结束
";
        assert_parity(source);
    }

    #[test]
    fn 元素加序号双变量遍历对拍() {
        let source = "\
定义 函数 带序号(数组 数据) -> 整数
    变量 累计 = 0
    遍历 数据 中的 元素 序号
        累计 = 累计 + 元素 + 序号
    结束
    返回 累计
结束
";
        assert_parity(source);
    }

    #[test]
    fn 遍历内break与continue对拍() {
        let source = "\
定义 函数 跳项(数组 数据) -> 整数
    变量 计数 = 0
    遍历 数据 中的 元素
        如果 元素 等于 0 那么
            继续
        结束
        如果 元素 大于 5 那么
            跳出
        结束
        计数 = 计数 + 1
    结束
    返回 计数
结束
";
        assert_parity(source);
    }

    #[test]
    fn 嵌套遍历槽位与作用域对拍() {
        let source = "\
定义 函数 嵌套(数组 外组, 数组 内组) -> 整数
    变量 和 = 0
    遍历 外组 中的 外元
        遍历 内组 中的 内元
            和 = 和 + 外元 + 内元
        结束
    结束
    返回 和
结束
";
        assert_parity(source);
    }

    #[test]
    fn 函数调用作为遍历对象对拍() {
        // iterable 为函数调用（动态标签）。被调函数用参数透传，避免触发 H2-1 尚未
        // 实现的跨函数 upvalue 捕获（同级函数引用老路径发 LOAD_UPVALUE，超出当前切片）；
        // DYNAMIC 标签的对拍语义已由本用例的 ForStep tag=3 覆盖。
        let source = "\
定义 函数 汇总(数组 数据) -> 整数
    变量 和 = 0
    遍历 标识(数据) 中的 元素 序号
        和 = 和 + 序号
    结束
    返回 和
结束
";
        assert_parity(source);
    }

    #[test]
    fn 五类字面量对拍() {
        let source = "\
定义 函数 字面量(整数 甲) -> 整数
    变量 文本 = \"你好\"
    变量 成立 = 真
    变量 空槽 = 空
    变量 比值 = 3.14
    变量 单字 = '中'
    打印(文本)
    如果 成立 那么
        甲 = 甲 + 1
    结束
    返回 甲
结束
";
        assert_parity(source);
    }

    #[test]
    fn 字面量作调用实参与二元操作数对拍() {
        // 字面量作 Call 实参与 Binary 操作数；被调函数在同函数内仅以名字引用，
        // 规避 H2-1 未实现的跨函数 upvalue（同级函数引用老路径发 LOAD_UPVALUE）。
        let source = "\
定义 函数 组装(整数 甲) -> 整数
    变量 标记 = 打印(1、\"x\"、真)
    变量 和 = 甲 + 2
    变量 拼接 = 3.14 + 0.5
    返回 和
结束
";
        assert_parity(source);
    }

    #[test]
    fn 负数与逻辑非及嵌套一元对拍() {
        // 负数（Times 档曾受阻的 Expr::Unary 形态）、逻辑非、嵌套一元。
        let source = "\
定义 函数 一元(整数 甲, 布尔 旗) -> 整数
    变量 负 = -甲
    变量 否 = 非 旗
    变量 嵌套 = 非 -甲
    如果 否 那么
        负 = 负 + 嵌套
    结束
    返回 负
结束
";
        assert_parity(source);
    }

    #[test]
    fn 同值字面量重复常量去重对拍() {
        // 重复的字符串/整数/布尔字面量：两路径常量池去重后值集合须相等。
        let source = "\
定义 函数 去重(整数 甲) -> 整数
    变量 文本甲 = \"同名\"
    变量 文本乙 = \"同名\"
    变量 布尔甲 = 真
    变量 布尔乙 = 真
    变量 和 = 甲 + 100 + 100
    返回 和
结束
";
        assert_parity(source);
    }

    #[test]
    fn 空值与字符串此前受阻场景回归对拍() {
        let source = "\
定义 函数 可空(整数 甲) -> 字符串
    变量 结果 = 空
    如果 甲 大于 0 那么
        结果 = \"正数\"
    否则
        结果 = \"非正\"
    结束
    返回 结果
结束
";
        assert_parity(source);
    }

    #[test]
    fn 成员访问与链式成员对拍() {
        let source = "\
定义 函数 成员面(字典 映射, 数组 名单) -> 整数
    变量 长 = 名单 的 长度
    变量 端口 = 映射 的 配置 的 端口
    变量 标题 = 映射.标题
    返回 长
结束
";
        assert_parity(source);
    }

    #[test]
    fn 下标访问与嵌套下标对拍() {
        let source = "\
定义 函数 下标面(数组 名单, 字典 映射) -> 整数
    变量 首 = 名单[0]
    变量 嵌 = 映射[0][1]
    变量 成员下标 = 映射 的 表[2]
    返回 首
结束
";
        assert_parity(source);
    }

    #[test]
    fn 多实参方法调用栈序对拍() {
        // 方法调用：实参先压栈、接收者后压栈、GetMember、Call(argc)；不发 InvokeMethod。
        let source = "\
定义 函数 方法面(数组 名单, 整数 甲, 整数 乙) -> 整数
    名单.追加(甲)
    名单.插入(0、乙)
    变量 果 = 名单.查找(甲 加 乙)
    返回 果
结束
";
        assert_parity(source);
    }

    #[test]
    fn 方法调用展开实参使用标记栈与标记调用() {
        let source = "\
定义 函数 收集面(任意 包, 数组 甲, 数组 乙)
    包.收集(0, ...甲, 2, ...乙)
    包.子包.收集(...甲, 取更多())
结束
";
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        let function = chunk
            .functions
            .iter()
            .find(|function| function.name == "收集面")
            .expect("缺少收集面函数");
        let texts = op_texts(&function.body);
        let marked = texts
            .iter()
            .position(|text| text == "CALL_MARKED")
            .unwrap_or_else(|| panic!("缺少 CallMarked：{texts:?}"));

        assert!(texts[marked - 1].starts_with("GET_MEMBER"), "{texts:?}");
        assert!(texts[marked - 1].contains("\"收集\""), "{texts:?}");
        assert!(texts[marked - 2].starts_with("LOAD_LOCAL"), "{texts:?}");
        assert_eq!(texts[marked - 3], "SPREAD", "{texts:?}");
        assert!(texts[marked - 4].starts_with("LOAD_LOCAL"), "{texts:?}");
        assert!(texts[marked - 5].contains("Int(2)"), "{texts:?}");
        assert_eq!(texts[marked - 6], "SPREAD", "{texts:?}");
        assert!(texts[marked - 7].starts_with("LOAD_LOCAL"), "{texts:?}");
        assert!(texts[marked - 8].contains("Int(0)"), "{texts:?}");
        assert_eq!(texts[marked - 9], "PUSH_MARK", "{texts:?}");
        assert_eq!(
            texts
                .iter()
                .filter(|text| text.as_str() == "SPREAD")
                .count(),
            3,
            "每个 Spread value 只能降低并展开一次：{texts:?}"
        );
        assert_eq!(
            texts
                .iter()
                .filter(|text| text.as_str() == "PUSH_MARK")
                .count(),
            2,
            "每个 marked 调用只能有一个标记：{texts:?}"
        );
        assert!(
            !texts[marked - 9..=marked]
                .iter()
                .any(|text| text.starts_with("CALL argc=")),
            "外层含 Spread 方法调用不得改发 Call(argc)：{texts:?}"
        );
    }

    #[test]
    fn 无括号零参调用对拍() {
        // parser 仅在「表达式语句」上下文把无括号成员（如 名单.长度 单独成行）
        // 产 MaybeCall(auto) → CallIfFunc；变量初值里的同名写法只是普通 Member。
        let source = "\
定义 函数 零参面(数组 名单, 字典 映射) -> 整数
    名单.长度
    映射.配置
    变量 长 = 0
    返回 长
结束
";
        assert_parity(source);
        // 显式坐实两路径都发射 CALL_IF_FUNC（而非普通 GetMember 后不调用）。
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let ast_chunk: ModuleChunk = compile_program(&program).expect("AST 直降应成功");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        for chunk in [&ast_chunk, &hir_chunk] {
            let func = &chunk.functions[0];
            let m = mnemonics(&func.body);
            assert!(
                m.iter().any(|n| n == "CALL_IF_FUNC"),
                "无括号零参调用应发射 CALL_IF_FUNC，实际 {m:?}"
            );
        }
    }

    #[test]
    fn 字段赋值与下标赋值对拍() {
        let source = "\
定义 函数 赋值面(数组 名单, 字典 映射, 整数 值) -> 整数
    名单[1] = 值
    映射.名 = \"凡\"
    映射 的 计数 = 值 加 1
    返回 值
结束
";
        assert_parity(source);
    }

    #[test]
    fn 成员方法面嵌入控制流对拍() {
        let source = "\
定义 函数 组合面(数组 名单, 整数 上限) -> 整数
    变量 和 = 0
    遍历 名单 中的 元素
        如果 元素 大于 0 那么
            和 = 和 加 元素
            名单.记录(元素)
        结束
        如果 和 大于 上限 那么
            跳出
        结束
    结束
    变量 首 = 名单[0]
    返回 和
结束
";
        assert_parity(source);
    }

    #[test]
    fn 数组与字典字面量对拍() {
        let source = "\
定义 函数 字面量(整数 甲) -> 整数
    变量 空表 = []
    变量 数表 = [1, 2, 甲, 4]
    变量 空映 = {}
    变量 映表 = {\"名\": \"凡\", \"值\": 甲}
    返回 数表[0]
结束
";
        assert_parity(source);
    }

    #[test]
    fn 含展开数组与字典对拍() {
        // PushMark/Spread/BuildArrayMarked 与 SpreadDict/BuildDictMarked 序列。
        let source = "\
定义 函数 展开面(数组 旧表, 字典 旧映) -> 整数
    变量 展表 = [0, ...旧表, 4]
    变量 副本 = [...旧表]
    变量 展映 = {...旧映, \"x\": 1}
    返回 展表[0]
结束
";
        assert_parity(source);
    }

    #[test]
    fn 元组与四种切片边界对拍() {
        let source = "\
定义 函数 切片面(数组 数列, 字符串 文本) -> 整数
    变量 双甲, 双乙 = 1, 2
    变量 全片 = 数列[:]
    变量 起片 = 数列[2:]
    变量 止片 = 数列[:3]
    变量 间片 = 数列[1:3]
    变量 字符片 = 文本[2:4]
    返回 双甲
结束
";
        assert_parity(source);
    }

    #[test]
    fn 多目标声明与赋值对拍() {
        // 空元组无初值（逐名 Nil+StoreLocal）、Tuple 右侧（UnpackTuple）、MultiAssign。
        let source = "\
定义 函数 多目标(整数 甲) -> 整数
    变量 有甲, 有乙 = 1, 2
    变量 无甲, 无乙
    有甲, 有乙 = 3, 4
    无甲 = 甲
    返回 有甲
结束
";
        assert_parity(source);
    }

    #[test]
    fn 多返回值元组右侧多声明对拍() {
        // 单函数内：Tuple 右侧经 UnpackTuple 解构（规避跨函数 upvalue 边界，
        // Call 右侧的 MultiDecl 由 fan-sdk 全量测试与结构单测另覆盖）。
        let source = "\
定义 函数 消费(整数 甲) -> 整数
    变量 双甲, 双乙 = 甲, 2
    变量 无甲, 无乙
    双甲, 双乙 = 3, 4
    返回 双甲 加 双乙
结束
";
        assert_parity(source);
    }

    #[test]
    fn 按名调用实参展开对拍() {
        // 可变参数调用：PushMark/Spread/CallMarked（无 argc），对齐 compile_call。
        // 被调函数在同函数内仅以名字引用，规避跨函数 upvalue；实参展开序列是本档重点。
        let source = "\
定义 函数 调用面(整数 甲) -> 整数
    变量 表 = [甲, 2]
    变量 果 = 打印(...[1, 2, 3], ...表)
    返回 甲
结束
";
        assert_parity(source);
    }

    #[test]
    fn 间接调用精确栈序与argc对拍() {
        let source = "\
定义 函数 调用面(任意 表, 任意 回调)
    表[\"cb\"](21)
    回调[0](1, 2)
    表[\"zero\"]()
结束
";
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        let function = chunk
            .functions
            .iter()
            .find(|function| function.name == "调用面")
            .expect("缺少调用面函数");
        let texts = op_texts(&function.body);
        let get_indexes: Vec<_> = texts
            .iter()
            .enumerate()
            .filter_map(|(index, text)| (text == "GetIndex").then_some(index))
            .collect();
        assert_eq!(get_indexes.len(), 3, "应有三个 Index callee：{texts:?}");

        let first = get_indexes[0];
        assert!(texts[first - 3].contains("Int(21)"), "{texts:?}");
        assert!(texts[first - 2].starts_with("LOAD_LOCAL"), "{texts:?}");
        assert!(texts[first - 1].contains("\"cb\""), "{texts:?}");
        assert_eq!(texts[first + 1], "CALL argc=1", "{texts:?}");

        let second = get_indexes[1];
        assert!(texts[second - 4].contains("Int(1)"), "{texts:?}");
        assert!(texts[second - 3].contains("Int(2)"), "{texts:?}");
        assert!(texts[second - 2].starts_with("LOAD_LOCAL"), "{texts:?}");
        assert!(texts[second - 1].contains("Int(0)"), "{texts:?}");
        assert_eq!(texts[second + 1], "CALL argc=2", "{texts:?}");

        let zero = get_indexes[2];
        assert!(texts[zero - 2].starts_with("LOAD_LOCAL"), "{texts:?}");
        assert!(texts[zero - 1].contains("\"zero\""), "{texts:?}");
        assert_eq!(texts[zero + 1], "CALL argc=0", "{texts:?}");
        assert!(
            !texts.iter().any(|text| {
                text.starts_with("CALL_NATIVE")
                    || text.starts_with("MIXFIX_CALL")
                    || text.starts_with("NEW_NAMED")
            }),
            "间接 callee 不得走按名特例：{texts:?}"
        );
    }

    #[test]
    fn 间接调用展开实参使用标记栈与标记调用() {
        let source = "\
定义 函数 收集面(任意 表, 任意 更多)
    表[\"收集\"](1, ...更多)
结束
";
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        let function = &chunk.functions[0];
        let texts = op_texts(&function.body);
        let marked = texts
            .iter()
            .position(|text| text == "CALL_MARKED")
            .unwrap_or_else(|| panic!("缺少 CallMarked：{texts:?}"));

        assert_eq!(texts[marked - 1], "GetIndex", "{texts:?}");
        assert!(texts[marked - 2].contains("\"收集\""), "{texts:?}");
        assert!(texts[marked - 3].starts_with("LOAD_LOCAL"), "{texts:?}");
        assert_eq!(texts[marked - 4], "SPREAD", "{texts:?}");
        assert!(texts[marked - 5].starts_with("LOAD_LOCAL"), "{texts:?}");
        assert!(texts[marked - 6].contains("Int(1)"), "{texts:?}");
        assert_eq!(texts[marked - 7], "PUSH_MARK", "{texts:?}");
        assert_eq!(
            texts
                .iter()
                .filter(|text| text.as_str() == "SPREAD")
                .count(),
            1,
            "Spread value 只能降低并展开一次：{texts:?}"
        );
        assert!(
            !texts.iter().any(|text| text.starts_with("CALL argc=")),
            "含 Spread 时不得改发 Call(argc)：{texts:?}"
        );
    }

    #[test]
    fn 间接调用嵌套callee与模块入口完整对拍() {
        let source = "\
定义 函数 调用面(任意 表, 任意 回调, 任意 更多)
    变量 甲 = 表[\"cb\"](1, 2 加 3)
    变量 乙 = 回调[0]()
    变量 丙 = 回调()(甲)
    变量 丁 = 表[\"spread\"](1, ...更多)
    返回 甲
结束

变量 包 = {\"cb\": 空}
包[\"cb\"]()
";
        assert_parity(source);
    }

    #[test]
    fn 复合量嵌入遍历与成员下标对拍() {
        let source = "\
定义 函数 组合面(数组 名单) -> 整数
    变量 和 = 0
    遍历 [1, 2, 3] 中的 元素
        如果 元素 大于 0 那么
            和 = 和 加 元素
        结束
    结束
    变量 映表 = {\"k\": 名单}
    变量 取 = 映表[\"k\"][0]
    返回 和
结束
";
        assert_parity(source);
    }

    #[test]
    fn foreach静态类型标签两路径一致() {
        // 仅当 iterable 是字面量本身时才命中静态标签：数组字面量→ARRAY(0)、
        // 字符串字面量→STRING(1)、字典字面量→DICT(2)；标识符 iterable 两路径均为 DYNAMIC(3)。
        let source = "\
定义 函数 标签面() -> 整数
    变量 和 = 0
    遍历 [1, 2, 3] 中的 元素
        和 = 和 加 元素
    结束
    遍历 \"凡语言\" 中的 字
        和 = 和 加 1
    结束
    遍历 {\"a\": 1, \"b\": 2} 中的 键
        和 = 和 加 1
    结束
    返回 和
结束
";
        assert_parity(source);
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let ast_chunk: ModuleChunk = compile_program(&program).expect("AST 直降应成功");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        for chunk in [&ast_chunk, &hir_chunk] {
            let texts = op_texts(&chunk.functions[0].body);
            let tags: Vec<&str> = texts
                .iter()
                .filter_map(|t| {
                    t.strip_prefix("FOR_STEP tag=")
                        .map(|rest| rest.split(' ').next().unwrap_or(""))
                })
                .collect();
            // 依次为数组字面量(0)、字符串字面量(1)、字典字面量(2)。
            assert_eq!(tags, vec!["0", "1", "2"], "静态标签序列不符：{tags:?}");
        }
    }

    #[test]
    fn 原生绑定与公开导出对拍() {
        // core 裸名 + ext 模块.函数；native 不进函数表，公开者进 native_exports/exports。
        let source = "\
定义 公开 原生(\"print\") 函数 打印(任意... 值)
    返回 空
结束

定义 原生(\"json.jsonEncode\") 函数 编码(任意 值) -> 字符串
    返回 \"\"
结束

定义 公开 函数 普通(整数 甲) -> 整数
    返回 甲
结束

定义 公开 变量 计数 = 3
";
        assert_parity(source);
        // 显式坐实 native 不进函数表、普通函数进表。
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let ast_chunk: ModuleChunk = compile_program(&program).expect("AST 直降应成功");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        let names = |c: &ModuleChunk| {
            c.functions
                .iter()
                .map(|f| f.name.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&ast_chunk), names(&hir_chunk));
        assert_eq!(names(&hir_chunk), vec!["普通".to_string()]);
        assert_eq!(
            hir_chunk.native_exports,
            vec![("打印".to_string(), "print".to_string())]
        );
        assert_eq!(
            hir_chunk.exports,
            vec!["打印".to_string(), "普通".to_string(), "计数".to_string()]
        );
    }

    #[test]
    fn 原生调用与含展开实参对拍() {
        // 普通原生调用发 CallNative；含展开实参发 CallNativeMarked。
        let source = "\
定义 原生(\"print\") 函数 打印(任意... 值)
    返回 空
结束

定义 函数 调用面(整数 甲) -> 整数
    打印(甲, 2)
    打印(...[1, 2], ...[3])
    返回 甲
结束
";
        assert_parity(source);
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        let body = &hir_chunk.functions[0].body;
        let texts = op_texts(body);
        assert!(
            texts.iter().any(|t| t.starts_with("CALL_NATIVE")),
            "应发 CallNative：{texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.starts_with("CALL_NATIVE_MARKED")),
            "应发 CallNativeMarked：{texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t.starts_with("CALL_MARKED")),
            "不应发普通 CallMarked"
        );
    }

    #[test]
    fn native别名匹配不检查局部遮蔽与老路径一致() {
        // 即使参数与 native 别名同名，编译期别名查询无条件命中（对齐 compile_call：
        // native 别名不做 bound 检查，遮蔽由运行期名字解析负责），两路径都发 CallNative。
        let source = "\
定义 原生(\"print\") 函数 打印(任意... 值)
    返回 空
结束

定义 函数 遮蔽面(整数 打印) -> 整数
    打印(打印)
    返回 打印
结束
";
        assert_parity(source);
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        let texts = op_texts(&hir_chunk.functions[0].body);
        assert!(
            texts.iter().any(|t| t.starts_with("CALL_NATIVE")),
            "别名应无条件命中发 CallNative：{texts:?}"
        );
    }

    #[test]
    fn native与普通函数交错声明的函数表槽位对拍() {
        // native 跳过 MakeClosure、普通函数索引连续，锁定函数表与 top_slots 不错位。
        // 函数体内只调 native 别名（不跨函数引用普通函数，规避已知 upvalue 边界）。
        let source = "\
定义 原生(\"a\") 函数 原生甲(整数 数) -> 整数
    返回 数
结束

定义 函数 普通乙(整数 数) -> 整数
    原生甲(数)
    返回 数
结束

定义 原生(\"b\") 函数 原生丙(整数 数) -> 整数
    返回 数
结束

定义 函数 普通丁(整数 数) -> 整数
    原生丙(数)
    返回 数
结束
";
        assert_parity(source);
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let ast_chunk: ModuleChunk = compile_program(&program).expect("AST 直降应成功");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        let names = |c: &ModuleChunk| {
            c.functions
                .iter()
                .map(|f| f.name.clone())
                .collect::<Vec<_>>()
        };
        // 两个 native 不进函数表，仅两个普通函数，顺序与 AST 直降一致。
        assert_eq!(names(&ast_chunk), names(&hir_chunk));
        assert_eq!(
            names(&hir_chunk),
            vec!["普通乙".to_string(), "普通丁".to_string()]
        );
        assert_eq!(ast_chunk.top_slots, hir_chunk.top_slots);
    }

    #[test]
    fn 单条与多条导入对拍() {
        // 显式 作为 别名 + 省略 作为 的默认别名；IMPORT_NAMES 后接 STORE_LOCAL。
        let source = "\
导入 \"基础/系统\" 作为 系统
导入 \"集合/数组\"
变量 首 = 1
";
        assert_parity(source);
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        assert_eq!(
            hir.imports,
            vec!["基础/系统".to_string(), "集合/数组".to_string()]
        );
        let hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        let texts = op_texts(&hir_chunk.entry);
        assert!(
            texts.iter().any(|t| t.starts_with("IMPORT_NAMES")),
            "应发 ImportNames：{texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t.starts_with("LOAD_MODULE")),
            "不应发 LoadModule"
        );
        // 导入别名是当前模块局部，不进 exports。
        assert!(hir_chunk.exports.is_empty());
        assert_eq!(
            hir_chunk.imports,
            vec!["基础/系统".to_string(), "集合/数组".to_string()]
        );
    }

    #[test]
    fn 同路径重复导入去重对拍() {
        // 同路径两次导入：语句保留两条、imports 元数据只记一次。
        // 导入置于函数声明之前（真实库文件的固定写法），规避 HIR 两阶段函数提升
        // （MakeClosure 先于 entry 语句）与 AST 源码顺序在「交错声明」时的架构性差异。
        let source = "\
导入 \"基础/系统\" 作为 甲
导入 \"基础/系统\" 作为 乙
定义 公开 函数 取数(整数 计数) -> 整数
    返回 计数
结束
";
        assert_parity(source);
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let ast_chunk: ModuleChunk = compile_program(&program).expect("AST 直降应成功");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        assert_eq!(ast_chunk.imports, hir_chunk.imports);
        assert_eq!(hir_chunk.imports, vec!["基础/系统".to_string()]);
        // 入口两条 IMPORT_NAMES 都在（语句不丢），元数据去重。
        let count = op_texts(&hir_chunk.entry)
            .iter()
            .filter(|t| t.starts_with("IMPORT_NAMES"))
            .count();
        assert_eq!(count, 2);
        // 公开函数仍正常导出，导入别名不混入 exports。
        assert_eq!(hir_chunk.exports, vec!["取数".to_string()]);
    }

    #[test]
    fn 导入别名与原生声明混合对拍() {
        // 导入在前、声明在后；导入别名上的成员访问走既有 GetMember，native 走 CallNative。
        let source = "\
导入 \"基础/系统\" 作为 系统
定义 原生(\"print\") 函数 打印(任意... 值)
    返回 空
结束
定义 函数 用模块(整数 甲) -> 整数
    打印(甲)
    返回 甲
结束
";
        assert_parity(source);
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        assert_eq!(hir_chunk.imports, vec!["基础/系统".to_string()]);
        // 导入别名不进 exports/native_exports。
        assert!(hir_chunk.exports.is_empty());
        assert!(hir_chunk.native_exports.is_empty());
    }

    #[test]
    fn 单默认与双默认参数对拍() {
        // 单默认 + 双默认；默认值为字面量，序言发 ArgCount/Const/BinOp/Dup/JumpIfFalse/...。
        let source = "\
定义 函数 截取(数组 列表，整数 开始，整数 数量 = 5) -> 数组
    返回 列表
结束
定义 函数 运行(字符串 命令，任意 参数 = 空，任意 选项 = 空)
    返回 空
结束
";
        assert_parity(source);
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        let f1 = &hir_chunk.functions[0];
        assert_eq!(f1.arity.optional, 1);
        assert_eq!(f1.arity.fixed, 3);
        let f2 = &hir_chunk.functions[1];
        assert_eq!(f2.arity.optional, 2);
        // 函数体序言含 ArgCount 与跳转。
        let texts = op_texts(&f1.body);
        assert!(
            texts.iter().any(|t| t.starts_with("ARG_COUNT")),
            "{texts:?}"
        );
        assert!(texts.iter().any(|t| t.starts_with("JUMP_IF_FALSE")));
    }

    #[test]
    fn 分段函数定义与同根重载调用对拍() {
        // 同根名两个分段重载 + 空末段分段；定义侧 mixfix、调用侧 MixfixCall 与模块表去重。
        let source = "\
定义 函数 修改(字符串 值)的状态为(字符串 状态) -> 字符串
    返回 状态
结束
定义 函数 修改(整数 值)的状态为(字符串 状态) -> 字符串
    返回 状态
结束
定义 函数 标记(字符串 值)的状态为无效() -> 字符串
    返回 值
结束
定义 函数 主()
    变量 甲 = 修改(1)的状态为(\"x\")
    变量 乙 = 标记(\"a\")的状态为无效()
    返回 甲
结束
";
        assert_parity(source);
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let ast_chunk: ModuleChunk = compile_program(&program).expect("AST 直降应成功");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        // 两个分段定义带 mixfix，普通函数主()不带。
        let seg_count = hir_chunk
            .functions
            .iter()
            .filter(|f| f.mixfix.is_some())
            .count();
        assert_eq!(seg_count, 3);
        assert_eq!(
            hir_chunk.functions[0]
                .mixfix
                .as_ref()
                .expect("首个函数应为分段定义")
                .signature,
            "修改(字符串)的状态为(字符串)"
        );
        assert_eq!(
            hir_chunk.functions[0].mixfix.as_ref().unwrap().signature,
            ast_chunk.functions[0].mixfix.as_ref().unwrap().signature
        );
        // 模块段结构表两路径内容集合一致（去重后）。
        assert_eq!(ast_chunk.mixfix_calls.len(), hir_chunk.mixfix_calls.len());
        // 主函数体发出 MIXFIX_CALL。
        let main_fn = hir_chunk
            .functions
            .iter()
            .find(|f| f.name == "主")
            .expect("应有主函数");
        assert!(
            mnemonics(&main_fn.body).iter().any(|m| m == "MIXFIX_CALL"),
            "主函数应发 MixfixCall"
        );
    }

    #[test]
    fn member分段调用完整模块结构与不加载receiver对拍() {
        let source = "\
导入 \"基础/模块工具\" 作为 工具
导入 \"时间/时间\" 作为 时间模块
导入 \"文本/字符串\" 作为 字符串模块

函数 测试跨模块分段函数()
    返回 工具.求([3, 9, 2])的最大值()
结束

函数 测试时间加减()
    变量 时间戳 = 1000000
    返回 时间模块.在(时间戳)上加秒(5)
结束

函数 测试字符串替换()
    变量 甲 = 字符串模块.把(\"a-b-a\")里的(\"a\")替换成(\"X\")
    变量 乙 = 字符串模块.把(\"abc\")里的(\"\")替换成(\"X\")
    返回 甲
结束
";
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        assert_eq!(chunk.mixfix_calls.len(), 3, "同构字符串调用应去重");
        for name in ["测试跨模块分段函数", "测试时间加减", "测试字符串替换"] {
            let function = chunk
                .functions
                .iter()
                .find(|f| f.name == name)
                .unwrap_or_else(|| panic!("应存在函数 {name}"));
            assert!(
                function.upvalues.is_empty(),
                "{name} 不应登记模块 receiver upvalue"
            );
            let ops = mnemonics(&function.body);
            assert!(
                ops.iter().any(|op| op == "MIXFIX_CALL"),
                "{name} 应发 MixfixCall：{ops:?}"
            );
            for forbidden in ["LOAD_UPVALUE", "GET_MEMBER", "CALL"] {
                assert!(
                    !ops.iter().any(|op| op == forbidden),
                    "{name} 不应额外发射 {forbidden}：{ops:?}"
                );
            }
        }
    }

    #[test]
    fn 分段与普通native函数混合不扰动函数表() {
        // 分段 + native + 普通函数混合，验证函数表/槽位/arity 不回归。
        let source = "\
定义 原生(\"print\") 函数 打印(任意... 值)
    返回 空
结束
定义 函数 问好(字符串 名)的问候() -> 字符串
    打印(名)
    返回 名
结束
定义 函数 普通(整数 甲) -> 整数
    返回 甲
结束
";
        assert_parity(source);
    }

    #[test]
    fn 分段调用展开实参两路径同文报错() {
        // 分段调用不支持展开实参，两路径都拒绝且错误消息一致。
        let source = "\
定义 函数 修改(整数 值)的状态为(字符串 状态) -> 字符串
    返回 状态
结束
定义 函数 主(数组 入参)
    返回 修改(...入参)的状态为(\"x\")
结束
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let ast_err = compile_program(&program).expect_err("AST 直降应拒绝展开实参");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let hir_err = lower_hir(&hir).expect_err("HIR 路径应拒绝展开实参");
        assert_eq!(ast_err, hir_err);
        assert!(ast_err.contains("分段函数调用不支持展开参数"));
    }

    #[test]
    fn 复合赋值四种运算与复杂右值对拍() {
        let source = "\
定义 函数 计算(整数 甲, 整数 乙)
    甲 += 乙 乘 2
    甲 -= 乙 加 1
    甲 *= 2
    甲 /= 2
    返回 甲
结束
";
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        let func = chunk.functions.iter().find(|f| f.name == "计算").unwrap();
        let ops = mnemonics(&func.body);
        // 四次读改写均以 StoreLocal 结束，且复合语句本身不产生额外 Pop。
        assert_eq!(
            ops.iter().filter(|m| m.as_str() == "STORE_LOCAL").count(),
            4
        );
        assert!(!ops.iter().any(|m| m == "Pop"));
    }

    #[test]
    fn 模块根名字复合赋值对拍() {
        let source = "\
变量 总数 = 1
总数 += 2
总数 -= 1
总数 *= 3
总数 /= 2
总数
";
        assert_parity(source);
    }

    #[test]
    fn 自增自减前后缀与表达式上下文对拍() {
        let source = "\
定义 函数 计算(整数 计数)
    变量 旧 = 计数++
    变量 新 = ++计数
    变量 尾 = 0
    尾 = 计数--
    print(计数++)
    返回 旧 加 新 加 尾
结束
定义 函数 前缀返回(整数 计数)
    返回 --计数
结束
";
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        let func = chunk.functions.iter().find(|f| f.name == "计算").unwrap();
        let ops = mnemonics(&func.body);
        // 三次后缀/前缀初始化与赋值、一次实参中的后缀，均保留 Dup 读写序列。
        assert_eq!(ops.iter().filter(|m| m.as_str() == "Dup").count(), 4);
        // 只有前缀形式额外 Pop 旧值并重新 Load；print 语句的表达式 Pop 不计入 Update 内部。
        let prefix_func = chunk
            .functions
            .iter()
            .find(|f| f.name == "前缀返回")
            .unwrap();
        let prefix_ops = mnemonics(&prefix_func.body);
        assert!(prefix_ops.iter().any(|m| m == "Pop"));
        assert_eq!(prefix_ops.iter().filter(|m| m.as_str() == "Dup").count(), 1);
    }

    #[test]
    fn 字段下标复合赋值与嵌套目标对拍() {
        let source = r#"
定义 函数 计算(任意 对象, 任意 映射, 任意 矩阵, 整数 r, 整数 c, 整数 乙)
    对象.计数 += 乙 乘 2
    对象.计数 -= 1
    对象.计数 *= 2
    对象.计数 /= 2
    映射["计数"] += 3
    矩阵[r][c] += 对象.计数
    矩阵[r][c]++
    --对象.计数
    返回 矩阵[r][c]
结束
变量 顶层 = [1]
顶层[0] += 2
顶层[0]++
"#;
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        assert!(
            chunk
                .top_slots
                .iter()
                .all(|(name, _)| !name.starts_with("$rmw_")),
            "合成槽不得污染模块根 top_slots：{:?}",
            chunk.top_slots
        );
        let function = chunk.functions.iter().find(|f| f.name == "计算").unwrap();
        let text = op_texts(&function.body).join("\n");
        assert!(text.contains("GET_MEMBER") || text.contains("GetMember"));
        assert!(text.contains("SET_MEMBER") || text.contains("SetMember"));
        assert!(text.contains("GET_INDEX") || text.contains("GetIndex"));
        assert!(text.contains("SET_INDEX") || text.contains("SetIndex"));
    }

    #[test]
    fn 字段下标update嵌套上下文与pop规则对拍() {
        let source = r#"
定义 函数 接受(整数 值) -> 整数
    返回 值
结束
定义 函数 上下文(任意 列表, 任意 对象)
    变量 旧 = 列表[0]++
    变量 新 = ++对象.计数
    列表[0]--
    --对象.计数
    返回 接受(列表[0]++)
结束
定义 函数 前缀返回(任意 对象)
    返回 ++对象.计数
结束
"#;
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        let function = chunk.functions.iter().find(|f| f.name == "上下文").unwrap();
        let pops = mnemonics(&function.body)
            .into_iter()
            .filter(|op| op == "Pop")
            .count();
        assert_eq!(pops, 2, "只有两条表达式语句应由外层补 Pop");

        let module_source = "变量 列表 = [1]\n列表[0]++\n++列表[0]\n";
        assert_parity(module_source);
        let (program, errors) = parse_program(module_source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        assert!(
            !mnemonics(&chunk.entry).iter().any(|op| op == "Pop"),
            "模块入口 Update 不应额外 Pop"
        );
        assert!(chunk
            .top_slots
            .iter()
            .all(|(name, _)| !name.starts_with("$rmw_")));
    }

    #[test]
    fn 顶层与函数体表达式语句pop规则对拍() {
        let module_source = "\
变量 计数 = 0
计数 += 2
计数++
";
        assert_parity(module_source);
        let (program, errors) = parse_program(module_source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        assert!(!mnemonics(&chunk.entry).iter().any(|m| m == "Pop"));

        let function_source = "\
定义 函数 自增语句(整数 计数)
    计数++
    返回 计数
结束
";
        assert_parity(function_source);
        let (program, errors) = parse_program(function_source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        let func = &chunk.functions[0];
        assert_eq!(
            mnemonics(&func.body)
                .iter()
                .filter(|m| m.as_str() == "Pop")
                .count(),
            1
        );
    }

    #[test]
    fn 模块顶层分支与全部循环形态完整对拍() {
        let source = "\
导入 \"工具\" 作为 工具
变量 计数 = 0
定义 函数 前置()
    返回 计数
结束
如果 计数 等于 0 那么
    计数 = 1
否则如果 真 那么
    计数 = 2
否则
    计数 = 3
结束
判断 计数
    为 1
        计数 = 10
    为 2、3
        计数 = 20
    其他
        计数 = 30
结束
当 计数 小于 0 循环
    如果 真 那么
        跳出
    结束
结束
重复
    计数 = 计数 加 1
直到 计数 大于 0 结束
重复 2 次
    计数 = 计数 加 1
结束
遍历 [1, 2] 中的 项 序号
    如果 项 等于 1 那么
        继续
    结束
    计数 = 计数 加 项 加 序号
结束
定义 函数 后置()
    返回 计数
结束
";
        assert_parity(source);
    }

    #[test]
    fn 模块顶层多目标字段下标与声明交错完整对拍() {
        let source = "\
变量 甲, 乙 = 1, 2
定义 函数 前置()
    返回 甲
结束
变量 无甲, 无乙
变量 映射 = {\"名\": \"凡\"}
变量 名单 = [1, 2]
甲, 乙 = 3, 4
无甲, 无乙 = 5, 6
映射.名 = \"改\"
映射 的 计数 = 甲 加 乙
名单[0] = 9
名单[1] = 名单[0] 加 乙
定义 函数 后置()
    返回 甲 加 乙
结束
";
        assert_parity(source);
    }

    #[test]
    fn 模块顶层循环外跳转两路径错误一致() {
        for source in ["跳出\n", "继续\n"] {
            let (program, errors) = parse_program(source);
            assert!(errors.is_empty(), "{errors:?}");
            let ast_err = compile_program(&program).expect_err("AST 直降应拒绝顶层循环外跳转");
            let hir = lower_program(&program).expect("顶层跳转应先完成结构降级");
            let hir_err = lower_hir(&hir).expect_err("HIR 后端应拒绝顶层循环外跳转");
            assert_eq!(ast_err, hir_err, "源码：{source}");
        }
    }

    #[test]
    fn 循环计数与累加组合对拍() {
        let source = "\
定义 函数 累加(整数 上限)
    变量 计数 = 0
    变量 和 = 0
    当 计数 小于 上限 循环
        和 += 计数
        计数++
    结束
    返回 和
结束
";
        assert_parity(source);
    }

    #[test]
    fn 读改写非法目标与运算符在后端明确报错() {
        use fan_ast::Position;
        let pos = Position::new(1, 1);
        let ident = || {
            Box::new(HirExpr::Ident {
                name: "甲".to_string(),
                pos,
            })
        };
        let invalid_target = || Box::new(HirExpr::Int(0, pos));
        let one = || HirExpr::Int(1, pos);
        let cases = vec![
            (
                HirStmt::CompoundAssign {
                    target: invalid_target(),
                    op: "加".to_string(),
                    value: one(),
                    pos,
                },
                "复合赋值读改写仅支持标识符、字段或下标目标".to_string(),
            ),
            (
                HirStmt::Expr(HirExpr::Update {
                    target: invalid_target(),
                    op: "加".to_string(),
                    prefix: false,
                    pos,
                }),
                "自增自减读改写仅支持标识符、字段或下标目标".to_string(),
            ),
            (
                HirStmt::CompoundAssign {
                    target: ident(),
                    op: "异或".to_string(),
                    value: one(),
                    pos,
                },
                "未知复合赋值运算符：异或".to_string(),
            ),
            (
                HirStmt::Expr(HirExpr::Update {
                    target: ident(),
                    op: "乘".to_string(),
                    prefix: true,
                    pos,
                }),
                "未知自增运算符：乘".to_string(),
            ),
        ];

        for (stmt, expected) in cases {
            let program = HirProgram {
                entry: vec![stmt],
                top_order: vec![fan_hir::HirTopItem::Entry(0)],
                ..Default::default()
            };
            let err = lower_hir(&program).expect_err("非法读改写应返回错误");
            assert_eq!(err, expected);
        }
    }

    #[test]
    fn 普通模型函数与入口交错对拍() {
        let source = "\
定义 函数 前置()
    返回 空
结束
定义 公开 模型 坐标
    公开 属性 整数 横向
    属性 字符串 名称
结束
变量 起点 = 坐标{横向: 1, 名称: \"家\"}
模型 空模型
结束
定义 函数 后置()
    返回 空
结束
变量 终点 = 坐标{横向: 2}
";
        assert_parity(source);
    }

    #[test]
    fn 模型嵌入元数据与函数入口交错对拍() {
        let source = "\
定义 函数 前置()
    返回 空
结束
模型 左件
    公开 属性 整数 宽度
结束
模型 右件
    公开 属性 整数 宽度
结束
定义 公开 模型 整机
    嵌入 右件
    嵌入 左件
    公开 属性 整数 型号
结束
变量 m = 整机{}
定义 函数 后置()
    返回 空
结束
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let ast_chunk = compile_program(&program).expect("AST 直降应成功");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        assert_eq!(hir.classes.len(), 3);
        assert_eq!(hir.classes[2].embeds, vec!["右件", "左件"]);
        let hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        assert_eq!(hir_chunk.classes[2].embeds, vec!["右件", "左件"]);
        assert_chunks_parity(ast_chunk, hir_chunk);
    }

    #[test]
    fn composite全字段部分字段嵌套与字段读写对拍() {
        let source = "\
模型 坐标
    公开 属性 整数 横向
    公开 属性 整数 纵向
结束
模型 线段
    公开 属性 坐标 起点
    公开 属性 坐标 终点
结束
模型 空盒
结束
定义 函数 更新(任意 物)
    物.纵向 = 5
    返回 物.横向 加 物.纵向
结束
变量 p = 坐标{横向: 3, 纵向: 4}
变量 q = 坐标{横向: 9}
变量 线 = 线段{起点: p, 终点: 坐标{横向: 6, 纵向: 7}}
变量 空对象 = 空盒{}
变量 结果 = 更新(p) 加 q.横向 加 线.终点.横向
";
        assert_parity(source);
    }

    #[test]
    fn 无参构造复用普通调用对拍() {
        let source = "\
模型 坐标
    属性 整数 横向
结束
变量 p = 坐标()
";
        assert_parity(source);
    }

    #[test]
    fn composite缺省字段值按nil降级并与ast对拍() {
        let source = "\
模型 坐标
    属性 整数 横向
结束
变量 p = 坐标{横向: 空}
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let ast_chunk = compile_program(&program).expect("AST 直降应成功");
        let mut hir = lower_program(&program).expect("AST→HIR 应成功");
        let HirStmt::Let { value, .. } = &mut hir.entry[0] else {
            panic!("首条入口语句应为 Let");
        };
        let HirExpr::Composite { fields, .. } = value else {
            panic!("Let 值应为 Composite");
        };
        fields[0].value = None;
        let hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        assert_chunks_parity(ast_chunk, hir_chunk);
    }

    #[test]
    fn composite成员模型与嵌套求值顺序精确一致() {
        let source = "变量 p = 图形.坐标{横向: 3, 嵌套: 坐标{纵向: 4}}\n";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let ast_chunk = compile_program(&program).expect("AST 直降应成功");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        assert_chunks_parity(ast_chunk.clone(), hir_chunk);
        assert_eq!(ast_chunk.top_slots.len(), 1);
        assert_eq!(ast_chunk.top_slots[0].0, "p");
        assert!(
            ast_chunk
                .top_slots
                .iter()
                .all(|(name, _)| !name.starts_with('$')),
            "合成模型槽不得进入模块根导出映射：{:?}",
            ast_chunk.top_slots
        );

        let ops = op_texts(&ast_chunk.entry);
        let position = |needle: &str| {
            ops.iter()
                .position(|text| text.contains(needle))
                .unwrap_or_else(|| panic!("指令中找不到 {needle:?}：{ops:#?}"))
        };
        let outer_model = ops
            .iter()
            .position(|text| text.starts_with("GET_MEMBER") && text.contains("\"坐标\""))
            .expect("应先完整求值 图形.坐标");
        assert!(ops[outer_model + 1].starts_with("STORE_LOCAL"));
        let outer_store = outer_model + 1;
        let first_field = position("\"横向\"");
        let inner_field_name = ops
            .iter()
            .position(|text| text.starts_with("CONST") && text.contains("\"嵌套\""))
            .expect("应包含第二个字段名");
        let inner_model = ops
            .iter()
            .position(|text| text.starts_with("LOAD_GLOBAL") && text.contains("\"坐标\""))
            .expect("嵌套模型应在第二个字段名之后求值");
        let inner_new = position("NEW_INSTANCE");
        let outer_new = ops
            .iter()
            .rposition(|text| text.starts_with("NEW_INSTANCE_DYNAMIC"))
            .expect("应有外层 NewInstanceDynamic");
        assert!(outer_store < first_field);
        assert!(first_field < inner_field_name);
        assert!(inner_field_name < inner_model);
        assert!(inner_model < inner_new);
        assert!(inner_new < outer_new);
        assert!(ops[outer_new - 1].starts_with("LOAD_LOCAL"));
        assert!(ops[outer_new].contains("fields=2"));
    }

    #[test]
    fn 非法非标识符hir模型在后端明确报错() {
        use fan_ast::Position;
        let pos = Position::new(1, 1);
        let program = HirProgram {
            entry: vec![HirStmt::Expr(HirExpr::Composite {
                model: Box::new(HirExpr::Nil(pos)),
                fields: Vec::new(),
                pos,
            })],
            top_order: vec![fan_hir::HirTopItem::Entry(0)],
            ..Default::default()
        };
        let err = lower_hir(&program).expect_err("非标识符模型应被拒绝");
        assert!(err.contains("仅支持标识符或成员模型"), "实际错误：{err}");
    }

    #[test]
    fn 方法接收者字段写入与函数表交错对拍() {
        let source = "\
定义 函数 甲()
    返回 空
结束
定义 原生(\"print\") 函数 记录(任意 值)
    返回 空
结束
模型 计数器
    公开 属性 整数 次数
结束
定义 计数器 的 方法 累加(整数 增量) -> 整数
    自己.次数 = 自己.次数 加 增量
    返回 自己.次数
结束
定义 函数 乙()
    返回 空
结束
变量 c = 计数器{次数: 1}
c.累加(2)
";
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        assert_eq!(chunk.functions.len(), 3, "native 不占函数表");
        assert_eq!(chunk.functions[0].name, "甲");
        assert_eq!(chunk.functions[1].name, "计数器#累加");
        assert_eq!(chunk.functions[2].name, "乙");
        assert_eq!(chunk.methods.len(), 1);
        assert_eq!(chunk.methods[0].class_name, "计数器");
        assert_eq!(chunk.methods[0].method_name, "累加");
        assert_eq!(chunk.methods[0].function_index, 1);
        assert!(!chunk.methods[0].primitive);

        let method = &chunk.functions[1];
        assert_eq!(method.params, vec!["自己", "增量"]);
        assert_eq!(method.param_types, vec!["", "整数"]);
        assert_eq!(method.return_types, vec!["整数"]);
        assert_eq!(method.arity.fixed, 2);
        assert_eq!(method.mixfix, None);

        // 方法声明入口是 MakeClosure + Pop，不以方法名占模块根槽。
        let entry_ops = op_texts(&chunk.entry);
        assert!(
            entry_ops
                .windows(2)
                .any(|pair| pair[0] == "MAKE_CLOSURE fn[1]" && pair[1] == "Pop"),
            "入口缺少方法闭包登记序列：{entry_ops:?}"
        );
        assert!(
            !chunk.top_slots.iter().any(|(name, _)| name == "累加"),
            "方法名不应占 root slot：{:?}",
            chunk.top_slots
        );
        for name in ["甲", "记录", "乙", "计数器"] {
            assert!(
                chunk
                    .top_slots
                    .iter()
                    .any(|(slot_name, _)| slot_name == name),
                "top_slots 缺少 {name}：{:?}",
                chunk.top_slots
            );
        }
    }

    #[test]
    fn 方法默认值可变参数与公开导出对拍() {
        let source = "\
模型 点
    属性 整数 横
结束
定义 点 的 方法 默认偏移(任意 自己, 整数 增量 = 2) -> 整数
    返回 自己.横 加 增量
结束
定义 点 的 方法 收集(整数... 项)
    返回 项
结束
定义 点 的 公开 方法 内公开()
    返回 空
结束
公开 定义 点 的 方法 外公开()
    返回 空
结束
";
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        assert_eq!(chunk.methods.len(), 4);
        assert_eq!(chunk.exports, vec!["外公开".to_string()]);

        let default_method = &chunk.functions[0];
        assert_eq!(default_method.name, "点#默认偏移");
        assert_eq!(default_method.params, vec!["自己", "增量"]);
        assert_eq!(default_method.param_types, vec!["", "整数"]);
        assert_eq!(default_method.return_types, vec!["整数"]);
        assert_eq!(
            default_method.arity,
            crate::chunk::Arity {
                fixed: 2,
                variadic: false,
                optional: 1,
            }
        );

        let variadic_method = &chunk.functions[1];
        assert_eq!(variadic_method.name, "点#收集");
        assert_eq!(variadic_method.params, vec!["自己", "项"]);
        assert_eq!(variadic_method.param_types, vec!["", "整数"]);
        assert_eq!(
            variadic_method.arity,
            crate::chunk::Arity {
                fixed: 1,
                variadic: true,
                optional: 0,
            }
        );
    }

    #[test]
    fn 非法方法顶层引用明确报错() {
        let source = "\
模型 点
结束
定义 点 的 方法 计算()
    返回 1
结束
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");

        let mut duplicate = hir.clone();
        let method_item = duplicate
            .top_order
            .iter()
            .find(|item| matches!(item, fan_hir::HirTopItem::Method { .. }))
            .cloned()
            .expect("top_order 应含方法");
        duplicate.top_order.push(method_item);
        let err = lower_hir(&duplicate).expect_err("重复方法引用应失败");
        assert!(err.contains("重复引用方法下标"), "实际错误：{err}");

        let mut out_of_range = hir.clone();
        out_of_range
            .top_order
            .push(fan_hir::HirTopItem::Method { method_index: 99 });
        let err = lower_hir(&out_of_range).expect_err("越界方法引用应失败");
        assert!(err.contains("超出 methods 范围"), "实际错误：{err}");

        let mut missing = hir;
        let position = missing
            .top_order
            .iter()
            .position(|item| matches!(item, fan_hir::HirTopItem::Method { .. }))
            .expect("top_order 应含方法");
        missing.top_order.remove(position);
        let err = lower_hir(&missing).expect_err("遗漏方法登记应失败");
        assert!(err.contains("未在 top_order 中登记"), "实际错误：{err}");
    }

    #[test]
    fn 扩展方法与普通声明交错及参数元数据对拍() {
        let source = "\
定义 函数 前置()
    返回 空
结束
定义 状态 的 方法 前置问候(任意 自己) -> 整数
    返回 自己
结束
类型 状态 整数
定义 整数 的 方法 偏移(任意 自己, 整数 增量 = 2) -> 整数
    返回 自己 加 增量
结束
模型 点
结束
定义 点 的 方法 面积() -> 整数
    返回 1
结束
定义 函数 后置()
    返回 空
结束
公开 定义 状态 的 方法 收集(整数... 项)
    返回 项
结束
定义 字符串 的 公开 方法 感叹() -> 字符串
    返回 自己 加 \"!\"
结束
";
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        assert_eq!(hir.extension_methods.len(), 4);
        assert_eq!(hir.methods.len(), 1);
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");

        let function_names: Vec<_> = chunk.functions.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            function_names,
            vec![
                "前置",
                "状态#前置问候",
                "整数#偏移",
                "点#面积",
                "后置",
                "状态#收集",
                "字符串#感叹",
            ]
        );
        let method_meta: Vec<_> = chunk
            .methods
            .iter()
            .map(|m| {
                (
                    m.class_name.as_str(),
                    m.method_name.as_str(),
                    m.function_index,
                    m.primitive,
                )
            })
            .collect();
        assert_eq!(
            method_meta,
            vec![
                ("状态", "前置问候", 1, false),
                ("整数", "偏移", 2, true),
                ("点", "面积", 3, false),
                ("状态", "收集", 5, false),
                ("字符串", "感叹", 6, true),
            ]
        );
        assert_eq!(chunk.exports, vec!["收集".to_string()]);

        let explicit = &chunk.functions[1];
        assert_eq!(explicit.params, vec!["自己"]);
        assert_eq!(explicit.param_types, vec![""]);
        assert_eq!(explicit.arity.fixed, 1);

        let defaulted = &chunk.functions[2];
        assert_eq!(defaulted.params, vec!["自己", "增量"]);
        assert_eq!(defaulted.param_types, vec!["", "整数"]);
        assert_eq!(
            defaulted.arity,
            crate::chunk::Arity {
                fixed: 2,
                variadic: false,
                optional: 1,
            }
        );

        let variadic = &chunk.functions[5];
        assert_eq!(variadic.params, vec!["自己", "项"]);
        assert_eq!(variadic.param_types, vec!["", "整数"]);
        assert_eq!(
            variadic.arity,
            crate::chunk::Arity {
                fixed: 1,
                variadic: true,
                optional: 0,
            }
        );

        // 每个方法都按自己的实际函数表索引发出 MakeClosure + Pop，且方法名不占根槽。
        let entry_ops = op_texts(&chunk.entry);
        for method in &chunk.methods {
            let closure = format!("MAKE_CLOSURE fn[{}]", method.function_index);
            assert!(
                entry_ops
                    .windows(2)
                    .any(|pair| pair[0] == closure && pair[1] == "Pop"),
                "{}#{} 缺少闭包 Pop 入口：{entry_ops:?}",
                method.class_name,
                method.method_name
            );
            assert!(
                !chunk
                    .top_slots
                    .iter()
                    .any(|(name, _)| name == &method.method_name),
                "方法名 {} 不应占 root slot：{:?}",
                method.method_name,
                chunk.top_slots
            );
        }
        for name in ["前置", "后置", "点"] {
            assert!(
                chunk.top_slots.iter().any(|(slot, _)| slot == name),
                "top_slots 缺少 {name}：{:?}",
                chunk.top_slots
            );
        }
    }

    #[test]
    fn 非法扩展方法顶层引用明确报错() {
        let source = "\
类型 状态 整数
定义 状态 的 方法 问候()
    返回 1
结束
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");

        let mut duplicate = hir.clone();
        let method_item = duplicate
            .top_order
            .iter()
            .find(|item| matches!(item, fan_hir::HirTopItem::ExtensionMethod { .. }))
            .cloned()
            .expect("top_order 应含扩展方法");
        duplicate.top_order.push(method_item);
        let err = lower_hir(&duplicate).expect_err("重复扩展方法引用应失败");
        assert!(err.contains("重复引用扩展方法下标"), "实际错误：{err}");

        let mut out_of_range = hir.clone();
        out_of_range
            .top_order
            .push(fan_hir::HirTopItem::ExtensionMethod {
                extension_method_index: 99,
            });
        let err = lower_hir(&out_of_range).expect_err("越界扩展方法引用应失败");
        assert!(
            err.contains("超出 extension_methods 范围"),
            "实际错误：{err}"
        );

        let mut missing = hir;
        let position = missing
            .top_order
            .iter()
            .position(|item| matches!(item, fan_hir::HirTopItem::ExtensionMethod { .. }))
            .expect("top_order 应含扩展方法");
        missing.top_order.remove(position);
        let err = lower_hir(&missing).expect_err("遗漏扩展方法登记应失败");
        assert!(
            err.contains("extension_methods[0] 未在 top_order 中登记"),
            "实际错误：{err}"
        );
    }

    #[test]
    #[should_panic(expected = "methods 元数据不一致")]
    fn methods扩展primitive差异不会被指令对拍漏掉() {
        let source = "\
定义 字符串 的 方法 感叹()
    返回 自己
结束
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let ast_chunk = compile_program(&program).expect("AST 直降应成功");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let mut hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        assert!(hir_chunk.methods[0].primitive);
        hir_chunk.methods[0].primitive = false;
        assert_chunks_parity(ast_chunk, hir_chunk);
    }

    #[test]
    #[should_panic(expected = "classes 元数据不一致")]
    fn classes字段顺序差异不会被指令对拍漏掉() {
        let source = "\
模型 坐标
    属性 整数 横向
    属性 整数 纵向
结束
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let ast_chunk = compile_program(&program).expect("AST 直降应成功");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let mut hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        hir_chunk.classes[0].fields.reverse();
        assert_chunks_parity(ast_chunk, hir_chunk);
    }

    #[test]
    #[should_panic(expected = "classes 元数据不一致")]
    fn classes嵌入名称与顺序差异不会被指令对拍漏掉() {
        let source = "\
模型 左件
结束
模型 右件
结束
模型 整机
    嵌入 左件
    嵌入 右件
结束
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let ast_chunk = compile_program(&program).expect("AST 直降应成功");
        let mut hir = lower_program(&program).expect("AST→HIR 应成功");
        hir.classes[2].embeds.reverse();
        let hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        assert_eq!(hir_chunk.classes[2].embeds, vec!["右件", "左件"]);
        assert_chunks_parity(ast_chunk, hir_chunk);
    }

    #[test]
    #[should_panic(expected = "methods 元数据不一致")]
    fn methods函数索引差异不会被指令对拍漏掉() {
        let source = "\
模型 点
结束
定义 点 的 方法 计算()
    返回 1
结束
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let ast_chunk = compile_program(&program).expect("AST 直降应成功");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let mut hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        hir_chunk.methods[0].function_index += 1;
        assert_chunks_parity(ast_chunk, hir_chunk);
    }

    #[test]
    fn 参数局部与模块根同名绑定遮蔽类型构造() {
        let source = "\
类型 状态 整数
定义 函数 参数遮蔽(任意 状态)
    变量 结果 = 状态(1)
    返回 结果
结束
定义 函数 局部遮蔽()
    变量 状态 = 1
    变量 结果 = 状态(1)
    返回 结果
结束
定义 函数 块后恢复()
    如果 真 那么
        变量 状态 = 1
        状态(1)
    结束
    返回 状态(1)
结束
变量 状态 = 1
变量 入口结果 = 状态(1)
";
        assert_parity(source);
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        for name in ["参数遮蔽", "局部遮蔽"] {
            let function = chunk.functions.iter().find(|f| f.name == name).unwrap();
            let ops = mnemonics(&function.body);
            assert!(!ops.iter().any(|m| m == "NEW_NAMED"), "{name}: {ops:?}");
            assert!(ops.iter().any(|m| m == "CALL"), "{name}: {ops:?}");
        }
        let after_block = chunk
            .functions
            .iter()
            .find(|f| f.name == "块后恢复")
            .unwrap();
        let ops = mnemonics(&after_block.body);
        assert_eq!(ops.iter().filter(|m| *m == "CALL").count(), 1);
        assert_eq!(ops.iter().filter(|m| *m == "NEW_NAMED").count(), 1);
        let entry_ops = mnemonics(&chunk.entry);
        assert!(!entry_ops.iter().any(|m| m == "NEW_NAMED"));
        assert!(entry_ops.iter().any(|m| m == "CALL"));
    }

    #[test]
    fn 同名native别名继续优先于命名类型构造() {
        let source = "\
定义 原生(\"print\") 函数 状态(任意 值)
    返回 空
结束
类型 状态 整数
定义 函数 调用原生(任意 值)
    返回 状态(值)
结束
";
        assert_parity(source);
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        let function = &chunk.functions[0];
        let ops = mnemonics(&function.body);
        assert!(ops.iter().any(|m| m == "CALL_NATIVE"), "{ops:?}");
        assert!(!ops.iter().any(|m| m == "NEW_NAMED"), "{ops:?}");
    }

    #[test]
    fn 类型声明不占根槽且入口无指令() {
        let source = "\
公开 类型 状态 整数
类型 标识 字符串 或 整数
";
        assert_parity(source);
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        assert!(chunk.top_slots.is_empty(), "类型名不应占根槽");
        assert_eq!(chunk.exports, vec!["状态".to_string()]);
        assert_eq!(mnemonics(&chunk.entry), vec!["Halt".to_string()]);
    }

    #[test]
    fn 命名类型构造按顶层声明时序识别() {
        let source = "\
定义 函数 前置(任意 值)
    返回 状态(值)
结束
类型 状态 整数
定义 函数 后置(任意 值)
    返回 状态(值)
结束
";
        assert_parity(source);
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        assert_eq!(chunk.functions.len(), 2);
        let before = mnemonics(&chunk.functions[0].body);
        let after = mnemonics(&chunk.functions[1].body);
        assert!(
            before.iter().any(|m| m == "CALL"),
            "类型声明前应是普通调用：{before:?}"
        );
        assert!(!before.iter().any(|m| m == "NEW_NAMED"));
        assert!(
            after.iter().any(|m| m == "NEW_NAMED"),
            "类型声明后应发 NewNamed：{after:?}"
        );
        assert!(!after.iter().any(|m| m == "CALL"));
    }

    #[test]
    fn 命名类型构造参数与展开错误两路径同文() {
        let cases = [
            (
                "类型 状态 整数\n状态()\n",
                "命名类型 状态 构造需要恰好 1 个参数，实际 0 个",
            ),
            (
                "类型 状态 整数\n状态(1, 2)\n",
                "命名类型 状态 构造需要恰好 1 个参数，实际 2 个",
            ),
            (
                "类型 状态 整数\n状态(...值)\n",
                "命名类型构造暂不支持展开实参 ...",
            ),
        ];
        for (source, expected) in cases {
            let (program, errors) = parse_program(source);
            assert!(errors.is_empty(), "{source}\n{errors:?}");
            let ast_err = compile_program(&program).expect_err("AST 直降应拒绝非法构造");
            let hir = lower_program(&program).expect("AST→HIR 应成功");
            let hir_err = lower_hir(&hir).expect_err("HIR 降级应拒绝非法构造");
            assert_eq!(ast_err, hir_err, "用例：{source}");
            assert!(hir_err.contains(expected), "实际错误：{hir_err}");
        }
    }

    #[test]
    fn 非法命名类型顶层引用明确报错() {
        let source = "类型 状态 整数\n";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");

        let mut duplicate = hir.clone();
        let item = duplicate
            .top_order
            .iter()
            .find(|item| matches!(item, fan_hir::HirTopItem::NamedType { .. }))
            .cloned()
            .unwrap();
        duplicate.top_order.push(item);
        let err = lower_hir(&duplicate).expect_err("重复命名类型引用应失败");
        assert!(err.contains("重复引用命名类型下标"), "实际错误：{err}");

        let mut out_of_range = hir.clone();
        out_of_range.top_order.push(fan_hir::HirTopItem::NamedType {
            named_type_index: 99,
        });
        let err = lower_hir(&out_of_range).expect_err("越界命名类型引用应失败");
        assert!(err.contains("超出 named_types 范围"), "实际错误：{err}");

        let mut missing = hir;
        missing
            .top_order
            .retain(|item| !matches!(item, fan_hir::HirTopItem::NamedType { .. }));
        let err = lower_hir(&missing).expect_err("遗漏命名类型登记应失败");
        assert!(err.contains("未在 top_order 中登记"), "实际错误：{err}");
    }

    #[test]
    #[should_panic(expected = "named_types 元数据不一致")]
    fn named_types成员或联合标记差异不会被漏掉() {
        let source = "类型 标识 字符串 或 整数\n";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let ast_chunk = compile_program(&program).expect("AST 直降应成功");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let mut hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        hir_chunk.named_types[0].base_members.reverse();
        assert_chunks_parity(ast_chunk, hir_chunk);
    }

    #[test]
    fn 类型判断转换与命名类型元数据对拍() {
        let source = "\
公开 类型 状态 整数
类型 标识 字符串 或 整数
定义 函数 类型面(任意 输入)
    变量 整数吗 = 输入 是 整数
    变量 状态吗 = 输入 是 状态
    变量 标识吗 = 输入 是 标识
    变量 值、成功 = 输入 转为 状态
    变量 复杂 = 取得输入() 转为 标识
    返回 整数吗
结束
变量 入口值 = \"42\" 转为 整数
";
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        assert_eq!(
            chunk.named_types,
            vec![
                NamedTypeChunk {
                    name: "状态".to_string(),
                    base_members: vec!["整数".to_string()],
                    is_union: false,
                },
                NamedTypeChunk {
                    name: "标识".to_string(),
                    base_members: vec!["字符串".to_string(), "整数".to_string()],
                    is_union: true,
                },
            ]
        );
        assert_eq!(chunk.exports, vec!["状态".to_string()]);

        let function = chunk
            .functions
            .iter()
            .find(|f| f.name == "类型面")
            .expect("应有类型面函数");
        let ops = mnemonics(&function.body);
        assert_eq!(ops.iter().filter(|m| *m == "TYPE_TEST").count(), 3);
        assert_eq!(ops.iter().filter(|m| *m == "TYPE_CAST").count(), 2);
        assert_eq!(
            mnemonics(&chunk.entry)
                .iter()
                .filter(|m| *m == "TYPE_CAST")
                .count(),
            1
        );
    }

    #[test]
    fn 插值字符串完整结构与多种上下文对拍() {
        let source = "\
定义 函数 回显(任意 值) -> 任意
    返回 值
结束
定义 函数 插值(整数 x, 整数 y, 任意 空值) -> 字符串
    变量 局部 = \"局部=$x\"
    变量 算术 = \"共 ${x 乘 y} 个\"
    变量 相邻 = \"$x$y\"
    变量 开头 = \"$x 后缀\"
    变量 结尾 = \"前缀 $x\"
    变量 重复一 = \"重复文本\"
    变量 重复二 = \"重复文本\"
    变量 空文本 = \"空值=$空值\"
    变量 美元 = \"\\$x 不是 $x\"
    变量 普通 = \"价格 $100\"
    返回 \"返回=${x 乘 y}\"
结束
变量 顶层列表 = [\"数组=${1 加 2}\", 3]
回显(\"参数=${4}\")
变量 入口文本 = \"入口 ${1 加 2}\"
";
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        let function = chunk
            .functions
            .iter()
            .find(|f| f.name == "插值")
            .expect("应有插值函数");
        let texts = op_texts(&function.body);
        assert_eq!(
            texts
                .iter()
                .filter(|text| text.starts_with("TO_STR"))
                .count(),
            9,
            "每个插值表达式都应先 ToStr：{texts:?}"
        );
        assert_eq!(
            texts
                .iter()
                .filter(|text| text.starts_with("BIN_OP") && text.contains("Str(\"加\")"))
                .count(),
            9,
            "每次已有输出后的文本追加都应发 BinOp(加)：{texts:?}"
        );
    }

    #[test]
    fn 全空插值补空字符串且不发拼接指令() {
        let source = "变量 文本 = \"$x\"\n";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let mut empty = hir;
        let HirStmt::Let { value, .. } = &mut empty.entry[0] else {
            panic!("首条入口语句应为 Let");
        };
        let HirExpr::InterpStr { parts, exprs, .. } = value else {
            panic!("Let 值应为 InterpStr");
        };
        *parts = vec![String::new()];
        exprs.clear();

        let chunk = lower_hir(&empty).expect("合法全空插值应降级成功");
        let texts = op_texts(&chunk.entry);
        let ops = mnemonics(&chunk.entry);
        assert_eq!(ops[0], "CONST", "全空插值应先压入一个空字符串：{texts:?}");
        assert!(
            texts[0].contains("Str(\"\")"),
            "首个常量应为空字符串：{:?}",
            texts[0]
        );
        assert!(!ops.iter().any(|op| op == "TO_STR"));
        assert!(!ops.iter().any(|op| op == "BIN_OP"));
        assert!(chunk
            .entry
            .constants
            .contains(&ConstValue::Str("加".to_string())));
    }

    #[test]
    fn 非法插值parts与exprs数量在后端明确报错() {
        let source = "变量 文本 = \"$x\"\n";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");

        let mut too_many_parts = hir.clone();
        let HirStmt::Let { value, .. } = &mut too_many_parts.entry[0] else {
            panic!("首条入口语句应为 Let");
        };
        let HirExpr::InterpStr { parts, .. } = value else {
            panic!("Let 值应为 InterpStr");
        };
        *parts = vec![String::new(); 3];
        let err = lower_hir(&too_many_parts).expect_err("parts 过多应失败");
        assert!(
            err.contains("parts 数量 3 必须为 exprs 数量 1 加 1"),
            "实际错误：{err}"
        );

        let mut too_many_exprs = hir;
        let HirStmt::Let { value, .. } = &mut too_many_exprs.entry[0] else {
            panic!("首条入口语句应为 Let");
        };
        let HirExpr::InterpStr { exprs, .. } = value else {
            panic!("Let 值应为 InterpStr");
        };
        exprs.push(HirExpr::Int(1, fan_ast::Position::new(1, 1)));
        let err = lower_hir(&too_many_exprs).expect_err("exprs 过多应失败");
        assert!(
            err.contains("parts 数量 2 必须为 exprs 数量 2 加 1"),
            "实际错误：{err}"
        );
    }

    #[test]
    fn 无初值单变量声明与顶层函数及有初值变量交错对拍() {
        let source = "\
变量 首 = 1
定义 函数 前置()
    返回 空
结束
定义 公开 变量 顶层空
定义 函数 局部()
    变量 a
    变量 整数 b
    变量 整数 或 字符串 u
    a = 1
    b = 42
    u = \"文本\"
    如果 真 那么
        变量 块内
        块内 = 9
    结束
    返回 [a, b, u]
结束
变量 尾
变量 结果 = 局部()
";
        assert_parity(source);
    }

    #[test]
    fn 无初值声明保持nil存储且多目标不发unpack() {
        let source = "\
定义 函数 单声明()
    变量 a
    返回 a
结束
定义 函数 多目标()
    变量 m, n
    返回 m
结束
定义 函数 显式空值()
    变量 a = 空
    返回 a
结束
";
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");

        let function = |name: &str| {
            chunk
                .functions
                .iter()
                .find(|function| function.name == name)
                .unwrap_or_else(|| panic!("缺少函数 {name}"))
        };

        let single = function("单声明");
        let texts = op_texts(&single.body);
        let ops = mnemonics(&single.body);
        assert_eq!(&ops[..2], &["CONST", "STORE_LOCAL"], "{texts:?}");
        assert!(texts[0].contains("Nil"), "首条应为 Nil 常量：{texts:?}");
        assert_eq!(
            ops.iter().filter(|op| op.as_str() == "STORE_LOCAL").count(),
            1,
            "声明与返回读值不得重复写槽：{texts:?}"
        );
        assert!(!ops.iter().any(|op| op == "UNPACK_TUPLE"));
        assert!(!ops.iter().any(|op| op == "Pop"));

        for name in ["多目标", "显式空值"] {
            let texts = op_texts(&function(name).body);
            let ops = mnemonics(&function(name).body);
            assert!(
                !ops.iter().any(|op| op == "UNPACK_TUPLE"),
                "{name} 不应走 UnpackTuple：{texts:?}"
            );
            assert!(!ops.iter().any(|op| op == "Pop"));
            assert!(
                texts
                    .iter()
                    .any(|text| { text.starts_with("CONST") && text.contains("Nil") }),
                "{name} 应保留 Nil 初始化：{texts:?}"
            );
        }
    }

    #[test]
    fn through嵌套普通调用与特殊分派对拍() {
        let source = "\
定义 原生(\"sqrt\") 函数 平方根(任意 x)
    返回 空
结束
定义 类型 状态 为 整数
定义 函数 读取(任意 工具, 任意 备选)
    变量 c = 0
    变量 值 = 通过 工具 答案
    变量 调用 = 通过 工具 加倍(3)
    变量 嵌套 = 通过 工具 加倍(通过 备选 答案)
    变量 列表结果 = 通过 工具 求和([1, 2, 3])
    变量 原生结果 = 通过 工具 平方根(9)
    变量 命名结果 = 通过 工具 状态(1)
    c = 2
    返回 答案
结束
";
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        let function = chunk
            .functions
            .iter()
            .find(|function| function.name == "读取")
            .expect("缺少读取函数");
        let texts = op_texts(&function.body);
        let first_member = texts
            .iter()
            .position(|text| text.starts_with("GET_MEMBER") && text.contains("答案"))
            .expect("首个模块值应生成 GetMember");
        assert!(
            texts[first_member - 1].starts_with("LOAD_LOCAL"),
            "模块别名应先按原作用域读取：{texts:?}"
        );
        assert!(
            texts[first_member].starts_with("GET_MEMBER")
                && texts[first_member].contains("Str(\"答案\")"),
            "成员名应作为 GetMember 的字符串常量：{:?}",
            texts[first_member]
        );
        assert!(
            !texts[first_member - 1].contains("答案"),
            "不得把模块别名误当成目标名：{:?}",
            texts[first_member - 1]
        );
        assert!(
            texts[first_member + 1].starts_with("STORE_LOCAL"),
            "模块值读取后应直接写声明槽，不得插入 Pop：{:?}",
            texts[first_member + 1]
        );

        let last_load = texts
            .iter()
            .rev()
            .find(|text| text.starts_with("LOAD_"))
            .expect("Through 外的答案应有普通读取");
        assert!(
            last_load.starts_with("LOAD_GLOBAL") && last_load.contains("答案"),
            "Through 退出后应恢复普通名字读取：{last_load:?}\n{texts:?}"
        );
    }

    #[test]
    fn through顶层导入与分段调用对拍() {
        let source = "\
导入 \"工具\" 作为 工具
变量 前置 = 1
定义 函数 加倍(整数 数) -> 整数
    返回 数 乘 2
结束
变量 值 = 通过 工具 答案
变量 分段 = 通过 工具 求([7, 1, 4])的最大值()
变量 退出后 = 答案
";
        assert_parity(source);
    }

    #[test]
    fn 隐式接收者普通调用精确栈序与argc对拍() {
        let source = "\
定义 函数 调用面(任意 包)
    包 算(21)
    包 合计(1, 2)
    包 答案()
结束
";
        assert_ast_implicit_count(source, 3);
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        let function = chunk
            .functions
            .iter()
            .find(|function| function.name == "调用面")
            .expect("缺少调用面函数");
        let texts = op_texts(&function.body);

        let member_index = |name: &str| {
            texts
                .iter()
                .position(|text| {
                    text.starts_with("GET_MEMBER") && text.contains(&format!("\"{name}\""))
                })
                .unwrap_or_else(|| panic!("缺少成员 {name} 的 GetMember：{texts:?}"))
        };

        let suan = member_index("算");
        assert!(texts[suan - 2].starts_with("CONST"), "{texts:?}");
        assert!(texts[suan - 2].contains("Int(21)"), "{texts:?}");
        assert!(texts[suan - 1].starts_with("LOAD_LOCAL"), "{texts:?}");
        assert_eq!(texts[suan + 1], "CALL argc=1", "{texts:?}");

        let total = member_index("合计");
        assert!(texts[total - 3].contains("Int(1)"), "{texts:?}");
        assert!(texts[total - 2].contains("Int(2)"), "{texts:?}");
        assert!(texts[total - 1].starts_with("LOAD_LOCAL"), "{texts:?}");
        assert_eq!(texts[total + 1], "CALL argc=2", "{texts:?}");

        let answer = member_index("答案");
        assert!(texts[answer - 1].starts_with("LOAD_LOCAL"), "{texts:?}");
        assert_eq!(texts[answer + 1], "CALL argc=0", "{texts:?}");
        assert!(
            !texts.iter().any(|text| text.starts_with("CALL_NATIVE")),
            "隐式成员名不得走 native 分派：{texts:?}"
        );
        assert!(
            !texts.iter().any(|text| text.starts_with("MIXFIX_CALL")),
            "隐式调用不得走 mixfix 分派：{texts:?}"
        );
    }

    #[test]
    fn 隐式接收者展开实参使用标记栈与标记调用() {
        let source = "\
定义 函数 收集面(任意 包, 任意 更多)
    包 收集(1, ...更多)
结束
";
        assert_ast_implicit_count(source, 1);
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        let function = chunk
            .functions
            .iter()
            .find(|function| function.name == "收集面")
            .expect("缺少收集面函数");
        let texts = op_texts(&function.body);
        let marked = texts
            .iter()
            .position(|text| text == "CALL_MARKED")
            .unwrap_or_else(|| panic!("缺少 CallMarked：{texts:?}"));

        assert!(texts[marked - 1].starts_with("GET_MEMBER"), "{texts:?}");
        assert!(texts[marked - 1].contains("\"收集\""), "{texts:?}");
        assert!(texts[marked - 2].starts_with("LOAD_LOCAL"), "{texts:?}");
        assert_eq!(texts[marked - 3], "SPREAD", "{texts:?}");
        assert!(texts[marked - 4].starts_with("LOAD_LOCAL"), "{texts:?}");
        assert!(texts[marked - 5].contains("Int(1)"), "{texts:?}");
        assert_eq!(texts[marked - 6], "PUSH_MARK", "{texts:?}");
        assert_eq!(
            texts
                .iter()
                .filter(|text| text.as_str() == "SPREAD")
                .count(),
            1,
            "每个 Spread 实参只能发一次 Spread：{texts:?}"
        );
        assert_eq!(
            texts
                .iter()
                .filter(|text| text.as_str() == "PUSH_MARK")
                .count(),
            1,
            "Marked 调用只能有一个标记：{texts:?}"
        );
        assert!(
            !texts.iter().any(|text| text.starts_with("CALL argc=")),
            "含 Spread 时不得改发带 argc 的 Call：{texts:?}"
        );
    }

    #[test]
    fn 隐式接收者复杂程序与through作用域完整对拍() {
        let source = "\
导入 \"工具\" 作为 工具
变量 前置 = 1
定义 函数 隐式面(任意 包, 任意 更多)
    包 算 \"张三\"
    包 合计(1 加 2, 3)
    包 答案()
    包 收集(1, ...更多)
    包 的 内层 算(3)
    包 算(包 的 值)
结束
变量 后置 = 2
定义 函数 穿透(任意 工具, 任意 包, 任意 甲)
    通过 工具 包 算(甲)
    包 算(甲)
结束
变量 末尾 = 前置
";
        assert_ast_implicit_count(source, 8);
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        let function = chunk
            .functions
            .iter()
            .find(|function| function.name == "穿透")
            .expect("缺少穿透函数");
        let texts = op_texts(&function.body);
        let member_ops: Vec<_> = texts
            .iter()
            .enumerate()
            .filter(|(_, text)| text.starts_with("GET_MEMBER"))
            .collect();
        // Through 内：甲、包各经一次模块 GetMember，随后取成员 算；退出后甲为局部读取，
        // 只剩 receiver 包的局部读取和成员 算的 GetMember。
        assert!(member_ops.len() >= 4, "{texts:?}");
        let suan_positions: Vec<_> = texts
            .iter()
            .enumerate()
            .filter(|(_, text)| text.starts_with("GET_MEMBER") && text.contains("\"算\""))
            .map(|(index, _)| index)
            .collect();
        assert_eq!(suan_positions.len(), 2, "{texts:?}");
        let through_suan = suan_positions[0];
        assert!(texts[through_suan - 1].contains("\"包\""), "{texts:?}");
        assert!(texts[through_suan - 3].contains("\"甲\""), "{texts:?}");
        let ordinary_suan = suan_positions[1];
        assert!(
            texts[ordinary_suan - 1].starts_with("LOAD_LOCAL"),
            "{texts:?}"
        );
        assert!(
            !texts[ordinary_suan - 1].contains("GetMember"),
            "Through 退出后 receiver 应恢复局部读取：{texts:?}"
        );
    }

    #[test]
    fn spawn表达式与独立语句多位置对拍() {
        let source = "\
定义 函数 零参()
    返回 1
结束
定义 函数 工作(任意 甲, 任意 乙)
    返回 甲
结束
定义 函数 主(任意 工作, 任意 包)
    启动 工作(1, 2)
    变量 任务 = 启动 工作(3, 4 加 5)
    等待(启动 工作(6, 7))
    如果 真 那么
        启动 工作(10, 11)
    结束
    返回 启动 工作(8, 9)
结束
变量 包 = {\"工作\": 工作}
启动 零参()
启动 工作(10, 11)
变量 顶层任务 = 启动 包.工作(12, 13)
";
        assert_parity(source);
    }

    #[test]
    fn spawn绕过native命名类型与mixfix分派对拍() {
        let native = "\
定义 原生(\"goTaskWait\") 函数 等待(任意 任务)
    返回 空
结束
启动 等待(空)
变量 任务 = 启动 等待(空)
";
        assert_parity(native);

        let named = "\
类型 状态 整数
启动 状态(1)
";
        assert_parity(named);

        let mixfix = "\
定义 函数 修改(整数 值)的状态为(字符串 状态) -> 字符串
    返回 状态
结束
启动 修改(1)的状态为(\"x\")
";
        assert_parity(mixfix);

        let (program, errors) = parse_program(mixfix);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        let entry = op_texts(&chunk.entry);
        assert!(
            entry.iter().any(|text| text.starts_with("SPAWN")),
            "{entry:?}"
        );
        assert!(!entry.iter().any(|text| text.starts_with("MIXFIX_CALL")));
        assert!(
            chunk.mixfix_calls.is_empty(),
            "Spawn 不应登记 mixfix 调用表"
        );
    }

    #[test]
    fn spawn精确指令与语句pop差异() {
        let source = "\
定义 函数 工作()
    返回 空
结束
定义 函数 主(任意 工作)
    启动 工作(1, 2)
    (启动 工作(3))
    变量 任务 = 启动 工作(4)
    返回 任务
结束
启动 工作()
";
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        let function = chunk
            .functions
            .iter()
            .find(|function| function.name == "主")
            .expect("缺少主函数");
        let texts = op_texts(&function.body);
        let spawns: Vec<_> = texts
            .iter()
            .enumerate()
            .filter(|(_, text)| text.starts_with("SPAWN argc="))
            .map(|(index, text)| (index, text.as_str()))
            .collect();
        assert_eq!(spawns.len(), 3, "{texts:?}");

        let (first, first_text) = spawns[0];
        assert_eq!(first_text, "SPAWN argc=2");
        assert!(texts[first - 1].starts_with("LOAD_LOCAL"), "{texts:?}");
        assert!(texts[first - 2].contains("Int(2)"), "{texts:?}");
        assert!(texts[first - 3].contains("Int(1)"), "{texts:?}");
        assert!(
            texts[first + 1].starts_with("CONST"),
            "独立 Spawn 后不应 Pop：{texts:?}"
        );

        let (second, second_text) = spawns[1];
        assert_eq!(second_text, "SPAWN argc=1");
        assert_eq!(
            texts[second + 1],
            "Pop",
            "ExprStmt 应在函数体内 Pop：{texts:?}"
        );

        let (third, third_text) = spawns[2];
        assert_eq!(third_text, "SPAWN argc=1");
        assert!(
            texts[third + 1].starts_with("STORE_LOCAL"),
            "Let 应消费任务句柄：{texts:?}"
        );
        assert!(!texts.iter().any(|text| text.starts_with("CALL argc=")));

        let entry = op_texts(&chunk.entry);
        let last_real = entry.iter().rev().find(|text| text.as_str() != "Halt");
        assert_eq!(
            last_real.map(String::as_str),
            Some("SPAWN argc=0"),
            "{entry:?}"
        );
    }

    #[test]
    fn spawn展开错误同文且非法内部hir明确失败() {
        for source in ["启动 工人(...更多)\n", "启动 包.工作(...更多)\n"] {
            let (program, errors) = parse_program(source);
            assert!(errors.is_empty(), "{errors:?}");
            let ast_err = compile_program(&program).expect_err("AST 直降应拒绝 Spawn Spread");
            let hir = lower_program(&program).expect("AST→HIR 应保留 Spread");
            let hir_err = lower_hir(&hir).expect_err("HIR 后端应拒绝 Spawn Spread");
            assert_eq!(ast_err, hir_err);
            assert_eq!(ast_err, "启动 派生协程暂不支持展开实参 ...");
        }

        let source = "启动 工人()\n";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let mut hir = lower_program(&program).expect("AST→HIR 应成功");
        let HirStmt::Spawn { call, .. } = &mut hir.entry[0] else {
            panic!("首条应为 HirStmt::Spawn");
        };
        **call = HirExpr::Ident {
            name: "工人".to_string(),
            pos: fan_ast::Position::new(1, 4),
        };
        let err = lower_hir(&hir).expect_err("非调用内部 HIR 应失败");
        assert_eq!(err, "启动 后必须是函数调用");
    }

    #[test]
    fn lambda直接捕获参数与局部变量对拍() {
        assert_parity(
            "\
定义 函数 测试()
    变量 基数 = 100
    变量 翻倍 = (整数 x) => x 加 基数
    返回 翻倍(21)
结束
测试()
",
        );
    }

    #[test]
    fn 多层lambda捕获与后序函数表对拍() {
        assert_parity(
            "\
定义 函数 加法器(整数 基)
    返回 (整数 x) => (整数 y) => x 加 y 加 基
结束
变量 加十 = 加法器(10)
加十(5)
",
        );
    }

    #[test]
    fn 局部具名函数修改捕获变量与双重绑定对拍() {
        assert_parity(
            "\
定义 函数 造计数器()
    变量 数 = 0
    函数 增加()
        数 = 数 加 1
        返回 数
    结束
    返回 增加
结束
变量 计数 = 造计数器()
计数()
",
        );
    }

    #[test]
    fn 顶层递归与互调upvalue对拍() {
        assert_parity(
            "\
定义 函数 偶数(整数 n)
    如果 n 等于 0 那么 返回 真 结束
    返回 奇数(n 减 1)
结束
定义 函数 奇数(整数 n)
    如果 n 等于 0 那么 返回 假 结束
    返回 偶数(n 减 1)
结束
偶数(4)
",
        );
    }

    #[test]
    fn 模块根捕获按函数实际编译点推进对拍() {
        let source = "\
定义 函数 前读()
    返回 基数
结束
变量 基数 = 7
定义 函数 后读()
    返回 基数
结束
前读()
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let ast = compile_program(&program).expect("AST 直降应成功");
        let hir = lower_hir(&lower_program(&program).unwrap()).expect("HIR 降级应成功");
        assert_chunks_parity(ast.clone(), hir.clone());

        let before = ast.functions.iter().find(|f| f.name == "前读").unwrap();
        let after = ast.functions.iter().find(|f| f.name == "后读").unwrap();
        assert!(before.upvalues.is_empty(), "未来顶层变量应按全局解析");
        assert_eq!(after.upvalues.len(), 1);
        assert_eq!(after.upvalues[0].name, "基数");
        assert!(after.upvalues[0].from_local);
    }

    #[test]
    fn 匿名箭头默认可变参数与复合量位置对拍() {
        assert_parity(
            "\
定义 函数 应用(任意 回调, 整数 值)
    返回 回调(值)
结束
定义 函数 综合()
    变量 无参 = () => 42
    变量 求和 = (整数 a, 整数 b) => a 加 b
    变量 缺省 = 函数(整数 x = 3)
        返回 x 乘 2
    结束
    变量 可变 = 函数(任意... 值)
        返回 值
    结束
    变量 立即 = ((整数 x) => x 加 1)(41)
    变量 回调 = 应用((整数 x) => x 乘 3, 7)
    变量 嵌套返回 = (整数 基) => (整数 x) => x 加 基
    变量 函数数组 = [(整数 x) => x, 无参]
    变量 函数字典 = {\"f\": (整数 x) => x 加 1}
    变量 函数甲, 函数乙 = 缺省, 无参
    返回 [无参(), 求和(2, 3), 缺省(), 缺省(5), 可变(1, 2), 立即, 回调, 嵌套返回(10)(5), 函数数组, 函数字典, 函数甲, 函数乙]
结束
综合()
",
        );
    }

    #[test]
    fn 多个具名匿名嵌套函数共享修改与真实遮蔽对拍() {
        assert_parity(
            "\
定义 函数 外层(整数 基)
    变量 数 = 0
    函数 增加()
        数 = 数 加 1
        返回 数
    结束
    函数 读取()
        返回 数
    结束
    变量 遮蔽 = 函数(整数 数)
        数 = 数 加 基
        返回 数
    结束
    变量 读数 = () => 数
    变量 读基 = () => 基
    返回 [增加(), 增加(), 读取(), 读数(), 读基(), 遮蔽(5)]
结束
外层(10)
",
        );
    }

    #[test]
    fn 精确锁定后序函数表与跨层upvalue指令() {
        let source = "\
定义 函数 外层(整数 基)
    变量 中层 = 函数(整数 x)
        变量 内层 = 函数()
            基 = 基 加 x
            返回 基
        结束
        返回 内层
    结束
    返回 中层
结束
外层(10)
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let ast = compile_program(&program).expect("AST 直降应成功");
        let hir = lower_hir(&lower_program(&program).unwrap()).expect("HIR 降级应成功");
        assert_chunks_parity(ast.clone(), hir.clone());

        assert_eq!(ast.functions.len(), 3);
        assert_eq!(ast.functions[0].name, "<匿名>");
        assert_eq!(ast.functions[1].name, "<匿名>");
        assert_eq!(ast.functions[2].name, "外层");
        assert_eq!(
            ast.functions[0].upvalues,
            vec![
                UpvalueDesc {
                    name: "基".to_string(),
                    from_local: false,
                    index: 0,
                },
                UpvalueDesc {
                    name: "x".to_string(),
                    from_local: true,
                    index: 0,
                },
            ]
        );
        assert_eq!(
            ast.functions[1].upvalues,
            vec![UpvalueDesc {
                name: "基".to_string(),
                from_local: true,
                index: 0,
            }]
        );
        assert!(ast.functions[2].upvalues.is_empty());

        let inner = op_texts(&ast.functions[0].body);
        assert!(
            inner
                .windows(2)
                .any(|pair| pair[0].starts_with("BIN_OP") && pair[1] == "STORE_UPVALUE 0"),
            "内层应把捕获计算结果写回 upvalue 0：{inner:?}"
        );
        assert!(inner.contains(&"LOAD_UPVALUE 0".to_string()), "{inner:?}");
        assert!(inner.contains(&"LOAD_UPVALUE 1".to_string()), "{inner:?}");
        assert!(
            !inner.iter().any(|text| text.starts_with("RETURN_LOCAL")),
            "捕获名字不能误用 ReturnLocal：{inner:?}"
        );

        let middle = op_texts(&ast.functions[1].body);
        let outer = op_texts(&ast.functions[2].body);
        let entry = op_texts(&ast.entry);
        assert!(
            middle.contains(&"MAKE_CLOSURE fn[0]".to_string()),
            "{middle:?}"
        );
        assert!(
            outer.contains(&"MAKE_CLOSURE fn[1]".to_string()),
            "{outer:?}"
        );
        assert!(
            entry.contains(&"MAKE_CLOSURE fn[2]".to_string()),
            "{entry:?}"
        );
    }

    #[test]
    fn defer调用提升实参并生成相同合成闭包() {
        let source = "\
定义 函数 记录(任意 项)
    返回 空
结束
定义 函数 执行()
    变量 文本 = \"旧\"
    稍后 记录(文本)
    文本 = \"新\"
    返回 文本
结束
执行()
";
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let chunk = compile_program(&program).expect("AST 直降应成功");
        assert_eq!(chunk.functions.len(), 3, "记录、<稍后>、执行依次入表");
        assert_eq!(chunk.functions[1].name, "<稍后>");
        assert_eq!(chunk.functions[1].arity.fixed, 0);
        assert!(!chunk.functions[1].arity.variadic);
        assert_eq!(chunk.functions[1].arity.optional, 0);
        assert!(chunk.functions[1].params.is_empty());
        assert_eq!(
            chunk.functions[1].upvalues,
            vec![
                UpvalueDesc {
                    name: "__稍后实参6_0__".to_string(),
                    from_local: true,
                    index: 1,
                },
                UpvalueDesc {
                    name: "记录".to_string(),
                    from_local: false,
                    index: 0,
                },
            ]
        );

        let outer = op_texts(&chunk.functions[2].body);
        assert!(outer.contains(&"LOAD_LOCAL 0".to_string()), "{outer:?}");
        assert!(outer.contains(&"STORE_LOCAL 1".to_string()), "{outer:?}");
        assert!(
            outer.contains(&"MAKE_CLOSURE fn[1]".to_string()),
            "{outer:?}"
        );
        assert!(outer.contains(&"REGISTER_DEFER".to_string()), "{outer:?}");
        let deferred = op_texts(&chunk.functions[1].body);
        assert!(
            deferred.contains(&"LOAD_UPVALUE 0".to_string()),
            "{deferred:?}"
        );
        assert!(
            deferred.contains(&"LOAD_UPVALUE 1".to_string()),
            "{deferred:?}"
        );
        assert!(
            deferred.iter().any(|text| text.starts_with("CALL argc=1")),
            "{deferred:?}"
        );
        assert!(deferred.contains(&"Pop".to_string()), "{deferred:?}");
    }

    #[test]
    fn defer零参与多参调用对拍() {
        let source = "\
定义 函数 清理()
    返回 空
结束
定义 函数 记录(任意 甲, 任意 乙)
    返回 空
结束
定义 函数 执行()
    稍后 清理()
    稍后 记录(1, 2)
结束
";
        assert_parity(source);
    }

    #[test]
    fn 多个defer与循环块作用域对拍() {
        let source = "\
定义 函数 记录(任意 项)
    返回 空
结束
定义 函数 执行()
    变量 项 = 0
    稍后 记录(项)
    重复 2 次
        稍后 记录(项)
    结束
    如果 真 那么
        稍后 记录(项)
    结束
    稍后 记录(项)
结束
";
        assert_parity(source);
    }

    #[test]
    fn defer局部函数callee对拍() {
        let source = "\
定义 函数 执行()
    函数 内层()
        返回 空
    结束
    稍后 内层()
结束
";
        assert_parity(source);
    }

    #[test]
    fn defer的native成员与间接callee对拍() {
        let native_source = "\
定义 原生(\"print\") 函数 打印(任意... 值)
    返回 空
结束
定义 函数 执行()
    稍后 打印(\"旧\")
结束
";
        assert_parity(native_source);
        let (program, errors) = parse_program(native_source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        assert_eq!(chunk.functions.len(), 2, "<稍后> 与 执行");
        let deferred = op_texts(&chunk.functions[0].body);
        assert!(
            deferred.iter().any(|text| text.starts_with("CALL_NATIVE")),
            "{deferred:?}"
        );
        assert!(
            !deferred
                .iter()
                .any(|text| text.starts_with("LOAD_UPVALUE 1")),
            "native 名不应额外捕获：{deferred:?}"
        );

        let callee_source = "\
定义 函数 执行()
    变量 记录器 = {}
    变量 回调表 = []
    稍后 记录器.写入(1)
    稍后 回调表[0](2)
结束
";
        assert_parity(callee_source);
    }

    #[test]
    fn defer函数字面量与嵌套lambda函数表对拍() {
        let source = "\
定义 函数 执行()
    稍后 函数()
        变量 加倍 = (整数 x) => x * 2
        返回 加倍(3)
    结束
结束
";
        assert_parity(source);
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let chunk = compile_program(&program).expect("AST 直降应成功");
        assert_eq!(
            chunk.functions.len(),
            4,
            "lambda、延迟函数字面量、<稍后>、执行"
        );
        assert_eq!(chunk.functions[2].name, "<稍后>");
        assert!(op_texts(&chunk.functions[1].body)
            .iter()
            .any(|text| text.starts_with("MAKE_CLOSURE fn[0]")));
        assert!(op_texts(&chunk.functions[2].body)
            .iter()
            .any(|text| text.starts_with("MAKE_CLOSURE fn[1]")));
        assert!(op_texts(&chunk.functions[3].body)
            .iter()
            .any(|text| text.starts_with("MAKE_CLOSURE fn[2]")));
    }

    #[test]
    fn 模块入口defer对拍且非法内部目标报错() {
        let source = "\
定义 函数 记录(任意 项)
    返回 空
结束
变量 项 = 1
稍后 记录(项)
";
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let mut hir = lower_program(&program).expect("AST→HIR 应成功");
        let defer = hir
            .entry
            .iter_mut()
            .find_map(|stmt| match stmt {
                HirStmt::Defer { call, .. } => Some(call),
                _ => None,
            })
            .expect("入口应有 Defer");
        **defer = HirExpr::Nil(Default::default());
        assert_eq!(
            lower_hir(&hir).expect_err("非法内部 Defer 目标应失败"),
            "稍后 只支持函数调用或函数字面量"
        );
    }

    #[test]
    fn 异常恢复与崩溃特殊调用及同名绑定对拍() {
        let special_source = "\
定义 函数 执行()
    稍后 函数()
        变量 拿到 = 恢复()
    结束
    崩溃了(\"失败\")
结束
";
        assert_parity(special_source);

        let shadowed_source = "\
定义 函数 执行()
    变量 恢复 = 函数()
        返回 空
    结束
    变量 崩溃了 = 函数(任意 消息)
        返回 消息
    结束
    稍后 函数()
        恢复()
    结束
    崩溃了(\"普通调用\")
结束
";
        assert_parity(shadowed_source);

        for source in [
            "定义 函数 执行()\n    恢复(1)\n结束\n",
            "定义 函数 执行()\n    崩溃了()\n结束\n",
        ] {
            let (program, errors) = parse_program(source);
            assert!(errors.is_empty(), "{errors:?}");
            let ast_error = compile_program(&program).expect_err("AST 应拒绝非法参数数量");
            let hir = lower_program(&program).expect("AST→HIR 应成功");
            let hir_error = lower_hir(&hir).expect_err("HIR 后端应拒绝非法参数数量");
            assert_eq!(hir_error, ast_error);
        }
    }

    #[test]
    fn 手工非法native与mixfix函数表达式在后端明确报错() {
        let (program, errors) =
            parse_program("定义 函数 外层()\n    变量 f = () => 1\n    返回 f\n结束\n");
        assert!(errors.is_empty(), "{errors:?}");

        let mut native = lower_program(&program).expect("AST→HIR 应成功");
        let HirStmt::Let { value, .. } = &mut native.functions[0].body[0] else {
            panic!("首条应为 Let");
        };
        let HirExpr::Function { function, .. } = value else {
            panic!("初值应为函数表达式");
        };
        function.native = Some(fan_hir::HirNativeDecl {
            spec: "codec.echo".to_string(),
            module: Some("codec".to_string()),
            name: "echo".to_string(),
        });
        assert_eq!(
            lower_hir(&native).expect_err("内部 native 函数表达式应失败"),
            "表达式位置的 native 函数暂不支持"
        );

        let mut mixfix = lower_program(&program).expect("AST→HIR 应成功");
        let HirStmt::Let { value, .. } = &mut mixfix.functions[0].body[0] else {
            panic!("首条应为 Let");
        };
        let HirExpr::Function { function, .. } = value else {
            panic!("初值应为函数表达式");
        };
        function.mixfix = Some(fan_hir::HirMixfix {
            root: "甲".to_string(),
            segments: vec!["甲".to_string()],
            connectors: vec![String::new()],
            group_sizes: vec![0],
        });
        assert_eq!(
            lower_hir(&mixfix).expect_err("内部 mixfix 函数表达式应失败"),
            "表达式位置的分段/mixfix 函数暂不支持"
        );
    }

    #[test]
    fn 接口声明元数据根绑定与顶层顺序对拍() {
        let source = "\
公开 接口 说话者
    方法 说话(整数 次数) -> 字符串
结束
接口 有名的说话者
    嵌入 说话者
    方法 取名(字符串 前缀 = \"名\") -> 字符串
结束
定义 函数 甲()
    返回 空
结束
模型 鹦鹉
    属性 字符串 名
结束
变量 数量 = 1
";
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        assert_eq!(
            chunk.interfaces,
            vec![
                InterfaceChunk {
                    name: "说话者".to_string(),
                    embeds: Vec::new(),
                    methods: vec![InterfaceMethodChunk {
                        name: "说话".to_string(),
                        param_types: vec!["整数".to_string()],
                        return_types: vec!["字符串".to_string()],
                    }],
                },
                InterfaceChunk {
                    name: "有名的说话者".to_string(),
                    embeds: vec!["说话者".to_string()],
                    methods: vec![InterfaceMethodChunk {
                        name: "取名".to_string(),
                        param_types: vec!["字符串".to_string()],
                        return_types: vec!["字符串".to_string()],
                    }],
                },
            ]
        );
        assert_eq!(chunk.exports, vec!["说话者".to_string()]);
        let slots: Vec<_> = chunk
            .top_slots
            .iter()
            .map(|(name, slot)| (name.as_str(), *slot))
            .collect();
        assert_eq!(
            slots,
            vec![
                ("甲", 0),
                ("说话者", 1),
                ("有名的说话者", 2),
                ("鹦鹉", 3),
                ("数量", 4),
            ]
        );
        let entry = op_texts(&chunk.entry);
        assert!(
            entry[0].starts_with("CONST") && entry[0].contains("Nil"),
            "{entry:?}"
        );
        assert!(entry[1].starts_with("STORE_LOCAL"), "{entry:?}");
        assert!(
            entry[2].starts_with("CONST") && entry[2].contains("Nil"),
            "{entry:?}"
        );
        assert!(entry[3].starts_with("STORE_LOCAL"), "{entry:?}");
    }

    #[test]
    fn native模型契约与字段别名完整对拍() {
        let source = "\
定义 原生(\"codec.user\") 模型 用户
    原生(\"name\") 属性 字符串 姓名
    属性 整数 年龄
结束
模型 普通
    属性 任意 值
结束
";
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        assert_eq!(chunk.classes.len(), 2);
        assert_eq!(chunk.classes[0].native_name.as_deref(), Some("codec.user"));
        assert_eq!(
            chunk.classes[0].field_aliases,
            vec![Some("name".to_string()), None]
        );
        assert_eq!(chunk.classes[1].native_name, None);
        assert_eq!(chunk.classes[1].field_aliases, vec![None]);
    }

    #[test]
    fn 接口与native元数据任一关键字段差异都会使完整对拍失败() {
        let interface_source = "\
接口 说话者
    嵌入 父接口
    方法 说话(整数 次数) -> 字符串
结束
";
        for case in 0..5 {
            let (program, errors) = parse_program(interface_source);
            assert!(errors.is_empty(), "{errors:?}");
            let ast_chunk = compile_program(&program).expect("AST 直降应成功");
            let hir = lower_program(&program).expect("AST→HIR 应成功");
            let mut hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");
            match case {
                0 => hir_chunk.interfaces[0].name = "其他".to_string(),
                1 => hir_chunk.interfaces[0].embeds[0] = "其他父接口".to_string(),
                2 => hir_chunk.interfaces[0].methods[0].name = "其他方法".to_string(),
                3 => hir_chunk.interfaces[0].methods[0].param_types[0] = "字符串".to_string(),
                4 => hir_chunk.interfaces[0].methods[0].return_types[0] = "整数".to_string(),
                _ => unreachable!(),
            }
            let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                assert_chunks_parity(ast_chunk, hir_chunk);
            }))
            .expect_err("接口元数据差异必须导致对拍失败");
            let message = panic
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_string()))
                .unwrap_or_default();
            assert!(message.contains("interfaces 元数据不一致"), "{message}");
        }

        let class_source = "\
定义 原生(\"codec.user\") 模型 用户
    原生(\"name\") 属性 字符串 姓名
结束
";
        for case in 0..2 {
            let (program, errors) = parse_program(class_source);
            assert!(errors.is_empty(), "{errors:?}");
            let ast_chunk = compile_program(&program).expect("AST 直降应成功");
            let hir = lower_program(&program).expect("AST→HIR 应成功");
            let mut hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");
            if case == 0 {
                hir_chunk.classes[0].native_name = Some("other.user".to_string());
            } else {
                hir_chunk.classes[0].field_aliases[0] = Some("other_name".to_string());
            }
            let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                assert_chunks_parity(ast_chunk, hir_chunk);
            }))
            .expect_err("native 元数据差异必须导致对拍失败");
            let message = panic
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_string()))
                .unwrap_or_default();
            assert!(message.contains("classes 元数据不一致"), "{message}");
        }
    }

    #[test]
    fn 函数与模型标签完整对拍且apply顺序精确() {
        let source = "\
@路由(\"/用户\", 请求方法 = \"POST\")
@路由(\"/重复\")
公开 定义 函数 创建用户()
    返回 7
结束

定义 函数 外层(整数 基数) -> 整数
    @局部标记(基数, 额外 = 1)
    函数 内部()
        返回 基数
    结束
    返回 内部()
结束

@模型标记(1)
模型 盒子
    属性 值
结束
";
        assert_parity(source);

        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        assert_eq!(hir.functions.len(), 2, "内部函数不应进入顶层函数表");
        assert_eq!(hir.functions[0].tags.len(), 2);
        assert_eq!(hir.functions[1].tags.len(), 0);
        assert_eq!(hir.classes[0].tags.len(), 1);

        let chunk = lower_hir(&hir).expect("HIR→字节码应成功");
        assert_eq!(
            chunk.tags,
            vec![
                TagChunk {
                    name: "路由".to_string(),
                    named_names: vec!["请求方法".to_string()],
                    has_positional: true,
                },
                TagChunk {
                    name: "路由".to_string(),
                    named_names: Vec::new(),
                    has_positional: true,
                },
                TagChunk {
                    name: "局部标记".to_string(),
                    named_names: vec!["额外".to_string()],
                    has_positional: true,
                },
            ],
            "标签应按出现次数追加且模型标签不进入字节码标签表"
        );

        let entry_ops = op_texts(&chunk.entry);
        let entry_applies: Vec<String> = entry_ops
            .iter()
            .filter(|text| text.starts_with("APPLY_TAG"))
            .cloned()
            .collect();
        assert_eq!(
            entry_applies,
            vec![
                "APPLY_TAG tag[0] slot=0 argc=2".to_string(),
                "APPLY_TAG tag[1] slot=0 argc=1".to_string(),
            ],
            "顶层连续标签必须在同一函数槽上按序应用：{entry_ops:?}"
        );

        let outer = chunk
            .functions
            .iter()
            .find(|function| function.name == "外层")
            .expect("应找到外层函数");
        let outer_ops = op_texts(&outer.body);
        let local_applies: Vec<String> = outer_ops
            .iter()
            .filter(|text| text.starts_with("APPLY_TAG"))
            .cloned()
            .collect();
        assert_eq!(
            local_applies,
            vec!["APPLY_TAG tag[2] slot=1 argc=2".to_string()],
            "局部标签应作用于内部函数绑定槽：{outer_ops:?}"
        );
    }

    #[test]
    fn 标签多个位置参数在两路径均明确失败() {
        let source = "\
@坏标签(1, 2)
定义 函数 普通()
    返回 空
结束
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let ast_err = compile_program(&program).expect_err("AST 直降应拒绝多个位置参数");
        assert!(ast_err.to_string().contains("最多一个"), "{ast_err}");

        let hir = lower_program(&program).expect("HIR 保留通用位置参数，数量由后端检查");
        let hir_err = lower_hir(&hir).expect_err("HIR 后端必须拒绝多个位置参数");
        assert!(hir_err.contains("最多一个"), "{hir_err}");
    }

    #[test]
    fn 带标签隐式函数命中upvalue时明确失败而非跳过() {
        let source = "\
定义 函数 外层()
    变量 被装饰 = 空
    函数 内层()
        @标记
        函数 被装饰()
            返回 2
        结束
        返回 被装饰()
    结束
    返回 内层()
结束
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let mut hir = lower_program(&program).expect("AST→HIR 应保留局部声明标签");
        // 具名函数字面量会先在当前函数根作用域自绑定；清空内部函数自身名字，
        // 模拟匿名函数字面量写入外层同名 upvalue 的可到达内部 HIR 形态。
        let inner = hir.functions[0]
            .body
            .iter_mut()
            .find_map(|stmt| match stmt {
                HirStmt::ImplicitAssign { name, value, .. } | HirStmt::Let { name, value, .. }
                    if name == "内层" =>
                {
                    match value {
                        HirExpr::Function { function, .. } => Some(function),
                        _ => None,
                    }
                }
                _ => None,
            })
            .expect("应找到内层函数");
        let decorated = inner
            .body
            .iter_mut()
            .find_map(|stmt| match stmt {
                HirStmt::ImplicitAssign { name, value, .. } | HirStmt::Let { name, value, .. }
                    if name == "被装饰" =>
                {
                    match value {
                        HirExpr::Function { function, .. } => Some(function),
                        _ => None,
                    }
                }
                _ => None,
            })
            .expect("应找到被装饰函数");
        decorated.name.clear();
        let err = lower_hir(&hir).expect_err("无法写回 upvalue 时不得静默跳过标签");
        assert!(err.contains("upvalue"), "{err}");
        assert!(err.contains("ApplyTag"), "{err}");
    }

    #[test]
    fn 手工顶层标签不会在字节码层被忽略() {
        let source = "\
定义 函数 普通()
    返回 空
结束
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let mut hir = lower_program(&program).expect("AST→HIR 应成功");
        hir.functions[0].tags.push(fan_hir::HirTag {
            type_name: "标记".to_string(),
            positional: Vec::new(),
            named: Vec::new(),
            pos: fan_ast::Position::new(1, 1),
        });
        // 顶层函数标签本身合法，这里只验证后端不会因手工 HIR 丢失标签；
        // native/方法的 AST 边界由 fan-hir 测试覆盖。
        let chunk = lower_hir(&hir).expect("手工顶层标签应可降级");
        assert_eq!(chunk.tags.len(), 1);
        assert!(op_texts(&chunk.entry)
            .iter()
            .any(|text| text.starts_with("APPLY_TAG")));
    }

    #[test]
    fn 非法接口顶层引用明确报错() {
        let source = "接口 说话者\n    方法 说话()\n结束\n";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let hir = lower_program(&program).expect("AST→HIR 应成功");

        let mut duplicate = hir.clone();
        let item = duplicate
            .top_order
            .iter()
            .find(|item| matches!(item, fan_hir::HirTopItem::Interface { .. }))
            .cloned()
            .unwrap();
        duplicate.top_order.push(item);
        let err = lower_hir(&duplicate).expect_err("重复接口引用应失败");
        assert!(err.contains("重复引用接口下标"), "实际错误：{err}");

        let mut out_of_range = hir.clone();
        out_of_range.top_order.push(fan_hir::HirTopItem::Interface {
            interface_index: 99,
        });
        let err = lower_hir(&out_of_range).expect_err("越界接口引用应失败");
        assert!(err.contains("超出 interfaces 范围"), "实际错误：{err}");

        let mut missing = hir;
        missing
            .top_order
            .retain(|item| !matches!(item, fan_hir::HirTopItem::Interface { .. }));
        let err = lower_hir(&missing).expect_err("遗漏接口登记应失败");
        assert!(err.contains("未在 top_order 中登记"), "实际错误：{err}");
    }
}
