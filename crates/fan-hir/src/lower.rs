//! AST → HIR 降级器。
//!
//! 覆盖切片：顶层函数声明（可被可见性包裹，含 `定义 原生(...) 函数` 原生绑定、
//! 默认参数 `HirParam.default` 与分段/混fix 函数 `HirMixfix`）、
//! 模块入口语句、局部声明/赋值（含无初值单变量声明）与标识符复合赋值、标识符引用、
//! 返回语句、表达式语句、
//! 整数字面量、普通函数调用与分段（mixfix）调用、二元运算（含短路逻辑）、控制流
//! （Block/If/While/Repeat/Times/ForEach/Break/Continue）、Switch 多分支判断、基础
//! 字面量（字符串/布尔/空值/小数/字符）、字符串插值、一元运算与标识符自增自减，成员/下标访问、
//! 方法调用、无括号零参调用与字段/下标赋值，以及数组/字典/元组/切片字面量、展开与
//! 多目标声明/赋值、普通模型声明（含嵌入目标名）与 Composite、普通模型方法及
//! 基本类型/命名类型扩展方法；顶层公开（`公开`）绑定与公开原生别名被收集进
//! HirProgram 的 exports/native_exports，顶层导入被承接为 HirStmt::Import 并收集
//! 静态路径到 imports，模型、普通/扩展方法与命名类型经 classes/methods/
//! extension_methods/named_types/top_order 保留声明顺序；`是`/`转为` 保留为类型表达式，
//! `通过 模块` 保留为带模块别名的递归作用域表达式，隐式接收者调用保留 receiver、
//! 成员名、实参与 spaced 标记，普通间接调用保留任意已纳管 callee，Spawn 保留内部
//! 调用并区分表达式与独立语句，普通函数表达式递归复用函数/参数/函数体降级，Defer
//! 保留延迟调用或函数字面量及位置（实参提升由后端负责），顶层 Interface 保留嵌入
//! 与方法签名，native 模型及字段保留英文契约名；顶层/直接局部函数声明与模型的
//! 通用标签按顺序保留参数表达式。
//! 命中任何切片外构造（字段/下标目标的复合赋值或自增自减、函数体内导入/类/方法/
//! 接口/类型声明、方法标签/native/分段形态、native 函数标签、非直接声明的函数
//! 表达式标签、Defer 的非法目标或直接展开实参/标签、Expr::Tag、非 Ident/Member
//! 模型 Composite、非 VarDecl/Class/MethodDef/Interface/TypeDef 的 Public 或非 Public
//! 顶层可见性包裹等）
//! 时返回 [`LowerError::UnsupportedConstruct`]，fail-fast、不静默跳过。

use fan_ast::expr::{Expr, FunctionLit};
use fan_ast::stmt::{Stmt, Visibility};
use fan_ast::Program;

use crate::error::LowerError;
use crate::node::{
    HirBranch, HirClass, HirCompositeField, HirDictPair, HirExpr, HirExtensionMethod, HirField,
    HirFunction, HirInterface, HirInterfaceMethod, HirMethod, HirMixfix, HirNamedTagArg,
    HirNamedType, HirNativeDecl, HirParam, HirProgram, HirStmt, HirSwitchBranch, HirSwitchKind,
    HirTag, HirTopItem, HirVisibility,
};

/// 降级结果别名。
pub type LowerResult<T> = Result<T, LowerError>;

/// 把一份 AST 程序降级为 HIR 程序。
pub fn lower_program(ast: &Program) -> LowerResult<HirProgram> {
    let named_type_names = collect_top_level_named_type_names(&ast.statements);
    let mut hir = HirProgram::default();
    for stmt in &ast.statements {
        lower_top_level(stmt, &mut hir, &named_type_names)?;
    }
    Ok(hir)
}

/// 预扫描本模块全部顶层 TypeDef 名字。parser 的 `MethodDef.primitive` 只标识
/// 内置类型名，自定义命名类型上的扩展方法需要借助该集合识别，且不能受声明顺序影响。
fn collect_top_level_named_type_names(statements: &[Stmt]) -> std::collections::HashSet<String> {
    let mut names = std::collections::HashSet::new();
    for stmt in statements {
        match stmt {
            Stmt::TypeDef(type_def) => {
                names.insert(type_def.name.clone());
            }
            Stmt::Visibility(visibility) => {
                if let Stmt::TypeDef(type_def) = &*visibility.inner {
                    names.insert(type_def.name.clone());
                }
            }
            _ => {}
        }
    }
    names
}

