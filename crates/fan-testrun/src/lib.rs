//! 凡语言测试运行器：发现 `*_测试.凡` 并执行其中的测试函数。
//!
//! 对应 Go 版 `internal/testrun`。判定规则与之一致：
//!
//! - 文件：名字以 `_测试.凡` / `_test.凡` / `_测试.fan` / `_test.fan` 结尾
//! - 用例：顶层声明、值是一个函数字面量，且名字以 `测试`/`Test` 开头，
//!   或函数上带 `@测试`/`@test` 标签
//! - 执行：逐个无参调用；抛出错误即记为失败
//!
//! 测试文件先整体求值一遍（顶层 `导入`、辅助函数等），再逐个调用用例，
//! 因此用例之间共享同一份环境。

use fan_ast::{Expr, Ident, Program, Stmt, TagExpr};
pub use fan_code::VmCodegen;
use fan_eval::{default_modules_dirs, FanError, Interpreter};
use fan_object::{Object, Runtime};
use fan_parser::parse_program;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

mod vm_run;

/// 测试执行引擎：树遍历求值器（默认）或栈式字节码虚拟机。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Engine {
    #[default]
    Tree,
    Vm,
}

impl Engine {
    /// 解析引擎名，接受英文与中文取值，与 CLI 的 `--engine` 取值一致。
    pub fn parse(value: &str) -> Result<Engine, String> {
        match value {
            "tree" | "树" => Ok(Engine::Tree),
            "vm" | "虚拟机" => Ok(Engine::Vm),
            other => Err(format!("未知引擎：{other}（可选 tree/树 或 vm/虚拟机）")),
        }
    }
}

/// 一个测试用例。
#[derive(Debug, Clone)]
pub struct TestCase {
    pub name: String,
    pub line: usize,
    pub column: usize,
}

/// 一次失败。
#[derive(Debug, Clone)]
pub struct Failure {
    pub name: String,
    pub line: usize,
    pub column: usize,
    pub reason: String,
}

/// 一次跳过：当前引擎不具备该用例所需能力（如协程并发仅 VM 支持），显式跳过而非记失败。
#[derive(Debug, Clone)]
pub struct Skip {
    pub name: String,
    pub line: usize,
    pub column: usize,
    pub reason: String,
}

/// 单个测试文件的执行结果。
#[derive(Debug, Clone, Default)]
pub struct FileResult {
    pub path: String,
    pub tests: Vec<TestCase>,
    pub failures: Vec<Failure>,
    /// 因引擎能力缺失而跳过的用例（不计入失败，不影响退出码）。
    pub skipped: Vec<Skip>,
    /// 文件级错误（解析失败、求值失败等），非空则整个文件无法继续。
    pub setup_error: String,
}

impl FileResult {
    /// 该文件是否有失败（跳过不算失败）。
    pub fn failed(&self) -> bool {
        !self.setup_error.is_empty() || !self.failures.is_empty()
    }
}

/// 判断一条错误是否属于「当前引擎不支持、应跳过」而非真实失败。
///
/// 协程并发（管道/启动/选择/任务组）仅在虚拟机引擎实现；tree/Go 宿主的并发模块
/// 兜底函数体与 `启动` 语句统一报带 `ENGINE_UNSUPPORTED` 码的可恢复错误。优先按稳定
/// 错误码判定；消息子串匹配仅作旧产物/未带码路径的兼容兜底。
fn is_engine_unsupported(reason: &str) -> bool {
    reason.contains("仅支持虚拟机引擎") || reason.contains("请使用 --engine=vm")
}

/// 按稳定错误码判定引擎能力缺失。错误对象的 `inspect` 会把码渲染进消息
/// （形如 `错误：...（ENGINE_UNSUPPORTED）`），故同时提供按 `FanError.code` 与按
/// 渲染文本两条判定，优先码、文本兜底。
fn is_engine_unsupported_code(code: Option<&str>) -> bool {
    matches!(code, Some(c) if c == fan_object::ENGINE_UNSUPPORTED)
}

/// 一批结果中是否存在失败。
pub fn has_failure(results: &[FileResult]) -> bool {
    results.iter().any(|r| r.failed())
}

