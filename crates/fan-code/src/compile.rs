//! 生产 VM 的编译路径选择。
//!
//! AST 直降仍作为语义对拍与显式回退保留；默认先走 AST→HIR→字节码。
//! 本模块不捕获 HIR 错误后自动重试 AST，避免生产路径是否经过 HIR 不可观测。

use fan_ast::Program;

use crate::compiler::{compile_program, CompileResult};
use crate::hir_lower::lower_hir;
use crate::ModuleChunk;

/// VM 模块的字节码生成路径。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VmCodegen {
    /// AST → HIR → 字节码（生产默认）。
    #[default]
    Hir,
    /// 既有 AST 直接降级（显式回退与对拍基准）。
    Ast,
}

impl VmCodegen {
    /// 解析 CLI 取值；大小写不敏感。
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.to_ascii_lowercase().as_str() {
            "hir" => Ok(Self::Hir),
            "ast" => Ok(Self::Ast),
            other => Err(format!("未知 VM 代码生成路径：{other}（可选 hir 或 ast）")),
        }
    }
}

/// 按选定路径把一个源文件编译成模块块。
pub fn compile_program_for_vm(program: &Program, codegen: VmCodegen) -> CompileResult<ModuleChunk> {
    match codegen {
        VmCodegen::Ast => compile_program(program),
        VmCodegen::Hir => {
            let hir = fan_hir::lower_program(program).map_err(|error| {
                format!(
                    "HIR 降级失败：{error}\n\
                     如构造暂未承接，可使用 --vm-codegen=ast 显式回退 AST 直降"
                )
            })?;
            lower_hir(&hir).map_err(|error| {
                format!(
                    "HIR 字节码降级失败：{error}\n\
                     可使用 --vm-codegen=ast 显式回退 AST 直降"
                )
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fan_ast::stmt::Stmt;
    use fan_ast::Expr;
    use fan_parser::parse_program;

    #[test]
    fn codegen解析支持大小写并拒绝未知值() {
        assert_eq!(VmCodegen::parse("hir").unwrap(), VmCodegen::Hir);
        assert_eq!(VmCodegen::parse("HIR").unwrap(), VmCodegen::Hir);
        assert_eq!(VmCodegen::parse("Ast").unwrap(), VmCodegen::Ast);
        assert!(VmCodegen::parse("llvm").unwrap_err().contains("hir 或 ast"));
        assert_eq!(VmCodegen::default(), VmCodegen::Hir);
    }

    #[test]
    fn 两种路径生成相同导出与槽位() {
        let source = "\
变量 前缀 = \"甲\"
定义 公开 函数 取数(整数 数) -> 整数
    返回 数
结束
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let ast = compile_program_for_vm(&program, VmCodegen::Ast).expect("AST 应成功");
        let hir = compile_program_for_vm(&program, VmCodegen::Hir).expect("HIR 应成功");
        assert_eq!(ast.exports, hir.exports);
        assert_eq!(ast.top_slots, hir.top_slots);
        assert_eq!(ast.tags, hir.tags);
        assert_eq!(ast.functions.len(), hir.functions.len());
    }

    #[test]
    fn hir失败不会自动回退ast() {
        let source = "\
定义 原生(\"len\") 函数 长度(任意 值)
    返回 空
结束
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let mut program = program;
        let Stmt::VarDecl(decl) = &mut program.statements[0] else {
            panic!("应为 native 函数声明");
        };
        let Some(Expr::Function(function)) = decl.value.as_mut() else {
            panic!("应为函数");
        };
        function.tags.push(fan_ast::expr::TagExpr {
            pos: function.pos,
            type_name: "标记".to_string(),
            positional: Vec::new(),
            named: Vec::new(),
        });

        // 原 AST 路径会提前返回；HIR 必须明确拒绝，不能悄悄执行 AST 产物。
        compile_program_for_vm(&program, VmCodegen::Ast).expect("AST 基准仍可编译");
        let error = compile_program_for_vm(&program, VmCodegen::Hir)
            .expect_err("HIR 未承接的 native 标签必须失败");
        assert!(error.contains("native"), "{error}");
        assert!(error.contains("--vm-codegen=ast"), "{error}");
    }
}