/// 降级顶层语句：函数/模型声明进入对应元数据表，其余受支持语句进入模块入口；
/// 公开绑定、原生别名与导入路径按首次出现去重，所有顶层项按源码顺序登记。
fn lower_top_level(
    stmt: &Stmt,
    hir: &mut HirProgram,
    named_type_names: &std::collections::HashSet<String>,
) -> LowerResult<()> {
    match stmt {
        Stmt::VarDecl(decl) => lower_var_decl_top(
            decl,
            &mut hir.functions,
            &mut hir.entry,
            &mut hir.exports,
            &mut hir.native_exports,
            &mut hir.top_order,
        ),
        // 穿透 `公开`/`私有` 包裹：本档仅承接 Public + VarDecl/Class/MethodDef/TypeDef。
        Stmt::Visibility(v) => {
            if v.visibility != Visibility::Public {
                return Err(LowerError::unsupported(
                    v.pos,
                    "Stmt::Visibility",
                    "非 Public（私有/文件级）可见性包裹本档暂不支持",
                ));
            }
            match &*v.inner {
                Stmt::VarDecl(decl) => lower_var_decl_top(
                    decl,
                    &mut hir.functions,
                    &mut hir.entry,
                    &mut hir.exports,
                    &mut hir.native_exports,
                    &mut hir.top_order,
                ),
                Stmt::Class(class) => lower_top_class(class, hir),
                Stmt::Interface(interface) => {
                    lower_top_interface(interface, hir)?;
                    // 与 Class/TypeDef 一致：AST 直降先编译内部声明，再由可见性
                    // 包裹层按 v.name 去重导出。
                    if !hir.exports.contains(&v.name) {
                        hir.exports.push(v.name.clone());
                    }
                    Ok(())
                }
                Stmt::MethodDef(method) => {
                    lower_top_method(method, hir, named_type_names)?;
                    // AST 直降在 Visibility 包裹层另行导出 declared_name；方法自身的
                    // visibility 不会在 compile_method_def 内自动登记 exports。
                    if !hir.exports.contains(&v.name) {
                        hir.exports.push(v.name.clone());
                    }
                    Ok(())
                }
                Stmt::TypeDef(type_def) => {
                    lower_top_type_def(type_def, hir)?;
                    // compile_type_def 已按内层 visibility 导出；外层包裹再按 v.name
                    // 去重登记，确保手工构造的 AST 也与 compile_stmt 行为一致。
                    if !hir.exports.contains(&v.name) {
                        hir.exports.push(v.name.clone());
                    }
                    Ok(())
                }
                other => Err(LowerError::unsupported(
                    other.pos(),
                    stmt_name(other),
                    "可见性包裹内层仅支持 VarDecl（函数/变量声明）、Class（模型）、Interface（接口）、MethodDef（模型方法）或 TypeDef（命名类型）",
                )),
            }
        }
        Stmt::Class(class) => lower_top_class(class, hir),
        Stmt::Interface(interface) => lower_top_interface(interface, hir),
        Stmt::MethodDef(method) => lower_top_method(method, hir, named_type_names),
        Stmt::TypeDef(type_def) => lower_top_type_def(type_def, hir),
        // 顶层导入：语句进 entry 保序，路径首次出现时进 imports 元数据（去重）。
        Stmt::Import(import) => {
            if !hir.imports.contains(&import.path) {
                hir.imports.push(import.path.clone());
            }
            let entry_index = hir.entry.len();
            hir.entry.push(HirStmt::Import {
                path: import.path.clone(),
                name: import.name.clone(),
                pos: import.pos,
            });
            hir.top_order.push(HirTopItem::Entry(entry_index));
            Ok(())
        }
        // 其余可执行语句统一进入模块入口。节点本身已由 lower_stmt 承接，
        // 顶层不再维护一份会漏掉新语句的白名单；循环外跳转等上下文错误由后端判定。
        stmt @ (Stmt::Assign(_)
        | Stmt::CompoundAssign(_)
        | Stmt::MultiDecl(_)
        | Stmt::MultiAssign(_)
        | Stmt::Expr(_)
        | Stmt::Block(_)
        | Stmt::If(_)
        | Stmt::Switch(_)
        | Stmt::While(_)
        | Stmt::Repeat(_)
        | Stmt::Times(_)
        | Stmt::ForEach(_)
        | Stmt::Break(_)
        | Stmt::Continue(_)
        | Stmt::Return(_)
        | Stmt::Defer(_)
        | Stmt::Spawn(_)
        | Stmt::FieldAssign(_)
        | Stmt::IndexAssign(_)) => {
            let entry_index = hir.entry.len();
            let lowered = lower_stmt(stmt)?;
            hir.entry.push(lowered);
            hir.top_order.push(HirTopItem::Entry(entry_index));
            Ok(())
        }
    }
}

/// 降级一个顶层普通或 native 模型：严格保留自身字段、嵌入目标与原生契约顺序，
/// 并登记 classes、exports 与 top_order。嵌入目标只保存名字，不做存在性或展开检查。
fn lower_top_class(class: &fan_ast::stmt::ClassStmt, hir: &mut HirProgram) -> LowerResult<()> {
    let tags = lower_tags(&class.tags)?;
    let fields = class
        .fields
        .iter()
        .map(|field| HirField {
            name: field.name.clone(),
            type_name: field.type_.0.clone(),
            visibility: map_visibility(field.visibility),
            native_alias: field.native_alias.clone(),
            pos: field.pos,
        })
        .collect();
    if class.visibility == Visibility::Public && !hir.exports.contains(&class.name) {
        hir.exports.push(class.name.clone());
    }
    let class_index = hir.classes.len();
    hir.classes.push(HirClass {
        name: class.name.clone(),
        fields,
        embeds: class.embeds.clone(),
        native: class.native.as_ref().map(|native| lower_native(native)),
        visibility: map_visibility(class.visibility),
        tags,
        pos: class.pos,
    });
    hir.top_order.push(HirTopItem::Class { class_index });
    Ok(())
}

/// 降级一个顶层接口：原样保留嵌入和方法签名，不做嵌入展平或签名检查。
fn lower_top_interface(
    interface: &fan_ast::stmt::InterfaceStmt,
    hir: &mut HirProgram,
) -> LowerResult<()> {
    let mut methods = Vec::with_capacity(interface.methods.len());
    for method in &interface.methods {
        methods.push(HirInterfaceMethod {
            name: method.name.clone(),
            params: lower_params(&method.params)?,
            return_types: method.return_types.iter().map(|t| t.0.clone()).collect(),
            pos: method.pos,
        });
    }
    if interface.visibility == Visibility::Public && !hir.exports.contains(&interface.name) {
        hir.exports.push(interface.name.clone());
    }
    let interface_index = hir.interfaces.len();
    hir.interfaces.push(HirInterface {
        name: interface.name.clone(),
        embeds: interface.embeds.clone(),
        methods,
        visibility: map_visibility(interface.visibility),
        pos: interface.pos,
    });
    hir.top_order
        .push(HirTopItem::Interface { interface_index });
    Ok(())
}

