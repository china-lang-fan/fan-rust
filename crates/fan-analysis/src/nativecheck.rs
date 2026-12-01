//! `定义 原生("模块.函数")` 的静态诊断。
//!
//! 运行时语义是「native 优先、找不到则静默回退函数体」，因此 native 名拼错
//! 不会产生任何运行时信号。这里在**不执行程序**的前提下，静态读取 fan-native
//! 编译期注册的 core/ext 内建名单，对三类「找不到」给出 Warning 级提示，
//! 不阻断运行（回退仍会发生）：
//!
//! 1. 无模块前缀且名字不在 core 内建里；
//! 2. 模块名没有任何 ext 实现；
//! 3. 模块存在但其中没有该函数名。

use std::collections::{HashMap, HashSet};

use fan_ast::expr::Expr;
use fan_ast::stmt::Stmt;
use fan_ast::{NativeDecl, Program};
use fan_native::ext;

use crate::diagnostic::{Diagnostic, Severity};

/// 静态 native 目录：core 名集合 + 各扩展模块的函数名集合。
///
/// 全部来自编译期内建描述符，构造过程不触碰文件系统、不执行代码。
#[derive(Debug, Default)]
struct NativeCatalog {
    /// core 组内建名（无模块前缀时查这里）。
    core: HashSet<&'static str>,
    /// 归一模块名 → 该模块提供的函数名。
    ext_modules: HashMap<String, HashSet<&'static str>>,
}

impl NativeCatalog {
    fn build() -> Self {
        NativeCatalog {
            core: fan_native::core::specs().iter().map(|s| s.name).collect(),
            ext_modules: ext::ext_catalog(),
        }
    }

    /// 校验一条原生声明，返回 0 或 1 条 Warning。
    fn check_decl(&self, decl: &NativeDecl) -> Option<Diagnostic> {
        let (line, column) = (decl.pos.line, decl.pos.column);
        let warn = |msg: String| Diagnostic::new(line, column, Severity::Warning, "native", msg);

        match &decl.module {
            // 无模块前缀：只能命中 core 已注册内建。
            None => {
                if self.core.contains(decl.name.as_str()) {
                    None
                } else {
                    Some(warn(format!(
                        "原生绑定 {} 未在 core 内建中注册，运行时将回退执行函数体",
                        decl.spec
                    )))
                }
            }
            // 带模块前缀：core 组也允许带点号的契约名（如 codec.echoUser），
            // 先按完整 spec 查 core 全名单；未命中再按 ext 模块目录解析。
            Some(module) => {
                if self.core.contains(decl.spec.as_str()) {
                    None
                } else {
                    let key = ext::normalize_module(module);
                    match self.ext_modules.get(&key) {
                        None => Some(warn(format!(
                            "原生绑定模块 {} 没有 ext 实现，运行时将回退执行函数体",
                            module
                        ))),
                        Some(names) => {
                            if names.contains(decl.name.as_str()) {
                                None
                            } else {
                                Some(warn(format!(
                                    "模块 {} 中没有原生函数 {}，运行时将回退执行函数体",
                                    module, decl.name
                                )))
                            }
                        }
                    }
                }
            }
        }
    }
}

/// 遍历程序里所有带 `原生` 声明的函数，产出 native 诊断。
pub fn check_native_bindings(prog: &Program) -> Vec<Diagnostic> {
    let catalog = NativeCatalog::build();
    let mut diags = Vec::new();
    for stmt in &prog.statements {
        let inner = match stmt {
            Stmt::Visibility(v) => &*v.inner,
            other => other,
        };
        match inner {
            Stmt::VarDecl(v) => {
                let Some(Expr::Function(f)) = &v.value else {
                    continue;
                };
                if let Some(decl) = &f.native {
                    if let Some(diag) = catalog.check_decl(decl) {
                        diags.push(diag);
                    }
                }
            }
            Stmt::Class(_) => {
                // 模型级未注册告警无静态名单（宿主自定义类型）；重复契约名由
                // check_duplicate_native_types 统一检测。
            }
            _ => {}
        }
    }
    diags
}

/// 跨全部模型检测重复的模型级原生类型名，冲突时产出 Error 级诊断。
pub fn check_duplicate_native_types(prog: &Program) -> Vec<Diagnostic> {
    let mut seen: HashMap<String, (String, usize, usize)> = HashMap::new();
    let mut diags = Vec::new();
    for stmt in &prog.statements {
        let inner = match stmt {
            Stmt::Visibility(v) => &*v.inner,
            other => other,
        };
        let Stmt::Class(c) = inner else { continue };
        let Some(decl) = &c.native else { continue };
        let key = decl.spec.clone();
        if let Some((prev_name, _, _)) = seen.get(&key) {
            diags.push(Diagnostic::new(
                decl.pos.line,
                decl.pos.column,
                Severity::Error,
                "native",
                format!(
                    "原生类型名 {key} 已被模型 {prev_name} 绑定，模型 {} 不能重复绑定",
                    c.name
                ),
            ));
        } else {
            seen.insert(key, (c.name.clone(), decl.pos.line, decl.pos.column));
        }
    }
    diags
}

