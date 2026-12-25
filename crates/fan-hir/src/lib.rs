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
//! 当前切片已覆盖顶层函数、普通/成员/间接调用、普通 lambda/嵌套函数、Defer、
//! 控制流、模型/方法、Interface、native 模型契约与 Spawn 等构造。仍未承接的
//! EVOLVING 特性（Ternary、Check、Tag、模型标签等）由降级器显式返回
//! [`LowerError::UnsupportedConstruct`]，不静默分歧。
//!
//! 三套版本号职责平行：语言契约版本管接口稳定性、[`HirVersion`] 管 HIR 结构、
//! `BYTECODE_VERSION` 管字节码兼容，互不混用。

pub mod binding;
pub mod error;
pub mod lower;
pub mod node;
pub mod version;

pub use binding::{
    analyze_bindings, Access, AnalysisModuleId, Binding, BindingAnalysis, BindingAnalysisError,
    BindingId, BindingKind, Declaration, DeclarationId, NameReference, ReferenceId, Resolution,
    ScopeId, ScopeRecord, SpecialCallKind,
};
pub use error::LowerError;
pub use lower::{lower_program, LowerResult};
pub use node::{
    HirBranch, HirClass, HirCompositeField, HirExpr, HirField, HirFunction, HirInterface,
    HirInterfaceMethod, HirMethod, HirMixfix, HirNamedTagArg, HirNativeDecl, HirParam, HirProgram,
    HirStmt, HirSwitchBranch, HirSwitchKind, HirTag, HirTopItem, HirVisibility,
};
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
    fn 当前版本为零点二十九() {
        assert_eq!(HIR_VERSION, HirVersion::new(0, 29));
        assert_eq!(HIR_VERSION.to_string(), "0.29");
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
    fn 启动调用保留表达式与独立语句形态() {
        let source = "\
定义 函数 工作(任意 值)
    返回 值
结束
变量 包 = {\"工作\": 工作}
变量 参数 = [2, 3]
变量 任务甲 = 启动 工作(40 加 2)
变量 任务乙 = 启动 包.工作(41)
变量 任务丙 = 启动 工作(1, ...参数)
启动 工作(0)
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let expected_stmt_pos = program
            .statements
            .iter()
            .find_map(|stmt| match stmt {
                fan_ast::stmt::Stmt::Spawn(sp) => Some(sp.pos),
                _ => None,
            })
            .expect("应存在独立 Spawn 语句");

        let hir = lower_program(&program).expect("Spawn 应成功降级");
        let expr_spawns: Vec<_> = hir
            .entry
            .iter()
            .filter_map(|stmt| match stmt {
                HirStmt::Let {
                    name,
                    value: HirExpr::Spawn { call, pos },
                    ..
                } => Some((name.as_str(), call.as_ref(), *pos)),
                _ => None,
            })
            .collect();
        assert_eq!(expr_spawns.len(), 3);
        assert_eq!(
            expr_spawns
                .iter()
                .map(|(name, ..)| *name)
                .collect::<Vec<_>>(),
            vec!["任务甲", "任务乙", "任务丙"]
        );

        let (_, first, first_pos) = expr_spawns[0];
        let HirExpr::Call { name, args, .. } = first else {
            panic!("按名 Spawn 内部应为 Call，实际 {first:?}");
        };
        assert_eq!(name, "工作");
        assert_eq!(args.len(), 1);
        assert!(matches!(args[0], HirExpr::Binary { .. }));
        assert_eq!(first_pos, first.pos());

        let (_, second, second_pos) = expr_spawns[1];
        let HirExpr::MethodCall {
            receiver,
            name,
            args,
            ..
        } = second
        else {
            panic!("成员 Spawn 内部应为 MethodCall，实际 {second:?}");
        };
        assert!(matches!(receiver.as_ref(), HirExpr::Ident { name, .. } if name == "包"));
        assert_eq!(name, "工作");
        assert!(matches!(&args[0], HirExpr::Int(41, _)));
        assert_eq!(second_pos, second.pos());

        let (_, third, _) = expr_spawns[2];
        let HirExpr::Call { args, .. } = third else {
            panic!("Spread Spawn 内部应为 Call，实际 {third:?}");
        };
        assert_eq!(args.len(), 2);
        let HirExpr::Spread { value, .. } = &args[1] else {
            panic!("第二个实参应保留为 Spread");
        };
        assert!(matches!(value.as_ref(), HirExpr::Ident { name, .. } if name == "参数"));

        let standalone = hir
            .entry
            .iter()
            .find_map(|stmt| match stmt {
                HirStmt::Spawn { call, pos } => Some((call, pos)),
                _ => None,
            })
            .expect("应保留 HirStmt::Spawn");
        assert!(matches!(standalone.0.as_ref(), HirExpr::Call { .. }));
        assert_eq!(*standalone.1, expected_stmt_pos);

        let debug = format!("{hir:?}");
        assert!(!debug.contains("Opcode::Spawn"));
        assert!(!debug.contains("ConstValue"));
    }

    #[test]
    fn 启动的非法内部调用与未支持实参仍明确报错() {
        for source in ["启动 名单[0](1)\n", "启动 工人(甲 ? 1 : 2)\n"] {
            let (program, errors) = parse_program(source);
            assert!(errors.is_empty(), "{errors:?}");
            let err = lower_program(&program).expect_err("Spawn 非法 callee 或实参应被拒绝");
            assert!(
                matches!(err, LowerError::UnsupportedConstruct { .. }),
                "实际：{err:?}"
            );
            if source.contains("名单[0]") {
                assert!(format!("{err}").contains("CallExpr.callee"), "实际：{err}");
            }
        }

        let source = "启动 工人()\n";
        let (mut program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let Some(fan_ast::stmt::Stmt::Spawn(sp)) = program.statements.first_mut() else {
            panic!("首条应为 Spawn 语句");
        };
        sp.call = fan_ast::Expr::Integer(fan_ast::expr::IntegerLit {
            pos: sp.pos,
            value: 1,
        });
        let err = lower_program(&program).expect_err("非 Call 的手工 AST 应被拒绝");
        assert!(
            format!("{err}").contains("启动 后必须是函数调用"),
            "实际：{err}"
        );
    }

    #[test]
    fn 分段函数定义与调用被承接为结构化节点() {
        // 分段定义 `修改(..)的状态为(..)` 与分段调用 `修改(1)的状态为("x")`。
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
        let hir = lower_program(&program).expect("分段函数本档应被承接");
        // 定义侧：HirFunction.mixfix 承载两段结构，name 为拼接全名。
        let seg = hir
            .functions
            .iter()
            .find(|f| f.mixfix.is_some())
            .expect("应存在分段函数");
        let mix = seg.mixfix.as_ref().unwrap();
        assert_eq!(mix.root, "修改");
        assert_eq!(mix.segments, vec!["修改".to_string(), "状态为".to_string()]);
        assert_eq!(mix.group_sizes, vec![1, 1]);
        // HirFunction.name 保留源码声明名（含连接词）；函数表名由后端按 segments 拼接。
        assert_eq!(seg.name, "修改的状态为");
        // 调用侧：函数体内的 HirExpr::Call 携带 mixfix。
        let main_fn = hir
            .functions
            .iter()
            .find(|f| f.name == "主")
            .expect("应存在主函数");
        let has_mixfix_call = main_fn.body.iter().any(|s| match s {
            HirStmt::Return(vals, _) => vals.iter().any(|e| {
                matches!(
                    e,
                    HirExpr::Call {
                        mixfix: Some(_),
                        ..
                    }
                )
            }),
            _ => false,
        });
        assert!(has_mixfix_call, "主函数应含分段调用");
    }

    #[test]
    fn member分段调用保留接收者全名实参段结构与位置() {
        let source = "\
定义 函数 调用面(任意 工具) -> 整数
    变量 最大值 = 工具.求([3, 9, 2])的最大值()
    变量 普通值 = 工具.加倍(21)
    返回 最大值
结束
";
        let hir = lower_src(source);
        let func = &hir.functions[0];
        let HirStmt::Let { value, .. } = &func.body[0] else {
            panic!("首条应为 Let，实际 {:?}", func.body[0]);
        };
        let HirExpr::MemberMixfixCall {
            receiver,
            name,
            args,
            mixfix,
            pos,
        } = value
        else {
            panic!("Member 分段调用应生成专用节点，实际 {value:?}");
        };
        assert!(matches!(receiver.as_ref(), HirExpr::Ident { name, .. } if name == "工具"));
        assert_eq!(name, "求的最大值");
        assert_eq!(args.len(), 1);
        assert!(matches!(args[0], HirExpr::Array { .. }));
        assert_eq!(mixfix.root, "求");
        assert_eq!(mixfix.segments, vec!["求", "最大值"]);
        assert_eq!(mixfix.connectors, vec!["", "的"]);
        assert_eq!(mixfix.group_sizes, vec![1, 0]);
        assert_eq!(*pos, value.pos());
        assert_eq!(pos.line, 2);

        let HirStmt::Let { value, .. } = &func.body[1] else {
            panic!("第二条应为 Let，实际 {:?}", func.body[1]);
        };
        assert!(matches!(value, HirExpr::MethodCall { name, .. } if name == "加倍"));
        assert!(!format!("{hir:?}").contains("MixfixCall("));
    }

    #[test]
    fn 降级控制流与二元运算节点() {
        let source = "\
定义 函数 选择(整数 甲) -> 整数
    变量 乙 = 0
    如果 甲 大于 0 那么
        乙 = 甲
    否则如果 甲 小于 0 那么
        乙 = 0
    否则
        乙 = 1
    结束
    当 甲 大于 0 循环
        如果 甲 等于 1 那么
            跳出
        结束
        继续
    结束
    重复
        乙 = 乙 + 1
    直到 乙 大于 3 结束
    返回 乙
结束
";
        let hir = lower_src(source);
        let func = &hir.functions[0];

        // 第一条是 Let，控制流从第二条开始。
        match &func.body[1] {
            HirStmt::If {
                branches, else_, ..
            } => {
                assert_eq!(branches.len(), 2, "应有 如果 + 否则如果 两个分支");
                assert!(else_.is_some(), "应有 否则 块");
                // 分支条件是比较二元运算，运算符字符串如实保留。
                match &branches[0].condition {
                    HirExpr::Binary { op, .. } => assert_eq!(op, "大于"),
                    other => panic!("分支条件应为 Binary，实际 {other:?}"),
                }
            }
            other => panic!("第二条应为 If，实际 {other:?}"),
        }

        // 第三条：当型循环，条件为 Binary，体含嵌套 If（其分支体内含 跳出）与顶层 继续。
        match &func.body[2] {
            HirStmt::While {
                condition, body, ..
            } => {
                assert!(matches!(condition, HirExpr::Binary { .. }));
                // 继续 在循环体顶层。
                assert!(body.iter().any(|s| matches!(s, HirStmt::Continue(_))));
                // 跳出 嵌套在 If 分支体内。
                let nested_if = body
                    .iter()
                    .find(|s| matches!(s, HirStmt::If { .. }))
                    .expect("循环体应含嵌套 If");
                let has_break = match nested_if {
                    HirStmt::If { branches, .. } => branches
                        .iter()
                        .any(|br| br.body.iter().any(|s| matches!(s, HirStmt::Break(_)))),
                    _ => false,
                };
                assert!(has_break, "嵌套 If 分支体应含 Break");
            }
            other => panic!("第三条应为 While，实际 {other:?}"),
        }

        // 第四条：后判断循环，until 为 Binary。
        match &func.body[3] {
            HirStmt::Repeat { body, until, .. } => {
                assert!(!body.is_empty());
                assert!(matches!(until, HirExpr::Binary { op, .. } if op == "大于"));
            }
            other => panic!("第四条应为 Repeat，实际 {other:?}"),
        }
    }

    #[test]
    fn 分支与循环体承载块语句序列() {
        // 语言无独立块语句（parser 不产生顶层 Stmt::Block），块作用域经 If/While 的
        // body 字段承载；这里验证多条语句的块体被完整翻译为 Vec<HirStmt>。
        let source = "\
定义 函数 含块(整数 甲)
    如果 甲 大于 0 那么
        变量 内 = 1
        print(内)
    结束
    返回 甲
结束
";
        let hir = lower_src(source);
        let func = &hir.functions[0];
        match &func.body[0] {
            HirStmt::If { branches, .. } => {
                assert_eq!(branches[0].body.len(), 2, "分支块体应含两条语句");
                assert!(matches!(branches[0].body[0], HirStmt::Let { .. }));
                assert!(matches!(branches[0].body[1], HirStmt::Expr(_)));
            }
            other => panic!("首条应为 If，实际 {other:?}"),
        }
    }

    #[test]
    fn 短路逻辑运算符如实保留且不预标短路() {
        let source = "\
定义 函数 逻辑(整数 甲, 整数 乙) -> 布尔
    返回 甲 大于 0 且 乙 大于 0 或 甲 等于 0
结束
";
        let hir = lower_src(source);
        let func = &hir.functions[0];
        match &func.body[0] {
            HirStmt::Return(values, _) => match &values[0] {
                // 外层 或
                HirExpr::Binary {
                    op, left, right, ..
                } => {
                    assert_eq!(op, "或");
                    // 左子树为 且
                    assert!(matches!(&**left, HirExpr::Binary { op, .. } if op == "且"));
                    assert!(matches!(&**right, HirExpr::Binary { .. }));
                }
                other => panic!("应为 Binary，实际 {other:?}"),
            },
            other => panic!("应为 Return，实际 {other:?}"),
        }
    }

    #[test]
    fn 循环外跳转仍可纯结构翻译为hir() {
        // HIR 不做循环上下文判定：循环外 跳出/继续 也翻译为节点，
        // 由后端 lower_hir 在循环栈为空时报错（与 AST 直降同文）。
        let source = "\
定义 函数 越界()
    跳出
结束
";
        let hir = lower_src(source);
        assert!(matches!(hir.functions[0].body[0], HirStmt::Break(_)));
    }

    #[test]
    fn 降级计数循环为结构化times节点() {
        let source = "\
定义 函数 计次(整数 上限) -> 整数
    变量 和 = 0
    重复 5 次
        和 = 和 + 1
    结束
    重复 上限 加 1 次
        变量 内 = 1
        和 = 和 + 内
    结束
    返回 和
结束
";
        let hir = lower_src(source);
        let func = &hir.functions[0];
        // 第二条（Let 之后）是字面量次数的 Times。
        match &func.body[1] {
            HirStmt::Times { count, body, .. } => {
                assert!(matches!(count, HirExpr::Int(5, _)));
                assert_eq!(body.len(), 1);
            }
            other => panic!("应为 Times，实际 {other:?}"),
        }
        // 第三条是表达式次数（Binary）的 Times，HIR 不预求值、不含计数器细节。
        match &func.body[2] {
            HirStmt::Times { count, body, .. } => {
                assert!(matches!(count, HirExpr::Binary { .. }));
                assert_eq!(body.len(), 2, "循环体应承载两条语句");
            }
            other => panic!("应为 Times，实际 {other:?}"),
        }
        // 节点不内嵌计数器名/槽位：HIR 文本中不应出现合成计数器。
        let dbg = format!("{:?}", hir);
        assert!(!dbg.contains("__times_counter__"), "HIR 不应含隐藏计数器名");
    }

    #[test]
    fn 降级遍历为结构化foreach节点() {
        let source = "\
定义 函数 求和(数组 数据) -> 整数
    变量 和 = 0
    遍历 数据 中的 元素
        和 = 和 + 元素
    结束
    遍历 数据 中的 值 序号
        和 = 和 + 序号
    结束
    返回 和
结束
";
        let hir = lower_src(source);
        let func = &hir.functions[0];
        // 第一条（Let 之后）是单变量遍历：index 为 None。
        match &func.body[1] {
            HirStmt::ForEach {
                iterable,
                element,
                index,
                body,
                ..
            } => {
                assert!(matches!(iterable, HirExpr::Ident { name, .. } if name == "数据"));
                assert_eq!(element, "元素");
                assert!(index.is_none(), "单变量遍历 index 应为 None");
                assert_eq!(body.len(), 1);
            }
            other => panic!("应为 ForEach，实际 {other:?}"),
        }
        // 第二条是双变量遍历：index 为 Some。
        match &func.body[2] {
            HirStmt::ForEach { element, index, .. } => {
                assert_eq!(element, "值");
                assert_eq!(index.as_deref(), Some("序号"));
            }
            other => panic!("应为 ForEach，实际 {other:?}"),
        }
        // 节点不内嵌 ForStep 标签/槽位/哨兵。
        let dbg = format!("{:?}", hir);
        assert!(!dbg.contains("ForStep"));
        assert!(!dbg.contains("__foreach"));
        assert!(!dbg.contains("65535"));
    }

    #[test]
    fn 数组字面量作为遍历对象已纳管() {
        // 复合量档后数组字面量可降级，ForEach iterable 为 Array 时整段成功。
        let source = "\
定义 函数 字面量遍历() -> 整数
    变量 和 = 0
    遍历 [1, 2, 3] 中的 元素
        和 = 和 + 元素
    结束
    返回 和
结束
";
        let hir = lower_src(source);
        let func = &hir.functions[0];
        // 第一条是 Let，第二条 ForEach 的 iterable 应为 Array。
        match &func.body[1] {
            HirStmt::ForEach { iterable, .. } => {
                assert!(matches!(iterable, HirExpr::Array { .. }));
            }
            other => panic!("应为 ForEach，实际 {other:?}"),
        }
    }

    #[test]
    fn 降级基础字面量为值透传节点() {
        let source = "\
定义 函数 字面量(整数 甲) -> 整数
    变量 文本 = \"你好\"
    变量 成立 = 真
    变量 空槽 = 空
    变量 比值 = 2.5
    变量 单字 = '中'
    返回 甲
结束
";
        let hir = lower_src(source);
        let func = &hir.functions[0];
        // 依次为 文本/成立/空槽/比值/单字 五条 Let。
        match &func.body[0] {
            HirStmt::Let { value, .. } => {
                assert!(matches!(value, HirExpr::Str(s, _) if s == "你好"))
            }
            other => panic!("应为 Str，实际 {other:?}"),
        }
        match &func.body[1] {
            HirStmt::Let { value, .. } => assert!(matches!(value, HirExpr::Bool(true, _))),
            other => panic!("应为 Bool，实际 {other:?}"),
        }
        match &func.body[2] {
            HirStmt::Let { value, .. } => assert!(matches!(value, HirExpr::Nil(_))),
            other => panic!("应为 Nil，实际 {other:?}"),
        }
        match &func.body[3] {
            HirStmt::Let { value, .. } => {
                assert!(matches!(value, HirExpr::Float(f, _) if *f == 2.5))
            }
            other => panic!("应为 Float，实际 {other:?}"),
        }
        match &func.body[4] {
            HirStmt::Let { value, .. } => assert!(matches!(value, HirExpr::Char('中', _))),
            other => panic!("应为 Char，实际 {other:?}"),
        }
        // 节点只承载值，不含常量池索引/ConstValue 痕迹。
        let dbg = format!("{hir:?}");
        assert!(!dbg.contains("ConstValue"));
    }

    #[test]
    fn 降级一元与嵌套一元为结构化节点() {
        let source = "\
定义 函数 一元(整数 甲) -> 整数
    变量 负 = -甲
    变量 否 = 非 甲
    变量 嵌套 = 非 -甲
    返回 负
结束
";
        let hir = lower_src(source);
        let func = &hir.functions[0];
        match &func.body[0] {
            HirStmt::Let { value, .. } => match value {
                HirExpr::Unary { op, operand, .. } => {
                    assert_eq!(op, "-");
                    assert!(matches!(operand.as_ref(), HirExpr::Ident { .. }));
                }
                other => panic!("应为 Unary，实际 {other:?}"),
            },
            other => panic!("应为 Let，实际 {other:?}"),
        }
        // 嵌套：非(-甲) → Unary(非, Unary(-, 甲))。
        match &func.body[2] {
            HirStmt::Let { value, .. } => match value {
                HirExpr::Unary { op, operand, .. } => {
                    assert_eq!(op, "非");
                    match operand.as_ref() {
                        HirExpr::Unary {
                            op: inner_op,
                            operand: inner,
                            ..
                        } => {
                            assert_eq!(inner_op, "-");
                            assert!(matches!(inner.as_ref(), HirExpr::Ident { .. }));
                        }
                        other => panic!("内层应为 Unary，实际 {other:?}"),
                    }
                }
                other => panic!("应为 Unary，实际 {other:?}"),
            },
            other => panic!("应为 Let，实际 {other:?}"),
        }
    }

    #[test]
    fn 插值字符串保留片段顺序与递归表达式() {
        let source = "\
定义 函数 插值(整数 x, 整数 y) -> 字符串
    返回 \"a$x${y 加 1}b\"
结束
";
        let hir = lower_src(source);
        let func = &hir.functions[0];
        let HirStmt::Return(values, _) = &func.body[0] else {
            panic!("首条语句应为 Return");
        };
        let HirExpr::InterpStr { parts, exprs, pos } = &values[0] else {
            panic!("返回值应为 InterpStr");
        };
        assert_eq!(
            parts,
            &vec!["a".to_string(), String::new(), "b".to_string()]
        );
        assert_eq!(exprs.len(), 2);
        assert!(matches!(&exprs[0], HirExpr::Ident { name, .. } if name == "x"));
        assert!(matches!(
            &exprs[1],
            HirExpr::Binary { op, .. } if op == "加"
        ));
        assert_eq!(pos.line, 2);
        let debug = format!("{values:?}");
        assert!(!debug.contains("ToStr"));
        assert!(!debug.contains("Const("));
    }

    #[test]
    fn 插值字符串保留首尾相邻空片段与美元文本() {
        let source = "\
定义 函数 片段(整数 x) -> 字符串
    变量 相邻 = \"$x$x\"
    变量 开头 = \"$x 后缀\"
    变量 结尾 = \"前缀$x\"
    变量 转义 = \"\\$x 不是 $x\"
    变量 普通 = \"价格 $100\"
    返回 相邻
结束
";
        let hir = lower_src(source);
        let func = &hir.functions[0];
        let value = |index: usize| match &func.body[index] {
            HirStmt::Let { value, .. } => value,
            other => panic!("第 {index} 条应为 Let，实际 {other:?}"),
        };
        let HirExpr::InterpStr { parts, exprs, .. } = value(0) else {
            panic!("相邻插值应为 InterpStr");
        };
        assert_eq!(parts, &vec![String::new(); 3]);
        assert_eq!(exprs.len(), 2);

        let HirExpr::InterpStr { parts, exprs, .. } = value(1) else {
            panic!("开头插值应为 InterpStr");
        };
        assert_eq!(parts, &vec![String::new(), " 后缀".to_string()]);
        assert_eq!(exprs.len(), 1);

        let HirExpr::InterpStr { parts, exprs, .. } = value(2) else {
            panic!("结尾插值应为 InterpStr");
        };
        assert_eq!(parts, &vec!["前缀".to_string(), String::new()]);
        assert_eq!(exprs.len(), 1);

        let HirExpr::InterpStr { parts, exprs, .. } = value(3) else {
            panic!("转义美元加插值应为 InterpStr");
        };
        assert_eq!(parts, &vec!["$x 不是 ".to_string(), String::new()]);
        assert_eq!(exprs.len(), 1);
        assert!(matches!(value(4), HirExpr::Str(s, _) if s == "价格 $100"));
    }

    #[test]
    fn 插值字符串可用于返回调用实参和数组上下文() {
        let source = "\
定义 函数 取文本(字符串 值) -> 字符串
    返回 值
结束
定义 函数 上下文(整数 x, 字符串 值) -> 字符串
    变量 局部 = \"局部=$x\"
    变量 列表 = [\"数组=${取文本(值)}\", 2]
    取文本(\"参数=$x\")
    返回 \"返回=$x\"
结束
";
        let hir = lower_src(source);
        let func = &hir.functions[1];
        let HirStmt::Let { value: local, .. } = &func.body[0] else {
            panic!("首条应为 Let");
        };
        assert!(matches!(local, HirExpr::InterpStr { .. }));

        let HirStmt::Let { value: array, .. } = &func.body[1] else {
            panic!("第二条应为 Let");
        };
        let HirExpr::Array { elements, .. } = array else {
            panic!("数组值应为 Array");
        };
        let HirExpr::InterpStr { exprs, .. } = &elements[0] else {
            panic!("数组首元素应为 InterpStr");
        };
        assert!(matches!(&exprs[0], HirExpr::Call { name, .. } if name == "取文本"));

        let HirStmt::Expr(call) = &func.body[2] else {
            panic!("第三条应为表达式语句");
        };
        let HirExpr::Call { args, .. } = call else {
            panic!("第三条应为 Call");
        };
        assert!(matches!(&args[0], HirExpr::InterpStr { .. }));

        let HirStmt::Return(values, _) = &func.body[3] else {
            panic!("第四条应为 Return");
        };
        assert!(matches!(&values[0], HirExpr::InterpStr { .. }));
    }

    #[test]
    fn 插值表达式内未支持构造仍明确报错() {
        let source = "\
定义 函数 插值() -> 字符串
    返回 \"${甲 ? 1 : 2}\"
结束
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let err = lower_program(&program).expect_err("插值中的三元表达式应被拒绝");
        let LowerError::UnsupportedConstruct { what, pos, .. } = err;
        assert_eq!(what, "Expr::Ternary");
        assert!(pos.line > 0);
    }

    #[test]
    fn 降级成员与下标及方法调用为结构化节点() {
        let source = "\
定义 函数 成员面(数组 名单, 字典 映射) -> 整数
    变量 长 = 名单 的 长度
    名单.追加(5)
    变量 项 = 名单[0]
    变量 链 = 映射 的 配置 的 端口
    返回 项
结束
";
        let hir = lower_src(source);
        let func = &hir.functions[0];
        // body[0]: Let(Member)；成员访问 object 为标识符。
        match &func.body[0] {
            HirStmt::Let { value, .. } => match value {
                HirExpr::Member { object, name, .. } => {
                    assert_eq!(name, "长度");
                    assert!(matches!(object.as_ref(), HirExpr::Ident { .. }));
                }
                other => panic!("应为 Member，实际 {other:?}"),
            },
            other => panic!("应为 Let，实际 {other:?}"),
        }
        // body[1]: 表达式语句 MethodCall（名单.追加(5)）。
        match &func.body[1] {
            HirStmt::Expr(HirExpr::MethodCall {
                receiver,
                name,
                args,
                ..
            }) => {
                assert_eq!(name, "追加");
                assert_eq!(args.len(), 1);
                assert!(matches!(receiver.as_ref(), HirExpr::Ident { .. }));
            }
            other => panic!("应为 MethodCall 表达式语句，实际 {other:?}"),
        }
        // body[2]: Let(Index)。
        match &func.body[2] {
            HirStmt::Let { value, .. } => assert!(matches!(value, HirExpr::Index { .. })),
            other => panic!("应为 Let(Index)，实际 {other:?}"),
        }
        // body[3]: 链式成员 → Member(Member(Ident))。
        match &func.body[3] {
            HirStmt::Let { value, .. } => match value {
                HirExpr::Member { object, name, .. } => {
                    assert_eq!(name, "端口");
                    assert!(matches!(object.as_ref(), HirExpr::Member { .. }));
                }
                other => panic!("应为嵌套 Member，实际 {other:?}"),
            },
            other => panic!("应为 Let，实际 {other:?}"),
        }
        // 节点不内嵌 opcode/常量池痕迹。
        let dbg = format!("{hir:?}");
        assert!(!dbg.contains("GetMember"));
        assert!(!dbg.contains("ConstValue"));
    }

    #[test]
    fn 降级两类赋值与无括号零参调用() {
        let source = "\
定义 函数 赋值面(数组 名单, 字典 映射) -> 整数
    名单[1] = 9
    映射 的 名 = \"凡\"
    名单.长度
    变量 零参 = 0
    返回 零参
结束
";
        let hir = lower_src(source);
        let func = &hir.functions[0];
        assert!(matches!(&func.body[0], HirStmt::IndexAssign { .. }));
        assert!(matches!(&func.body[1], HirStmt::FieldAssign { .. }));
        // 独立表达式语句里的无括号成员：parser 产 MaybeCall(auto)。
        match &func.body[2] {
            HirStmt::Expr(HirExpr::MaybeCall { callee, .. }) => {
                assert!(matches!(callee.as_ref(), HirExpr::Member { .. }));
            }
            other => panic!("应为 Expr(MaybeCall)，实际 {other:?}"),
        }
    }

    #[test]
    fn 间接调用保留callee实参位置与展开形态() {
        let source = "\
定义 函数 调用面(字典 表, 数组 更多) -> 整数
    变量 甲 = 表[\"cb\"](1, 2 加 3)
    变量 乙 = 取回调()(4, ...更多)
    返回 甲
结束
";
        let hir = lower_src(source);
        let func = &hir.functions[0];

        let HirStmt::Let { value, .. } = &func.body[0] else {
            panic!("首条应为 Let，实际 {:?}", func.body[0]);
        };
        let HirExpr::IndirectCall { callee, args, pos } = value else {
            panic!("Index callee 应生成 IndirectCall，实际 {value:?}");
        };
        let HirExpr::Index { target, index, .. } = callee.as_ref() else {
            panic!("callee 应保留 Index，实际 {callee:?}");
        };
        assert!(matches!(target.as_ref(), HirExpr::Ident { name, .. } if name == "表"));
        assert!(matches!(index.as_ref(), HirExpr::Str(value, _) if value == "cb"));
        assert_eq!(args.len(), 2);
        assert!(matches!(args[0], HirExpr::Int(1, _)));
        assert!(matches!(args[1], HirExpr::Binary { .. }));
        assert_eq!(*pos, Position::new(2, 19));
        assert!(!format!("{hir:?}").contains("GetIndex"));

        let HirStmt::Let { value, .. } = &func.body[1] else {
            panic!("第二条应为 Let，实际 {:?}", func.body[1]);
        };
        let HirExpr::IndirectCall { callee, args, .. } = value else {
            panic!("嵌套 Call callee 应生成 IndirectCall，实际 {value:?}");
        };
        assert!(matches!(
            callee.as_ref(),
            HirExpr::Call { name, args, .. } if name == "取回调" && args.is_empty()
        ));
        assert_eq!(args.len(), 2);
        let HirExpr::Spread { value, .. } = &args[1] else {
            panic!("第二个实参应保留 Spread，实际 {:?}", args[1]);
        };
        assert!(matches!(value.as_ref(), HirExpr::Ident { name, .. } if name == "更多"));
    }

    #[test]
    fn 间接调用不得丢弃手工ast的mixfix元数据() {
        let source = "工作(1)\n";
        let (mut program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let Some(fan_ast::stmt::Stmt::Expr(stmt)) = program.statements.first_mut() else {
            panic!("首条应为表达式语句");
        };
        let fan_ast::expr::Expr::Call(call) = &mut stmt.expr else {
            panic!("首条应为 Call");
        };
        *call.callee = fan_ast::expr::Expr::Integer(fan_ast::expr::IntegerLit {
            pos: call.pos,
            value: 1,
        });
        call.mixfix = Some(fan_ast::expr::MixfixCallInfo {
            root: "工作".to_string(),
            segments: vec!["工作".to_string()],
            connectors: vec![String::new()],
            group_sizes: vec![1],
        });

        let err = lower_program(&program).expect_err("非 Ident/Member callee 的 mixfix 应被拒绝");
        assert!(format!("{err}").contains("CallExpr.mixfix"), "实际：{err}");
    }

    #[test]
    fn 降级数组字典元组切片为结构化节点() {
        let source = "\
定义 函数 复合面(数组 旧表, 整数 甲) -> 整数
    变量 空表 = []
    变量 数表 = [1, 2, 3]
    变量 展表 = [0, ...旧表, 4]
    变量 映表 = {\"名\": \"凡\", \"值\": 甲}
    变量 展映 = {...映表, \"x\": 1}
    变量 双甲, 双乙 = 1, 2
    变量 片段 = 旧表[1:3]
    变量 半片 = 旧表[:2]
    返回 甲
结束
";
        let hir = lower_src(source);
        let func = &hir.functions[0];
        // body[0] 空数组：elements 为空。
        match &func.body[0] {
            HirStmt::Let { value, .. } => match value {
                HirExpr::Array { elements, .. } => assert!(elements.is_empty()),
                other => panic!("应为空 Array，实际 {other:?}"),
            },
            other => panic!("应为 Let，实际 {other:?}"),
        }
        // body[2] 含展开数组：中间元素为 HirExpr::Spread。
        match &func.body[2] {
            HirStmt::Let { value, .. } => match value {
                HirExpr::Array { elements, .. } => {
                    assert_eq!(elements.len(), 3);
                    assert!(matches!(elements[1], HirExpr::Spread { .. }));
                }
                other => panic!("应为含展开 Array，实际 {other:?}"),
            },
            other => panic!("应为 Let，实际 {other:?}"),
        }
        // body[3] 普通字典：两对都有 key、spread=false。
        match &func.body[3] {
            HirStmt::Let { value, .. } => match value {
                HirExpr::Dict { pairs, .. } => {
                    assert_eq!(pairs.len(), 2);
                    assert!(pairs.iter().all(|p| p.key.is_some() && !p.spread));
                }
                other => panic!("应为 Dict，实际 {other:?}"),
            },
            other => panic!("应为 Let，实际 {other:?}"),
        }
        // body[4] 含展开字典：首对 spread=true、key=None。
        match &func.body[4] {
            HirStmt::Let { value, .. } => match value {
                HirExpr::Dict { pairs, .. } => {
                    assert!(pairs[0].spread && pairs[0].key.is_none());
                    assert!(!pairs[1].spread && pairs[1].key.is_some());
                }
                other => panic!("应为含展开 Dict，实际 {other:?}"),
            },
            other => panic!("应为 Let，实际 {other:?}"),
        }
        // body[5] 多目标声明，右侧逗号序列包装为 Tuple 两元素。
        match &func.body[5] {
            HirStmt::MultiDecl { value, .. } => match value {
                HirExpr::Tuple { elements, .. } => assert_eq!(elements.len(), 2),
                other => panic!("应为 Tuple 右侧，实际 {other:?}"),
            },
            other => panic!("应为 MultiDecl，实际 {other:?}"),
        }
        // body[6] 切片两边界都有；body[7] 切片下界缺省为 None。
        match &func.body[6] {
            HirStmt::Let { value, .. } => match value {
                HirExpr::Slice { low, high, .. } => {
                    assert!(low.is_some() && high.is_some());
                }
                other => panic!("应为 Slice，实际 {other:?}"),
            },
            other => panic!("应为 Let，实际 {other:?}"),
        }
        match &func.body[7] {
            HirStmt::Let { value, .. } => match value {
                HirExpr::Slice { low, high, .. } => {
                    assert!(low.is_none() && high.is_some());
                }
                other => panic!("应为缺下界 Slice，实际 {other:?}"),
            },
            other => panic!("应为 Let，实际 {other:?}"),
        }
        // 节点不内嵌 opcode/标记栈/常量池痕迹。
        let dbg = format!("{hir:?}");
        assert!(!dbg.contains("BuildArray"));
        assert!(!dbg.contains("PushMark"));
        assert!(!dbg.contains("ConstValue"));
    }

    #[test]
    fn 降级多目标声明与赋值() {
        let source = "\
定义 函数 多目标(整数 甲) -> 整数
    变量 多甲, 多乙 = 1, 2
    变量 无甲, 无乙
    多甲, 多乙 = 3, 4
    返回 甲
结束
";
        let hir = lower_src(source);
        let func = &hir.functions[0];
        // body[0] MultiDecl，右侧为逗号序列包装的 Tuple 两元素。
        match &func.body[0] {
            HirStmt::MultiDecl { names, value, .. } => {
                assert_eq!(names, &["多甲".to_string(), "多乙".to_string()]);
                assert!(matches!(value, HirExpr::Tuple { .. }));
            }
            other => panic!("应为 MultiDecl，实际 {other:?}"),
        }
        // body[1] 无初值 MultiDecl：右侧为空 Tuple。
        match &func.body[1] {
            HirStmt::MultiDecl { names, value, .. } => {
                assert_eq!(names.len(), 2);
                assert!(
                    matches!(value, HirExpr::Tuple { ref elements, .. } if elements.is_empty())
                );
            }
            other => panic!("应为无初值 MultiDecl，实际 {other:?}"),
        }
        // body[2] MultiAssign。
        assert!(matches!(&func.body[2], HirStmt::MultiAssign { .. }));
    }

    #[test]
    fn 类型判断与转换保留值表达式和类型名() {
        let source = "\
定义 函数 类型面(任意 输入)
    变量 结果 = 输入 是 整数
    变量 值、成功 = 输入 转为 状态
    变量 复杂 = 取得输入() 转为 说话者
    变量 未知 = 输入 是 未来类型
    返回 结果
结束
";
        let hir = lower_src(source);
        let body = &hir.functions[0].body;

        let HirStmt::Let { value, .. } = &body[0] else {
            panic!("第一条应为 Let");
        };
        let HirExpr::TypeTest {
            object,
            type_name,
            pos,
        } = value
        else {
            panic!("第一条应为 TypeTest，实际 {value:?}");
        };
        assert_eq!(type_name, "整数");
        assert!(matches!(object.as_ref(), HirExpr::Ident { name, .. } if name == "输入"));
        assert_eq!(value.pos(), *pos);
        assert_eq!(pos.line, 2);

        let HirStmt::MultiDecl { names, value, .. } = &body[1] else {
            panic!("第二条应为 MultiDecl");
        };
        assert_eq!(names, &["值".to_string(), "成功".to_string()]);
        let HirExpr::TypeCast {
            object, type_name, ..
        } = value
        else {
            panic!("右侧应为 TypeCast，实际 {value:?}");
        };
        assert_eq!(type_name, "状态");
        assert!(matches!(object.as_ref(), HirExpr::Ident { name, .. } if name == "输入"));

        let HirStmt::Let { value, .. } = &body[2] else {
            panic!("第三条应为 Let");
        };
        let HirExpr::TypeCast {
            object, type_name, ..
        } = value
        else {
            panic!("第三条应为 TypeCast");
        };
        assert_eq!(type_name, "说话者");
        assert!(matches!(object.as_ref(), HirExpr::Call { name, .. } if name == "取得输入"));

        let HirStmt::Let { value, .. } = &body[3] else {
            panic!("第四条应为 Let");
        };
        assert!(matches!(
            value,
            HirExpr::TypeTest { type_name, .. } if type_name == "未来类型"
        ));
    }

    #[test]
    fn 降级判断为结构化switch节点() {
        let source = "\
定义 函数 分类(整数 甲) -> 整数
    变量 结果 = 0
    判断 甲
        为 1
            结果 = 10
        为 2、3
            结果 = 20
        当 甲 大于 10
            结果 = 30
        其他
            结果 = 99
    结束
    返回 结果
结束
";
        let hir = lower_src(source);
        let func = &hir.functions[0];
        // 第二条（Let 之后）即 Switch。
        let switch = match &func.body[1] {
            HirStmt::Switch {
                subject, branches, ..
            } => {
                assert!(matches!(subject, Some(HirExpr::Ident { name, .. }) if name == "甲"));
                assert_eq!(branches.len(), 4);
                (subject, branches)
            }
            other => panic!("应为 Switch，实际 {other:?}"),
        };
        let branches = switch.1;
        // 单候选值匹配。
        assert!(matches!(&branches[0].kind, HirSwitchKind::Match(v) if v.len() == 1));
        // 多候选值匹配（短路或链）。
        assert!(matches!(&branches[1].kind, HirSwitchKind::Match(v) if v.len() == 2));
        // 守卫分支。
        assert!(matches!(
            &branches[2].kind,
            HirSwitchKind::Guard(HirExpr::Binary { .. })
        ));
        // 默认分支无候选/条件。
        assert!(matches!(&branches[3].kind, HirSwitchKind::Default));
        // 分支块体被承载。
        assert_eq!(branches[0].body.len(), 1);
    }

    #[test]
    fn 无subject纯守卫判断的subject为空() {
        let source = "\
定义 函数 评级(整数 分) -> 整数
    判断
        当 分 大于等于 60
            返回 1
        其他
            返回 0
    结束
结束
";
        let hir = lower_src(source);
        let func = &hir.functions[0];
        match &func.body[0] {
            HirStmt::Switch {
                subject, branches, ..
            } => {
                assert!(subject.is_none(), "纯守卫判断 subject 应为 None");
                assert_eq!(branches.len(), 2);
                assert!(matches!(&branches[0].kind, HirSwitchKind::Guard(_)));
                assert!(matches!(&branches[1].kind, HirSwitchKind::Default));
            }
            other => panic!("应为 Switch，实际 {other:?}"),
        }
    }

    #[test]
    fn 降级局部声明赋值与标识符引用() {
        // 显式 `变量` 为 Let；`乙 = 甲` 是隐式声明（parser 产出 VarDecl），
        // 这里用对已声明变量的再赋值场景由独立测试覆盖，本测试聚焦 Let 与 Ident。
        let source = "\
定义 函数 计算(整数 甲)
    变量 乙 = 1
    变量 丙 = 甲
    返回 乙
结束
";
        let hir = lower_src(source);
        let func = &hir.functions[0];
        assert_eq!(func.body.len(), 3);

        match &func.body[0] {
            HirStmt::Let { name, value, .. } => {
                assert_eq!(name, "乙");
                assert_eq!(value, &HirExpr::Int(1, Position::new(2, 12)));
            }
            other => panic!("首条应为 Let，实际 {other:?}"),
        }
        match &func.body[1] {
            HirStmt::Let { name, value, .. } => {
                assert_eq!(name, "丙");
                assert!(matches!(value, HirExpr::Ident { name, .. } if name == "甲"));
            }
            other => panic!("第二条应为 Let，实际 {other:?}"),
        }
        // HIR 不预判绑定层级：标识符只存名字，无槽位信息。
        match &func.body[2] {
            HirStmt::Return(values, _) => {
                assert!(matches!(&values[0], HirExpr::Ident { name, .. } if name == "乙"));
            }
            other => panic!("第三条应为 Return，实际 {other:?}"),
        }
    }

    #[test]
    fn 隐式赋值使用独立节点供后端解析绑定层级() {
        // 无关键字赋值在 parser 中仍是 VarDecl；HIR 用 ImplicitAssign 保留该形态，
        // 由后端按「已有 local → upvalue → 新槽」复刻 AST 直降语义。
        let source = "\
定义 函数 计算()
    变量 乙 = 1
    乙 = 2
    返回 乙
结束
";
        let hir = lower_src(source);
        let func = &hir.functions[0];
        assert!(matches!(&func.body[0], HirStmt::Let { .. }));
        assert!(matches!(
            &func.body[1],
            HirStmt::ImplicitAssign { name, .. } if name == "乙"
        ));
    }

    #[test]
    fn 模块入口收集顶层语句() {
        let source = "\
定义 函数 加倍(整数 数)
    返回 数
结束

变量 结果 = 加倍(2)
";
        let hir = lower_src(source);
        assert_eq!(hir.functions.len(), 1);
        assert_eq!(hir.entry.len(), 1);
        match &hir.entry[0] {
            HirStmt::Let { name, value, .. } => {
                assert_eq!(name, "结果");
                assert!(matches!(value, HirExpr::Call { name: callee, .. } if callee == "加倍"));
            }
            other => panic!("入口应为 Let，实际 {other:?}"),
        }
    }

    #[test]
    fn 无初值声明保留名字位置且不混淆显式空值与多目标() {
        let source = "\
定义 函数 声明()
    变量 a
    变量 整数 b
    变量 整数 或 字符串 u
    变量 显式空 = 空
    变量 m, n
    a = 1
    如果 真 那么
        变量 块内
    结束
结束
";
        let hir = lower_src(source);
        let body = &hir.functions[0].body;
        let assert_no_init = |stmt: &HirStmt, name: &str, line: usize| {
            let HirStmt::NoInitDecl { name: actual, pos } = stmt else {
                panic!("应为 NoInitDecl({name})，实际 {stmt:?}");
            };
            assert_eq!(actual, name);
            assert_eq!(pos.line, line);
        };
        assert_no_init(&body[0], "a", 2);
        assert_no_init(&body[1], "b", 3);
        assert_no_init(&body[2], "u", 4);

        let HirStmt::Let { name, value, .. } = &body[3] else {
            panic!("显式空值应为 Let");
        };
        assert_eq!(name, "显式空");
        assert!(matches!(value, HirExpr::Nil(_)));

        let HirStmt::MultiDecl { names, value, .. } = &body[4] else {
            panic!("多目标无初值应保持 MultiDecl");
        };
        assert_eq!(names, &vec!["m".to_string(), "n".to_string()]);
        assert!(matches!(
            value,
            HirExpr::Tuple { elements, .. } if elements.is_empty()
        ));
        assert!(
            matches!(&body[5], HirStmt::ImplicitAssign { name, value, .. } if name == "a" && matches!(value, HirExpr::Int(1, _)))
        );

        let HirStmt::If { branches, .. } = &body[6] else {
            panic!("末条应为 If");
        };
        assert_no_init(&branches[0].body[0], "块内", 9);
    }

    #[test]
    fn 顶层公开无初值声明进入入口顺序与导出() {
        let source = "\
变量 首 = 1
定义 公开 变量 顶层空
定义 函数 占位()
    返回 空
结束
变量 尾
";
        let hir = lower_src(source);
        assert_eq!(hir.entry.len(), 3);
        assert!(matches!(&hir.entry[0], HirStmt::Let { name, .. } if name == "首"));
        assert!(matches!(&hir.entry[1], HirStmt::NoInitDecl { name, .. } if name == "顶层空"));
        assert!(matches!(&hir.entry[2], HirStmt::NoInitDecl { name, .. } if name == "尾"));
        assert_eq!(hir.exports, vec!["顶层空".to_string()]);
        assert!(matches!(&hir.top_order[0], HirTopItem::Entry(0)));
        assert!(matches!(&hir.top_order[1], HirTopItem::Entry(1)));
        assert!(matches!(
            &hir.top_order[2],
            HirTopItem::Function { name, .. } if name == "占位"
        ));
        assert!(matches!(&hir.top_order[3], HirTopItem::Entry(2)));
    }

    #[test]
    fn through保留模块名位置与嵌套表达式() {
        let source = "\
变量 普通 = 通过 工具 加倍(3)
变量 值 = 通过 工具 答案
变量 嵌套 = 通过 甲 加倍(通过 乙 答案)
";
        let hir = lower_src(source);
        let through_of = |index: usize| match &hir.entry[index] {
            HirStmt::Let { value, .. } => value,
            other => panic!("入口 {index} 应为 Let，实际 {other:?}"),
        };

        let HirExpr::Through {
            module_name,
            expr,
            pos,
        } = through_of(0)
        else {
            panic!("普通调用应为 Through");
        };
        assert_eq!(module_name, "工具");
        assert_eq!(pos.line, 1);
        assert!(matches!(
            expr.as_ref(),
            HirExpr::Call { name, args, .. }
                if name == "加倍" && matches!(args.as_slice(), [HirExpr::Int(3, _)])
        ));

        let HirExpr::Through {
            module_name, expr, ..
        } = through_of(1)
        else {
            panic!("模块值应为 Through");
        };
        assert_eq!(module_name, "工具");
        assert!(matches!(
            expr.as_ref(),
            HirExpr::Ident { name, .. } if name == "答案"
        ));

        let HirExpr::Through {
            module_name, expr, ..
        } = through_of(2)
        else {
            panic!("外层应为 Through");
        };
        assert_eq!(module_name, "甲");
        let HirExpr::Call { args, .. } = expr.as_ref() else {
            panic!("外层内部应为 Call");
        };
        let HirExpr::Through {
            module_name, expr, ..
        } = &args[0]
        else {
            panic!("实参应为内层 Through");
        };
        assert_eq!(module_name, "乙");
        assert!(matches!(
            expr.as_ref(),
            HirExpr::Ident { name, .. } if name == "答案"
        ));
    }

    #[test]
    fn through内部未支持构造仍明确报错() {
        let source = "变量 坏 = 通过 工具 加倍(甲 ? 1 : 2)\n";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let err = lower_program(&program).expect_err("Through 内的未支持实参不应被跳过");
        assert!(format!("{err}").contains("Expr::Ternary"), "实际：{err}");
    }

    #[test]
    fn 隐式接收者调用保留形态位置与全部实参() {
        let source = "\
变量 包 = {\"算\": 空, \"合计\": 空, \"答案\": 空, \"收集\": 空}
变量 更多 = [2, 3]
包 算 \"张三\"
包 合计(1 加 2, 3)
包 答案()
包 收集(1, ...更多)
包 的 内层 算(3)
包 算(包 的 值)
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let expected: Vec<_> = program
            .statements
            .iter()
            .filter_map(|stmt| match stmt {
                fan_ast::stmt::Stmt::Expr(s) => match &s.expr {
                    fan_ast::expr::Expr::ImplicitReceiverCall(c) => Some(c),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(expected.len(), 6, "测试源码应含 6 个隐式接收者调用");

        let hir = lower_program(&program).expect("隐式接收者调用应成功降级");
        let actual: Vec<_> = hir
            .entry
            .iter()
            .filter_map(|stmt| match stmt {
                HirStmt::Expr(HirExpr::ImplicitReceiverCall {
                    receiver,
                    name,
                    args,
                    spaced,
                    pos,
                }) => Some((receiver, name, args, spaced, pos)),
                _ => None,
            })
            .collect();
        assert_eq!(actual.len(), expected.len());

        let names: Vec<_> = actual.iter().map(|(_, name, ..)| name.as_str()).collect();
        assert_eq!(names, vec!["算", "合计", "答案", "收集", "算", "算"]);
        let arg_counts: Vec<_> = actual.iter().map(|(_, _, args, ..)| args.len()).collect();
        assert_eq!(arg_counts, vec![1, 2, 0, 2, 1, 1]);
        for (actual_call, expected) in actual.iter().zip(&expected) {
            assert_eq!(*actual_call.3, expected.spaced);
            assert_eq!(*actual_call.4, expected.pos);
        }

        let (receiver, _, args, _, _) = &actual[0];
        assert!(matches!(receiver.as_ref(), HirExpr::Ident { name, .. } if name == "包"));
        assert!(matches!(&args[0], HirExpr::Str(value, _) if value == "张三"));

        let (_, _, args, _, _) = &actual[1];
        assert!(matches!(&args[0], HirExpr::Binary { .. }));
        assert!(matches!(&args[1], HirExpr::Int(3, _)));

        let (_, _, args, _, _) = &actual[3];
        assert!(matches!(&args[0], HirExpr::Int(1, _)));
        let HirExpr::Spread { value, .. } = &args[1] else {
            panic!("第二个实参应为 Spread");
        };
        assert!(matches!(value.as_ref(), HirExpr::Ident { name, .. } if name == "更多"));

        let (receiver, _, _, _, _) = &actual[4];
        assert!(matches!(receiver.as_ref(), HirExpr::Member { name, .. } if name == "内层"));
        let (_, _, args, _, _) = &actual[5];
        let HirExpr::MaybeCall { callee, .. } = &args[0] else {
            panic!(
                "括号末尾的成员实参按 parser 规则应为 MaybeCall，实际 {:?}",
                args[0]
            );
        };
        assert!(matches!(callee.as_ref(), HirExpr::Member { name, .. } if name == "值"));

        let debug = format!("{hir:?}");
        assert!(!debug.contains("GetMember"));
        assert!(!debug.contains("CallMarked"));
        assert!(!debug.contains("ConstValue"));
    }

    #[test]
    fn 隐式接收者的未支持子表达式仍明确报错() {
        for source in ["包 算(甲 ? 1 : 2)\n", "(甲 ? 1 : 2) 算(2)\n"] {
            let (program, errors) = parse_program(source);
            assert!(errors.is_empty(), "测试源码应无解析错误：{errors:?}");
            let err = lower_program(&program).expect_err("未支持的三元表达式不应被递归跳过");
            assert!(
                matches!(err, LowerError::UnsupportedConstruct { .. }),
                "实际：{err:?}"
            );
            assert!(format!("{err}").contains("Expr::Ternary"), "实际：{err}");
        }
    }

    #[test]
    fn 原生绑定结构化承载且保留兜底体() {
        // core 裸名与 ext 模块.函数两组契约；native 函数的兜底体不丢。
        let source = "\
定义 公开 原生(\"print\") 函数 打印(任意... 值)
    返回 空
结束

定义 原生(\"json.jsonEncode\") 函数 编码(任意 值) -> 字符串
    返回 \"\"
结束
";
        let hir = lower_src(source);
        assert_eq!(hir.functions.len(), 2);

        let core = &hir.functions[0];
        let native = core.native.as_ref().expect("core native 应被承载");
        assert_eq!(native.spec, "print");
        assert_eq!(native.module, None);
        assert_eq!(native.name, "print");
        assert_eq!(core.visibility, HirVisibility::Public);
        assert!(!core.body.is_empty(), "兜底函数体应保留");

        let ext = &hir.functions[1];
        let native = ext.native.as_ref().expect("ext native 应被承载");
        assert_eq!(native.spec, "json.jsonEncode");
        assert_eq!(native.module.as_deref(), Some("json"));
        assert_eq!(native.name, "jsonEncode");
        // 未写可见性关键字 → 默认文件级，不进 exports。
        assert_eq!(ext.visibility, HirVisibility::File);

        // 公开 native 同时进 native_exports 与 exports。
        assert_eq!(
            hir.native_exports,
            vec![("打印".to_string(), "print".to_string())]
        );
        assert_eq!(hir.exports, vec!["打印".to_string()]);
    }

    #[test]
    fn 公开函数与变量按首次出现去重导出() {
        let source = "\
定义 公开 函数 甲() -> 整数
    返回 1
结束
定义 公开 变量 乙 = 2
定义 函数 丙()
    返回 空
结束
";
        let hir = lower_src(source);
        assert_eq!(hir.exports, vec!["甲".to_string(), "乙".to_string()]);
        assert!(hir.native_exports.is_empty());
        // 普通公开函数不带 native 标记。
        assert!(hir.functions[0].native.is_none());
        assert_eq!(hir.functions[0].visibility, HirVisibility::Public);
        assert_eq!(hir.functions[1].visibility, HirVisibility::File);
    }

    #[test]
    fn 默认参数降级为后端中立表达式() {
        // 单默认 + 双默认参数；右值为 HIR 已支持的字面量。
        let source = "\
定义 函数 截取(数组 列表，整数 开始，整数 数量 = 5) -> 数组
    返回 列表
结束
定义 函数 运行(字符串 命令，任意 参数 = 空，任意 选项 = 空)
    返回 空
结束
";
        let hir = lower_src(source);
        let f1 = &hir.functions[0];
        assert_eq!(f1.params[0].default, None);
        assert!(f1.params[2].default.is_some());
        assert!(matches!(
            f1.params[2].default.as_ref().unwrap().as_ref(),
            HirExpr::Int(5, _)
        ));
        let f2 = &hir.functions[1];
        assert!(f2.params[1].default.is_some());
        assert!(f2.params[2].default.is_some());
        assert!(matches!(
            f2.params[1].default.as_ref().unwrap().as_ref(),
            HirExpr::Nil(_)
        ));
        // 后端中立：不含 ArgCount/跳转/槽位。
        let debug = format!("{hir:?}");
        assert!(!debug.contains("ArgCount"));
        assert!(!debug.contains("JumpIfFalse"));
        // 普通函数不带 mixfix。
        assert!(f1.mixfix.is_none());
    }

    #[test]
    fn hir节点不含原生指令与槽位序号() {
        let source = "\
定义 公开 原生(\"print\") 函数 打印(任意... 值)
    返回 空
结束
";
        let hir = lower_src(source);
        let debug = format!("{hir:?}");
        assert!(!debug.contains("CallNative"));
        assert!(!debug.contains("CALL_NATIVE"));
        assert!(!debug.contains("StoreLocal"));
    }

    #[test]
    fn 顶层导入降级为结构化节点并收集路径() {
        // 显式 作为 别名 + 省略 作为 的默认别名（取路径末段）。
        let source = "\
导入 \"基础/系统\" 作为 系统
导入 \"集合/数组\"
";
        let hir = lower_src(source);
        assert_eq!(
            hir.imports,
            vec!["基础/系统".to_string(), "集合/数组".to_string()]
        );
        match &hir.entry[0] {
            HirStmt::Import { path, name, .. } => {
                assert_eq!(path, "基础/系统");
                assert_eq!(name, "系统");
            }
            other => panic!("应为 Import，实际 {other:?}"),
        }
        match &hir.entry[1] {
            HirStmt::Import { path, name, .. } => {
                assert_eq!(path, "集合/数组");
                assert_eq!(name, "数组"); // 默认别名取路径末段
            }
            other => panic!("应为 Import，实际 {other:?}"),
        }
        // 后端中立：不含指令/常量池/槽位。
        let debug = format!("{hir:?}");
        assert!(!debug.contains("ImportNames"));
        assert!(!debug.contains("StoreLocal"));
    }

    #[test]
    fn 同路径重复导入语句保留但元数据去重() {
        let source = "\
导入 \"基础/系统\" 作为 甲
导入 \"基础/系统\" 作为 乙
";
        let hir = lower_src(source);
        // entry 保留两条语句（顺序与绑定完整）。
        assert_eq!(hir.entry.len(), 2);
        // imports 元数据只记一次。
        assert_eq!(hir.imports, vec!["基础/系统".to_string()]);
    }

    #[test]
    fn 函数体内导入仍显式报错() {
        let source = "\
定义 函数 入口()
    导入 \"基础/系统\" 作为 系统
    返回 空
结束
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let err = lower_program(&program).expect_err("函数体内导入应被拒绝");
        assert!(matches!(err, LowerError::UnsupportedConstruct { .. }));
    }

    #[test]
    fn 顶层顺序视图保留函数与导入的交错顺序() {
        // top_order 按源码顺序登记函数（Function(名)）与入口语句（Entry 索引）。
        let source = "\
导入 \"基础/系统\" 作为 系统
定义 函数 甲(整数 数) -> 整数
    返回 数
结束
变量 乙 = 2
";
        let hir = lower_src(source);
        use HirTopItem::*;
        assert_eq!(
            hir.top_order,
            vec![
                Entry(0), // 导入
                Function {
                    name: "甲".to_string(),
                    func_index: 0
                },
                Entry(1), // 顶层变量
            ]
        );
        // Entry 索引与 entry 语句对应。
        assert!(matches!(hir.entry[0], HirStmt::Import { .. }));
        assert!(matches!(hir.entry[1], HirStmt::Let { .. }));
    }

    #[test]
    fn 顶层控制流与多目标赋值统一进入入口顺序() {
        let source = "\
变量 计数 = 0
变量 甲, 乙 = 1, 2
变量 映射 = {\"名\": \"凡\"}
变量 名单 = [1]
如果 真 那么
    计数 = 1
否则
    计数 = 2
结束
遍历 [1, 2] 中的 项
    如果 项 等于 1 那么
        继续
    结束
    计数 = 计数 加 项
结束
当 计数 小于 0 循环
    跳出
结束
甲, 乙 = 3, 4
映射.名 = \"改\"
名单[0] = 2
定义 函数 后置()
    返回 甲
结束
";
        let hir = lower_src(source);
        assert_eq!(hir.entry.len(), 10);
        let expected = [
            "Let",
            "MultiDecl",
            "Let",
            "Let",
            "If",
            "ForEach",
            "While",
            "MultiAssign",
            "FieldAssign",
            "IndexAssign",
        ];
        for (index, expected) in expected.iter().enumerate() {
            let actual = match &hir.entry[index] {
                HirStmt::Let { .. } => "Let",
                HirStmt::MultiDecl { .. } => "MultiDecl",
                HirStmt::If { .. } => "If",
                HirStmt::ForEach { .. } => "ForEach",
                HirStmt::While { .. } => "While",
                HirStmt::MultiAssign { .. } => "MultiAssign",
                HirStmt::FieldAssign { .. } => "FieldAssign",
                HirStmt::IndexAssign { .. } => "IndexAssign",
                other => panic!("未预期的入口语句 {index}：{other:?}"),
            };
            assert_eq!(actual, *expected, "entry[{index}] 类型不符");
        }

        let expected_order: Vec<_> = (0..10).map(HirTopItem::Entry).collect();
        assert_eq!(
            hir.top_order,
            [
                expected_order,
                vec![HirTopItem::Function {
                    name: "后置".to_string(),
                    func_index: 0,
                }],
            ]
            .concat()
        );
    }

    #[test]
    fn 顶层循环外跳转保留结构并交给后端校验() {
        for source in ["跳出\n", "继续\n"] {
            let hir = lower_src(source);
            assert_eq!(hir.entry.len(), 1);
            assert_eq!(hir.top_order, vec![HirTopItem::Entry(0)]);
            match (&hir.entry[0], source.trim()) {
                (HirStmt::Break(_), "跳出") | (HirStmt::Continue(_), "继续") => {}
                (other, expected) => panic!("{expected} 应保留对应节点，实际 {other:?}"),
            }
        }
    }

    #[test]
    fn 复合赋值保留四种运算符与表达式树() {
        let source = "\
定义 函数 计算(整数 甲, 整数 乙)
    甲 += 乙 乘 2
    甲 -= 1
    甲 *= 2
    甲 /= 2
    返回 甲
结束
";
        let hir = lower_src(source);
        let body = &hir.functions[0].body;
        let expected_ops = ["加", "减", "乘", "除"];
        for (index, expected_op) in expected_ops.iter().enumerate() {
            match &body[index] {
                HirStmt::CompoundAssign {
                    target,
                    op,
                    value,
                    pos,
                } => {
                    assert_eq!(op, expected_op);
                    assert_eq!(pos.line, index + 2);
                    assert!(matches!(
                        &**target,
                        HirExpr::Ident { name, .. } if name == "甲"
                    ));
                    if index == 0 {
                        assert!(matches!(
                            value,
                            HirExpr::Binary { op, .. } if op == "乘"
                        ));
                    } else {
                        assert!(matches!(value, HirExpr::Int(..)));
                    }
                    let debug = format!("{target:?}{op:?}{value:?}");
                    assert!(!debug.contains("LoadLocal"));
                    assert!(!debug.contains("StoreLocal"));
                    assert!(!debug.contains("BinOp"));
                }
                other => panic!("第 {index} 条应为 CompoundAssign，实际 {other:?}"),
            }
        }
    }

    #[test]
    fn 自增自减保留前后缀并可嵌套于声明() {
        let source = "\
定义 函数 计算(整数 计数)
    变量 旧 = 计数++
    变量 新 = ++计数
    计数--
    --计数
    返回 旧 加 新
结束
";
        let hir = lower_src(source);
        let body = &hir.functions[0].body;

        fn update_in_let(stmt: &HirStmt) -> &HirExpr {
            match stmt {
                HirStmt::Let { value, .. } => value,
                other => panic!("应为 Let，实际 {other:?}"),
            }
        }
        let cases = [
            (update_in_let(&body[0]), "加", false, 2),
            (update_in_let(&body[1]), "加", true, 3),
        ];
        for (expr, expected_op, expected_prefix, expected_line) in cases {
            match expr {
                HirExpr::Update {
                    target,
                    op,
                    prefix,
                    pos,
                } => {
                    assert_eq!(op, expected_op);
                    assert_eq!(*prefix, expected_prefix);
                    assert_eq!(pos.line, expected_line);
                    assert_eq!(expr.pos(), *pos);
                    assert!(matches!(
                        &**target,
                        HirExpr::Ident { name, .. } if name == "计数"
                    ));
                    let debug = format!("{expr:?}");
                    assert!(!debug.contains("Dup"));
                    assert!(!debug.contains("StoreLocal"));
                }
                other => panic!("应为 Update，实际 {other:?}"),
            }
        }

        for (index, expected_op, expected_prefix) in [(2usize, "减", false), (3, "减", true)] {
            match &body[index] {
                HirStmt::Expr(HirExpr::Update { op, prefix, .. }) => {
                    assert_eq!(op, expected_op);
                    assert_eq!(*prefix, expected_prefix);
                }
                other => panic!("第 {index} 条应为 Update 表达式语句，实际 {other:?}"),
            }
        }
    }

    #[test]
    fn 字段下标读改写保留完整目标树() {
        let source = "\
定义 函数 改(任意 甲, 任意 乙)
    甲.计数 += 1
    乙[0] += 2
    甲.计数++
    ++乙[0]
    外层.项[甲].值--
    矩阵[乙][0] += 3
结束
";
        let hir = lower_src(source);
        let body = &hir.functions[0].body;
        assert!(matches!(
            &body[0],
            HirStmt::CompoundAssign { target, .. }
                if matches!(&**target, HirExpr::Member { object, name, .. }
                    if matches!(&**object, HirExpr::Ident { name, .. } if name == "甲") && name == "计数")
        ));
        assert!(matches!(
            &body[1],
            HirStmt::CompoundAssign { target, .. }
                if matches!(&**target, HirExpr::Index { target, index, .. }
                    if matches!(&**target, HirExpr::Ident { name, .. } if name == "乙")
                        && matches!(&**index, HirExpr::Int(0, _))
                )
        ));
        assert!(matches!(
            &body[2],
            HirStmt::Expr(HirExpr::Update { target, prefix: false, .. })
                if matches!(&**target, HirExpr::Member { .. })
        ));
        assert!(matches!(
            &body[3],
            HirStmt::Expr(HirExpr::Update { target, prefix: true, .. })
                if matches!(&**target, HirExpr::Index { .. })
        ));
        assert!(matches!(
            &body[4],
            HirStmt::Expr(HirExpr::Update { target, prefix: false, .. })
                if matches!(&**target, HirExpr::Member { object, .. }
                    if matches!(&**object, HirExpr::Index { .. })
                )
        ));
        assert!(matches!(
            &body[5],
            HirStmt::CompoundAssign { target, .. }
                if matches!(&**target, HirExpr::Index { target, index, .. }
                    if matches!(&**target, HirExpr::Index { .. })
                        && matches!(&**index, HirExpr::Int(0, _))
                )
        ));
    }

    #[test]
    fn 非法读改写目标均显式报错() {
        use fan_ast::stmt::Stmt;

        // 普通非法复合赋值会在 parser 阶段被拒；这里移植手工 AST 目标，
        // 验证 HIR 对绕过 parser 的输入仍然 fail-fast。
        for target_source in ["取值()", "甲 加 乙"] {
            let (target_program, errors) = parse_program(target_source);
            assert!(errors.is_empty(), "目标 {target_source}：{errors:?}");
            let target = match &target_program.statements[0] {
                Stmt::Expr(stmt) => stmt.expr.clone(),
                other => panic!("目标应为表达式语句，实际 {other:?}"),
            };
            let (mut program, errors) = parse_program("甲 += 1");
            assert!(errors.is_empty(), "{errors:?}");
            let Stmt::CompoundAssign(assign) = &mut program.statements[0] else {
                panic!("应为 CompoundAssign");
            };
            assign.target = target;
            let err = lower_program(&program).expect_err("非法复合赋值目标应返回 HIR 错误");
            match err {
                LowerError::UnsupportedConstruct { what, reason, .. } => {
                    assert_eq!(what, "Stmt::CompoundAssign");
                    assert!(
                        reason.contains("仅支持标识符、字段或下标"),
                        "实际原因：{reason}"
                    );
                }
            }
        }

        for statement in ["取值()++", "++取值()"] {
            let source = format!("定义 函数 改()\n    {statement}\n结束\n");
            let (program, errors) = parse_program(&source);
            assert!(
                errors.is_empty(),
                "源码 {statement} 应无解析错误：{errors:?}"
            );
            let err = lower_program(&program).expect_err("非法 Update 目标应返回 HIR 错误");
            match err {
                LowerError::UnsupportedConstruct { what, reason, .. } => {
                    assert_eq!(what, "Expr::Update", "用例 {statement}");
                    assert!(
                        reason.contains("仅支持标识符、字段或下标"),
                        "实际原因：{reason}"
                    );
                }
            }
        }
    }

    #[test]
    fn 顶层复合赋值与自增进入入口和顺序视图() {
        let source = "\
变量 计数 = 0
计数 += 1
计数++
";
        let hir = lower_src(source);
        assert_eq!(hir.entry.len(), 3);
        assert_eq!(
            hir.top_order,
            vec![
                HirTopItem::Entry(0),
                HirTopItem::Entry(1),
                HirTopItem::Entry(2),
            ]
        );
        assert!(matches!(&hir.entry[0], HirStmt::Let { .. }));
        assert!(matches!(
            &hir.entry[1],
            HirStmt::CompoundAssign { op, .. } if op == "加"
        ));
        assert!(matches!(
            &hir.entry[2],
            HirStmt::Expr(HirExpr::Update { prefix: false, .. })
        ));
    }

    #[test]
    fn 普通模型保留字段顺序可见性与顶层顺序() {
        let source = "\
定义 函数 前置()
    返回 空
结束
定义 公开 模型 坐标
    公开 属性 整数 横向
    属性 字符串 名称
结束
模型 空模型
结束
变量 p = 坐标{}
";
        let hir = lower_src(source);
        assert_eq!(hir.classes.len(), 2);
        assert_eq!(hir.exports, vec!["坐标".to_string()]);

        let class = &hir.classes[0];
        assert_eq!(class.name, "坐标");
        assert_eq!(class.visibility, HirVisibility::Public);
        assert_eq!(class.pos.line, 4);
        assert_eq!(class.fields.len(), 2);
        assert_eq!(class.fields[0].name, "横向");
        assert_eq!(class.fields[0].type_name, "整数");
        assert_eq!(class.fields[0].visibility, HirVisibility::Public);
        assert_eq!(class.fields[0].pos.line, 5);
        assert_eq!(class.fields[1].name, "名称");
        assert_eq!(class.fields[1].type_name, "字符串");
        assert_eq!(class.fields[1].visibility, HirVisibility::File);
        assert!(class.embeds.is_empty());
        assert!(hir.classes[1].fields.is_empty());
        assert!(hir.classes[1].embeds.is_empty());

        assert_eq!(
            hir.top_order,
            vec![
                HirTopItem::Function {
                    name: "前置".to_string(),
                    func_index: 0,
                },
                HirTopItem::Class { class_index: 0 },
                HirTopItem::Class { class_index: 1 },
                HirTopItem::Entry(0),
            ]
        );
    }

    #[test]
    fn composite保留模型字段顺序与嵌套表达式() {
        let source = "\
模型 坐标
    属性 整数 横向
    属性 坐标 嵌套
    属性 字符串 名称
结束
定义 函数 构造()
    变量 p = 坐标{横向: 3, 嵌套: 坐标{横向: 4}, 名称: \"凡\"}
    返回 p
结束
";
        let hir = lower_src(source);
        let function = &hir.functions[0];
        let HirStmt::Let { value, .. } = &function.body[0] else {
            panic!("首条语句应为 Let");
        };
        let HirExpr::Composite { model, fields, pos } = value else {
            panic!("Let 值应为 Composite");
        };
        assert!(matches!(model.as_ref(), HirExpr::Ident { name, .. } if name == "坐标"));
        assert_eq!(fields.len(), 3);
        assert_eq!(fields[0].name, "横向");
        assert_eq!(fields[0].name_pos.line, 7);
        assert!(matches!(fields[0].value, Some(HirExpr::Int(3, _))));
        assert_eq!(fields[1].name, "嵌套");
        let Some(HirExpr::Composite {
            model: inner_model,
            fields: inner_fields,
            ..
        }) = &fields[1].value
        else {
            panic!("第二字段值应为嵌套 Composite");
        };
        assert!(matches!(inner_model.as_ref(), HirExpr::Ident { name, .. } if name == "坐标"));
        assert_eq!(inner_fields[0].name, "横向");
        assert!(matches!(inner_fields[0].value, Some(HirExpr::Int(4, _))));
        assert_eq!(fields[2].name, "名称");
        assert!(matches!(
            fields[2].value,
            Some(HirExpr::Str(ref value, _)) if value == "凡"
        ));
        assert_eq!(value.pos(), *pos);
        let debug = format!("{value:?}");
        assert!(!debug.contains("Const("));
        assert!(!debug.contains("NewInstance"));
    }

    #[test]
    fn composite保留成员模型的接收者与末端名字() {
        let source = "变量 p = 图形.坐标{横向: 3}\n";
        let hir = lower_src(source);
        let HirStmt::Let { value, .. } = &hir.entry[0] else {
            panic!("首条语句应为 Let");
        };
        let HirExpr::Composite { model, fields, .. } = value else {
            panic!("值应为 Composite");
        };
        let HirExpr::Member { object, name, .. } = model.as_ref() else {
            panic!("模型应为 Member");
        };
        assert!(matches!(object.as_ref(), HirExpr::Ident { name, .. } if name == "图形"));
        assert_eq!(name, "坐标");
        assert_eq!(fields[0].name, "横向");
        assert!(matches!(fields[0].value, Some(HirExpr::Int(3, _))));
    }

    #[test]
    fn 模型嵌入保留顺序重复目标且不提前解析() {
        let source = "\
公开 模型 整机
    嵌入 未来件
    嵌入 左件
    嵌入 未来件
    公开 属性 整数 型号
结束
变量 m = 整机{}
";
        let hir = lower_src(source);
        assert_eq!(hir.classes.len(), 1);
        let class = &hir.classes[0];
        assert_eq!(class.name, "整机");
        assert_eq!(class.embeds, vec!["未来件", "左件", "未来件"]);
        assert_eq!(class.fields.len(), 1);
        assert_eq!(class.fields[0].name, "型号");
        assert_eq!(class.visibility, HirVisibility::Public);
        assert_eq!(hir.exports, vec!["整机".to_string()]);
        assert_eq!(hir.entry.len(), 1, "嵌入声明不应产生额外 entry 语句");
        assert_eq!(
            hir.top_order,
            vec![HirTopItem::Class { class_index: 0 }, HirTopItem::Entry(0)]
        );
    }

    #[test]
    fn 模型标签完整保留且不影响模型元数据() {
        let source = "\
@任意标记(\"位置\", 说明 = 1)
公开 模型 带标签
    属性 值
结束
";
        let hir = lower_src(source);
        assert_eq!(hir.classes.len(), 1);
        let class = &hir.classes[0];
        assert_eq!(class.name, "带标签");
        assert_eq!(class.visibility, HirVisibility::Public);
        assert_eq!(class.fields.len(), 1);
        assert_eq!(class.tags.len(), 1);
        let tag = &class.tags[0];
        assert_eq!(tag.type_name, "任意标记");
        assert!(tag.pos.line > 0);
        assert_eq!(tag.positional.len(), 1);
        assert!(matches!(
            &tag.positional[0],
            HirExpr::Str(value, _) if value == "位置"
        ));
        assert_eq!(tag.named.len(), 1);
        assert_eq!(tag.named[0].name, "说明");
        assert!(matches!(&tag.named[0].value, HirExpr::Int(1, _)));
        assert_eq!(hir.exports, vec!["带标签".to_string()]);
    }

    #[test]
    fn 调用与下标composite模型显式报错() {
        use fan_ast::{Expr, Stmt};

        for use_call in [true, false] {
            let (mut program, errors) = parse_program("坐标{横向: 1}\n");
            assert!(errors.is_empty(), "{errors:?}");
            let Stmt::Expr(expr_stmt) = &mut program.statements[0] else {
                panic!("首条语句应为表达式");
            };
            let Expr::Composite(lit) = &mut expr_stmt.expr else {
                panic!("表达式应为 Composite");
            };
            let pos = lit.model.pos();
            *lit.model = if use_call {
                Expr::Call(fan_ast::CallExpr {
                    pos,
                    callee: Box::new(Expr::Ident(fan_ast::Ident {
                        name: "取模型".to_string(),
                        pos,
                    })),
                    args: Vec::new(),
                    mixfix: None,
                })
            } else {
                Expr::Index(fan_ast::IndexExpr {
                    pos,
                    target: Box::new(Expr::Ident(fan_ast::Ident {
                        name: "模型表".to_string(),
                        pos,
                    })),
                    index: Box::new(Expr::Integer(fan_ast::IntegerLit { value: 0, pos })),
                })
            };
            let err = lower_program(&program).expect_err("非法模型表达式必须报错");
            let LowerError::UnsupportedConstruct { what, reason, .. } = err;
            assert_eq!(what, "Expr::Composite.model");
            assert!(reason.contains("仅支持标识符或成员模型"));
        }
    }

    #[test]
    fn 块内模型声明显式报错() {
        let cases = [(
            "定义 函数 内部声明()\n    模型 内部\n    结束\n结束\n",
            "Stmt::Class",
            "模型",
        )];
        for (source, expected_what, expected_reason) in cases {
            let (program, errors) = parse_program(source);
            assert!(errors.is_empty(), "源码应无解析错误：{source}\n{errors:?}");
            let err = lower_program(&program).expect_err("切片外构造必须报错");
            match err {
                LowerError::UnsupportedConstruct {
                    what, reason, pos, ..
                } => {
                    assert_eq!(what, expected_what, "用例：{source}");
                    assert!(reason.contains(expected_reason), "实际原因：{reason}");
                    assert!(pos.line > 0, "错误应携带源码位置");
                }
            }
        }
    }

    #[test]
    fn native模型与字段契约完整降级() {
        let source = "\
定义 原生(\"codec.user\") 模型 用户
    原生(\"name\") 属性 字符串 姓名
    属性 整数 年龄
结束
";
        let hir = lower_src(source);
        assert_eq!(hir.classes.len(), 1);
        let class = &hir.classes[0];
        assert_eq!(class.name, "用户");
        let native = class.native.as_ref().expect("模型 native 应被保留");
        assert_eq!(native.spec, "codec.user");
        assert_eq!(native.module.as_deref(), Some("codec"));
        assert_eq!(native.name, "user");
        assert_eq!(class.fields.len(), 2);
        assert_eq!(class.fields[0].name, "姓名");
        assert_eq!(class.fields[0].native_alias.as_deref(), Some("name"));
        assert_eq!(class.fields[1].name, "年龄");
        assert_eq!(class.fields[1].native_alias, None);
        assert_eq!(hir.top_order, vec![HirTopItem::Class { class_index: 0 }]);
    }

    #[test]
    fn 接口保留嵌入方法签名可见性与顶层顺序() {
        let source = "\
公开 接口 有名的说话者
    嵌入 未来接口
    嵌入 未来接口
    方法 说话(整数 次数, 任意... 其余) -> 字符串
    方法 取名(字符串 前缀 = \"名\") -> 字符串
结束
函数 甲()
    返回 空
结束
模型 鹦鹉
结束
变量 数量 = 1
";
        let hir = lower_src(source);
        assert_eq!(hir.interfaces.len(), 1);
        let interface = &hir.interfaces[0];
        assert_eq!(interface.name, "有名的说话者");
        assert_eq!(interface.embeds, vec!["未来接口", "未来接口"]);
        assert_eq!(interface.visibility, HirVisibility::Public);
        assert_eq!(interface.pos.line, 1);
        assert_eq!(interface.methods.len(), 2);
        assert_eq!(interface.methods[0].name, "说话");
        assert_eq!(interface.methods[0].return_types, vec!["字符串"]);
        assert_eq!(interface.methods[0].params.len(), 2);
        assert_eq!(interface.methods[0].params[0].name, "次数");
        assert_eq!(interface.methods[0].params[0].type_name, "整数");
        assert!(!interface.methods[0].params[0].variadic);
        assert_eq!(interface.methods[0].params[1].name, "其余");
        assert_eq!(interface.methods[0].params[1].type_name, "");
        assert!(interface.methods[0].params[1].variadic);
        assert_eq!(interface.methods[1].name, "取名");
        assert_eq!(interface.methods[1].return_types, vec!["字符串"]);
        assert_eq!(interface.methods[1].params[0].name, "前缀");
        assert_eq!(interface.methods[1].params[0].type_name, "字符串");
        assert!(matches!(
            interface.methods[1].params[0].default.as_deref(),
            Some(HirExpr::Str(value, _)) if value == "名"
        ));
        assert_eq!(hir.functions.len(), 1, "接口签名不应进入函数表");
        assert_eq!(hir.exports, vec!["有名的说话者"]);
        assert_eq!(
            hir.top_order,
            vec![
                HirTopItem::Interface { interface_index: 0 },
                HirTopItem::Function {
                    name: "甲".to_string(),
                    func_index: 0,
                },
                HirTopItem::Class { class_index: 0 },
                HirTopItem::Entry(0),
            ]
        );
        let debug = format!("{interface:?}");
        assert!(!debug.contains("StoreLocal"));
        assert!(!debug.contains("InterfaceChunk"));
    }

    #[test]
    fn 命名类型保留底层类型可见性与顶层顺序() {
        let source = "\
定义 函数 甲()
    返回 空
结束
公开 类型 状态 整数
类型 标识 字符串 或 整数
模型 点
结束
变量 x = 1
定义 点 的 方法 面积()
    返回 1
结束
";
        let hir = lower_src(source);
        assert_eq!(hir.named_types.len(), 2);
        assert_eq!(hir.named_types[0].name, "状态");
        assert_eq!(hir.named_types[0].base_type, "整数");
        assert_eq!(hir.named_types[0].visibility, HirVisibility::Public);
        assert_eq!(hir.named_types[0].pos.line, 4);
        assert_eq!(hir.named_types[1].name, "标识");
        assert_eq!(hir.named_types[1].base_type, "字符串|整数");
        assert_eq!(hir.named_types[1].visibility, HirVisibility::File);
        assert_eq!(hir.exports, vec!["状态".to_string()]);
        assert_eq!(hir.entry.len(), 1, "TypeDef 不应产生 entry 语句");
        assert_eq!(
            hir.top_order,
            vec![
                HirTopItem::Function {
                    name: "甲".to_string(),
                    func_index: 0,
                },
                HirTopItem::NamedType {
                    named_type_index: 0,
                },
                HirTopItem::NamedType {
                    named_type_index: 1,
                },
                HirTopItem::Class { class_index: 0 },
                HirTopItem::Entry(0),
                HirTopItem::Method { method_index: 0 },
            ]
        );
    }

    #[test]
    fn 类型声明与接口的块级边界明确报错() {
        let cases = [
            (
                "定义 函数 内部()\n    类型 状态 整数\n结束\n",
                "Stmt::TypeDef",
                "仅支持模块顶层",
            ),
            (
                "定义 函数 内部()\n    接口 内部接口\n        方法 说话()\n    结束\n结束\n",
                "Stmt::Interface",
                "接口声明仅支持模块顶层",
            ),
        ];
        for (source, expected_what, expected_reason) in cases {
            let (program, errors) = parse_program(source);
            assert!(errors.is_empty(), "源码应无解析错误：{errors:?}");
            let err = lower_program(&program).expect_err("范围外类型面构造应被拒绝");
            let LowerError::UnsupportedConstruct {
                what, reason, pos, ..
            } = err;
            assert_eq!(what, expected_what);
            assert!(reason.contains(expected_reason), "实际原因：{reason}");
            assert!(pos.line > 0);
        }
    }

    #[test]
    fn 普通方法保留接收者原形参默认值与返回类型() {
        let source = "\
模型 点
    属性 整数 横
结束
定义 点 的 方法 平移(任意 自己, 整数 增量 = 2) -> 整数
    自己.横 = 自己.横 加 增量
    返回 自己.横
结束
定义 点 的 方法 求和(整数... 项) -> 整数
    返回 0
结束
";
        let hir = lower_src(source);
        assert_eq!(hir.methods.len(), 2);
        let method = &hir.methods[0];
        assert_eq!(method.class_name, "点");
        assert_eq!(method.receiver_name, "自己");
        assert_eq!(method.pos.line, 4);
        assert_eq!(method.function.name, "平移");
        assert_eq!(method.function.visibility, HirVisibility::File);
        assert_eq!(method.function.return_types, vec!["整数".to_string()]);
        assert_eq!(method.function.params.len(), 2);
        assert_eq!(method.function.params[0].name, "自己");
        // `任意` 与未标注类型在 AST DeclType 中均为空串。
        assert_eq!(method.function.params[0].type_name, "");
        assert!(method.function.params[0].default.is_none());
        assert_eq!(method.function.params[1].name, "增量");
        assert_eq!(method.function.params[1].type_name, "整数");
        assert!(method.function.params[1].default.is_some());
        assert_eq!(method.function.body.len(), 2);

        let variadic = &hir.methods[1].function.params[0];
        assert_eq!(variadic.name, "项");
        assert!(variadic.variadic);
    }

    #[test]
    fn 方法顶层顺序与公开导出按包裹形态区分() {
        let source = "\
定义 函数 甲()
    返回 空
结束
模型 点
结束
定义 点 的 公开 方法 面积() -> 整数
    返回 1
结束
公开 定义 点 的 方法 描述() -> 字符串
    返回 \"点\"
结束
变量 x = 1
定义 函数 乙()
    返回 空
结束
";
        let hir = lower_src(source);
        assert_eq!(hir.methods.len(), 2);
        assert_eq!(hir.exports, vec!["描述".to_string()]);
        assert_eq!(hir.methods[0].function.visibility, HirVisibility::Public);
        assert_eq!(hir.methods[1].function.visibility, HirVisibility::Public);
        assert_eq!(
            hir.top_order,
            vec![
                HirTopItem::Function {
                    name: "甲".to_string(),
                    func_index: 0,
                },
                HirTopItem::Class { class_index: 0 },
                HirTopItem::Method { method_index: 0 },
                HirTopItem::Method { method_index: 1 },
                HirTopItem::Entry(0),
                HirTopItem::Function {
                    name: "乙".to_string(),
                    func_index: 1,
                },
            ]
        );
    }

    #[test]
    fn 扩展方法保留目标primitive参数与公开导出() {
        let source = "\
定义 字符串 的 公开 方法 感叹(任意 自己, 整数 次数 = 1) -> 字符串
    返回 自己
结束
公开 定义 状态 的 方法 问候(整数... 项) -> 整数
    返回 1
结束
类型 状态 整数
定义 状态 的 方法 描述() -> 整数
    返回 1
结束
";
        let hir = lower_src(source);
        assert_eq!(hir.extension_methods.len(), 3);
        assert!(hir.methods.is_empty());
        assert_eq!(hir.exports, vec!["问候".to_string()]);

        let first = &hir.extension_methods[0];
        assert_eq!(first.target_name, "字符串");
        assert!(first.primitive);
        assert_eq!(first.receiver_name, "自己");
        assert!(first.pos.line > 0);
        assert_eq!(first.function.name, "感叹");
        assert_eq!(first.function.visibility, HirVisibility::Public);
        assert_eq!(first.function.return_types, vec!["字符串".to_string()]);
        assert_eq!(first.function.params.len(), 2);
        assert_eq!(first.function.params[0].name, "自己");
        assert_eq!(first.function.params[0].type_name, "");
        assert!(first.function.params[1].default.is_some());
        assert_eq!(first.function.body.len(), 1);

        let second = &hir.extension_methods[1];
        assert_eq!(second.target_name, "状态");
        assert!(!second.primitive);
        assert_eq!(second.function.name, "问候");
        assert_eq!(second.function.visibility, HirVisibility::Public);
        assert_eq!(second.function.params.len(), 1);
        assert!(second.function.params[0].variadic);

        let third = &hir.extension_methods[2];
        assert_eq!(third.target_name, "状态");
        assert!(!third.primitive);
        assert_eq!(third.function.name, "描述");
        assert_eq!(third.function.visibility, HirVisibility::File);
    }

    #[test]
    fn 扩展方法与函数普通方法及类型声明保持源码交错() {
        let source = "\
定义 函数 甲()
    返回 空
结束
定义 状态 的 方法 前置()
    返回 1
结束
类型 状态 整数
模型 点
结束
定义 点 的 方法 面积()
    返回 1
结束
变量 x = 1
定义 字符串 的 方法 感叹()
    返回 \"!\"
结束
定义 函数 乙()
    返回 空
结束
";
        let hir = lower_src(source);
        assert_eq!(hir.extension_methods.len(), 2);
        assert_eq!(hir.methods.len(), 1);
        assert_eq!(hir.named_types.len(), 1);
        assert_eq!(
            hir.top_order,
            vec![
                HirTopItem::Function {
                    name: "甲".to_string(),
                    func_index: 0,
                },
                HirTopItem::ExtensionMethod {
                    extension_method_index: 0,
                },
                HirTopItem::NamedType {
                    named_type_index: 0,
                },
                HirTopItem::Class { class_index: 0 },
                HirTopItem::Method { method_index: 0 },
                HirTopItem::Entry(0),
                HirTopItem::ExtensionMethod {
                    extension_method_index: 1,
                },
                HirTopItem::Function {
                    name: "乙".to_string(),
                    func_index: 1,
                },
            ]
        );
    }

    #[test]
    fn 方法切片外形态显式报错() {
        use fan_ast::stmt::{MethodDef, Stmt, VarDecl};

        fn parse_method(source: &str) -> fan_ast::Program {
            let (program, errors) = parse_program(source);
            assert!(errors.is_empty(), "源码应无解析错误：{errors:?}");
            program
        }

        fn assert_method_error(program: &fan_ast::Program, expected_what: &str) {
            let err = lower_program(program).expect_err("切片外方法必须报错");
            let LowerError::UnsupportedConstruct { what, reason, .. } = err;
            assert_eq!(what, expected_what);
            assert!(!reason.is_empty());
        }

        let mut tagged = parse_method("定义 点 的 方法 计算()\n    返回 1\n结束\n");
        let Stmt::MethodDef(method) = &mut tagged.statements[0] else {
            panic!("应为方法");
        };
        method.function.tags.push(fan_ast::expr::TagExpr {
            pos: method.pos,
            type_name: "标记".to_string(),
            positional: Vec::new(),
            named: Vec::new(),
        });
        assert_method_error(&tagged, "MethodDef.function.tags");

        let mut native = parse_method("定义 点 的 方法 计算()\n    返回 1\n结束\n");
        let Stmt::MethodDef(method) = &mut native.statements[0] else {
            panic!("应为方法");
        };
        method.function.native = Some(Box::new(fan_ast::expr::NativeDecl::parse(
            "codec.echo",
            method.pos,
        )));
        assert_method_error(&native, "MethodDef.function.native");

        let mut segmented = parse_method("定义 点 的 方法 计算()\n    返回 1\n结束\n");
        let Stmt::MethodDef(method) = &mut segmented.statements[0] else {
            panic!("应为方法");
        };
        method.function.name_segments = vec!["计算".to_string(), "为".to_string()];
        assert_method_error(&segmented, "MethodDef.function.name_segments");

        // 手工把顶层方法移入函数体，绕过 parser 的顶层限制，验证 lower_stmt 边界。
        let mut inner = parse_method("定义 点 的 方法 计算()\n    返回 1\n结束\n");
        let method: MethodDef = match inner.statements.remove(0) {
            Stmt::MethodDef(method) => method,
            other => panic!("应为方法，实际 {other:?}"),
        };
        let mut outer = parse_method("定义 函数 外层()\n    返回 空\n结束\n");
        let Stmt::VarDecl(VarDecl {
            value: Some(fan_ast::Expr::Function(function)),
            ..
        }) = &mut outer.statements[0]
        else {
            panic!("应为普通函数声明");
        };
        function.body.statements.push(Stmt::MethodDef(method));
        assert_method_error(&outer, "Stmt::MethodDef");
    }

    #[test]
    fn 函数表达式递归保留签名默认值与位置且不进入顶层表() {
        let source = "\
定义 函数 外层(整数 基数)
    变量 翻倍 = (整数 x) => x 乘 基数
    变量 取默认 = 函数(整数 x = 3)
        返回 x 加 基数
    结束
    返回 翻倍(21)
结束
";
        let hir = lower_src(source);
        assert_eq!(hir.functions.len(), 1, "只有外层函数进入顶层函数表");
        assert_eq!(hir.top_order.len(), 1);
        let outer = &hir.functions[0];
        assert_eq!(outer.body.len(), 3);

        let HirStmt::Let { name, value, .. } = &outer.body[0] else {
            panic!("首条应为翻倍局部声明");
        };
        assert_eq!(name, "翻倍");
        let HirExpr::Function { function, pos } = value else {
            panic!("初值应为函数表达式");
        };
        assert_eq!(function.name, "");
        assert_eq!(function.params.len(), 1);
        assert_eq!(function.params[0].name, "x");
        assert_eq!(function.params[0].type_name, "整数");
        assert_eq!(function.params[0].default, None);
        assert_eq!(function.body.len(), 1, "箭头表达式体应降级为 Return");
        assert_eq!(function.pos, *pos);
        assert!(pos.line > 0 && pos.column > 0);

        let HirStmt::Let {
            value: default_value,
            ..
        } = &outer.body[1]
        else {
            panic!("第二条应为默认参数函数声明");
        };
        let HirExpr::Function {
            function: default_func,
            ..
        } = default_value
        else {
            panic!("初值应为匿名函数");
        };
        let default = default_func.params[0]
            .default
            .as_ref()
            .expect("应保留默认值");
        assert!(matches!(default.as_ref(), HirExpr::Int(3, _)));
        assert_eq!(default_func.return_types, Vec::<String>::new());
        assert_eq!(default_func.body.len(), 1);

        let debug = format!("{hir:?}");
        assert!(!debug.contains("MakeClosure"));
        assert!(!debug.contains("UpvalueDesc"));
        assert!(!debug.contains("LoadLocal"));
    }

    #[test]
    fn 局部具名函数保留名字和局部声明位置() {
        let source = "\
定义 函数 外层()
    函数 增加()
        返回 1
    结束
    返回 增加()
结束
";
        let hir = lower_src(source);
        assert_eq!(hir.functions.len(), 1);
        let HirStmt::ImplicitAssign { name, value, pos } = &hir.functions[0].body[0] else {
            panic!("无关键字的局部具名函数应表示为 ImplicitAssign + Function");
        };
        assert_eq!(name, "增加");
        assert!(pos.line > 0);
        let HirExpr::Function { function, .. } = value else {
            panic!("局部声明初值应为函数表达式");
        };
        assert_eq!(function.name, "增加");
        assert!(function.mixfix.is_none());
        assert_eq!(function.body.len(), 1);
        assert!(matches!(&hir.functions[0].body[1], HirStmt::Return(_, _)));
    }

    #[test]
    fn 函数表达式的native分段明确报错() {
        use fan_ast::stmt::{Stmt, VarDecl};

        fn parse_outer() -> fan_ast::Program {
            let source = "\
定义 函数 外层()
    函数 内层()
        返回 1
    结束
    返回 内层()
结束
";
            let (program, errors) = parse_program(source);
            assert!(errors.is_empty(), "{errors:?}");
            program
        }

        fn inner_function(program: &mut fan_ast::Program) -> &mut fan_ast::expr::FunctionLit {
            let Stmt::VarDecl(VarDecl {
                value: Some(fan_ast::Expr::Function(outer)),
                ..
            }) = &mut program.statements[0]
            else {
                panic!("应为外层函数");
            };
            let Stmt::VarDecl(VarDecl {
                value: Some(fan_ast::Expr::Function(inner)),
                ..
            }) = &mut outer.body.statements[0]
            else {
                panic!("应为内层函数");
            };
            inner
        }

        for case in ["native", "segmented"] {
            let mut program = parse_outer();
            let pos = {
                let function = inner_function(&mut program);
                match case {
                    "native" => {
                        function.native = Some(Box::new(fan_ast::expr::NativeDecl::parse(
                            "codec.echo",
                            function.pos,
                        )));
                    }
                    "segmented" => {
                        function.name_segments = vec!["内层".to_string(), "为".to_string()]
                    }
                    _ => unreachable!(),
                }
                function.pos
            };
            let err = lower_program(&program).expect_err("不支持的函数表达式形态应失败");
            let LowerError::UnsupportedConstruct {
                what, pos: err_pos, ..
            } = err;
            assert_eq!(what, "Expr::Function");
            assert_eq!(err_pos, pos);
        }
    }

    #[test]
    fn 顶层与局部函数声明标签按顺序完整保留() {
        let source = "\
@第一标记(基数)
@第二标记(\"文本\", 命名 = 2)
公开 定义 函数 带标签(整数 基数)
    @局部标记(基数)
    函数 局部()
        返回 基数
    结束
    返回 局部()
结束
";
        let hir = lower_src(source);
        assert_eq!(hir.functions.len(), 1);
        assert_eq!(hir.exports, vec!["带标签".to_string()]);
        let function = &hir.functions[0];
        assert_eq!(function.tags.len(), 2);
        assert_eq!(function.tags[0].type_name, "第一标记");
        assert_eq!(function.tags[1].type_name, "第二标记");
        assert!(matches!(
            &function.tags[0].positional[0],
            HirExpr::Ident { name, .. } if name == "基数"
        ));
        assert!(matches!(
            &function.tags[1].positional[0],
            HirExpr::Str(value, _) if value == "文本"
        ));
        assert_eq!(function.tags[1].named[0].name, "命名");
        assert!(matches!(
            function.tags[1].named[0].value,
            HirExpr::Int(2, _)
        ));

        let value = match &function.body[0] {
            HirStmt::ImplicitAssign { value, .. } | HirStmt::Let { value, .. } => value,
            other => panic!("局部函数应为声明语句，实际 {other:?}"),
        };
        let HirExpr::Function {
            function: local, ..
        } = value
        else {
            panic!("局部声明初值应为函数");
        };
        assert_eq!(local.tags.len(), 1);
        assert_eq!(local.tags[0].type_name, "局部标记");
        assert!(matches!(
            &local.tags[0].positional[0],
            HirExpr::Ident { name, .. } if name == "基数"
        ));
    }

    #[test]
    fn 非声明返回位置的函数标签明确报错() {
        use fan_ast::stmt::Stmt;

        let source = "\
定义 函数 外层()
    返回 函数()
        返回 1
    结束
结束
";
        let (program, errors) = parse_program(source);
        assert!(errors.is_empty(), "{errors:?}");
        let mut program = program;
        let Stmt::VarDecl(outer_decl) = &mut program.statements[0] else {
            panic!("应为外层函数声明");
        };
        let Some(fan_ast::Expr::Function(outer)) = outer_decl.value.as_mut() else {
            panic!("应为外层函数");
        };
        let Stmt::Return(ret) = &mut outer.body.statements[0] else {
            panic!("应为返回语句");
        };
        let fan_ast::Expr::Function(function) = &mut ret.values[0] else {
            panic!("应直接返回函数字面量");
        };
        function.tags.push(fan_ast::expr::TagExpr {
            pos: function.pos,
            type_name: "标记".to_string(),
            positional: Vec::new(),
            named: Vec::new(),
        });
        let err = lower_program(&program).expect_err("返回位置的标签函数必须失败");
        let LowerError::UnsupportedConstruct { what, reason, .. } = err;
        assert_eq!(what, "Expr::Function");
        assert!(reason.contains("非直接变量声明位置"));
    }

    #[test]
    fn native函数标签明确报错而非静默丢弃() {
        use fan_ast::stmt::Stmt;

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
        let Some(fan_ast::Expr::Function(function)) = decl.value.as_mut() else {
            panic!("应为函数");
        };
        function.tags.push(fan_ast::expr::TagExpr {
            pos: function.pos,
            type_name: "标记".to_string(),
            positional: Vec::new(),
            named: Vec::new(),
        });
        let err = lower_program(&program).expect_err("native 标签必须失败");
        let LowerError::UnsupportedConstruct { what, reason, .. } = err;
        assert_eq!(what, "FunctionLit.tags");
        assert!(reason.contains("native"));
    }

    #[test]
    fn defer调用与函数字面量保留表达式树且不进入顶层表() {
        let source = "\
定义 函数 外层(整数 当前值)
    稍后 清理(当前值)
    稍后 函数()
        稍后 清理()
    结束
结束
";
        let hir = lower_src(source);
        assert_eq!(hir.functions.len(), 1, "只有外层函数进入顶层表");
        assert_eq!(hir.top_order.len(), 1);
        let body = &hir.functions[0].body;
        assert_eq!(body.len(), 2);

        let HirStmt::Defer { call, pos } = &body[0] else {
            panic!("首条应为 Defer");
        };
        assert!(pos.line > 0 && pos.column > 0);
        let HirExpr::Call { name, args, .. } = &**call else {
            panic!("延迟目标应为普通调用");
        };
        assert_eq!(name, "清理");
        assert_eq!(args.len(), 1);
        assert!(matches!(&args[0], HirExpr::Ident { name, .. } if name == "当前值"));

        let HirStmt::Defer { call, .. } = &body[1] else {
            panic!("第二条应为 Defer");
        };
        let HirExpr::Function { function, .. } = &**call else {
            panic!("延迟目标应为函数字面量");
        };
        assert_eq!(function.name, "");
        assert_eq!(function.body.len(), 1);
        assert!(matches!(&function.body[0], HirStmt::Defer { .. }));
        assert!(!format!("{hir:?}").contains("__稍后实参"));
        assert!(!format!("{hir:?}").contains("RegisterDefer"));
    }

    #[test]
    fn defer成员与间接调用保留相应调用节点() {
        let source = "\
定义 函数 外层()
    稍后 记录器.写入(1)
    稍后 回调表[0](2)
结束
";
        let hir = lower_src(source);
        let body = &hir.functions[0].body;
        let HirStmt::Defer { call: first, .. } = &body[0] else {
            panic!("首条应为 Defer");
        };
        assert!(
            matches!(&**first, HirExpr::MethodCall { name, args, .. } if name == "写入" && args.len() == 1)
        );
        let HirStmt::Defer { call: second, .. } = &body[1] else {
            panic!("次条应为 Defer");
        };
        assert!(matches!(&**second, HirExpr::IndirectCall { args, .. } if args.len() == 1));
    }

    #[test]
    fn defer非法目标与直接展开实参明确报错() {
        use fan_ast::stmt::{Stmt, VarDecl};

        fn parse_outer() -> fan_ast::Program {
            let (program, errors) = parse_program("定义 函数 外层()\n    稍后 清理(1)\n结束\n");
            assert!(errors.is_empty(), "{errors:?}");
            program
        }

        fn first_defer(program: &mut fan_ast::Program) -> &mut fan_ast::stmt::DeferStmt {
            let Stmt::VarDecl(VarDecl {
                value: Some(fan_ast::Expr::Function(outer)),
                ..
            }) = &mut program.statements[0]
            else {
                panic!("应为外层函数");
            };
            let Stmt::Defer(defer) = &mut outer.body.statements[0] else {
                panic!("首条应为 Defer");
            };
            defer
        }

        let mut invalid_target = parse_outer();
        let defer = first_defer(&mut invalid_target);
        let pos = defer.pos;
        defer.call = fan_ast::Expr::Ident(fan_ast::expr::Ident {
            pos,
            name: "清理".to_string(),
        });
        let err = lower_program(&invalid_target).expect_err("非调用目标应失败");
        assert!(format!("{err}").contains("Stmt::Defer"), "实际：{err}");
        assert!(format!("{err}").contains("只支持函数调用"), "实际：{err}");

        let mut spread = parse_outer();
        let defer = first_defer(&mut spread);
        let pos = defer.pos;
        let fan_ast::Expr::Call(call) = &mut defer.call else {
            panic!("应为调用");
        };
        call.args
            .push(fan_ast::Expr::Spread(fan_ast::expr::SpreadExpr {
                pos,
                value: Box::new(fan_ast::Expr::Ident(fan_ast::expr::Ident {
                    pos,
                    name: "项".to_string(),
                })),
            }));
        let err = lower_program(&spread).expect_err("直接展开实参应失败");
        assert!(format!("{err}").contains("Stmt::Defer"), "实际：{err}");
        assert!(format!("{err}").contains("暂不支持展开实参"), "实际：{err}");
    }

    #[test]
    fn defer函数字面量的native分段和标签仍明确报错() {
        use fan_ast::stmt::{Stmt, VarDecl};

        for case in ["tags", "native", "segmented"] {
            let source = "\
定义 函数 外层()
    稍后 函数()
        返回 1
    结束
结束
";
            let (mut program, errors) = parse_program(source);
            assert!(errors.is_empty(), "{errors:?}");
            let Stmt::VarDecl(VarDecl {
                value: Some(fan_ast::Expr::Function(outer)),
                ..
            }) = &mut program.statements[0]
            else {
                panic!("应为外层函数");
            };
            let Stmt::Defer(defer) = &mut outer.body.statements[0] else {
                panic!("首条应为 Defer");
            };
            let fan_ast::Expr::Function(function) = &mut defer.call else {
                panic!("Defer 目标应为函数字面量");
            };
            let pos = function.pos;
            match case {
                "tags" => function.tags.push(fan_ast::expr::TagExpr {
                    pos,
                    type_name: "标记".to_string(),
                    positional: Vec::new(),
                    named: Vec::new(),
                }),
                "native" => {
                    function.native = Some(Box::new(fan_ast::expr::NativeDecl::parse(
                        "codec.echo",
                        pos,
                    )));
                }
                "segmented" => function.name_segments = vec!["内层".to_string(), "为".to_string()],
                _ => unreachable!(),
            }
            let err = lower_program(&program).expect_err("非法 Defer 函数字面量应失败");
            let LowerError::UnsupportedConstruct { what, .. } = err;
            assert_eq!(what, "Expr::Function");
        }
    }
}