/// 降级一个顶层方法。基本类型与命名类型扩展进入独立扩展方法表，其余非 primitive
/// 目标沿用普通模型方法表。方法名/可见性存入 `HirFunction`，原形参保持不变；
/// 外层 Visibility 的导出由调用方按 AST 直降规则另行处理。
fn lower_top_method(
    method: &fan_ast::stmt::MethodDef,
    hir: &mut HirProgram,
    named_type_names: &std::collections::HashSet<String>,
) -> LowerResult<()> {
    let is_extension = method.primitive || named_type_names.contains(&method.class_name);
    if !method.function.tags.is_empty() {
        return Err(LowerError::unsupported(
            method.pos,
            "MethodDef.function.tags",
            "方法标签属演进中的标签分派面，本档暂不支持",
        ));
    }
    if method.function.native.is_some() {
        return Err(LowerError::unsupported(
            method.pos,
            "MethodDef.function.native",
            "native 只能用于顶层普通函数，不能用于类型方法",
        ));
    }
    if method.function.is_segmented() {
        return Err(LowerError::unsupported(
            method.pos,
            "MethodDef.function.name_segments",
            "方法不支持分段（mixfix）形态",
        ));
    }

    let function = lower_function(&method.method_name, &method.function, method.visibility)?;
    if is_extension {
        let extension_method_index = hir.extension_methods.len();
        hir.extension_methods.push(HirExtensionMethod {
            target_name: method.class_name.clone(),
            primitive: method.primitive,
            receiver_name: method.receiver_name.clone(),
            pos: method.pos,
            function,
        });
        hir.top_order.push(HirTopItem::ExtensionMethod {
            extension_method_index,
        });
    } else {
        let method_index = hir.methods.len();
        hir.methods.push(HirMethod {
            class_name: method.class_name.clone(),
            receiver_name: method.receiver_name.clone(),
            pos: method.pos,
            function,
        });
        hir.top_order.push(HirTopItem::Method { method_index });
    }
    Ok(())
}

/// 降级一个顶层命名类型声明。类型声明是纯元数据，不进入 entry、不占模块根槽。
fn lower_top_type_def(
    type_def: &fan_ast::stmt::TypeDefStmt,
    hir: &mut HirProgram,
) -> LowerResult<()> {
    if type_def.visibility == Visibility::Public && !hir.exports.contains(&type_def.name) {
        hir.exports.push(type_def.name.clone());
    }
    let named_type_index = hir.named_types.len();
    hir.named_types.push(HirNamedType {
        name: type_def.name.clone(),
        base_type: type_def.base_type.0.clone(),
        visibility: map_visibility(type_def.visibility),
        pos: type_def.pos,
    });
    hir.top_order
        .push(HirTopItem::NamedType { named_type_index });
    Ok(())
}

/// 降级一条顶层 VarDecl：函数（含原生绑定）进函数表，非函数变量进模块入口；
/// 同时按其可见性登记公开导出，并把顶层项按源码顺序登记进 `top_order`。
fn lower_var_decl_top(
    decl: &fan_ast::stmt::VarDecl,
    functions: &mut Vec<HirFunction>,
    entry: &mut Vec<HirStmt>,
    exports: &mut Vec<String>,
    native_exports: &mut Vec<(String, String)>,
    top_order: &mut Vec<HirTopItem>,
) -> LowerResult<()> {
    let is_public = decl.visibility == Visibility::Public;
    match &decl.value {
        Some(Expr::Function(func)) => {
            let lowered = lower_function(&decl.name, func, decl.visibility)?;
            // 公开原生别名没有运行期槽值，登记 (凡语名, spec) 供加载器导出真实 Builtin。
            if is_public {
                if let Some(native) = &lowered.native {
                    native_exports.push((decl.name.clone(), native.spec.clone()));
                }
                if !exports.contains(&decl.name) {
                    exports.push(decl.name.clone());
                }
            }
            // 先记下将占用的 functions 下标，再 push；top_order 同时保留源码声明名（槽位绑定用）
            // 与函数表下标（后端稳定定位，规避同根分段重载的同名冲突）。
            let func_index = functions.len();
            functions.push(lowered);
            top_order.push(HirTopItem::Function {
                name: decl.name.clone(),
                func_index,
            });
            Ok(())
        }
        // 顶层非函数变量声明（含无初值声明）：作为模块入口语句。
        Some(_) | None => {
            let entry_index = entry.len();
            entry.push(lower_var_decl(decl)?);
            top_order.push(HirTopItem::Entry(entry_index));
            if is_public && !exports.contains(&decl.name) {
                exports.push(decl.name.clone());
            }
            Ok(())
        }
    }
}

/// 把一个非函数的单变量声明降级为 `Let`、`ImplicitAssign` 或 `NoInitDecl`。
fn lower_var_decl(decl: &fan_ast::stmt::VarDecl) -> LowerResult<HirStmt> {
    let value = match &decl.value {
        // 直接声明初值中的函数字面量有明确绑定槽，可承接其声明标签；
        // 其他表达式位置的函数标签仍由 lower_function_expression 拒绝。
        Some(Expr::Function(function)) => Some(lower_declared_function_expression(function)?),
        Some(value) => Some(lower_expr(value)?),
        None => None,
    };
    match value {
        Some(value) if decl.is_explicit => Ok(HirStmt::Let {
            name: decl.name.clone(),
            value,
            pos: decl.pos,
        }),
        Some(value) => Ok(HirStmt::ImplicitAssign {
            name: decl.name.clone(),
            value,
            pos: decl.pos,
        }),
        None => Ok(HirStmt::NoInitDecl {
            name: decl.name.clone(),
            pos: decl.pos,
        }),
    }
}

