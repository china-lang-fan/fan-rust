//! 栈式虚拟机（VM）测试执行路径。
//!
//! 与树遍历（tree）路径共用测试文件发现与用例判定（见 `lib.rs` 的
//! `collect_tests`/`is_test_function`），仅执行后端不同：
//!
//! 1. 把整个测试文件编译为 VM 主模块并整体运行一遍，使顶层 `导入`、辅助函数就绪，
//!    顶层测试函数闭包落入入口槽（与 tree「先整体求值再逐用例调用」语义一致）。
//! 2. 按编译产物 `top_slots` 把测试名解析到顶层槽位，取出函数闭包逐个零参调用。
//!
//! 测试函数是模块私有的，但这里读的是编译产物的顶层槽位而非模块公开导出表，
//! 因此无需修改测试可见性。模块加载器复刻 fan-cli 的 `FsModuleLoader` 装配，
//! 让主/子 VM 共享同一组运行时、闭包表、模块表与分派表。

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use fan_code::{compile_program_for_vm, VmCodegen};
use fan_eval::{default_modules_dirs, register_builtins};
use fan_object::{ModuleValue, Object, Runtime};
use fan_parser::parse_program;
use fan_vm::{
    ModuleId, ModuleLoader, SharedMethodTables, SharedMixfixRegistry, SharedModules,
    SharedRegistry, Vm, VmError, VmResult, MAIN_MODULE,
};

use crate::{Failure, FileResult, TestCase};

/// 跨嵌套加载共享的可变核心：缓存、模块块所有权、ID 分配与环检测。
struct Core {
    search_dirs: Vec<String>,
    codegen: VmCodegen,
    runtime: Rc<RefCell<Runtime>>,
    registry: SharedRegistry,
    modules: SharedModules,
    mixfix: SharedMixfixRegistry,
    methods: SharedMethodTables,
    path_to_id: HashMap<String, ModuleId>,
    loaded: HashMap<String, Object>,
    loading: Vec<String>,
    next_id: ModuleId,
}

/// 基于文件系统的测试模块加载器，结构与 fan-cli 的生产加载器一致。
struct FsTestLoader {
    core: Rc<RefCell<Core>>,
}

impl FsTestLoader {
    fn new(
        script_dir: &str,
        runtime: Rc<RefCell<Runtime>>,
        registry: SharedRegistry,
        modules: SharedModules,
        mixfix: SharedMixfixRegistry,
        methods: SharedMethodTables,
    ) -> FsTestLoader {
        let core = Rc::new(RefCell::new(Core {
            search_dirs: default_modules_dirs(script_dir),
            codegen: VmCodegen::default(),
            runtime,
            registry,
            modules,
            mixfix,
            methods,
            path_to_id: HashMap::new(),
            loaded: HashMap::new(),
            loading: Vec::new(),
            next_id: 1,
        }));
        FsTestLoader { core }
    }

    fn with_codegen(self, codegen: VmCodegen) -> Self {
        self.core.borrow_mut().codegen = codegen;
        self
    }

    fn proxy(&self) -> FsTestLoader {
        FsTestLoader {
            core: Rc::clone(&self.core),
        }
    }
}

impl ModuleLoader for FsTestLoader {
    fn load(&mut self, path: &str) -> VmResult<Object> {
        let full = {
            let core = self.core.borrow();
            resolve_path(&core.search_dirs, path).map_err(VmError::new)?
        };
        if let Some(cached) = self.core.borrow().loaded.get(&full).cloned() {
            return Ok(cached);
        }
        if self.core.borrow().loading.iter().any(|p| p == &full) {
            return Err(VmError::new(format!("检测到循环导入：{path}")));
        }
        self.core.borrow_mut().loading.push(full.clone());

        let outcome = self.execute(&full);

        let mut core = self.core.borrow_mut();
        if core.loading.last() == Some(&full) {
            core.loading.pop();
        } else {
            core.loading.retain(|p| p != &full);
        }
        let module = outcome?;
        core.loaded.insert(full, module.clone());
        Ok(module)
    }
}

impl FsTestLoader {
    fn execute(&mut self, full: &str) -> VmResult<Object> {
        let codegen = self.core.borrow().codegen;
        let id = {
            let core = self.core.borrow();
            core.path_to_id.get(full).copied()
        };
        let id = match id {
            Some(id) => id,
            None => {
                let source = std::fs::read_to_string(full)
                    .map_err(|e| VmError::new(format!("读取模块 {full} 失败：{e}")))?;
                let (program, errors) = parse_program(&source);
                if !errors.is_empty() {
                    return Err(VmError::new(format!(
                        "模块 {full} 解析失败：{}",
                        errors.0.first().expect("至少一个解析错误")
                    )));
                }
                let chunk = compile_program_for_vm(&program, codegen).map_err(VmError::new)?;
                let mut core = self.core.borrow_mut();
                let id = core.next_id;
                core.next_id += 1;
                core.modules.borrow_mut().insert(id, Rc::new(chunk));
                core.path_to_id.insert(full.to_string(), id);
                id
            }
        };

        let (chunk, runtime, registry, modules, mixfix, methods) = {
            let core = self.core.borrow();
            let chunk = Rc::clone(core.modules.borrow().get(&id).expect("模块已注册"));
            (
                chunk,
                Rc::clone(&core.runtime),
                Rc::clone(&core.registry),
                Rc::clone(&core.modules),
                Rc::clone(&core.mixfix),
                Rc::clone(&core.methods),
            )
        };
        let exports = chunk.exports.clone();
        let top_slots = chunk.top_slots.clone();
        let native_exports = chunk.native_exports.clone();
        let name = Path::new(full)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| full.to_string());