#[cfg(test)]
mod tests {
    use super::*;
    use fan_parser::parse_program;

    fn diag_codes(src: &str) -> Vec<(String, Severity)> {
        let (prog, errors) = parse_program(src);
        assert!(errors.is_empty(), "解析错误：{errors}");
        check_native_bindings(&prog)
            .into_iter()
            .map(|d| (d.code, d.severity))
            .collect()
    }

    fn warnings(src: &str) -> Vec<Diagnostic> {
        let (prog, errors) = parse_program(src);
        assert!(errors.is_empty(), "解析错误：{errors}");
        check_native_bindings(&prog)
    }

    #[test]
    fn core已注册名无诊断() {
        // print 是 core 内建。
        let src = "定义 原生(\"print\") 函数 输出(任意... 内容)\n    返回 空\n结束\n";
        assert!(warnings(src).is_empty());
    }

    #[test]
    fn 未注册core名告警() {
        let src = "定义 原生(\"不存在的函数\") 函数 甲()\n    返回 空\n结束\n";
        let diags = warnings(src);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].severity, Severity::Warning);
        assert_eq!(diags[0].code, "native");
        assert!(diags[0].message.contains("core 内建"));
    }

    #[test]
    fn 扩展模块命中静态注册无诊断() {
        let src = "定义 原生(\"json.jsonEncode\") 函数 生成(任意 值)\n    返回 空\n结束\n";
        assert!(warnings(src).is_empty());
    }

    #[test]
    fn 中文模块别名可识别() {
        let src =
            "定义 原生(\"正则.regexMatch\") 函数 匹配(任意 模式, 任意 文本)\n    返回 空\n结束\n";
        assert!(warnings(src).is_empty());
    }

    #[test]
    fn 模块中无此函数告警() {
        let src = "定义 原生(\"json.不存在\") 函数 甲()\n    返回 空\n结束\n";
        let diags = warnings(src);
        assert_eq!(diags.len(), 1);
        assert!(diags[0].message.contains("没有原生函数"));
    }

    #[test]
    fn 未知模块告警() {
        let src = "定义 原生(\"不存在的模块.某某\") 函数 甲()\n    返回 空\n结束\n";
        let diags = warnings(src);
        assert_eq!(diags.len(), 1);
        assert!(diags[0].message.contains("没有 ext 实现"));
    }

    #[test]
    fn 普通函数不产生native诊断() {
        let src = "函数 甲()\n    返回 1\n结束\n";
        assert!(warnings(src).is_empty());
    }

    #[test]
    fn 诊断级别为warning不阻断() {
        let src = "定义 原生(\"nope\") 函数 甲()\n    返回 1\n结束\n";
        assert_eq!(
            diag_codes(src),
            vec![("native".to_string(), Severity::Warning)]
        );
    }

    #[test]
    fn 原生模型不触发函数native告警() {
        let src = "\
定义 原生(\"user\") 模型 用户
    原生(\"name\") 属性 字符串 姓名
结束
";
        assert!(warnings(src).is_empty());
    }

    #[test]
    fn 重复模型原生类型名报错() {
        let src = "\
定义 原生(\"user\") 模型 甲
    属性 整数 年龄
结束
定义 原生(\"user\") 模型 乙
    属性 整数 年龄
结束
";
        let (prog, errors) = parse_program(src);
        assert!(errors.is_empty());
        let diags = check_duplicate_native_types(&prog);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].severity, Severity::Error);
        assert!(diags[0].message.contains("user"));
    }

    #[test]
    fn 带点号core探针名不误报() {
        // codec.echoUser 注册在 core 组但带模块前缀，不应被 ext 目录逻辑误判。
        let src = "定义 原生(\"codec.echoUser\") 函数 回声(任意 入参)\n    返回 空\n结束\n";
        assert!(warnings(src).is_empty());
    }

    #[test]
    fn 未知带前缀模块仍告警() {
        let src = "定义 原生(\"不存在模块.函数\") 函数 甲()\n    返回 空\n结束\n";
        let diags = warnings(src);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].severity, Severity::Warning);
    }

    #[test]
    fn 不同模型原生类型名无诊断() {
        let src = "\
定义 原生(\"user\") 模型 甲
    属性 整数 年龄
结束
定义 原生(\"order\") 模型 乙
    属性 整数 序号
结束
";
        let (prog, errors) = parse_program(src);
        assert!(errors.is_empty());
        assert!(check_duplicate_native_types(&prog).is_empty());
    }
}