/// 把 AST 可见性三态映射为 HIR 可见性。
fn map_visibility(vis: Visibility) -> HirVisibility {
    match vis {
        Visibility::File => HirVisibility::File,
        Visibility::Public => HirVisibility::Public,
        Visibility::Private => HirVisibility::Private,
    }
}

/// 由 AST 原生声明构造后端中立的 HIR 原生声明（按第一个 `.` 拆 module/name）。
fn lower_native(decl: &fan_ast::expr::NativeDecl) -> HirNativeDecl {
    HirNativeDecl {
        spec: decl.spec.clone(),
        module: decl.module.clone(),
        name: decl.name.clone(),
    }
}

/// 降级函数或接口方法的形参；默认值表达式与函数体使用同一表达式边界。
fn lower_params(params: &[fan_ast::Parameter]) -> LowerResult<Vec<HirParam>> {
    let mut lowered = Vec::with_capacity(params.len());
    for p in params {
        let default = p
            .default
            .as_ref()
            .map(|d| Ok(Box::new(lower_expr(d)?)))
            .transpose()?;
        lowered.push(HirParam {
            name: p.name.clone(),
            type_name: p.type_.0.clone(),
            variadic: p.variadic,
            default,
        });
    }
    Ok(lowered)
}

/// 按源码顺序降级声明标签及其全部参数表达式。
fn lower_tags(tags: &[fan_ast::expr::TagExpr]) -> LowerResult<Vec<HirTag>> {
    tags.iter()
        .map(|tag| {
            let positional = tag
                .positional
                .iter()
                .map(lower_expr)
                .collect::<LowerResult<Vec<_>>>()?;
            let named = tag
                .named
                .iter()
                .map(|arg| {
                    Ok(HirNamedTagArg {
                        name: arg.name.clone(),
                        value: lower_expr(&arg.value)?,
                    })
                })
                .collect::<LowerResult<Vec<_>>>()?;
            Ok(HirTag {
                type_name: tag.type_name.clone(),
                positional,
                named,
                pos: tag.pos,
            })
        })
        .collect()
}

/// 降级一个函数字面量为 HIR 函数。
fn lower_function(
    name: &str,
    func: &FunctionLit,
    visibility: Visibility,
) -> LowerResult<HirFunction> {
    if func.native.is_some() && !func.tags.is_empty() {
        return Err(LowerError::unsupported(
            func.pos,
            "FunctionLit.tags",
            "native 函数没有可由 ApplyTag 替换的运行期绑定槽，标签暂不支持",
        ));
    }
    let tags = lower_tags(&func.tags)?;
    // 分段（mixfix）函数：后端中立承载段结构（root 取首段）。
    let mixfix = if func.is_segmented() {
        Some(HirMixfix {
            root: func.name_segments[0].clone(),
            segments: func.name_segments.clone(),
            connectors: func.connectors.clone(),
            group_sizes: func.group_sizes.clone(),
        })
    } else {
        None
    };

    let params = lower_params(&func.params)?;

    // 原生绑定：结构化承载契约，兜底函数体仍照常降级（回退语义要求体不丢）。
    let native = func.native.as_ref().map(|d| lower_native(d));
    let body = lower_block(&func.body.statements)?;
    let return_types = func.return_types.iter().map(|t| t.0.clone()).collect();

    Ok(HirFunction {
        name: name.to_string(),
        params,
        body,
        return_types,
        native,
        mixfix,
        tags,
        visibility: map_visibility(visibility),
        pos: func.pos,
    })
}

/// 降级非声明表达式位置的普通函数字面量。
///
/// native、分段与标签没有可由现有字节码 ApplyTag 写回的直接绑定槽，必须显式
/// fail-fast，不能因复用 `HirFunction` 而悄悄丢掉。
fn lower_function_expression(func: &FunctionLit) -> LowerResult<HirExpr> {
    lower_function_value(func, false)
}

/// 降级直接作为单变量声明初值的函数字面量；该位置允许声明标签。
fn lower_declared_function_expression(func: &FunctionLit) -> LowerResult<HirExpr> {
    lower_function_value(func, true)
}

fn lower_function_value(func: &FunctionLit, allow_tags: bool) -> LowerResult<HirExpr> {
    if func.native.is_some() {
        return Err(LowerError::unsupported(
            func.pos,
            "Expr::Function",
            "表达式位置的 native 函数暂不支持",
        ));
    }
    if func.is_segmented() {
        return Err(LowerError::unsupported(
            func.pos,
            "Expr::Function",
            "表达式位置的分段/mixfix 函数暂不支持",
        ));
    }
    if !allow_tags && !func.tags.is_empty() {
        return Err(LowerError::unsupported(
            func.pos,
            "Expr::Function",
            "非直接变量声明位置的函数标签暂不支持",
        ));
    }
    let function = lower_function(&func.name, func, Visibility::File)?;
    Ok(HirExpr::Function {
        function: Box::new(function),
        pos: func.pos,
    })
}

/// 降级函数体语句序列。
fn lower_block(statements: &[Stmt]) -> LowerResult<Vec<HirStmt>> {
    statements.iter().map(lower_stmt).collect()
}

/// 降级一个 `判断` 分支：按 AST 的 guard/default/候选值翻译为互斥的 HIR 分支种类。
fn lower_switch_branch(branch: &fan_ast::stmt::SwitchBranch) -> LowerResult<HirSwitchBranch> {
    let kind = if branch.default {
        HirSwitchKind::Default
    } else if branch.guard {
        // 守卫分支的布尔条件存于 values[0]。
        HirSwitchKind::Guard(lower_expr(
            branch.values.first().expect("守卫分支必含一个条件表达式"),
        )?)
    } else {
        let candidates = branch
            .values
            .iter()
            .map(lower_expr)
            .collect::<LowerResult<Vec<_>>>()?;
        HirSwitchKind::Match(candidates)
    };
    Ok(HirSwitchBranch {
        kind,
        body: lower_block(&branch.body.statements)?,
        pos: branch.pos,
    })
}