        let proxy = self.proxy();
        let mut vm = Vm::new_unlinked(id, &chunk, runtime.clone())
            .with_shared_registry(registry)
            .with_shared_modules(modules)
            .with_shared_mixfix_registry(mixfix)
            .with_shared_method_tables(methods)
            .with_loader(Box::new(proxy));
        vm.link_module(id, &chunk);
        let base = vm.slots_len();
        vm.run_module(id)?;

        let mut module = ModuleValue::new(name);
        for export in &exports {
            // `定义 公开 原生(...)` 的原生别名不占运行期槽值，直接从 Runtime 取真实 Builtin
            // （与 fan-cli 的生产加载器保持一致，否则跨模块原生成员会解析为空）。
            if let Some((_, spec)) = native_exports.iter().find(|(alias, _)| alias == export) {
                let builtin = runtime.borrow().lookup_native(spec).or_else(|| {
                    spec.rsplit_once('.')
                        .and_then(|(_, short)| runtime.borrow().lookup_native(short))
                });
                if let Some(builtin) = builtin {
                    module.set(export.clone(), Object::Builtin(builtin));
                    continue;
                }
            }
            if let Some((_, slot)) = top_slots.iter().find(|(n, _)| n == export) {
                let value = vm.entry_slot(base, *slot);
                module.set(export.clone(), value);
            }
        }
        Ok(Object::Module(Rc::new(RefCell::new(module))))
    }
}

fn resolve_path(search_dirs: &[String], path: &str) -> Result<String, String> {
    let candidates = candidate_names(path);
    if Path::new(path).is_absolute() {
        return candidates
            .into_iter()
            .find(|p| Path::new(p).is_file())
            .ok_or_else(|| format!("找不到模块：{path}"));
    }
    let mut search: Vec<PathBuf> = Vec::new();
    for dir in search_dirs {
        for c in &candidates {
            search.push(Path::new(dir).join(c));
        }
    }
    for c in &candidates {
        search.push(PathBuf::from(c));
    }
    search
        .into_iter()
        .find(|p| p.is_file())
        .map(|p| p.to_string_lossy().to_string())
        .ok_or_else(|| format!("找不到模块：{path}"))
}

fn candidate_names(path: &str) -> Vec<String> {
    let has_ext = Path::new(path)
        .extension()
        .map(|e| e.eq_ignore_ascii_case("凡") || e.eq_ignore_ascii_case("fan"))
        .unwrap_or(false);
    if has_ext {
        vec![path.to_string()]
    } else {
        vec![
            format!("{path}.凡"),
            format!("{path}.fan"),
            path.to_string(),
        ]
    }
}

/// 以 VM 引擎执行单个测试文件，产出与 tree 路径同构的 [`FileResult`]。
pub fn run_file_vm(path: &Path, tests: Vec<TestCase>, codegen: VmCodegen) -> FileResult {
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

    let dir = path
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let rt = Rc::new(RefCell::new(Runtime::new()));
    rt.borrow_mut()
        .set_process_context(display.clone(), Vec::new());
    register_builtins(&mut rt.borrow_mut());

    let module = match compile_program_for_vm(&program, codegen) {
        Ok(m) => m,
        Err(e) => {
            return FileResult {
                path: display,
                tests,
                failures: Vec::new(),
                skipped: Vec::new(),
                setup_error: e,
            }
        }
    };

    // 先建未链接的主 VM，取出其共享表句柄，再用同一组表构造加载器（复刻 CLI 装配，
    // 确保主模块已登记的模块表不被新建空表替换）。
    let vm = Vm::new_unlinked(MAIN_MODULE, &module, Rc::clone(&rt));
    let registry = vm.shared_registry();
    let modules = vm.shared_modules();
    let mixfix = vm.shared_mixfix_registry();
    let methods = vm.shared_method_tables();
    let loader = FsTestLoader::new(
        &dir,
        Rc::clone(&rt),
        Rc::clone(&registry),
        Rc::clone(&modules),
        Rc::clone(&mixfix),
        Rc::clone(&methods),
    )
    .with_codegen(codegen);
    let mut vm = vm
        .with_shared_registry(registry)
        .with_shared_modules(modules)
        .with_shared_mixfix_registry(mixfix)
        .with_shared_method_tables(methods)
        .with_loader(Box::new(loader));
    vm.link_main_module();

    // 整体执行一遍：就绪顶层导入与辅助函数，测试函数闭包落入入口槽。
    let entry_base = vm.slots_len();
    if let Err(e) = vm.run() {
        return FileResult {
            path: display,
            tests,
            failures: Vec::new(),
            skipped: Vec::new(),
            setup_error: format!("{e}"),
        };
    }

    // 测试名 → 顶层槽位。
    let slot_by_name: HashMap<String, u16> = module.top_slots.iter().cloned().collect();
    let mut failures = Vec::new();
    for case in &tests {
        let Some(slot) = slot_by_name.get(&case.name).copied() else {
            failures.push(Failure {
                name: case.name.clone(),
                line: case.line,
                column: case.column,
                reason: "VM 顶层槽位找不到该测试函数".to_string(),
            });
            continue;
        };
        let callee = vm.entry_slot(entry_base, slot);
        if let Err(VmError { message, .. }) = vm.invoke_zero_arg(callee) {
            failures.push(Failure {
                name: case.name.clone(),
                line: case.line,
                column: case.column,
                reason: message,
            });
        }
    }

    FileResult {
        path: display,
        tests,
        failures,
        skipped: Vec::new(),
        setup_error: String::new(),
    }
}
