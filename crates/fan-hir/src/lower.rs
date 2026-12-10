//! AST → HIR 降级器。
//!
//! 覆盖切片：顶层函数声明（可被可见性包裹）、模块入口语句、局部声明/赋值、
//! 标识符引用、返回语句、表达式语句、整数字面量、普通（非分段）函数调用、
//! 二元运算（含短路逻辑）、控制流（Block/If/While/Repeat/Times/ForEach/Break/Continue）、
//! Switch 多分支判断、基础字面量（字符串/布尔/空值/小数/字符）、一元运算，成员/下标
//! 访问、方法调用、无括号零参调用与字段/下标赋值，以及数组/字典/元组/切片字面量、
//! 展开与多目标声明/赋值。命中任何 EVOLVING 或切片外构造（插值字符串、类实例化复合
//! 字面量、类型转换、隐式接收者调用等）时返回
//! [`LowerError::UnsupportedConstruct`]，fail-fast、不静默跳过。

use fan_ast::expr::{Expr, FunctionLit};
use fan_ast::stmt::Stmt;
use fan_ast::Program;

use crate::error::LowerError;
use crate::node::{
    HirBranch, HirDictPair, HirExpr, HirFunction, HirParam, HirProgram, HirStmt, HirSwitchBranch,
    HirSwitchKind,
};

/// 降级结果别名。
pub type LowerResult<T> = Result<T, LowerError>;

/// 把一份 AST 程序降级为 HIR 程序。
pub fn lower_program(program: &Program) -> LowerResult<HirProgram> {
    let mut functions = Vec::new();
    let mut entry = Vec::new();
    for stmt in &program.statements {
        lower_top_level(stmt, &mut functions, &mut entry)?;
    }
    Ok(HirProgram { entry, functions })
}

/// 降级顶层语句：函数声明收集进 `functions`，其余受支持语句进入模块入口 `entry`。
fn lower_top_level(
    stmt: &Stmt,
    functions: &mut Vec<HirFunction>,
    entry: &mut Vec<HirStmt>,
) -> LowerResult<()> {
    match stmt {
        Stmt::VarDecl(decl) => match &decl.value {
            Some(Expr::Function(func)) => {
                functions.push(lower_function(&decl.name, func)?);
                Ok(())
            }
            // 顶层非函数变量声明：作为模块入口的局部声明。
            Some(_) => {
                entry.push(lower_var_decl(decl)?);
                Ok(())
            }
            None => Err(LowerError::unsupported(
                decl.pos,
                "Stmt::VarDecl",
                "无初值变量声明暂不支持",
            )),
        },
        // 穿透 `公开`/`私有` 包裹。
        Stmt::Visibility(v) => lower_top_level(&v.inner, functions, entry),
        // 模块入口允许的普通语句。
        Stmt::Assign(_) | Stmt::Expr(_) | Stmt::Return(_) => {
            entry.push(lower_stmt(stmt)?);
            Ok(())
        }
        other => Err(LowerError::unsupported(
            other.pos(),
            stmt_name(other),
            "该顶层构造暂不支持（或属演进中特性）",
        )),
    }
}

/// 把一个非函数的 `变量/定义` 声明降级为 `Let`。
fn lower_var_decl(decl: &fan_ast::stmt::VarDecl) -> LowerResult<HirStmt> {
    let value = lower_expr(decl.value.as_ref().expect("已确认带初值"))?;
    Ok(HirStmt::Let {
        name: decl.name.clone(),
        value,
        pos: decl.pos,
    })
}

/// 降级一个函数字面量为 HIR 函数。
fn lower_function(name: &str, func: &FunctionLit) -> LowerResult<HirFunction> {
    // 原生绑定函数属 FFI/宿主契约面，H1 不建模。
    if func.native.is_some() {
        return Err(LowerError::unsupported(
            func.pos,
            "FunctionLit.native",
            "带 原生(\"...\") 绑定的函数属宿主契约面，H1 暂不支持",
        ));
    }
    // 分段（mixfix）函数属 EVOLVING 的高级分派面。
    if func.is_segmented() {
        return Err(LowerError::unsupported(
            func.pos,
            "FunctionLit(segmented)",
            "分段/混fix 函数属演进中的高级分派，H1 暂不支持",
        ));
    }

    let mut params = Vec::with_capacity(func.params.len());
    for p in &func.params {
        if p.default.is_some() {
            return Err(LowerError::unsupported(
                func.pos,
                "Parameter.default",
                "带默认值的参数 H1 暂不支持",
            ));
        }
        params.push(HirParam {
            name: p.name.clone(),
            type_name: p.type_.0.clone(),
            variadic: p.variadic,
        });
    }

    let body = lower_block(&func.body.statements)?;
    let return_types = func.return_types.iter().map(|t| t.0.clone()).collect();

    Ok(HirFunction {
        name: name.to_string(),
        params,
        body,
        return_types,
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
        // 函数体内的局部声明。
        Stmt::VarDecl(decl) => {
            if decl.value.is_none() {
                return Err(LowerError::unsupported(
                    decl.pos,
                    "Stmt::VarDecl",
                    "无初值局部声明暂不支持",
                ));
            }
            lower_var_decl(decl)
        }
        Stmt::Assign(a) => Ok(HirStmt::Assign {
            name: a.name.clone(),
            value: lower_expr(&a.value)?,
            pos: a.pos,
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
        // 多目标声明：names 透传，右侧递归（含 TypeCast 等切片外构造时自然 fail-fast）。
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
        other => Err(LowerError::unsupported(
            other.pos(),
            stmt_name(other),
            "该语句暂不支持（若为 启动 则属演进中的并发调度面）",
        )),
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
            // 分段/混fix 调用：mixfix 非空即属 EVOLVING，拒绝当普通调用降级。
            if call.mixfix.is_some() {
                return Err(LowerError::unsupported(
                    call.pos,
                    "Expr::Call(mixfix)",
                    "分段/混fix 调用属演进中的高级分派，H1 暂不支持",
                ));
            }
            // 方法调用：callee 为成员访问时转 MethodCall（后端按 实参→接收者→
            // GetMember→Call 降级）；下标/其他 callee 仍 fail-fast。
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
            // 按名普通调用：仅接受标识符 callee；下标/复合 callee 暂不支持。
            let name = match &*call.callee {
                Expr::Ident(id) => id.name.clone(),
                other => {
                    return Err(LowerError::unsupported(
                        other.pos(),
                        "CallExpr.callee",
                        "仅支持按名调用或成员方法调用，下标/复合 callee 暂不支持",
                    ));
                }
            };
            let args = call
                .args
                .iter()
                .map(lower_expr)
                .collect::<LowerResult<Vec<_>>>()?;
            Ok(HirExpr::Call {
                name,
                args,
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
        // 并发派生属 EVOLVING，给出明确原因。
        Expr::Spawn(inner) => Err(LowerError::unsupported(
            inner.pos(),
            "Expr::Spawn",
            "启动 派生协程属演进中的并发调度面，H1 暂不支持",
        )),
        other => Err(LowerError::unsupported(
            other.pos(),
            expr_name(other),
            "该表达式构造不在 H1 最小切片内，暂不支持",
        )),
    }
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