/// 降级单条语句。
fn lower_stmt(stmt: &Stmt) -> LowerResult<HirStmt> {
    match stmt {
        Stmt::Return(ret) => {
            let values = ret
                .values
                .iter()
                .map(lower_expr)
                .collect::<LowerResult<Vec<_>>>()?;
            Ok(HirStmt::Return(values, ret.pos))
        }
        Stmt::Expr(e) => Ok(HirStmt::Expr(lower_expr(&e.expr)?)),
        // 独立 Spawn 保留专门语句形态：后端不能再按普通表达式语句补 Pop。
        Stmt::Spawn(sp) => Ok(HirStmt::Spawn {
            call: lower_spawn_call(&sp.call, "Stmt::Spawn")?,
            pos: sp.pos,
        }),
        Stmt::Defer(defer) => Ok(HirStmt::Defer {
            call: lower_defer_call(defer)?,
            pos: defer.pos,
        }),
        // 函数体或块内的局部声明（含无初值声明）。
        Stmt::VarDecl(decl) => lower_var_decl(decl),
        Stmt::Assign(a) => Ok(HirStmt::Assign {
            name: a.name.clone(),
            value: lower_expr(&a.value)?,
            pos: a.pos,
        }),
        Stmt::CompoundAssign(c) => Ok(HirStmt::CompoundAssign {
            target: lower_rmw_target(&c.target, "Stmt::CompoundAssign")?,
            op: c.op.clone(),
            value: lower_expr(&c.value)?,
            pos: c.pos,
        }),
        // 独立块：纯结构翻译，作用域开闭由后端据块结构推导。
        Stmt::Block(block) => Ok(HirStmt::Block(lower_block(&block.statements)?)),
        Stmt::If(if_stmt) => {
            let branches = if_stmt
                .branches
                .iter()
                .map(|br| {
                    Ok(HirBranch {
                        condition: lower_expr(&br.condition)?,
                        body: lower_block(&br.body.statements)?,
                    })
                })
                .collect::<LowerResult<Vec<_>>>()?;
            let else_ = match &if_stmt.else_ {
                Some(block) => Some(lower_block(&block.statements)?),
                None => None,
            };
            Ok(HirStmt::If {
                branches,
                else_,
                pos: if_stmt.pos,
            })
        }
        Stmt::While(w) => Ok(HirStmt::While {
            condition: lower_expr(&w.condition)?,
            body: lower_block(&w.body.statements)?,
            pos: w.pos,
        }),
        Stmt::Repeat(r) => Ok(HirStmt::Repeat {
            body: lower_block(&r.body.statements)?,
            until: lower_expr(&r.until)?,
            pos: r.pos,
        }),
        // 循环外的 跳出/继续 在此不做上下文判定，HIR 仅做纯结构翻译，
        // 由后端 lower_hir 在循环栈为空时报错（与 AST 直降同文）。
        Stmt::Break(b) => Ok(HirStmt::Break(b.pos)),
        Stmt::Continue(c) => Ok(HirStmt::Continue(c.pos)),
        Stmt::Times(t) => Ok(HirStmt::Times {
            count: lower_expr(&t.count)?,
            body: lower_block(&t.body.statements)?,
            pos: t.pos,
        }),
        Stmt::ForEach(f) => Ok(HirStmt::ForEach {
            iterable: lower_expr(&f.iterable)?,
            element: f.first_name.clone(),
            index: f.second_name.clone(),
            body: lower_block(&f.body.statements)?,
            pos: f.pos,
        }),
        Stmt::Switch(switch) => {
            let subject = match &switch.subject {
                Some(expr) => Some(lower_expr(expr)?),
                None => None,
            };
            let branches = switch
                .branches
                .iter()
                .map(lower_switch_branch)
                .collect::<LowerResult<Vec<_>>>()?;
            Ok(HirStmt::Switch {
                subject,
                branches,
                pos: switch.pos,
            })
        }
        Stmt::FieldAssign(a) => Ok(HirStmt::FieldAssign {
            object: Box::new(lower_expr(&a.object)?),
            name: a.name.clone(),
            value: lower_expr(&a.value)?,
            pos: a.pos,
        }),
        Stmt::IndexAssign(a) => Ok(HirStmt::IndexAssign {
            target: Box::new(lower_expr(&a.target)?),
            index: lower_expr(&a.index)?,
            value: lower_expr(&a.value)?,
            pos: a.pos,
        }),
        // 多目标声明：names 透传，右侧递归（含其他切片外构造时自然 fail-fast）。
        Stmt::MultiDecl(d) => Ok(HirStmt::MultiDecl {
            names: d.names.clone(),
            value: lower_expr(&d.value)?,
            pos: d.pos,
        }),
        // 多目标赋值：names 透传，右侧递归。
        Stmt::MultiAssign(a) => Ok(HirStmt::MultiAssign {
            names: a.names.clone(),
            value: lower_expr(&a.value)?,
            pos: a.pos,
        }),
        // 模型声明只允许出现在模块顶层；函数/块内不能复用顶层类登记表。
        Stmt::Class(class) => Err(LowerError::unsupported(
            class.pos,
            "Stmt::Class",
            "模型声明仅支持模块顶层，函数或块内模型声明暂不支持",
        )),
        Stmt::MethodDef(method) => Err(LowerError::unsupported(
            method.pos,
            "Stmt::MethodDef",
            "模型方法仅支持模块顶层，函数或块内方法声明暂不支持",
        )),
        Stmt::TypeDef(type_def) => Err(LowerError::unsupported(
            type_def.pos,
            "Stmt::TypeDef",
            "命名类型声明仅支持模块顶层，函数或块内类型声明暂不支持",
        )),
        Stmt::Interface(interface) => Err(LowerError::unsupported(
            interface.pos,
            "Stmt::Interface",
            "接口声明仅支持模块顶层，函数或块内接口声明暂不支持",
        )),
        other => Err(LowerError::unsupported(
            other.pos(),
            stmt_name(other),
            "该语句暂不支持",
        )),
    }
}

