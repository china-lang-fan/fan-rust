//! 凡语言后端中立的高级中间表示（HIR）。
//!
//! HIR 位于 AST 与各后端低层 IR 之间，是 Track H 引入的统一中间层：
//!
//! ```text
//! fan-ast → fan-hir（后端中立，表面结构化、非 SSA）
//!              ├─ H2: fan-code 降到栈式字节码 LIR
//!              └─ 未来: Cranelift 降到 CLIF LIR
//! ```
//!
//! ## 依赖边界
//!
//! 本 crate **只依赖 `fan-ast`**，MUST NOT 依赖 fan-code / fan-vm / fan-eval /
//! fan-object / fan-native，以免任一后端或运行时约束污染中立层。`fan-parser`
//! 仅作为 dev-dependency 供单测构造 AST，不进入生产依赖图。
//!
//! ## H1 切片范围
//!
//! 当前为最小垂直切片，仅降级 FROZEN 子集：顶层函数、整数字面量、普通函数
//! 调用与返回/表达式语句。EVOLVING 特性（并发、FFI 句柄、高级分派、分段函数等）
//! 由降级器显式返回 [`LowerError::UnsupportedConstruct`]，不静默分歧。
//!
//! 三套版本号职责平行：语言契约版本管接口稳定性、[`HirVersion`] 管 HIR 结构、
//! `BYTECODE_VERSION` 管字节码兼容，互不混用。

pub mod error;
pub mod lower;
pub mod node;
pub mod version;

pub use error::LowerError;
pub use lower::{lower_program, LowerResult};
pub use node::{HirExpr, HirFunction, HirParam, HirProgram, HirStmt};
pub use version::{HirVersion, HIR_VERSION};

#[cfg(test)]
mod tests {
    use super::*;
    use fan_ast::Position;
    use fan_parser::parse_program;

    /// 解析源码并降级，断言无解析错误后返回 HIR 程序。
    fn lower_src(source: &str) -> HirProgram {
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "测试源码应无解析错误：{errors:?}");
        lower_program(&program).expect("H1 切片内应能成功降级")
    }

    #[test]
    fn 初始版本为零点一() {
        assert_eq!(HIR_VERSION, HirVersion::new(0, 1));
        assert_eq!(HIR_VERSION.to_string(), "0.1");
    }

    #[test]
    fn 降级含调用与返回的顶层函数() {
        let source = "\
定义 函数 答()
    print(1)
    返回 42
结束
";
        let hir = lower_src(source);
        assert_eq!(hir.functions.len(), 1);

        let func = &hir.functions[0];
        assert_eq!(func.name, "答");
        assert_eq!(func.body.len(), 2);

        // 第一条：表达式语句 print(1) → 通用 Call，不标原生。
        match &func.body[0] {
            HirStmt::Expr(HirExpr::Call { name, args, .. }) => {
                assert_eq!(name, "print");
                assert_eq!(args, &vec![HirExpr::Int(1, Position::new(2, 11))]);
            }
            other => panic!("应为 print 调用语句，实际 {other:?}"),
        }

        // 第二条：返回 42。
        match &func.body[1] {
            HirStmt::Return(values, _) => {
                assert_eq!(values, &vec![HirExpr::Int(42, Position::new(3, 8))]);
            }
            other => panic!("应为返回语句，实际 {other:?}"),
        }
    }

    #[test]
    fn 保留参数名类型与可变标记() {
        let source = "\
定义 函数 求和(整数 首, 整数... 其余) -> 整数
    返回 0
结束
";
        let hir = lower_src(source);
        let func = &hir.functions[0];
        assert_eq!(func.return_types, vec!["整数".to_string()]);
        assert_eq!(func.params.len(), 2);
        assert_eq!(func.params[0].name, "首");
        assert_eq!(func.params[0].type_name, "整数");
        assert!(!func.params[0].variadic);
        assert_eq!(func.params[1].name, "其余");
        assert_eq!(func.params[1].type_name, "整数");
        assert!(func.params[1].variadic);
    }

    #[test]
    fn 穿透公开可见性收集函数() {
        let source = "\
定义 公开 函数 加倍(整数 数) -> 整数
    返回 2
结束
";
        let hir = lower_src(source);
        assert_eq!(hir.functions.len(), 1);
        assert_eq!(hir.functions[0].name, "加倍");
        assert_eq!(hir.functions[0].params[0].name, "数");
    }

    #[test]
    fn 命中启动协程显式报错() {
        // 启动 派生 Spawn，属 EVOLVING 并发面；作为表达式语句出现以触达降级器。
        let source = "\
定义 函数 工人()
    返回 1
结束

定义 函数 主()
    启动 工人()
结束
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let err = lower_program(&program).expect_err("Spawn 应被拒绝");
        match err {
            LowerError::UnsupportedConstruct { what, .. } => {
                // 独立成句为 Stmt::Spawn，作为初值则为 Expr::Spawn，两者都须 fail-fast。
                assert!(what.contains("Spawn"), "实际 {what}");
            }
        }
    }

    #[test]
    fn 命中混fix调用显式报错() {
        // 分段调用 `修改(1)的状态为("x")` 的 CallExpr.mixfix 非空。
        let source = "\
定义 函数 修改(整数 值)的状态为(字符串 状态) -> 字符串
    返回 状态
结束

定义 函数 主()
    返回 修改(1)的状态为(\"x\")
结束
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let err = lower_program(&program).expect_err("分段函数应被拒绝");
        match err {
            LowerError::UnsupportedConstruct { what, .. } => {
                assert!(
                    what.contains("segmented") || what.contains("mixfix"),
                    "实际 {what}"
                );
            }
        }
    }

    #[test]
    fn 命中切片外语句显式报错且不产出部分程序() {
        // if 语句不在 H1 切片内。
        let source = "\
定义 函数 选择(整数 甲)
    如果 甲 大于 0 那么
        返回 甲
    结束
结束
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let err = lower_program(&program).expect_err("if 语句应被拒绝");
        assert!(matches!(err, LowerError::UnsupportedConstruct { .. }));
    }
}
