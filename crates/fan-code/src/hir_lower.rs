//! HIR → 字节码降级（与 AST 直降编译器并行的新路径）。
//!
//! 本模块是 H2-1 引入的**并行**降级器：输入后端中立的 [`fan_hir::HirProgram`]，
//! 产出与现有 [`crate::compiler::compile_program`] 同构的 [`ModuleChunk`]。它复用
//! 既有 [`ChunkBuilder`]、[`ScopeTracker`] 与 [`Opcode`] 契约，不修改老路径，且在
//! H2-1 中仅由对拍测试可达（生产仍走 AST 直降）。
//!
//! 设计约束（见变更 `add-hir-bytecode-lowering`）：
//!
//! - HIR 只存名字、不预判绑定层级；局部/全局解析在此处用 `ScopeTracker` 完成，
//!   规则与老编译器一致（命中局部发 LoadLocal/StoreLocal，否则发全局）。
//! - 仅覆盖 H2-1 切片：Int/Ident/普通 Call，Let/Assign/Expr/Return，顶层函数与入口。
//! - 不产生 upvalue（无嵌套函数）；不需要的复杂构造在 AST→HIR 阶段已被拒绝。

use fan_hir::{HirExpr, HirProgram, HirStmt};

use crate::chunk::{Arity, ChunkBuilder, FunctionChunk, ModuleChunk};
use crate::compiler::scope::ScopeTracker;
use crate::opcode::Opcode;
use crate::ConstValue;

/// HIR 降级结果。
pub type HirLowerResult<T> = Result<T, String>;

/// 把一份 HIR 程序降级为模块字节码块。
pub fn lower_hir(program: &HirProgram) -> HirLowerResult<ModuleChunk> {
    let mut functions = Vec::with_capacity(program.functions.len());
    let mut entry = ChunkBuilder::new();
    let mut root_scope = ScopeTracker::new();

    // 先编译各函数体（函数表顺序即声明顺序，MakeClosure 以索引引用）。
    for func in &program.functions {
        let chunk = compile_function(func)?;
        functions.push(chunk);
    }

    // 模块入口：先为每个顶层函数复刻老编译器的「预占槽 + MakeClosure 绑定」。
    for (index, func) in program.functions.iter().enumerate() {
        let slot = root_scope.declare_or_reuse_root(&func.name);
        entry.emit(Opcode::MakeClosure(index as u16));
        entry.emit(Opcode::StoreLocal(slot));
        // 与老编译器一致：具名函数绑定后再把函数值留在栈上（声明表达式有值）。
        entry.emit(Opcode::LoadLocal(slot));
        // 模块入口对函数声明不保留该临时值，再存回同一槽位使栈净空（对齐 AST 直降）。
        entry.emit(Opcode::StoreLocal(slot));
    }

    // 编译模块入口语句。模块入口 in_module=true：表达式语句保留末值、不 Pop。
    let mut ctx = LowerCtx::new(true);
    for stmt in &program.entry {
        ctx.lower_entry_stmt(stmt, &mut entry, &mut root_scope)?;
    }
    entry.emit(Opcode::Halt);

    let top_slots = root_scope.root_slots();
    Ok(ModuleChunk {
        entry: entry.build(),
        functions,
        top_slots,
        ..ModuleChunk::default()
    })
}

/// 编译单个 HIR 函数为 FunctionChunk。
fn compile_function(func: &fan_hir::HirFunction) -> HirLowerResult<FunctionChunk> {
    let mut builder = ChunkBuilder::new();
    let mut scope = ScopeTracker::new();

    // 参数前置占槽：固定参数按 0..fixed 顺序，可变参数落末槽（与老编译器一致）。
    let fixed_count = func.params.iter().filter(|p| !p.variadic).count();
    let mut fixed_index: u16 = 0;
    for param in &func.params {
        if param.variadic {
            let slot = func.params.len() as u16 - 1;
            scope.declare_at(&param.name, slot);
        } else {
            scope.declare_at(&param.name, fixed_index);
            fixed_index += 1;
        }
    }

    let mut ctx = LowerCtx::new(false);
    for stmt in &func.body {
        ctx.lower_func_stmt(stmt, &mut builder, &mut scope)?;
    }

    // 老编译器在函数体末尾补「压入空 + Return」，保证无显式返回也有返回值。
    let nil = builder.add_constant(ConstValue::Nil);
    builder.emit(Opcode::Const(nil));
    builder.emit(Opcode::Return);

    Ok(FunctionChunk {
        name: func.name.clone(),
        arity: Arity {
            fixed: fixed_count,
            variadic: func.params.iter().any(|p| p.variadic),
            optional: 0,
        },
        params: func.params.iter().map(|p| p.name.clone()).collect(),
        param_types: func.params.iter().map(|p| p.type_name.clone()).collect(),
        return_types: func.return_types.clone(),
        body: builder.build(),
        upvalues: Vec::new(),
        mixfix: None,
    })
}

/// 降级上下文：区分模块入口与函数体（决定表达式语句是否 Pop）。
struct LowerCtx {
    in_module: bool,
}

impl LowerCtx {
    fn new(in_module: bool) -> Self {
        LowerCtx { in_module }
    }