/// 降级读改写的根目标：只接受可赋值的 Ident/Member/Index，但其内部的对象、
/// 容器和下标表达式仍按普通表达式完整递归。
fn lower_rmw_target(target: &Expr, construct: &str) -> LowerResult<Box<HirExpr>> {
    if matches!(target, Expr::Ident(_) | Expr::Member(_) | Expr::Index(_)) {
        Ok(Box::new(lower_expr(target)?))
    } else {
        Err(LowerError::unsupported(
            target.pos(),
            construct,
            "读改写目标仅支持标识符、字段或下标，其他表达式不可赋值",
        ))
    }
}

/// 降级表达式。
fn lower_expr(expr: &Expr) -> LowerResult<HirExpr> {
    match expr {
        Expr::Integer(lit) => Ok(HirExpr::Int(lit.value, lit.pos)),
        Expr::Ident(id) => Ok(HirExpr::Ident {
            name: id.name.clone(),
            pos: id.pos,
        }),
        Expr::Call(call) => {
            // 分段信息必须先于 callee 的普通调用分类处理，否则 Member 会被提前
            // 降成 MethodCall 并丢失 mixfix。parser 只为 Ident/Member 首段生成
            // mixfix；手工 AST 中的其他 callee 继续明确拒绝。
            if let Some(info) = &call.mixfix {
                let mixfix = Box::new(HirMixfix {
                    root: info.root.clone(),
                    segments: info.segments.clone(),
                    connectors: info.connectors.clone(),
                    group_sizes: info.group_sizes.clone(),
                });
                return match &*call.callee {
                    Expr::Ident(id) => {
                        let args = call
                            .args
                            .iter()
                            .map(lower_expr)
                            .collect::<LowerResult<Vec<_>>>()?;
                        Ok(HirExpr::Call {
                            name: id.name.clone(),
                            args,
                            mixfix: Some(mixfix),
                            pos: call.pos,
                        })
                    }
                    Expr::Member(m) => {
                        let args = call
                            .args
                            .iter()
                            .map(lower_expr)
                            .collect::<LowerResult<Vec<_>>>()?;
                        Ok(HirExpr::MemberMixfixCall {
                            receiver: Box::new(lower_expr(&m.object)?),
                            name: m.name.clone(),
                            args,
                            mixfix,
                            pos: call.pos,
                        })
                    }
                    _ => Err(LowerError::unsupported(
                        call.pos,
                        "CallExpr.mixfix",
                        "非标识符/非成员 callee 的分段调用暂不支持",
                    )),
                };
            }
            // 普通方法调用：callee 为成员访问时转 MethodCall（后端按 实参→接收者→
            // GetMember→Call 降级）；其他非 Ident callee 走 IndirectCall。
            if let Expr::Member(m) = &*call.callee {
                let args = call
                    .args
                    .iter()
                    .map(lower_expr)
                    .collect::<LowerResult<Vec<_>>>()?;
                return Ok(HirExpr::MethodCall {
                    receiver: Box::new(lower_expr(&m.object)?),
                    name: m.name.clone(),
                    args,
                    pos: call.pos,
                });
            }
            // 间接调用：Index、嵌套 Call 等 callee 作为独立表达式递归承载。
            let Expr::Ident(id) = &*call.callee else {
                let args = call
                    .args
                    .iter()
                    .map(lower_expr)
                    .collect::<LowerResult<Vec<_>>>()?;
                let callee = lower_expr(&call.callee)?;
                return Ok(HirExpr::IndirectCall {
                    callee: Box::new(callee),
                    args,
                    pos: call.pos,
                });
            };
            let name = id.name.clone();
            let args = call
                .args
                .iter()
                .map(lower_expr)
                .collect::<LowerResult<Vec<_>>>()?;
            Ok(HirExpr::Call {
                name,
                args,
                mixfix: None,
                pos: call.pos,
            })
        }
        // 二元运算：op 字符串如实保留（含短路 且/或、&&/||），不预标短路。
        Expr::Binary(b) => Ok(HirExpr::Binary {
            op: b.op.clone(),
            left: Box::new(lower_expr(&b.left)?),
            right: Box::new(lower_expr(&b.right)?),
            pos: b.pos,
        }),
        // 基础字面量：值透传，常量入池留后端，HIR 不记录常量池索引。
        Expr::Str(s) => Ok(HirExpr::Str(s.value.clone(), s.pos)),
        Expr::InterpStr(interp) => {
            let exprs = interp
                .exprs
                .iter()
                .map(lower_expr)
                .collect::<LowerResult<Vec<_>>>()?;
            Ok(HirExpr::InterpStr {
                parts: interp.parts.clone(),
                exprs,
                pos: interp.pos,
            })
        }
        Expr::Bool(b) => Ok(HirExpr::Bool(b.value, b.pos)),
        Expr::Nil(n) => Ok(HirExpr::Nil(n.pos)),
        Expr::Float(f) => Ok(HirExpr::Float(f.value, f.pos)),
        Expr::Char(c) => Ok(HirExpr::Char(c.value, c.pos)),
        // 一元运算：递归降级操作数，op 如实保留；操作数切片外时递归自然 fail-fast。
        Expr::Unary(u) => Ok(HirExpr::Unary {
            op: u.op.clone(),
            operand: Box::new(lower_expr(&u.right)?),
            pos: u.pos,
        }),
        // 自增/自减：目标接受 Ident/Member/Index，前后缀与 op 原样保留。
        Expr::Update(u) => Ok(HirExpr::Update {
            target: lower_rmw_target(&u.target, "Expr::Update")?,
            op: u.op.clone(),
            prefix: u.prefix,
            pos: u.pos,
        }),
        // 成员访问：object 递归降级，成员名如实保留，链式由嵌套节点表达。
        Expr::Member(m) => Ok(HirExpr::Member {
            object: Box::new(lower_expr(&m.object)?),
            name: m.name.clone(),
            pos: m.pos,
        }),
        // 下标访问：target/index 递归降级。
        Expr::Index(i) => Ok(HirExpr::Index {
            target: Box::new(lower_expr(&i.target)?),
            index: Box::new(lower_expr(&i.index)?),
            pos: i.pos,
        }),
        // 隐式接收者调用：保留独立语法形态与 spaced，receiver/args 递归降级。
        Expr::ImplicitReceiverCall(c) => Ok(HirExpr::ImplicitReceiverCall {
            receiver: Box::new(lower_expr(&c.receiver)?),
            name: c.name.clone(),
            args: c
                .args
                .iter()
                .map(lower_expr)
                .collect::<LowerResult<Vec<_>>>()?,
            spaced: c.spaced,
            pos: c.pos,
        }),
        // 无括号零参调用：仅承接 auto_call=true（运行期是函数才调用）。
        Expr::MaybeCall(mc) => {
            if !mc.auto_call {
                return Err(LowerError::unsupported(
                    mc.pos,
                    "Expr::MaybeCall",
                    "auto_call=false 的无括号引用暂不支持",
                ));
            }
            Ok(HirExpr::MaybeCall {
                callee: Box::new(lower_expr(&mc.callee)?),
                pos: mc.pos,
            })
        }
        // 数组字面量：元素递归（含展开项），标记栈摊平留后端。
        Expr::Array(a) => Ok(HirExpr::Array {
            elements: a
                .elements
                .iter()
                .map(lower_expr)
                .collect::<LowerResult<Vec<_>>>()?,
            pos: a.pos,
        }),
        // 元组：元素递归；空元组供多目标无初值声明识别。
        Expr::Tuple(t) => Ok(HirExpr::Tuple {
            elements: t
                .elements
                .iter()
                .map(lower_expr)
                .collect::<LowerResult<Vec<_>>>()?,
            pos: t.pos,
        }),
        // 字典字面量：逐对映射，spread 透传、key 为 Option、value 递归。
        Expr::Dict(d) => Ok(HirExpr::Dict {
            pairs: d
                .pairs
                .iter()
                .map(|p| {
                    Ok(HirDictPair {
                        key: match &p.key {
                            Some(k) => Some(Box::new(lower_expr(k)?)),
                            None => None,
                        },
                        value: lower_expr(&p.value)?,
                        spread: p.spread,
                    })
                })
                .collect::<LowerResult<Vec<_>>>()?,
            pos: d.pos,
        }),
        // 切片：target/low/high 递归，缺省边界保留 None（Nil 哨兵留后端）。
        Expr::Slice(s) => Ok(HirExpr::Slice {
            target: Box::new(lower_expr(&s.target)?),
            low: match &s.low {
                Some(e) => Some(Box::new(lower_expr(e)?)),
                None => None,
            },
            high: match &s.high {
                Some(e) => Some(Box::new(lower_expr(e)?)),
                None => None,
            },
            pos: s.pos,
        }),
        // 展开表达式：作数组元素或按名调用实参，value 递归。
        Expr::Spread(sp) => Ok(HirExpr::Spread {
            value: Box::new(lower_expr(&sp.value)?),
            pos: sp.pos,
        }),
        // 普通模型 Composite：接受标识符与成员模型，字段值递归降级。
        Expr::Composite(lit) => {
            let model = match &*lit.model {
                Expr::Ident(id) => HirExpr::Ident {
                    name: id.name.clone(),
                    pos: id.pos,
                },
                Expr::Member(member) => HirExpr::Member {
                    object: Box::new(lower_expr(&member.object)?),
                    name: member.name.clone(),
                    pos: member.pos,
                },
                other => {
                    return Err(LowerError::unsupported(
                        other.pos(),
                        "Expr::Composite.model",
                        "复合字面量本档仅支持标识符或成员模型，调用/下标等模型表达式暂不支持",
                    ));
                }
            };
            let fields = lit
                .fields
                .iter()
                .map(|field| {
                    Ok(HirCompositeField {
                        name: field.name.clone(),
                        name_pos: field.name_pos,
                        value: field.value.as_ref().map(lower_expr).transpose()?,
                    })
                })
                .collect::<LowerResult<Vec<_>>>()?;
            Ok(HirExpr::Composite {
                model: Box::new(model),
                fields,
                pos: lit.pos,
            })
        }
        // 类型判断/转换：目标类型名只作为字符串保留，不求值、不要求已注册。
        Expr::TypeTest(test) => Ok(HirExpr::TypeTest {
            object: Box::new(lower_expr(&test.object)?),
            type_name: test.type_name.clone(),
            pos: test.pos,
        }),
        Expr::TypeCast(cast) => Ok(HirExpr::TypeCast {
            object: Box::new(lower_expr(&cast.object)?),
            type_name: cast.type_name.clone(),
            pos: cast.pos,
        }),
        // Through 只保留模块别名与表达式树；裸名如何解析由后端作用域决定。
        Expr::Through(through) => Ok(HirExpr::Through {
            module_name: through.module_name.clone(),
            expr: Box::new(lower_expr(&through.expr)?),
            pos: through.pos,
        }),
        // 普通函数字面量递归降级；native/分段/标签形态不能复用顶层声明路径后静默丢弃。
        Expr::Function(func) => lower_function_expression(func),
        // Spawn 保留外层表达式位置；内部 Call/MethodCall 由既有调用规则降级。
        Expr::Spawn(inner) => Ok(HirExpr::Spawn {
            pos: inner.pos(),
            call: lower_spawn_call(inner, "Expr::Spawn")?,
        }),
        other => Err(LowerError::unsupported(
            other.pos(),
            expr_name(other),
            "该表达式构造不在 H1 最小切片内，暂不支持",
        )),
    }
}