/// 统计信息。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Summary {
    pub files: usize,
    pub passed: usize,
    pub failed: usize,
    /// 因引擎能力缺失而跳过的用例数（不计失败）。
    pub skipped: usize,
}

/// 测试运行器。
pub struct Runner;

impl Runner {
    /// 在 `target`（文件或目录）下发现并执行测试，使用默认树遍历引擎。
    pub fn run(target: &str) -> Result<Vec<FileResult>, String> {
        Self::run_with_engine(target, Engine::Tree)
    }

    /// 在 `target` 下发现并执行测试，显式选择执行引擎。
    ///
    /// VM 默认使用 HIR 代码生成；需要显式 AST 对照时调用
    /// [`Runner::run_with_engine_and_codegen`]。
    pub fn run_with_engine(target: &str, engine: Engine) -> Result<Vec<FileResult>, String> {
        Self::run_with_engine_and_codegen(target, engine, VmCodegen::default())
    }

    /// 在 `target` 下发现并执行测试，同时指定 VM 代码生成路径。
    pub fn run_with_engine_and_codegen(
        target: &str,
        engine: Engine,
        codegen: VmCodegen,
    ) -> Result<Vec<FileResult>, String> {
        let root = std::path::absolute(Path::new(target))
            .map_err(|e| format!("路径 {} 无法解析：{}", target, e))?;
        if !root.exists() {
            return Err(format!("目标不存在：{}", target));
        }
        let paths = discover_files(&root);
        let results: Vec<FileResult> = paths
            .iter()
            .map(|p| run_file_with_engine_and_codegen(p, engine, codegen))
            .collect();
        Ok(results)
    }

    /// 汇总统计。
    pub fn summary(results: &[FileResult]) -> Summary {
        let mut summary = Summary {
            files: results.len(),
            ..Summary::default()
        };
        for r in results {
            let failed = r.failures.len() + if r.setup_error.is_empty() { 0 } else { 1 };
            summary.failed += failed;
            summary.skipped += r.skipped.len();
            summary.passed += r
                .tests
                .len()
                .saturating_sub(r.failures.len())
                .saturating_sub(r.skipped.len());
        }
        summary
    }
}

/// 找出目标下的全部测试文件，按路径排序。
fn discover_files(root: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if root.is_file() {
        if is_test_file(root) {
            paths.push(root.to_path_buf());
        }
        return paths;
    }
    collect_dir(root, &mut paths);
    paths.sort();
    paths
}

fn collect_dir(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            // 跳过隐藏目录与依赖目录
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name == "node_modules" || name == "vendor" {
                continue;
            }
            collect_dir(&path, out);
        } else if is_test_file(&path) {
            out.push(path);
        }
    }
}

/// 是否为测试文件。
pub fn is_test_file(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    ["_测试.凡", "_test.凡", "_测试.fan", "_test.fan"]
        .iter()
        .any(|suffix| name.ends_with(suffix))
}

/// 执行单个测试文件（默认树遍历引擎）。
pub fn run_file(path: &Path) -> FileResult {
    run_file_with_engine(path, Engine::Tree)
}

/// 以指定引擎执行单个测试文件。
///
/// VM 默认使用 HIR 代码生成；需要显式 AST 对照时调用
/// [`run_file_with_engine_and_codegen`]。
pub fn run_file_with_engine(path: &Path, engine: Engine) -> FileResult {
    run_file_with_engine_and_codegen(path, engine, VmCodegen::default())
}

/// 以指定引擎和 VM 代码生成路径执行单个测试文件。
pub fn run_file_with_engine_and_codegen(
    path: &Path,
    engine: Engine,
    codegen: VmCodegen,
) -> FileResult {
    let display = path.to_string_lossy().to_string();
    let source = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => {
            return FileResult {
                path: display,
                tests: Vec::new(),
                failures: Vec::new(),
                skipped: Vec::new(),
                setup_error: format!("无法读取：{}", e),
            }
        }
    };
    let (program, errors) = parse_program(&source);
    if !errors.is_empty() {
        let messages: Vec<String> = errors.0.iter().map(|e| e.to_string()).collect();
        return FileResult {
            path: display,
            tests: Vec::new(),
            failures: Vec::new(),
            skipped: Vec::new(),
            setup_error: messages.join("\n"),
        };
    }

    // 用例判定是纯语法职责，两引擎共用同一套收集规则。
    let tests = collect_tests(&program);
    match engine {
        Engine::Vm => vm_run::run_file_vm(path, tests, codegen),
        Engine::Tree => run_file_tree(path, &program, tests),
    }
}