    /// 模块入口语句降级。
    fn lower_entry_stmt(
        &mut self,
        stmt: &HirStmt,
        builder: &mut ChunkBuilder,
        scope: &mut ScopeTracker,
    ) -> HirLowerResult<()> {
        self.lower_stmt(stmt, builder, scope)
    }

    /// 函数体语句降级。
    fn lower_func_stmt(
        &mut self,
        stmt: &HirStmt,
        builder: &mut ChunkBuilder,
        scope: &mut ScopeTracker,
    ) -> HirLowerResult<()> {
        self.lower_stmt(stmt, builder, scope)
    }

    fn lower_stmt(
        &mut self,
        stmt: &HirStmt,
        builder: &mut ChunkBuilder,
        scope: &mut ScopeTracker,
    ) -> HirLowerResult<()> {
        match stmt {
            HirStmt::Let { name, value, .. } => {
                self.lower_expr(value, builder, scope)?;
                let slot = scope.declare_or_reuse_root(name);
                builder.emit(Opcode::StoreLocal(slot));
                Ok(())
            }
            HirStmt::Assign { name, value, .. } => {
                self.lower_expr(value, builder, scope)?;
                self.emit_store_name(name, builder, scope);
                Ok(())
            }
            HirStmt::Expr(expr) => {
                self.lower_expr(expr, builder, scope)?;
                // 函数体内表达式值丢弃；模块入口保留末值（与老编译器 in_module 规则一致）。
                if !self.in_module {
                    builder.emit(Opcode::Pop);
                }
                Ok(())
            }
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
                            let idx = builder.add_constant(ConstValue::Str(name.clone()));
                            builder.emit(Opcode::LoadGlobal(idx));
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
        }
    }

    fn lower_expr(
        &mut self,
        expr: &HirExpr,
        builder: &mut ChunkBuilder,
        scope: &mut ScopeTracker,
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
            HirExpr::Call { name, args, .. } => {
                // 参数先压栈，再压 callee，最后发 Call（与老编译器普通调用一致）。
                for arg in args {
                    self.lower_expr(arg, builder, scope)?;
                }
                // callee 标识符走与裸标识符相同的名字解析（命中局部发 LoadLocal）。
                self.emit_load_name(name, builder, scope);
                builder.emit(Opcode::Call(args.len() as u8));
                Ok(())
            }
        }
    }

    /// 按名读取：命中局部发 LoadLocal，否则发 LoadGlobal（H2-1 无 upvalue）。
    fn emit_load_name(&self, name: &str, builder: &mut ChunkBuilder, scope: &ScopeTracker) {
        match scope.resolve(name) {
            Some(slot) => {
                builder.emit(Opcode::LoadLocal(slot));
            }
            None => {
                let idx = builder.add_constant(ConstValue::Str(name.to_string()));
                builder.emit(Opcode::LoadGlobal(idx));
            }
        }
    }

    /// 按名写入：命中局部发 StoreLocal，否则发 StoreGlobal。
    fn emit_store_name(&self, name: &str, builder: &mut ChunkBuilder, scope: &ScopeTracker) {
        match scope.resolve(name) {
            Some(slot) => {
                builder.emit(Opcode::StoreLocal(slot));
            }
            None => {
                let idx = builder.add_constant(ConstValue::Str(name.to_string()));
                builder.emit(Opcode::StoreGlobal(idx));
            }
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

    /// 反汇编一个块，仅保留指令文本（已把常量索引渲染成值），忽略源码行与偏移，
    /// 从而消除两路径常量池索引/插入顺序差异造成的噪音。
    fn op_texts(chunk: &crate::Chunk) -> Vec<String> {
        disassemble(chunk)
            .expect("反汇编应成功")
            .into_iter()
            .map(|line| line.text)
            .collect()
    }

    /// 双路径对拍：同一源码分别走 AST 直降与 AST→HIR→字节码，断言结构等价。
    fn assert_parity(source: &str) {
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "测试源码应无解析错误：{errors:?}");

        let ast_chunk: ModuleChunk = compile_program(&program).expect("AST 直降应成功");
        let hir = lower_program(&program).expect("AST→HIR 应成功");
        let hir_chunk = lower_hir(&hir).expect("HIR→字节码应成功");

        // 入口块指令序列等价（忽略行号/偏移/常量索引数值）。
        assert_eq!(
            op_texts(&ast_chunk.entry),
            op_texts(&hir_chunk.entry),
            "入口块指令不等价\nAST: {:?}\nHIR: {:?}",
            op_texts(&ast_chunk.entry),
            op_texts(&hir_chunk.entry)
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
            assert_eq!(
                op_texts(&a.body),
                op_texts(&h.body),
                "{} 函数体指令不等价\nAST: {:?}\nHIR: {:?}",
                a.name,
                op_texts(&a.body),
                op_texts(&h.body)
            );
        }

        // 顶层槽位与导出一致。
        assert_eq!(ast_chunk.top_slots, hir_chunk.top_slots, "top_slots 不一致");
        assert_eq!(ast_chunk.exports, hir_chunk.exports, "exports 不一致");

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
    fn 切片外构造在ast到hir阶段即被拒绝() {
        // if 语句不在 H2-1 切片内：lower_program 直接报错，HIR 降级不被触发。
        let source = "\
定义 函数 选择(整数 甲)
    如果 甲 大于 0 那么
        返回 甲
    结束
结束
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(lower_program(&program).is_err());
    }
}