/// 降级 Defer 的延迟目标；parser 只允许调用或函数字面量，手工 AST 也不得绕过。
fn lower_defer_call(defer: &fan_ast::stmt::DeferStmt) -> LowerResult<Box<HirExpr>> {
    match &defer.call {
        Expr::Call(call) => {
            if let Some(arg) = call.args.iter().find(|arg| matches!(arg, Expr::Spread(_))) {
                return Err(LowerError::unsupported(
                    arg.pos(),
                    "Stmt::Defer",
                    "稍后 调用暂不支持展开实参 ...",
                ));
            }
        }
        Expr::Function(_) => {}
        other => {
            return Err(LowerError::unsupported(
                other.pos(),
                "Stmt::Defer",
                format!(
                    "稍后 只支持函数调用或函数字面量，实际是 {}",
                    expr_name(other)
                ),
            ));
        }
    }
    Ok(Box::new(lower_expr(&defer.call)?))
}

/// 降级 Spawn 内的调用；parser 只允许 `启动 调用(...)`，手工 AST 也不得绕过该校验。
fn lower_spawn_call(call: &Expr, node: &'static str) -> LowerResult<Box<HirExpr>> {
    let Expr::Call(call_expr) = call else {
        return Err(LowerError::unsupported(
            call.pos(),
            node,
            "启动 后必须是函数调用",
        ));
    };
    // 通用普通调用已接纳 Index/复合 callee，但 Spawn 仍限定按名与成员调用，
    // 避免本档意外扩大并发调度面。
    if !matches!(&*call_expr.callee, Expr::Ident(_) | Expr::Member(_)) {
        return Err(LowerError::unsupported(
            call_expr.callee.pos(),
            "CallExpr.callee",
            "启动 仅支持按名或成员方法调用，Index/复合 callee 暂不支持",
        ));
    }
    Ok(Box::new(lower_expr(call)?))
}