/// 树遍历引擎的测试执行：整体求值后逐用例无参调用。
fn run_file_tree(path: &Path, program: &Program, tests: Vec<TestCase>) -> FileResult {
    let display = path.to_string_lossy().to_string();
    let dir = path
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let rt = Rc::new(RefCell::new(Runtime::new()));
    rt.borrow_mut()
        .set_process_context(display.clone(), Vec::new());
    let mut interp = Interpreter::for_script(rt, default_modules_dirs(&dir), &dir, &display);

    if let Err(e) = interp.run(program) {
        // 整文件级「引擎不支持」（如文件顶层直接 启动）：降级为整组用例跳过，不记失败。
        // 优先按稳定错误码 ENGINE_UNSUPPORTED 判定，消息匹配仅作兼容兜底。
        if is_engine_unsupported_code(e.code.as_deref()) || is_engine_unsupported(&e.display()) {
            let skipped = tests
                .iter()
                .map(|case| Skip {
                    name: case.name.clone(),
                    line: case.line,
                    column: case.column,
                    reason: e.display(),
                })
                .collect();
            return FileResult {
                path: display,
                tests,
                failures: Vec::new(),
                skipped,
                setup_error: String::new(),
            };
        }
        return FileResult {
            path: display,
            tests: Vec::new(),
            failures: Vec::new(),
            skipped: Vec::new(),
            setup_error: e.display(),
        };
    }

    let mut failures = Vec::new();
    let mut skipped = Vec::new();
    for case in &tests {
        if let Err(e) = call_test(&mut interp, case) {
            let reason = e.display();
            // 优先按错误码 ENGINE_UNSUPPORTED 判定，消息匹配仅作兼容兜底。
            if is_engine_unsupported_code(e.code.as_deref()) || is_engine_unsupported(&reason) {
                skipped.push(Skip {
                    name: case.name.clone(),
                    line: case.line,
                    column: case.column,
                    reason,
                });
            } else {
                failures.push(Failure {
                    name: case.name.clone(),
                    line: case.line,
                    column: case.column,
                    reason,
                });
            }
        }
    }
    FileResult {
        path: display,
        tests,
        failures,
        skipped,
        setup_error: String::new(),
    }
}

/// 从顶层声明里收集测试用例。
fn collect_tests(program: &Program) -> Vec<TestCase> {
    let mut cases = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for stmt in &program.statements {
        let Some((name, pos, _lit)) = test_from_statement(stmt) else {
            continue;
        };
        // 同名只取一次（后声明的会覆盖先声明的绑定）
        if !seen.insert(name.clone()) {
            continue;
        }
        cases.push(TestCase {
            name,
            line: pos.line,
            column: pos.column,
        });
    }
    cases
}

/// 识别一条语句是否为测试声明，返回 (名字, 位置, 函数字面量)。
fn test_from_statement(stmt: &Stmt) -> Option<(String, fan_ast::Position, &fan_ast::FunctionLit)> {
    match stmt {
        Stmt::VarDecl(v) => {
            let Expr::Function(lit) = v.value.as_ref()? else {
                return None;
            };
            if is_test_function(&v.name, lit) {
                Some((v.name.clone(), v.pos, lit))
            } else {
                None
            }
        }
        Stmt::Visibility(v) => test_from_statement(&v.inner),
        _ => None,
    }
}

/// 名字以 `测试`/`Test` 开头，或带 `@测试`/`@test` 标签。
fn is_test_function(name: &str, lit: &fan_ast::FunctionLit) -> bool {
    if name.starts_with("测试") || name.starts_with("Test") {
        return true;
    }
    lit.tags
        .iter()
        .any(|t: &TagExpr| t.type_name == "测试" || t.type_name == "test")
}