/// 取语句变体名用于诊断。
fn stmt_name(stmt: &Stmt) -> &'static str {
    match stmt {
        Stmt::VarDecl(_) => "Stmt::VarDecl",
        Stmt::Assign(_) => "Stmt::Assign",
        Stmt::CompoundAssign(_) => "Stmt::CompoundAssign",
        Stmt::MultiDecl(_) => "Stmt::MultiDecl",
        Stmt::MultiAssign(_) => "Stmt::MultiAssign",
        Stmt::Expr(_) => "Stmt::Expr",
        Stmt::Block(_) => "Stmt::Block",
        Stmt::If(_) => "Stmt::If",
        Stmt::Switch(_) => "Stmt::Switch",
        Stmt::While(_) => "Stmt::While",
        Stmt::Repeat(_) => "Stmt::Repeat",
        Stmt::Times(_) => "Stmt::Times",
        Stmt::ForEach(_) => "Stmt::ForEach",
        Stmt::Break(_) => "Stmt::Break",
        Stmt::Continue(_) => "Stmt::Continue",
        Stmt::Return(_) => "Stmt::Return",
        Stmt::Defer(_) => "Stmt::Defer",
        Stmt::Spawn(_) => "Stmt::Spawn",
        Stmt::Import(_) => "Stmt::Import",
        Stmt::Visibility(_) => "Stmt::Visibility",
        Stmt::Class(_) => "Stmt::Class",
        Stmt::MethodDef(_) => "Stmt::MethodDef",
        Stmt::Interface(_) => "Stmt::Interface",
        Stmt::TypeDef(_) => "Stmt::TypeDef",
        Stmt::FieldAssign(_) => "Stmt::FieldAssign",
        Stmt::IndexAssign(_) => "Stmt::IndexAssign",
    }
}

/// 取表达式变体名用于诊断。
fn expr_name(expr: &Expr) -> &'static str {
    match expr {
        Expr::Integer(_) => "Expr::Integer",
        Expr::Float(_) => "Expr::Float",
        Expr::Str(_) => "Expr::Str",
        Expr::InterpStr(_) => "Expr::InterpStr",
        Expr::Char(_) => "Expr::Char",
        Expr::Bool(_) => "Expr::Bool",
        Expr::Nil(_) => "Expr::Nil",
        Expr::Ident(_) => "Expr::Ident",
        Expr::Unary(_) => "Expr::Unary",
        Expr::Binary(_) => "Expr::Binary",
        Expr::Ternary(_) => "Expr::Ternary",
        Expr::Update(_) => "Expr::Update",
        Expr::MaybeCall(_) => "Expr::MaybeCall",
        Expr::Call(_) => "Expr::Call",
        Expr::Index(_) => "Expr::Index",
        Expr::Slice(_) => "Expr::Slice",
        Expr::Member(_) => "Expr::Member",
        Expr::ImplicitReceiverCall(_) => "Expr::ImplicitReceiverCall",
        Expr::Array(_) => "Expr::Array",
        Expr::Dict(_) => "Expr::Dict",
        Expr::Spread(_) => "Expr::Spread",
        Expr::Tuple(_) => "Expr::Tuple",
        Expr::Function(_) => "Expr::Function",
        Expr::Composite(_) => "Expr::Composite",
        Expr::TypeTest(_) => "Expr::TypeTest",
        Expr::TypeCast(_) => "Expr::TypeCast",
        Expr::Check(_) => "Expr::Check",
        Expr::Through(_) => "Expr::Through",
        Expr::Tag(_) => "Expr::Tag",
        Expr::Spawn(_) => "Expr::Spawn",
    }
}