/// 构造一次对测试函数的无参调用并执行。
fn call_test(interp: &mut Interpreter, case: &TestCase) -> Result<Object, FanError> {
    let pos = fan_ast::Position {
        line: case.line,
        column: case.column,
    };
    let call = Expr::Call(fan_ast::CallExpr {
        pos,
        callee: Box::new(Expr::Ident(Ident {
            pos,
            name: case.name.clone(),
        })),
        args: Vec::new(),
        mixfix: None,
    });
    let program = Program::new(vec![Stmt::Expr(fan_ast::ExpressionStmt {
        pos,
        expr: call,
    })]);
    interp.run(&program)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        path
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fan-testrun-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn 按错误码识别引擎不支持且改文案不影响() {
        // 新路径：仅凭稳定码判定，不含任何中文提示子串也能命中。
        assert!(is_engine_unsupported_code(Some(
            fan_object::ENGINE_UNSUPPORTED
        )));
        assert!(!is_engine_unsupported_code(Some("CHANNEL_CLOSED")));
        assert!(!is_engine_unsupported_code(None));
        // 兼容兜底：未带码的旧产物仍可按消息识别。
        assert!(is_engine_unsupported("第1行：启动（协程）仅支持虚拟机引擎"));
        assert!(is_engine_unsupported("请使用 --engine=vm 运行"));
        assert!(!is_engine_unsupported("普通运行时错误"));
    }

    #[test]
    fn 识别测试文件名() {
        assert!(is_test_file(Path::new("a/数组_测试.凡")));
        assert!(is_test_file(Path::new("a_test.fan")));
        assert!(!is_test_file(Path::new("a/数组.凡")));
    }

    #[test]
    fn 通过的函数不计失败() {
        let dir = temp_dir("pass");
        let path = write(&dir, "甲_测试.凡", "函数 测试甲()\n    变量 值 = 1\n结束\n");
        let result = run_file(&path);
        assert_eq!(result.setup_error, "");
        assert_eq!(result.tests.len(), 1);
        assert!(result.failures.is_empty(), "{:?}", result.failures);
        assert!(!result.failed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 断言失败记为失败() {
        // 刻意不依赖标准库：单元测试不应受外部 fan-sdk 部署位置影响
        let dir = temp_dir("fail");
        let path = write(
            &dir,
            "乙_测试.凡",
            "函数 测试乙()\n    崩溃了(\"故意失败\")\n结束\n",
        );
        let result = run_file(&path);
        assert_eq!(result.tests.len(), 1);
        assert_eq!(result.failures.len(), 1);
        assert!(
            result.failures[0].reason.contains("故意失败"),
            "实际：{}",
            result.failures[0].reason
        );
        assert!(result.failed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 解析失败记为文件级错误() {
        let dir = temp_dir("parse");
        let path = write(&dir, "丙_测试.凡", "变量 = = =\n");
        let result = run_file(&path);
        assert!(!result.setup_error.is_empty(), "应有文件级错误");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 非测试函数不被收集() {
        let dir = temp_dir("skip");
        let path = write(
            &dir,
            "丁_测试.凡",
            "函数 辅助()\n    返回 1\n结束\n函数 测试丁()\n    变量 值 = 辅助()\n结束\n",
        );
        let result = run_file(&path);
        assert_eq!(result.tests.len(), 1);
        assert_eq!(result.tests[0].name, "测试丁");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 目录发现与统计() {
        let dir = temp_dir("dir");
        write(&dir, "甲_测试.凡", "函数 测试甲()\n    变量 值 = 1\n结束\n");
        write(&dir, "非测试.凡", "变量 值 = 1\n");
        let results = Runner::run(&dir.to_string_lossy()).unwrap();
        assert_eq!(results.len(), 1, "只应发现测试文件");
        let summary = Runner::summary(&results);
        assert_eq!(summary.files, 1);
        assert_eq!(summary.passed, 1);
        assert_eq!(summary.failed, 0);
        assert!(!has_failure(&results));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 目标不存在时报错() {
        let err = Runner::run("绝不存在的目录-凡").unwrap_err();
        assert!(err.contains("目标不存在"), "实际：{}", err);
    }

    #[test]
    fn vm引擎通过的函数不计失败() {
        let dir = temp_dir("vm-pass");
        let path = write(
            &dir,
            "甲_测试.凡",
            "函数 测试甲()\n    变量 组 = [1, 2]\n    如果 组.长度 不等于 2 那么\n      崩溃了(\"长度不对\")\n    结束\n结束\n",
        );
        let result = run_file_with_engine(&path, Engine::Vm);
        assert_eq!(result.setup_error, "");
        assert_eq!(result.tests.len(), 1);
        assert!(result.failures.is_empty(), "{:?}", result.failures);
        assert!(!result.failed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vm嵌套模块在hir与ast下均执行() {
        let dir = temp_dir("vm-codegen-import");
        let lib = dir.join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        write(
            &lib,
            "运算.凡",
            "公开 函数 相加(整数 a, 整数 b) -> 整数\n  返回 a 加 b\n结束\n",
        );
        write(
            &lib,
            "几何.凡",
            "导入 \"lib/运算\" 作为 运\n\
             公开 函数 面积(整数 宽, 整数 高) -> 整数\n  返回 运.相加(宽, 高) 乘 2\n结束\n",
        );
        let path = write(
            &dir,
            "嵌套_测试.凡",
            "导入 \"lib/几何\" 作为 几何\n\
             函数 测试嵌套导入()\n\
             \x20   如果 几何.面积(3, 4) 不等于 14 那么\n\
             \x20     崩溃了(\"嵌套模块结果不对\")\n\
             \x20   结束\n\
             结束\n",
        );

        for codegen in [VmCodegen::Hir, VmCodegen::Ast] {
            let results =
                Runner::run_with_engine_and_codegen(&path.to_string_lossy(), Engine::Vm, codegen)
                    .unwrap();
            assert_eq!(results.len(), 1);
            let result = &results[0];
            assert_eq!(result.setup_error, "", "{codegen:?}");
            assert_eq!(result.tests.len(), 1, "{codegen:?}");
            assert!(
                result.failures.is_empty(),
                "{codegen:?}: {:?}",
                result.failures
            );
            let summary = Runner::summary(&results);
            assert_eq!(summary.passed, 1);
            assert_eq!(summary.failed, 0);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vm引擎单用例失败被隔离() {
        let dir = temp_dir("vm-fail");
        let path = write(
            &dir,
            "乙_测试.凡",
            "函数 测试通过()\n    变量 值 = 1\n结束\n\
             函数 测试失败()\n    崩溃了(\"故意失败\")\n结束\n",
        );
        let result = run_file_with_engine(&path, Engine::Vm);
        assert_eq!(result.tests.len(), 2);
        assert_eq!(result.failures.len(), 1, "仅一个用例失败，另一个不受影响");
        assert_eq!(result.failures[0].name, "测试失败");
        assert!(
            result.failures[0].reason.contains("故意失败"),
            "实际：{}",
            result.failures[0].reason
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vm引擎解析失败记文件级错误() {
        let dir = temp_dir("vm-parse");
        let path = write(&dir, "丙_测试.凡", "变量 = = =\n");
        let result = run_file_with_engine(&path, Engine::Vm);
        assert!(!result.setup_error.is_empty(), "应有文件级错误");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 两引擎对同一测试结果一致() {
        let dir = temp_dir("engines");
        let path = write(
            &dir,
            "丁_测试.凡",
            "函数 测试数组()\n    变量 组 = [1, 2, 3]\n    如果 组.反转[0] 不等于 3 那么\n      崩溃了(\"反转不对\")\n    结束\n结束\n\
             函数 测试字典()\n    变量 表 = {\"甲\": 1}\n    如果 表.长度 不等于 1 那么\n      崩溃了(\"字典长度不对\")\n    结束\n结束\n",
        );
        let tree = run_file_with_engine(&path, Engine::Tree);
        let vm = run_file_with_engine(&path, Engine::Vm);
        assert!(tree.failures.is_empty(), "tree: {:?}", tree.failures);
        assert!(vm.failures.is_empty(), "vm: {:?}", vm.failures);
        assert_eq!(tree.tests.len(), vm.tests.len());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
